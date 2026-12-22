//! VST2 plugin hosting — raw FFI, no external crate.
//!
//! The `vst` crate (vst-rs) is deprecated upstream: Steinberg discontinued
//! VST2 licensing in 2018 and the crate is no longer maintained. VST 2.4's
//! ABI is small and has been frozen since ~2006 (`AEffect` C struct +
//! opcode-based dispatcher), so — mirroring how `clap.rs` already hosts CLAP
//! without a dependency — we talk to it directly via `libloading`.
//!
//! Lifecycle:
//!   1. dlopen() the DLL, resolve `VSTPluginMain` (2.4) or legacy `main`.
//!   2. entry(host_callback) → `AEffect*`; validate magic + API version.
//!   3. effOpen → effSetSampleRate/effSetBlockSize → effMainsChanged(1) → effStartProcess.
//!   4. processReplacing() per audio block.
//!   5. Drop: effEditClose (if open) → effStopProcess → effMainsChanged(0) → effClose.

use anyhow::{anyhow, Result};
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::plugins::core::{crash_protection::guard_native, transport};
use crate::plugins::types::{ParameterView, PluginParameter};

// ── Raw VST 2.4 ABI ──────────────────────────────────────────────────────────

const VST_MAGIC: i32 = 0x5673_7450_u32 as i32; // 'VstP'
const EFF_FLAGS_HAS_EDITOR: i32 = 1 << 0;
/// The plugin saves its settings as an opaque chunk (effGetChunk/effSetChunk).
const EFF_FLAGS_PROGRAM_CHUNKS: i32 = 1 << 5;

/// Layout fixed by the VST 2.4 SDK (`aeffect.h`). Field names are
/// snake_case here; the ABI only cares about offsets/types.
#[repr(C)]
pub(crate) struct AEffect {
    magic: i32,
    dispatcher: unsafe extern "C" fn(*mut AEffect, i32, i32, isize, *mut c_void, f32) -> isize,
    process: unsafe extern "C" fn(*mut AEffect, *const *const f32, *mut *mut f32, i32),
    set_parameter: unsafe extern "C" fn(*mut AEffect, i32, f32),
    get_parameter: unsafe extern "C" fn(*mut AEffect, i32) -> f32,
    num_programs: i32,
    num_params: i32,
    num_inputs: i32,
    num_outputs: i32,
    flags: i32,
    resvd1: isize,
    resvd2: isize,
    initial_delay: i32,
    real_qualities: i32,
    off_qualities: i32,
    io_ratio: f32,
    object: *mut c_void,
    user: *mut c_void,
    unique_id: i32,
    version: i32,
    process_replacing: unsafe extern "C" fn(*mut AEffect, *const *const f32, *mut *mut f32, i32),
    process_double_replacing: unsafe extern "C" fn(*mut AEffect, *const *const f64, *mut *mut f64, i32),
    future: [u8; 56],
}

/// `ERect` as filled in by `effEditGetRect` (top/left/bottom/right, 16-bit).
#[repr(C)]
struct ERect { top: i16, left: i16, bottom: i16, right: i16 }

/// Dispatcher opcodes actually used by this host (VST 2.4 spec).
mod eff {
    pub const OPEN:              i32 = 0;
    pub const CLOSE:             i32 = 1;
    pub const GET_PARAM_LABEL:   i32 = 6;  // ptr = char[]: the unit ("dB")
    pub const GET_PARAM_DISPLAY: i32 = 7;  // ptr = char[]: the current value as text
    pub const GET_PARAM_NAME:    i32 = 8;  // ptr = char[] (8 by the spec; plugins overrun it)
    pub const SET_SAMPLE_RATE:   i32 = 10;
    pub const SET_BLOCK_SIZE:    i32 = 11;
    pub const MAINS_CHANGED:     i32 = 12; // value: 1 = resume, 0 = suspend
    pub const EDIT_GET_RECT:     i32 = 13; // ptr = *mut *mut ERect (out)
    pub const EDIT_OPEN:         i32 = 14; // ptr = parent HWND
    pub const EDIT_CLOSE:        i32 = 15;
    pub const EDIT_IDLE:         i32 = 19;
    pub const GET_CHUNK:         i32 = 23; // ptr = *mut *mut c_void, index = 1 (prog)
    pub const SET_CHUNK:         i32 = 24; // ptr = data, value = size, index = 1
    pub const GET_VENDOR_NAME:   i32 = 47; // ptr = char[64]
    pub const GET_PRODUCT_NAME:  i32 = 48; // ptr = char[64]
    pub const GET_VST_VERSION:   i32 = 58; // return 2400 for VST 2.4
    pub const START_PROCESS:     i32 = 71; // after MAINS_CHANGED(1)
    pub const STOP_PROCESS:      i32 = 72; // before MAINS_CHANGED(0)
}

/// Function-pointer type for `VSTPluginMain` / legacy `main`.
type PluginEntryPoint = unsafe extern "C" fn(
    callback: extern "C" fn(*mut AEffect, i32, i32, isize, *mut c_void, f32) -> isize,
) -> *mut AEffect;

/// Sample rate / block size reported through the host callback. Process-wide
/// rather than per `AEffect`: every plugin in the chain runs at the same
/// rate and block size.
static HOST_SAMPLE_RATE: AtomicU32 = AtomicU32::new(48_000);
static HOST_BLOCK_SIZE: AtomicU32 = AtomicU32::new(512);

fn set_host_audio_config(sample_rate: f64, block_size: usize) {
    HOST_SAMPLE_RATE.store(sample_rate as u32, Ordering::Relaxed);
    HOST_BLOCK_SIZE.store(block_size as u32, Ordering::Relaxed);
}

/// `VstTimeInfo` (aeffectx.h, 8-byte packing on x64). The fields the audio
/// thread updates are atomics with the same layout as the `double`s the
/// plugin reads.
#[repr(C)]
struct VstTimeInfo {
    sample_pos: AtomicU64,    // double
    sample_rate: AtomicU64,   // double
    nano_seconds: f64,
    ppq_pos: AtomicU64,       // double
    tempo: AtomicU64,         // double
    bar_start_pos: AtomicU64, // double
    cycle_start_pos: f64,
    cycle_end_pos: f64,
    time_sig_numerator: i32,
    time_sig_denominator: i32,
    smpte_offset: i32,
    smpte_frame_rate: i32,
    samples_to_next_clock: i32,
    flags: i32,
}
const _: () = assert!(std::mem::size_of::<VstTimeInfo>() == 88);

// kVstTransportPlaying | kVstPpqPosValid | kVstTempoValid | kVstBarsValid | kVstTimeSigValid
const TIME_INFO_FLAGS: i32 = (1 << 1) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 13);

/// What `audioMasterGetTime` returns: the host transport (core::transport),
/// one for every VST2 plugin — they all run in the same chain.
static TIME_INFO: VstTimeInfo = VstTimeInfo::new();

impl VstTimeInfo {
    const fn new() -> Self {
        Self {
            sample_pos: AtomicU64::new(0),
            sample_rate: AtomicU64::new(0),
            nano_seconds: 0.0,
            ppq_pos: AtomicU64::new(0),
            tempo: AtomicU64::new(0x405E_0000_0000_0000), // 120.0; set_position stores the live tempo
            bar_start_pos: AtomicU64::new(0),
            cycle_start_pos: 0.0,
            cycle_end_pos: 0.0,
            time_sig_numerator: transport::TIME_SIG_NUM as i32,
            time_sig_denominator: transport::TIME_SIG_DENOM as i32,
            smpte_offset: 0,
            smpte_frame_rate: 0,
            samples_to_next_clock: 0,
            flags: TIME_INFO_FLAGS,
        }
    }

    /// Audio thread, before each processReplacing call.
    fn set_position(&self, sample_pos: i64, rate: f64) {
        let quarters = transport::quarters(sample_pos, rate);
        self.sample_pos.store((sample_pos as f64).to_bits(), Ordering::Relaxed);
        self.sample_rate.store(rate.to_bits(), Ordering::Relaxed);
        self.ppq_pos.store(quarters.to_bits(), Ordering::Relaxed);
        self.tempo.store(transport::tempo_bpm().to_bits(), Ordering::Relaxed);
        self.bar_start_pos.store(transport::bar_start(quarters).to_bits(), Ordering::Relaxed);
    }
}

/// Host callback (audioMaster opcodes):
///  - `Version` (1) confirms VST 2.4 support;
///  - `GetSampleRate` (16) / `GetBlockSize` (17): some plugins read them
///    instead of waiting for `effSetSampleRate`;
///  - `GetTime` (7): the host transport;
///  - `Automate` (0) / `EndEdit` (44): the user changed a parameter in the
///    plugin's editor — autosave (debounced), as VST3's endEdit does. Only
///    from the plugin host thread (where editors run): a plugin calling
///    this from its process() must not make the audio thread send/allocate.
///
/// Every other opcode can safely return 0.
extern "C" fn host_callback(
    _effect: *mut AEffect, opcode: i32, _index: i32, _value: isize, _ptr: *mut c_void, _opt: f32,
) -> isize {
    match opcode {
        0 | 44 => {
            if crate::core::host_thread::is_host_thread() {
                crate::core::autosave::request_plugin_chain_autosave();
            }
            (opcode == 44) as isize
        }
        1 => 2400,
        7 => &TIME_INFO as *const VstTimeInfo as isize,
        16 => HOST_SAMPLE_RATE.load(Ordering::Relaxed) as isize,
        17 => HOST_BLOCK_SIZE.load(Ordering::Relaxed) as isize,
        43 => 1, // audioMasterBeginEdit: nothing changed yet
        _ => 0,
    }
}

/// Tag of a state blob holding parameter values, for plugins without
/// `effFlagsProgramChunks` (their settings *are* their parameters):
/// magic, u32 LE count, then one f32 LE per parameter. Anything else in a
/// saved session is a plugin chunk.
const PARAM_STATE_MAGIC: &[u8; 8] = b"RLV2PRM1";

fn encode_param_state(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + values.len() * 4);
    out.extend_from_slice(PARAM_STATE_MAGIC);
    out.extend_from_slice(&(values.len() as u32).to_le_bytes());
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// `None` for anything that is not a complete parameter blob.
fn decode_param_state(data: &[u8]) -> Option<Vec<f32>> {
    let rest = data.strip_prefix(PARAM_STATE_MAGIC)?;
    let (count, values) = rest.split_first_chunk::<4>()?;
    let count = u32::from_le_bytes(*count) as usize;
    if values.len() != count.checked_mul(4)? {
        return None;
    }
    Some(values.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect())
}

/// Owns a loaded plugin's `AEffect*` and the DLL keeping it mapped.
pub(crate) struct RawPlugin {
    effect: *mut AEffect,
    _lib: libloading::Library, // keeps DLL mapped; dropped AFTER effClose
    editor_open: bool,
}

// SAFETY: processing and state (chunk) calls on `effect` are serialised by
// the Mutex<RawPlugin> in Vst2Processor. Editor and parameter calls go
// through `EffectHandle` without it — the documented exception.
unsafe impl Send for RawPlugin {}

impl RawPlugin {
    #[inline]
    fn dispatch(&self, op: i32, idx: i32, val: isize, p: *mut c_void, opt: f32) -> isize {
        unsafe { ((*self.effect).dispatcher)(self.effect, op, idx, val, p, opt) }
    }

    fn read_string(&self, opcode: i32) -> String {
        let mut buf = vec![0u8; 64];
        self.dispatch(opcode, 0, 0, buf.as_mut_ptr() as *mut c_void, 0.0);
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..nul]).into_owned()
    }

    fn num_inputs(&self)  -> i32 { unsafe { (*self.effect).num_inputs  } }
    fn num_outputs(&self) -> i32 { unsafe { (*self.effect).num_outputs } }
    pub(crate) fn has_editor(&self) -> bool { unsafe { (*self.effect).flags & EFF_FLAGS_HAS_EDITOR != 0 } }

    fn has_chunks(&self) -> bool { unsafe { (*self.effect).flags & EFF_FLAGS_PROGRAM_CHUNKS != 0 } }

    /// effMainsChanged(1) + effStartProcess.
    fn resume(&self) {
        self.dispatch(eff::MAINS_CHANGED, 0, 1, ptr::null_mut(), 0.0);
        self.dispatch(eff::START_PROCESS, 0, 0, ptr::null_mut(), 0.0);
    }

    /// effStopProcess + effMainsChanged(0).
    fn suspend(&self) {
        self.dispatch(eff::STOP_PROCESS, 0, 0, ptr::null_mut(), 0.0);
        self.dispatch(eff::MAINS_CHANGED, 0, 0, ptr::null_mut(), 0.0);
    }

    /// The plugin's chunk, or — without chunk support — its parameter
    /// values (see `PARAM_STATE_MAGIC`).
    fn get_state(&self) -> Vec<u8> {
        if self.has_chunks() {
            return self.get_chunk();
        }
        let handle = self.handle();
        let values: Vec<f32> = (0..handle.num_params()).map(|i| handle.get_parameter(i)).collect();
        if values.is_empty() { Vec::new() } else { encode_param_state(&values) }
    }

    fn set_state(&self, data: &[u8]) {
        match decode_param_state(data).filter(|_| !self.has_chunks()) {
            Some(values) => {
                let handle = self.handle();
                for (i, v) in values.iter().take(handle.num_params() as usize).enumerate() {
                    handle.set_parameter(i as i32, *v);
                }
            }
            // A chunk — also what older versions sent to every plugin.
            None => self.set_chunk(data),
        }
    }

    fn get_chunk(&self) -> Vec<u8> {
        let mut data_ptr: *mut c_void = ptr::null_mut();
        let size = self.dispatch(
            eff::GET_CHUNK, 1, 0,
            &mut data_ptr as *mut *mut c_void as *mut c_void,
            0.0,
        );
        if size > 0 && !data_ptr.is_null() {
            // SAFETY: plugin returned a valid buffer of `size` bytes.
            unsafe { std::slice::from_raw_parts(data_ptr as *const u8, size as usize).to_vec() }
        } else {
            Vec::new()
        }
    }

    fn set_chunk(&self, data: &[u8]) {
        self.dispatch(
            eff::SET_CHUNK, 1, data.len() as isize,
            data.as_ptr() as *mut c_void,
            0.0,
        );
    }

    /// Handle for the editor / parameter calls made without this mutex.
    pub(crate) fn handle(&self) -> EffectHandle {
        EffectHandle(self.effect)
    }

    /// Records that `EffectHandle::edit_open` succeeded (so Drop closes it).
    pub(crate) fn set_editor_open(&mut self) {
        self.editor_open = true;
    }

    /// Clears the editor-open mark; true if `effEditClose` is still owed.
    pub(crate) fn take_editor_open(&mut self) -> bool {
        std::mem::take(&mut self.editor_open)
    }

    fn editor_close(&mut self) {
        if self.take_editor_open() {
            self.handle().edit_close();
        }
    }
}

/// Editor and parameter calls (plugin host thread), made without the plugin
/// mutex on purpose: the audio thread `try_lock`s that mutex every block, and
/// holding it while an editor opens or repaints would drop blocks to dry
/// audio. Plugins expect these calls concurrently with processing (every
/// VST2 host opens editors and automates parameters while audio runs); the
/// editor window closes before the plugin is dropped.
#[derive(Clone, Copy)]
pub(crate) struct EffectHandle(pub(crate) *mut AEffect);

unsafe impl Send for EffectHandle {}

impl EffectHandle {
    fn dispatch(&self, op: i32, idx: i32, val: isize, p: *mut c_void, opt: f32) -> isize {
        unsafe { ((*self.0).dispatcher)(self.0, op, idx, val, p, opt) }
    }

    pub(crate) fn idle(&self) {
        self.dispatch(eff::EDIT_IDLE, 0, 0, ptr::null_mut(), 0.0);
    }

    /// Editor size via `effEditGetRect`. (0, 0) if unavailable.
    pub(crate) fn editor_size(&self) -> (i32, i32) {
        let mut rect_ptr: *mut ERect = ptr::null_mut();
        let ok = self.dispatch(
            eff::EDIT_GET_RECT, 0, 0,
            &mut rect_ptr as *mut *mut ERect as *mut c_void,
            0.0,
        );
        if ok != 0 && !rect_ptr.is_null() {
            // SAFETY: plugin-owned ERect, valid for the duration of this call.
            let r = unsafe { &*rect_ptr };
            ((r.right - r.left) as i32, (r.bottom - r.top) as i32)
        } else {
            (0, 0)
        }
    }

    /// `effEditOpen` — `parent` is a native window handle (HWND on Windows).
    pub(crate) fn edit_open(&self, parent: *mut c_void) -> bool {
        self.dispatch(eff::EDIT_OPEN, 0, 0, parent, 0.0) != 0
    }

    pub(crate) fn edit_close(&self) {
        self.dispatch(eff::EDIT_CLOSE, 0, 0, ptr::null_mut(), 0.0);
    }

    fn num_params(&self) -> i32 {
        unsafe { (*self.0).num_params }.max(0)
    }

    pub(crate) fn get_parameter(&self, index: i32) -> f32 {
        unsafe { ((*self.0).get_parameter)(self.0, index) }
    }

    pub(crate) fn set_parameter(&self, index: i32, value: f32) {
        unsafe { ((*self.0).set_parameter)(self.0, index, value) }
    }

    /// A per-parameter string opcode (name, label, display) for parameter `index`.
    fn param_string(&self, opcode: i32, index: i32) -> String {
        let mut buf = [0u8; 256];
        self.dispatch(opcode, index, 0, buf.as_mut_ptr() as *mut c_void, 0.0);
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..nul]).trim().to_string()
    }

    /// The plugin's text for the parameter's current value
    /// (`effGetParamDisplay` — VST2 has no call for any other value).
    pub(crate) fn param_text(&self, index: i32) -> String {
        if index < 0 || index >= self.num_params() {
            return String::new();
        }
        self.param_string(eff::GET_PARAM_DISPLAY, index)
    }

    /// Every parameter (id = index) with its current value; VST2 values
    /// are always 0..=1 and have no declared default, so the value at the
    /// time of the call stands in for it.
    pub(crate) fn parameters(&self) -> Vec<ParameterView> {
        (0..self.num_params())
            .map(|i| {
                let value = self.get_parameter(i) as f64;
                ParameterView {
                    param: PluginParameter {
                        id: i as u32,
                        name: self.param_string(eff::GET_PARAM_NAME, i),
                        value,
                        min: 0.0,
                        max: 1.0,
                        default: value,
                    },
                    text: self.param_string(eff::GET_PARAM_DISPLAY, i),
                    unit: self.param_string(eff::GET_PARAM_LABEL, i),
                    steps: 0,
                }
            })
            .collect()
    }

    /// Latency the plugin reports (`AEffect::initialDelay`) — a plain field.
    fn initial_delay(&self) -> u32 {
        unsafe { (*self.0).initial_delay }.max(0) as u32
    }
}

impl Drop for RawPlugin {
    fn drop(&mut self) {
        // Close the editor before shutdown to avoid use-after-free if the
        // plugin frees editor-related state during effClose.
        self.editor_close();
        self.suspend();
        self.dispatch(eff::CLOSE, 0, 0, ptr::null_mut(), 0.0);
        // _lib drops here, unloading the DLL.
    }
}

// ── Public Vst2Processor ─────────────────────────────────────────────────────

/// Wraps a loaded VST2 plugin instance and exposes the same surface as
/// `Vst3Processor` so `PluginInstance` can treat them uniformly.
pub struct Vst2Processor {
    /// Shared with the editor window (see `gui::vst2`) so editor open/close
    /// never races a concurrent `process_stereo` call.
    plugin: Arc<Mutex<RawPlugin>>,
    /// The same plugin, for the calls made without the mutex.
    effect: EffectHandle,
    /// Scratch buffers — avoids per-block heap allocation.
    in_l:  Vec<f32>,
    in_r:  Vec<f32>,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
    /// Channels past the first two: inputs read `zeros`, outputs write
    /// `discard`. One pointer per channel the plugin declares
    /// (max(numInputs, numOutputs, 2)), filled per chunk — pre-allocated
    /// so the audio thread never allocates.
    zeros:   Vec<f32>,
    discard: Vec<f32>,
    in_ptrs:  Vec<*const f32>,
    out_ptrs: Vec<*mut f32>,
    /// Block size negotiated via `effSetBlockSize` at load(). The real-time
    /// callback's actual block size can exceed this at runtime (see
    /// audio::manager's `BufferSize::Default`), so `process_stereo` chunks
    /// to this size instead of passing the raw block through — same fix
    /// already applied to vst3.rs for the identical host-contract issue.
    max_block: usize,
}

// SAFETY: the pointer vecs only ever point into this struct's own buffers
// and are rewritten before each use; the plugin itself is behind `plugin`.
unsafe impl Send for Vst2Processor {}

impl Vst2Processor {
    /// Load a VST2 plugin, configure it, and start processing.
    ///
    /// Tries `VSTPluginMain` first (VST 2.4 standard); falls back to the
    /// legacy `main` entry point (pre-2.4 plugins) if the symbol is absent.
    pub fn load(plugin_path: &str, sample_rate: f64, block_size: usize) -> Result<Self> {
        let cap = block_size.max(4096);
        set_host_audio_config(sample_rate, block_size);

        // DLL load + entry point run under the shared library-load lock (see
        // plugins::core::LIBRARY_LOAD_LOCK); effOpen and later run outside it.
        let load_guard = crate::plugins::core::LIBRARY_LOAD_LOCK.lock();
        // SAFETY: loading an external DLL from a user-configured plugin path.
        // (its own directory is searched for the DLLs it depends on).
        let lib = crate::plugins::core::load_plugin_library(std::path::Path::new(plugin_path))
            .map_err(|e| anyhow!("Cannot open DLL '{}': {}", plugin_path, e))?;

        let entry: libloading::Symbol<PluginEntryPoint> = unsafe {
            lib.get(b"VSTPluginMain\0").or_else(|_| lib.get(b"main\0"))
        }.map_err(|_| anyhow!(
            "VST2: '{}' exports neither 'VSTPluginMain' nor 'main'", plugin_path
        ))?;

        let effect = unsafe { entry(host_callback) };
        drop(load_guard);
        if effect.is_null() {
            return Err(anyhow!("VST2: entry point returned null for '{}'", plugin_path));
        }

        // Validate VST2 magic 'VstP' to guard against non-VST DLLs that
        // happen to export a matching entry-point symbol name.
        let magic = unsafe { (*effect).magic };
        if magic != VST_MAGIC {
            return Err(anyhow!(
                "VST2: '{}' has wrong magic 0x{:08X} (expected 0x56737450)",
                plugin_path, magic as u32
            ));
        }

        let raw = RawPlugin { effect, _lib: lib, editor_open: false };

        let api_ver = raw.dispatch(eff::GET_VST_VERSION, 0, 0, ptr::null_mut(), 0.0);
        if api_ver < 2400 {
            return Err(anyhow!(
                "VST2: '{}' reports API version {} (need >= 2400)", plugin_path, api_ver
            ));
        }

        // Init → query names → configure → resume.
        raw.dispatch(eff::OPEN, 0, 0, ptr::null_mut(), 0.0);
        let name   = raw.read_string(eff::GET_PRODUCT_NAME);
        let vendor = raw.read_string(eff::GET_VENDOR_NAME);
        log::info!(
            "VST2 loaded: '{}' by '{}' ({} in, {} out)",
            name, vendor, raw.num_inputs(), raw.num_outputs(),
        );
        raw.dispatch(eff::SET_SAMPLE_RATE, 0, 0,                  ptr::null_mut(), sample_rate as f32);
        raw.dispatch(eff::SET_BLOCK_SIZE,  0, block_size as isize, ptr::null_mut(), 0.0);
        raw.resume();

        Ok(Self::new(raw, cap, block_size))
    }

    fn new(raw: RawPlugin, cap: usize, block_size: usize) -> Self {
        let channels = raw.num_inputs().max(raw.num_outputs()).max(2) as usize;
        Self {
            effect: raw.handle(),
            plugin: Arc::new(Mutex::new(raw)),
            in_l:  vec![0.0f32; cap],
            in_r:  vec![0.0f32; cap],
            out_l: vec![0.0f32; cap],
            out_r: vec![0.0f32; cap],
            zeros:   vec![0.0f32; cap],
            discard: vec![0.0f32; cap],
            in_ptrs:  vec![ptr::null(); channels],
            out_ptrs: vec![ptr::null_mut(); channels],
            max_block: block_size.max(1),
        }
    }

    /// Process one stereo block in-place through the VST2 plugin.
    ///
    /// `Ok(false)`: part of the block was left dry (plugin busy).
    /// `Err(code)`: a native fault inside the plugin — never call it again.
    pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) -> Result<bool, u32> {
        let total = left.len().min(right.len());
        let mut processed = true;
        let mut offset = 0;
        while offset < total {
            let n = (total - offset).min(self.max_block);
            processed &= self.process_chunk(&mut left[offset..offset + n], &mut right[offset..offset + n], offset)?;
            offset += n;
        }
        Ok(processed)
    }

    /// `offset`: samples into the host block (for the transport position).
    fn process_chunk(&mut self, left: &mut [f32], right: &mut [f32], offset: usize) -> Result<bool, u32> {
        let n = left.len().min(right.len());
        if n == 0 { return Ok(true); }

        if self.in_l.len() < n {
            self.in_l.resize(n, 0.0);
            self.in_r.resize(n, 0.0);
            self.out_l.resize(n, 0.0);
            self.out_r.resize(n, 0.0);
            self.zeros.resize(n, 0.0);
            self.discard.resize(n, 0.0);
        }

        self.in_l[..n].copy_from_slice(&left[..n]);
        self.in_r[..n].copy_from_slice(&right[..n]);

        // try_lock: non-blocking so the audio callback never stalls. If an
        // editor call or a state save/restore holds the lock, pass this chunk
        // through dry — copying out_l/out_r here would replay the previous
        // chunk's output (an audible repeat).
        let Ok(plugin) = self.plugin.try_lock() else { return Ok(false) };
        {
            let out_ch = plugin.num_outputs().clamp(1, 2) as usize;
            if self.in_ptrs.len() > 2 {
                self.zeros[..n].fill(0.0); // a plugin may have written to it
            }
            for (i, p) in self.in_ptrs.iter_mut().enumerate() {
                *p = match i { 0 => self.in_l.as_ptr(), 1 => self.in_r.as_ptr(), _ => self.zeros.as_ptr() };
            }
            for (i, p) in self.out_ptrs.iter_mut().enumerate() {
                *p = match i { 0 => self.out_l.as_mut_ptr(), 1 => self.out_r.as_mut_ptr(), _ => self.discard.as_mut_ptr() };
            }

            // SAFETY: one pointer per declared channel, each valid for `n`
            // samples; processReplacing is guaranteed non-null by the
            // VST 2.4 API-version check in load().
            TIME_INFO.set_position(transport::position() + offset as i64, HOST_SAMPLE_RATE.load(Ordering::Relaxed) as f64);
            let (effect, ins, outs) = (plugin.effect, self.in_ptrs.as_ptr(), self.out_ptrs.as_mut_ptr());
            guard_native(&mut || unsafe {
                ((*effect).process_replacing)(effect, ins, outs, n as i32);
            })?;
            if out_ch < 2 {
                // Mono-output plugin: duplicate L → R.
                self.out_r[..n].copy_from_slice(&self.out_l[..n]);
            }
        }

        left[..n].copy_from_slice(&self.out_l[..n]);
        right[..n].copy_from_slice(&self.out_r[..n]);
        Ok(true)
    }

    /// Latency the plugin reports (`AEffect::initialDelay`). Lock-free.
    pub fn latency_samples(&self) -> u32 {
        self.effect.initial_delay()
    }

    /// Suspend + resume, so the plugin flushes what its delay lines / tails
    /// held while it sat bypassed. Plugin host thread.
    pub fn reset_processing(&mut self) {
        if let Ok(p) = self.plugin.lock() {
            p.suspend();
            p.resume();
        }
    }

    /// Snapshot the plugin preset as raw bytes.
    pub fn get_state(&mut self) -> Vec<u8> {
        self.plugin.lock().ok()
            .map(|p| p.get_state())
            .unwrap_or_default()
    }

    /// Restore the plugin preset from raw bytes.
    pub fn set_state(&mut self, data: &[u8]) {
        if let Ok(p) = self.plugin.lock() {
            p.set_state(data);
        }
    }

    /// The plugin, for opening its editor (gui::vst2) without holding the
    /// `Vst2Processor` mutex meanwhile.
    pub(crate) fn editor_handle(&self) -> Arc<Mutex<RawPlugin>> {
        Arc::clone(&self.plugin)
    }

    /// For parameter calls made without any mutex (see `EffectHandle`).
    pub(crate) fn handle(&self) -> EffectHandle {
        self.effect
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_callback_reports_current_sample_rate_and_block_size() {
        set_host_audio_config(44_100.0, 256);
        assert_eq!(host_callback(ptr::null_mut(), 16, 0, 0, ptr::null_mut(), 0.0), 44_100);
        assert_eq!(host_callback(ptr::null_mut(), 17, 0, 0, ptr::null_mut(), 0.0), 256);
        assert_eq!(host_callback(ptr::null_mut(), 1, 0, 0, ptr::null_mut(), 0.0), 2400);
    }

    #[test]
    fn get_time_returns_a_playing_transport_with_tempo_and_time_signature() {
        assert_eq!(host_callback(ptr::null_mut(), 7, 0, 0, ptr::null_mut(), 0.0), &TIME_INFO as *const VstTimeInfo as isize);
        let local = VstTimeInfo::new();
        local.set_position(96_000, 48_000.0);
        let info = &local as *const VstTimeInfo as *const [f64; 8];
        // Read the way a plugin does: eight doubles, then six int32s.
        let doubles = unsafe { *info };
        let ints = unsafe { *(info.add(1) as *const [i32; 6]) };
        assert_eq!(doubles[0], 96_000.0, "samplePos");
        assert_eq!(doubles[1], 48_000.0, "sampleRate");
        assert_eq!(doubles[3], 4.0, "ppqPos: 2 s at 120 BPM");
        assert_eq!(doubles[4], 120.0, "tempo");
        assert_eq!(doubles[5], 4.0, "barStartPos");
        assert_eq!((ints[0], ints[1]), (4, 4), "time signature");
        assert_eq!(ints[5], 0x2E02, "playing + ppq/tempo/bars/timesig valid");
    }

    #[test]
    fn edit_callbacks_are_answered() {
        assert_eq!(host_callback(ptr::null_mut(), 43, 0, 0, ptr::null_mut(), 0.0), 1);
        assert_eq!(host_callback(ptr::null_mut(), 44, 0, 0, ptr::null_mut(), 0.0), 1);
        assert_eq!(host_callback(ptr::null_mut(), 0, 0, 0, ptr::null_mut(), 0.5), 0);
    }

    #[test]
    fn parameter_state_round_trips_and_rejects_anything_else() {
        let blob = encode_param_state(&[0.0, 0.25, 1.0]);
        assert_eq!(decode_param_state(&blob), Some(vec![0.0, 0.25, 1.0]));
        assert_eq!(decode_param_state(b"CcnK....a plugin chunk"), None, "old chunk blob");
        assert_eq!(decode_param_state(&blob[..blob.len() - 1]), None, "truncated");
        assert_eq!(decode_param_state(b""), None);
        assert_eq!(decode_param_state(PARAM_STATE_MAGIC), None, "no count");
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32};

    static LAST_OPCODE: AtomicI32 = AtomicI32::new(-1);
    unsafe extern "C" fn dispatcher(_: *mut AEffect, op: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize {
        LAST_OPCODE.store(op, Ordering::SeqCst);
        0
    }
    unsafe extern "C" fn process(_: *mut AEffect, _: *const *const f32, _: *mut *mut f32, _: i32) {}
    unsafe extern "C" fn process_f64(_: *mut AEffect, _: *const *const f64, _: *mut *mut f64, _: i32) {}
    unsafe extern "C" fn set_param(_: *mut AEffect, _: i32, _: f32) {}
    unsafe extern "C" fn get_param(_: *mut AEffect, _: i32) -> f32 { 0.0 }

    /// 4-in/4-out plugin: copies every input to its output, so it touches
    /// all four pointers on both sides.
    unsafe extern "C" fn quad_copy(_: *mut AEffect, ins: *const *const f32, outs: *mut *mut f32, n: i32) {
        for ch in 0..4 {
            std::ptr::copy_nonoverlapping(*ins.add(ch), *outs.add(ch), n as usize);
        }
    }

    /// Doesn't touch LAST_OPCODE (the idle test runs in parallel).
    unsafe extern "C" fn quiet(_: *mut AEffect, _: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize { 0 }

    #[cfg(target_os = "windows")]
    #[test]
    fn plugin_with_more_than_two_channels_gets_a_valid_pointer_for_each() {
        let effect = Box::into_raw(Box::new(AEffect {
            magic: VST_MAGIC, dispatcher: quiet, process, set_parameter: set_param, get_parameter: get_param,
            num_programs: 0, num_params: 0, num_inputs: 4, num_outputs: 4, flags: 0,
            resvd1: 0, resvd2: 0, initial_delay: 0, real_qualities: 0, off_qualities: 0, io_ratio: 1.0,
            object: ptr::null_mut(), user: ptr::null_mut(), unique_id: 0, version: 0,
            process_replacing: quad_copy, process_double_replacing: process_f64, future: [0; 56],
        }));
        let lib: libloading::Library = libloading::os::windows::Library::this().unwrap().into();
        let mut proc = Vst2Processor::new(RawPlugin { effect, _lib: lib, editor_open: false }, 64, 64);
        let (mut l, mut r) = (vec![0.5f32; 64], vec![-0.5f32; 64]);
        assert_eq!(proc.process_stereo(&mut l, &mut r), Ok(true));
        assert_eq!((l[63], r[63]), (0.5, -0.5));
        assert!(proc.zeros.iter().all(|&z| z == 0.0), "extra inputs read silence");
        drop(proc); // effClose via the fake dispatcher
        drop(unsafe { Box::from_raw(effect) });
    }

    static PARAMS: [AtomicU32; 3] = [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];
    unsafe extern "C" fn store_param(_: *mut AEffect, i: i32, v: f32) { PARAMS[i as usize].store(v.to_bits(), Ordering::SeqCst) }
    unsafe extern "C" fn load_param(_: *mut AEffect, i: i32) -> f32 { f32::from_bits(PARAMS[i as usize].load(Ordering::SeqCst)) }
    static OPS: parking_lot::Mutex<Vec<i32>> = parking_lot::Mutex::new(Vec::new());
    unsafe extern "C" fn logging(_: *mut AEffect, op: i32, _: i32, _: isize, _: *mut c_void, _: f32) -> isize {
        OPS.lock().push(op);
        0
    }

    /// Answers the per-parameter string opcodes the way a plugin does.
    unsafe extern "C" fn strings(_: *mut AEffect, op: i32, index: i32, _: isize, p: *mut c_void, _: f32) -> isize {
        let text = match op {
            eff::GET_PARAM_NAME => format!("Gain {index}\0"),
            eff::GET_PARAM_DISPLAY => format!(" -{index}.5\0"),
            eff::GET_PARAM_LABEL => "dB\0".to_string(),
            _ => return 0,
        };
        ptr::copy_nonoverlapping(text.as_ptr(), p as *mut u8, text.len());
        0
    }

    #[test]
    fn parameters_come_with_the_plugins_display_text_and_unit() {
        let mut effect = AEffect {
            magic: VST_MAGIC, dispatcher: strings, process, set_parameter: set_param, get_parameter: get_param,
            num_programs: 0, num_params: 2, num_inputs: 2, num_outputs: 2, flags: 0,
            resvd1: 0, resvd2: 0, initial_delay: 0, real_qualities: 0, off_qualities: 0, io_ratio: 1.0,
            object: ptr::null_mut(), user: ptr::null_mut(), unique_id: 0, version: 0,
            process_replacing: process, process_double_replacing: process_f64, future: [0; 56],
        };
        let handle = EffectHandle(&mut effect);
        let params = handle.parameters();
        assert_eq!(params.iter().map(|v| (v.param.name.as_str(), v.text.as_str(), v.unit.as_str(), v.steps)).collect::<Vec<_>>(),
            [("Gain 0", "-0.5", "dB", 0), ("Gain 1", "-1.5", "dB", 0)]);
        assert_eq!(handle.param_text(1), "-1.5");
        assert_eq!(handle.param_text(2), "", "no such parameter: the plugin is not asked");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn state_is_parameters_without_chunk_support_and_a_chunk_otherwise() {
        let effect = Box::into_raw(Box::new(AEffect {
            magic: VST_MAGIC, dispatcher: logging, process, set_parameter: store_param, get_parameter: load_param,
            num_programs: 0, num_params: 3, num_inputs: 2, num_outputs: 2, flags: 0,
            resvd1: 0, resvd2: 0, initial_delay: 7, real_qualities: 0, off_qualities: 0, io_ratio: 1.0,
            object: ptr::null_mut(), user: ptr::null_mut(), unique_id: 0, version: 0,
            process_replacing: process, process_double_replacing: process_f64, future: [0; 56],
        }));
        let lib: libloading::Library = libloading::os::windows::Library::this().unwrap().into();
        let mut proc = Vst2Processor::new(RawPlugin { effect, _lib: lib, editor_open: false }, 64, 64);
        assert_eq!(proc.latency_samples(), 7);
        let set = |v: [f32; 3]| v.iter().enumerate().for_each(|(i, x)| PARAMS[i].store(x.to_bits(), Ordering::SeqCst));
        let get = || [0, 1, 2].map(|i| f32::from_bits(PARAMS[i].load(Ordering::SeqCst)));

        // No effFlagsProgramChunks: the parameters are the state.
        set([0.25, 0.5, 0.75]);
        let blob = proc.get_state();
        assert_eq!(decode_param_state(&blob), Some(vec![0.25, 0.5, 0.75]));
        assert_eq!(proc.handle().parameters().iter().map(|p| (p.param.id, p.param.value)).collect::<Vec<_>>(), [(0, 0.25), (1, 0.5), (2, 0.75)]);
        set([0.0; 3]);
        proc.set_state(&blob);
        assert_eq!(get(), [0.25, 0.5, 0.75]);
        // An untagged blob from an older version still goes to effSetChunk.
        OPS.lock().clear();
        proc.set_state(b"legacy chunk");
        assert_eq!(*OPS.lock(), [eff::SET_CHUNK]);
        assert_eq!(get(), [0.25, 0.5, 0.75]);

        // With chunk support every blob is the plugin's own, tagged or not.
        unsafe { (*effect).flags = EFF_FLAGS_PROGRAM_CHUNKS };
        OPS.lock().clear();
        proc.set_state(&encode_param_state(&[1.0, 1.0, 1.0]));
        assert_eq!(*OPS.lock(), [eff::SET_CHUNK]);
        assert_eq!(get(), [0.25, 0.5, 0.75]);
        proc.get_state();
        assert_eq!(OPS.lock().last(), Some(&eff::GET_CHUNK));

        // Un-bypass reset and teardown bracket mains with stop/start.
        OPS.lock().clear();
        proc.reset_processing();
        assert_eq!(*OPS.lock(), [eff::STOP_PROCESS, eff::MAINS_CHANGED, eff::MAINS_CHANGED, eff::START_PROCESS]);
        OPS.lock().clear();
        drop(proc);
        assert_eq!(*OPS.lock(), [eff::STOP_PROCESS, eff::MAINS_CHANGED, eff::CLOSE]);
        drop(unsafe { Box::from_raw(effect) });
    }

    /// Writes through a bad pointer, like a plugin bug would.
    unsafe extern "C" fn faulting(_: *mut AEffect, _: *const *const f32, _: *mut *mut f32, _: i32) {
        std::ptr::write_volatile(std::hint::black_box(8usize) as *mut u32, 1);
    }

    #[cfg(all(target_os = "windows", target_env = "msvc"))]
    #[test]
    fn an_access_violation_in_process_replacing_is_returned_not_fatal() {
        let effect = Box::into_raw(Box::new(AEffect {
            magic: VST_MAGIC, dispatcher: quiet, process, set_parameter: set_param, get_parameter: get_param,
            num_programs: 0, num_params: 0, num_inputs: 2, num_outputs: 2, flags: 0,
            resvd1: 0, resvd2: 0, initial_delay: 0, real_qualities: 0, off_qualities: 0, io_ratio: 1.0,
            object: ptr::null_mut(), user: ptr::null_mut(), unique_id: 0, version: 0,
            process_replacing: faulting, process_double_replacing: process_f64, future: [0; 56],
        }));
        let lib: libloading::Library = libloading::os::windows::Library::this().unwrap().into();
        let mut proc = Vst2Processor::new(RawPlugin { effect, _lib: lib, editor_open: false }, 64, 64);
        let (mut l, mut r) = (vec![0.5f32; 64], vec![0.5f32; 64]);
        assert_eq!(proc.process_stereo(&mut l, &mut r), Err(0xC000_0005));
        assert!(proc.plugin.try_lock().is_ok(), "plugin mutex released after the fault");
        drop(proc);
        drop(unsafe { Box::from_raw(effect) });
    }

    /// Editor opcodes seen by `recording`: (opcode, thread, host window alive).
    static EDITOR_CALLS: parking_lot::Mutex<Vec<(i32, std::thread::ThreadId, bool)>> = parking_lot::Mutex::new(Vec::new());
    static PARENT: AtomicIsize = AtomicIsize::new(0);

    #[cfg(target_os = "windows")]
    unsafe extern "C" fn recording(_: *mut AEffect, op: i32, _: i32, _: isize, p: *mut c_void, _: f32) -> isize {
        use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;
        if op == eff::EDIT_OPEN {
            PARENT.store(p as isize, Ordering::SeqCst);
        }
        if matches!(op, eff::EDIT_OPEN | eff::EDIT_IDLE | eff::EDIT_CLOSE | eff::EDIT_GET_RECT) {
            let alive = IsWindow(PARENT.load(Ordering::SeqCst) as _) != 0;
            EDITOR_CALLS.lock().push((op, std::thread::current().id(), alive));
        }
        (op == eff::EDIT_OPEN) as isize
    }

    /// JUCE binds its message thread to the thread that created the plugin
    /// (the plugin host thread), so the editor must be driven from there.
    #[cfg(target_os = "windows")]
    #[test]
    fn editor_runs_on_the_host_thread_and_closes_before_its_window() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        use crate::core::host_thread::{run_blocking, wait_a_moment};
        let effect = Box::into_raw(Box::new(AEffect {
            magic: VST_MAGIC, dispatcher: recording, process, set_parameter: set_param, get_parameter: get_param,
            num_programs: 0, num_params: 0, num_inputs: 2, num_outputs: 2, flags: EFF_FLAGS_HAS_EDITOR,
            resvd1: 0, resvd2: 0, initial_delay: 0, real_qualities: 0, off_qualities: 0, io_ratio: 1.0,
            object: ptr::null_mut(), user: ptr::null_mut(), unique_id: 0, version: 0,
            process_replacing: process, process_double_replacing: process_f64, future: [0; 56],
        }));
        let lib: libloading::Library = libloading::os::windows::Library::this().unwrap().into();
        let plugin = Arc::new(Mutex::new(RawPlugin { effect, _lib: lib, editor_open: false }));
        let flag = Arc::new(AtomicBool::new(true));
        let hwnd = Arc::new(AtomicIsize::new(0));

        crate::plugins::gui::vst2::open_vst2_gui(Arc::clone(&plugin), "fake", Arc::clone(&flag), Arc::clone(&hwnd)).unwrap();
        let host = run_blocking(|| std::thread::current().id());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !EDITOR_CALLS.lock().iter().any(|c| c.0 == eff::EDIT_IDLE) && std::time::Instant::now() < deadline {
            run_blocking(wait_a_moment); // the host pump delivers the idle timer
        }
        let win = hwnd.load(Ordering::Acquire);
        assert_ne!(win, 0, "host window published");
        unsafe { PostMessageW(win as _, WM_CLOSE, 0, 0) };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while flag.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            run_blocking(wait_a_moment);
        }

        let calls = EDITOR_CALLS.lock().clone();
        let ops: Vec<i32> = calls.iter().map(|c| c.0).collect();
        assert!(ops.contains(&eff::EDIT_OPEN) && ops.contains(&eff::EDIT_IDLE), "{ops:?}");
        assert_eq!(ops.last(), Some(&eff::EDIT_CLOSE), "{ops:?}");
        assert!(calls.iter().all(|c| c.1 == host), "every editor call on the plugin host thread: {calls:?}");
        assert!(calls.last().unwrap().2, "effEditClose while the host window still exists");
        assert!(!flag.load(Ordering::Acquire), "gui flag cleared");
        assert_eq!(hwnd.load(Ordering::Acquire), 0);
        drop(plugin); // effClose via the fake dispatcher
        drop(unsafe { Box::from_raw(effect) });
    }

    #[test]
    fn editor_idle_sends_eff_edit_idle() {
        let mut effect = AEffect {
            magic: VST_MAGIC, dispatcher, process, set_parameter: set_param, get_parameter: get_param,
            num_programs: 0, num_params: 0, num_inputs: 2, num_outputs: 2, flags: 0,
            resvd1: 0, resvd2: 0, initial_delay: 0, real_qualities: 0, off_qualities: 0, io_ratio: 1.0,
            object: ptr::null_mut(), user: ptr::null_mut(), unique_id: 0, version: 0,
            process_replacing: process, process_double_replacing: process_f64, future: [0; 56],
        };
        EffectHandle(&mut effect).idle();
        assert_eq!(LAST_OPCODE.load(Ordering::SeqCst), 19, "effEditIdle");
    }
}
