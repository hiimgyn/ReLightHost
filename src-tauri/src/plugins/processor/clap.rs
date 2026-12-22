//! CLAP plugin hosting — audio processing, state save/restore, GUI bridge.
//!
//! The CLAP (CLever Audio Plugin) API uses a single shared library with a
//! `clap_entry` symbol.  No COM — just raw C function-pointer structs.
//!
//! Lifecycle:
//!   1. dlopen() the .clap file  (libloading)
//!   2. entry.init(path)
//!   3. factory.create(host, plugin_id) → clap_plugin_t*
//!   4. plugin.init() → activate(); start_processing() on the first process call
//!   5. process() per audio block  (real-time, lock-free input/output arrays)
//!   6. Drop: stop_processing → deactivate → destroy → entry.deinit
//!
//! All raw CLAP structs are defined here so no external crate is needed.

use anyhow::{anyhow, Result};
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use crate::plugins::core::{crash_protection::guard_native, transport};
use crate::plugins::processor::vst3_host::{PendingParams, PENDING_CAPACITY};
use crate::plugins::types::{ParameterView, PluginParameter};

// ── CLAP ABI constants ───────────────────────────────────────────────────────

const CLAP_PLUGIN_FACTORY_ID : &[u8] = b"clap.plugin-factory\0";
const CLAP_EXT_STATE         : &[u8] = b"clap.state\0";
const CLAP_EXT_GUI           : &[u8] = b"clap.gui\0";
const CLAP_EXT_LATENCY       : &[u8] = b"clap.latency\0";
const CLAP_EXT_AUDIO_PORTS   : &[u8] = b"clap.audio-ports\0";
const CLAP_EXT_PARAMS        : &[u8] = b"clap.params\0";
const CLAP_NAME_SIZE: usize = 256;
const CLAP_PATH_SIZE: usize = 1024;

/// `clap_audio_port_info_t`.
#[repr(C)]
struct ClapAudioPortInfo {
    id: u32,
    name: [c_char; CLAP_NAME_SIZE],
    flags: u32,
    channel_count: u32,
    port_type: *const c_char,
    in_place_pair: u32,
}

/// `clap_plugin_audio_ports_t`. Main thread.
#[repr(C)]
struct ClapPluginAudioPorts {
    count: Option<unsafe extern "C" fn(*const ClapPlugin, bool) -> u32>,
    get: Option<unsafe extern "C" fn(*const ClapPlugin, u32, bool, *mut ClapAudioPortInfo) -> bool>,
}

/// `clap_param_info_t`.
#[repr(C)]
struct ClapParamInfo {
    id: u32,
    flags: u32,
    cookie: *mut c_void,
    name: [c_char; CLAP_NAME_SIZE],
    module: [c_char; CLAP_PATH_SIZE],
    min_value: f64,
    max_value: f64,
    default_value: f64,
}
const CLAP_PARAM_IS_STEPPED: u32 = 1 << 0;
const CLAP_PARAM_IS_HIDDEN: u32 = 1 << 2;
const CLAP_PARAM_IS_READONLY: u32 = 1 << 3;

/// `clap_plugin_params_t`. `count`/`get_info`/`get_value`/`value_to_text` are main-thread calls.
#[repr(C)]
struct ClapPluginParams {
    count: Option<unsafe extern "C" fn(*const ClapPlugin) -> u32>,
    get_info: Option<unsafe extern "C" fn(*const ClapPlugin, u32, *mut ClapParamInfo) -> bool>,
    get_value: Option<unsafe extern "C" fn(*const ClapPlugin, u32, *mut f64) -> bool>,
    /// (plugin, param id, value, out buffer, its capacity).
    value_to_text: Option<unsafe extern "C" fn(*const ClapPlugin, u32, f64, *mut c_char, u32) -> bool>,
    // text_to_value, flush: not used.
    _text_to_value: *const c_void,
    _flush: *const c_void,
}

/// `clap_event_header_t`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ClapEventHeader {
    size: u32,
    time: u32,
    space_id: u16,
    type_: u16,
    flags: u32,
}
const CLAP_CORE_EVENT_SPACE_ID: u16 = 0;
const CLAP_EVENT_PARAM_VALUE: u16 = 5;
const CLAP_EVENT_TRANSPORT: u16 = 9;

/// `clap_event_param_value_t`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ClapEventParamValue {
    header: ClapEventHeader,
    param_id: u32,
    cookie: *mut c_void,
    note_id: i32,
    port_index: i16,
    channel: i16,
    key: i16,
    value: f64,
}

/// `clap_event_transport_t`. Beat / second positions are fixed point
/// (`CLAP_BEATTIME_FACTOR` = `CLAP_SECTIME_FACTOR` = 2^31).
#[repr(C)]
pub struct ClapEventTransport {
    header: ClapEventHeader,
    flags: u32,
    song_pos_beats: i64,
    song_pos_seconds: i64,
    tempo: f64,
    tempo_inc: f64,
    loop_start_beats: i64,
    loop_end_beats: i64,
    loop_start_seconds: i64,
    loop_end_seconds: i64,
    bar_start: i64,
    bar_number: i32,
    tsig_num: u16,
    tsig_denom: u16,
}
const CLAP_TIME_FACTOR: f64 = (1i64 << 31) as f64;
// HAS_TEMPO | HAS_BEATS_TIMELINE | HAS_SECONDS_TIMELINE | HAS_TIME_SIGNATURE | IS_PLAYING
const CLAP_TRANSPORT_FLAGS: u32 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4);
const _: () = assert!(std::mem::size_of::<ClapEventParamValue>() == 56 && std::mem::size_of::<ClapEventTransport>() == 104);

/// The host transport (core::transport) at `sample_pos`.
fn transport_event(sample_pos: i64, sample_rate: f64) -> ClapEventTransport {
    let quarters = transport::quarters(sample_pos, sample_rate);
    let bar_start = transport::bar_start(quarters);
    let bar_len = transport::TIME_SIG_NUM as f64 * 4.0 / transport::TIME_SIG_DENOM as f64;
    let seconds = if sample_rate > 0.0 { sample_pos as f64 / sample_rate } else { 0.0 };
    ClapEventTransport {
        header: ClapEventHeader {
            size: std::mem::size_of::<ClapEventTransport>() as u32,
            time: 0,
            space_id: CLAP_CORE_EVENT_SPACE_ID,
            type_: CLAP_EVENT_TRANSPORT,
            flags: 0,
        },
        flags: CLAP_TRANSPORT_FLAGS,
        song_pos_beats: (quarters * CLAP_TIME_FACTOR).round() as i64,
        song_pos_seconds: (seconds * CLAP_TIME_FACTOR).round() as i64,
        tempo: transport::tempo_bpm(),
        tempo_inc: 0.0,
        loop_start_beats: 0,
        loop_end_beats: 0,
        loop_start_seconds: 0,
        loop_end_seconds: 0,
        bar_start: (bar_start * CLAP_TIME_FACTOR).round() as i64,
        bar_number: (bar_start / bar_len) as i32,
        tsig_num: transport::TIME_SIG_NUM,
        tsig_denom: transport::TIME_SIG_DENOM,
    }
}

/// `clap_plugin_latency_t`.
#[repr(C)]
struct ClapPluginLatency {
    get: Option<unsafe extern "C" fn(*const ClapPlugin) -> u32>,
}
pub  const CLAP_WINDOW_API_WIN32 : &[u8] = b"win32\0";

// ── Raw CLAP C ABI structs ────────────────────────────────────────────────────

#[repr(C)] #[derive(Clone, Copy)]
pub struct ClapVersion { pub major: u32, pub minor: u32, pub revision: u32 }

#[repr(C)]
pub struct ClapPluginDescriptor {
    pub clap_version : ClapVersion,
    pub id           : *const c_char,
    pub name         : *const c_char,
    pub vendor       : *const c_char,
    pub url          : *const c_char,
    pub manual_url   : *const c_char,
    pub support_url  : *const c_char,
    pub version      : *const c_char,
    pub description  : *const c_char,
    pub features     : *const *const c_char,
}

#[repr(C)]
struct ClapPluginEntry {
    clap_version : ClapVersion,
    init         : Option<unsafe extern "C" fn(*const c_char) -> bool>,
    deinit       : Option<unsafe extern "C" fn()>,
    get_factory  : Option<unsafe extern "C" fn(*const c_char) -> *const c_void>,
}

#[repr(C)]
pub struct ClapHost {
    pub clap_version     : ClapVersion,
    pub host_data        : *mut c_void,
    pub name             : *const c_char,
    pub vendor           : *const c_char,
    pub url              : *const c_char,
    pub version          : *const c_char,
    pub get_extension    : Option<unsafe extern "C" fn(*const ClapHost, *const c_char) -> *const c_void>,
    pub request_restart  : Option<unsafe extern "C" fn(*const ClapHost)>,
    pub request_process  : Option<unsafe extern "C" fn(*const ClapHost)>,
    pub request_callback : Option<unsafe extern "C" fn(*const ClapHost)>,
}

#[repr(C)]
pub struct ClapPlugin {
    pub desc             : *const ClapPluginDescriptor,
    pub plugin_data      : *mut c_void,
    pub init             : Option<unsafe extern "C" fn(*const ClapPlugin) -> bool>,
    pub destroy          : Option<unsafe extern "C" fn(*const ClapPlugin)>,
    pub activate         : Option<unsafe extern "C" fn(*const ClapPlugin, f64, u32, u32) -> bool>,
    pub deactivate       : Option<unsafe extern "C" fn(*const ClapPlugin)>,
    pub start_processing : Option<unsafe extern "C" fn(*const ClapPlugin) -> bool>,
    pub stop_processing  : Option<unsafe extern "C" fn(*const ClapPlugin)>,
    pub reset            : Option<unsafe extern "C" fn(*const ClapPlugin)>,
    pub process          : Option<unsafe extern "C" fn(*const ClapPlugin, *const ClapProcess) -> i32>,
    pub get_extension    : Option<unsafe extern "C" fn(*const ClapPlugin, *const c_char) -> *const c_void>,
    pub on_main_thread   : Option<unsafe extern "C" fn(*const ClapPlugin)>,
}

#[repr(C)]
struct ClapPluginFactory {
    get_plugin_count      : Option<unsafe extern "C" fn(*const ClapPluginFactory) -> u32>,
    get_plugin_descriptor : Option<unsafe extern "C" fn(*const ClapPluginFactory, u32) -> *const ClapPluginDescriptor>,
    create                : Option<unsafe extern "C" fn(*const ClapPluginFactory, *const ClapHost, *const c_char) -> *const ClapPlugin>,
}

#[repr(C)]
pub struct ClapAudioBuffer {
    pub data32        : *mut *mut f32,
    pub data64        : *mut *mut f64,
    pub channel_count : u32,
    pub latency       : u32,
    pub constant_mask : u64,
}

#[repr(C)]
pub struct ClapInputEvents {
    pub ctx  : *mut c_void,
    pub size : Option<unsafe extern "C" fn(*const ClapInputEvents) -> u32>,
    pub get  : Option<unsafe extern "C" fn(*const ClapInputEvents, u32) -> *const u8>,
}

#[repr(C)]
pub struct ClapOutputEvents {
    pub ctx      : *mut c_void,
    pub try_push : Option<unsafe extern "C" fn(*const ClapOutputEvents, *const u8) -> bool>,
}

#[repr(C)]
pub struct ClapProcess {
    pub steady_time         : i64,
    pub frames_count        : u32,
    pub transport           : *const ClapEventTransport,
    pub audio_inputs        : *const ClapAudioBuffer,
    pub audio_outputs       : *mut ClapAudioBuffer,
    pub audio_inputs_count  : u32,
    pub audio_outputs_count : u32,
    pub in_events           : *const ClapInputEvents,
    pub out_events          : *mut ClapOutputEvents,
}

// State extension
#[repr(C)]
pub struct ClapOStream {
    pub ctx   : *mut c_void,
    pub write : Option<unsafe extern "C" fn(*const ClapOStream, *const c_void, u64) -> i64>,
}

#[repr(C)]
pub struct ClapIStream {
    pub ctx  : *mut c_void,
    pub read : Option<unsafe extern "C" fn(*const ClapIStream, *mut c_void, u64) -> i64>,
}

#[repr(C)]
pub struct ClapPluginState {
    pub save : Option<unsafe extern "C" fn(*const ClapPlugin, *const ClapOStream) -> bool>,
    pub load : Option<unsafe extern "C" fn(*const ClapPlugin, *const ClapIStream) -> bool>,
}

// GUI extension
/// CLAP window descriptor — the `specific` field holds the platform window handle:
///   Win32  → HWND (usize)
///   Cocoa  → NSView* (usize)
///   X11    → Window (usize)
#[repr(C)]
pub struct ClapWindow {
    pub api      : *const c_char,
    pub specific : usize,
}

#[repr(C)]
pub struct ClapPluginGui {
    pub is_api_supported  : Option<unsafe extern "C" fn(*const ClapPlugin, *const c_char, bool) -> bool>,
    pub get_preferred_api : Option<unsafe extern "C" fn(*const ClapPlugin, *mut *const c_char, *mut bool) -> bool>,
    pub create            : Option<unsafe extern "C" fn(*const ClapPlugin, *const c_char, bool) -> bool>,
    pub destroy           : Option<unsafe extern "C" fn(*const ClapPlugin)>,
    pub set_scale         : Option<unsafe extern "C" fn(*const ClapPlugin, f64) -> bool>,
    pub get_size          : Option<unsafe extern "C" fn(*const ClapPlugin, *mut u32, *mut u32) -> bool>,
    pub can_resize        : Option<unsafe extern "C" fn(*const ClapPlugin) -> bool>,
    pub get_resize_hints  : Option<unsafe extern "C" fn(*const ClapPlugin, *mut c_void) -> bool>,
    pub adjust_size       : Option<unsafe extern "C" fn(*const ClapPlugin, *mut u32, *mut u32) -> bool>,
    pub set_size          : Option<unsafe extern "C" fn(*const ClapPlugin, u32, u32) -> bool>,
    pub set_parent        : Option<unsafe extern "C" fn(*const ClapPlugin, *const ClapWindow) -> bool>,
    pub set_transient     : Option<unsafe extern "C" fn(*const ClapPlugin, *const ClapWindow) -> bool>,
    pub suggest_title     : Option<unsafe extern "C" fn(*const ClapPlugin, *const c_char)>,
    pub show              : Option<unsafe extern "C" fn(*const ClapPlugin) -> bool>,
    pub hide              : Option<unsafe extern "C" fn(*const ClapPlugin) -> bool>,
}

// ── No-op host callbacks ─────────────────────────────────────────────────────

/// `clap_host_state`: the plugin reports state changes made in its own GUI.
#[repr(C)]
struct ClapHostState {
    mark_dirty: Option<unsafe extern "C" fn(*const ClapHost)>,
}
unsafe extern "C" fn host_mark_dirty(_h: *const ClapHost) {
    crate::core::autosave::request_plugin_chain_autosave(); // debounced
}
static HOST_STATE: ClapHostState = ClapHostState { mark_dirty: Some(host_mark_dirty) };

unsafe extern "C" fn host_get_extension(_h: *const ClapHost, id: *const c_char) -> *const c_void {
    if !id.is_null() && CStr::from_ptr(id).to_bytes_with_nul() == CLAP_EXT_STATE {
        return &HOST_STATE as *const ClapHostState as *const c_void;
    }
    std::ptr::null()
}
unsafe extern "C" fn host_request_restart  (_h: *const ClapHost) {}
unsafe extern "C" fn host_request_process  (_h: *const ClapHost) {}
unsafe extern "C" fn host_request_callback(h: *const ClapHost) {
    // host_data is the instance's Arc<MainThreadTarget> (see ClapProcessor::load).
    let data = if h.is_null() { std::ptr::null() } else { (*h).host_data as *const MainThreadTarget };
    if data.is_null() {
        return;
    }
    Arc::increment_strong_count(data);
    Arc::from_raw(data).request();
}

/// Delivers a plugin's `request_callback` as `on_main_thread` on the plugin
/// host thread (nih-plug, clap-wrapper and others rely on it for parameter
/// and GUI sync). The mutex serialises that call against the plugin being
/// destroyed.
pub(crate) struct MainThreadTarget {
    plugin: parking_lot::Mutex<*const ClapPlugin>,
    pending: AtomicBool,
}

unsafe impl Send for MainThreadTarget {}
unsafe impl Sync for MainThreadTarget {}

impl MainThreadTarget {
    fn new() -> Arc<Self> {
        Arc::new(Self { plugin: parking_lot::Mutex::new(std::ptr::null()), pending: AtomicBool::new(false) })
    }

    fn attach(&self, plugin: *const ClapPlugin) {
        *self.plugin.lock() = plugin;
    }

    /// Call before destroying the plugin; no callback runs after it returns.
    fn detach(&self) {
        *self.plugin.lock() = std::ptr::null();
    }

    fn request(self: Arc<Self>) {
        // Coalesce: one scheduled call serves every request made before it runs.
        if self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        // The plugin's "main thread" is the plugin host thread — the thread
        // that creates and destroys plugins (see core::host_thread).
        crate::core::host_thread::post(move || {
            self.pending.store(false, Ordering::Release);
            let plugin = self.plugin.lock();
            if plugin.is_null() {
                return;
            }
            if let Some(f) = unsafe { (**plugin).on_main_thread } {
                unsafe { f(*plugin) };
            }
        });
    }
}

// ── Event queues (required by CLAP spec; may not be null) ────────────────────

/// Input events: `ctx` is the processor's `Vec<ClapEventParamValue>` — the
/// host's parameter edits for this block (usually empty).
unsafe extern "C" fn evts_size(list: *const ClapInputEvents) -> u32 {
    let events = &*((*list).ctx as *const Vec<ClapEventParamValue>);
    events.len() as u32
}
unsafe extern "C" fn evts_get(list: *const ClapInputEvents, index: u32) -> *const u8 {
    let events = &*((*list).ctx as *const Vec<ClapEventParamValue>);
    events
        .get(index as usize)
        .map_or(std::ptr::null(), |e| e as *const ClapEventParamValue as *const u8)
}
unsafe extern "C" fn evts_try_push(_: *const ClapOutputEvents, _: *const u8) -> bool { true }

#[allow(clippy::ptr_arg)] // the callbacks read `ctx` back as this very Vec
fn input_events(events: &Vec<ClapEventParamValue>) -> ClapInputEvents {
    ClapInputEvents { ctx: events as *const Vec<ClapEventParamValue> as *mut c_void, size: Some(evts_size), get: Some(evts_get) }
}

fn param_value_event(param_id: u32, value: f64) -> ClapEventParamValue {
    ClapEventParamValue {
        header: ClapEventHeader {
            size: std::mem::size_of::<ClapEventParamValue>() as u32,
            time: 0,
            space_id: CLAP_CORE_EVENT_SPACE_ID,
            type_: CLAP_EVENT_PARAM_VALUE,
            flags: 0,
        },
        param_id,
        cookie: std::ptr::null_mut(), // allowed: the plugin looks the id up
        note_id: -1,
        port_index: -1,
        channel: -1,
        key: -1,
        value,
    }
}

// ── Send wrapper for raw plugin pointer ──────────────────────────────────────

/// Wraps `*const ClapPlugin` to allow moving it across threads.
/// Safety: CLAP plugins are designed for multi-threaded hosts; the audio
/// callback (process) and GUI thread (gui.show/hide) are called from different
/// threads per the CLAP spec.  We serialise all other mutations via `Mutex`.
struct RawPlugin(*const ClapPlugin);
unsafe impl Send for RawPlugin {}
unsafe impl Sync for RawPlugin {}

// ── clap_entry init/deinit reference counting ────────────────────────────────

type EntryInitFn = unsafe extern "C" fn(*const c_char) -> bool;
type EntryDeinitFn = unsafe extern "C" fn();

/// Live users of each `.clap` file's `clap_entry` (instances + scanner).
/// `init`/`deinit` are per *library*, not per instance: a second instance
/// of the same plugin (or a scan while it is loaded) must not re-init, and
/// removing one instance must not `deinit` the library under the other —
/// plugins built before CLAP 1.2 don't ref-count this themselves.
static ENTRY_REFS: parking_lot::Mutex<Option<std::collections::HashMap<String, u32>>> =
    parking_lot::Mutex::new(None);

/// One counted use of a library's `clap_entry`; `deinit` runs when the last
/// one drops.
pub(crate) struct EntryRef {
    key: String,
    deinit: Option<EntryDeinitFn>,
}

impl EntryRef {
    /// Calls `init` only for the first user of `key`. `None` if it failed.
    fn acquire(key: &str, path: &CStr, init: Option<EntryInitFn>, deinit: Option<EntryDeinitFn>) -> Option<Self> {
        let mut guard = ENTRY_REFS.lock();
        let refs = guard.get_or_insert_with(Default::default);
        let count = refs.get(key).copied().unwrap_or(0);
        if count == 0 {
            if let Some(f) = init {
                if !unsafe { f(path.as_ptr()) } {
                    return None;
                }
            }
        }
        refs.insert(key.to_string(), count + 1);
        Some(Self { key: key.to_string(), deinit })
    }
}

impl Drop for EntryRef {
    fn drop(&mut self) {
        let mut guard = ENTRY_REFS.lock();
        let refs = guard.get_or_insert_with(Default::default);
        match refs.get_mut(&self.key) {
            Some(n) if *n > 1 => *n -= 1,
            _ => {
                refs.remove(&self.key);
                if let Some(f) = self.deinit {
                    unsafe { f() };
                }
            }
        }
    }
}

// ── Stable host memory ───────────────────────────────────────────────────────

/// Box-allocated struct that holds the `ClapHost` vtable AND the C-string data
/// it points to.  Because `CString` stores its bytes on the heap independently,
/// the pointers stored in `ClapHost` remain valid through any move of this struct.
struct HostBox {
    /// `host.host_data` owns one `Arc<MainThreadTarget>` reference (released on drop).
    host  : ClapHost,
    _name : CString,
    _vend : CString,
    _url  : CString,
    _ver  : CString,
}

impl Drop for HostBox {
    fn drop(&mut self) {
        if !self.host.host_data.is_null() {
            unsafe { drop(Arc::from_raw(self.host.host_data as *const MainThreadTarget)) };
        }
    }
}

// ── State I/O helpers ────────────────────────────────────────────────────────

/// Context struct for the ostream write callback.
struct WriteCtx(Vec<u8>);

unsafe extern "C" fn state_write_cb(
    stream : *const ClapOStream,
    buf    : *const c_void,
    size   : u64,
) -> i64 {
    if stream.is_null() || buf.is_null() { return -1; }
    let ctx = &mut *((*stream).ctx as *mut WriteCtx);
    let slice = std::slice::from_raw_parts(buf as *const u8, size as usize);
    ctx.0.extend_from_slice(slice);
    size as i64
}

/// Context struct for the istream read callback.
struct ReadCtx {
    ptr : *const u8,
    len : usize,
    pos : usize,
}

unsafe extern "C" fn state_read_cb(
    stream : *const ClapIStream,
    buf    : *mut c_void,
    size   : u64,
) -> i64 {
    if stream.is_null() || buf.is_null() { return -1; }
    let ctx   = &mut *((*stream).ctx as *mut ReadCtx);
    let avail  = ctx.len.saturating_sub(ctx.pos);
    let to_read = (size as usize).min(avail);
    if to_read > 0 {
        std::ptr::copy_nonoverlapping(ctx.ptr.add(ctx.pos), buf as *mut u8, to_read);
        ctx.pos += to_read;
    }
    to_read as i64
}

// ── Processing helpers ───────────────────────────────────────────────────────

/// `start_processing` is an `[audio-thread]` call in CLAP, so it runs on the
/// first `process_stereo` rather than in `load`.
unsafe fn start_processing_once(plugin: *const ClapPlugin, started: &mut bool) {
    if *started {
        return;
    }
    *started = true;
    if let Some(f) = (*plugin).start_processing {
        if !f(plugin) {
            log::warn!("CLAP start_processing() returned false");
        }
    }
}

/// Channel counts of the plugin's input or output ports (`clap.audio-ports`).
unsafe fn query_ports(plugin: *const ClapPlugin, ext: *const ClapPluginAudioPorts, is_input: bool) -> Vec<u32> {
    let (Some(count), Some(get)) = ((*ext).count, (*ext).get) else { return Vec::new() };
    (0..count(plugin, is_input))
        .map(|i| {
            let mut info: ClapAudioPortInfo = std::mem::zeroed();
            if get(plugin, i, is_input, &mut info) { info.channel_count } else { 0 }
        })
        .collect()
}

/// A buffer for every audio port the plugin declares. Port 0 is the main
/// port and carries the chain's stereo signal (a mono main input gets
/// (L+R)/2, a mono main output is copied to both sides); every further
/// input port (sidechain) reads silence and every further output port
/// writes to a scratch buffer. All pre-allocated: `process` never allocates.
struct AudioPorts {
    /// Channels per port.
    in_channels: Vec<u32>,
    out_channels: Vec<u32>,
    /// Copy of the main input (sized `max_frames`).
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    zeros: Vec<f32>,
    discard: Vec<f32>,
    /// One pointer per channel, all ports in a row; rewritten per call.
    in_ptrs: Vec<*mut f32>,
    out_ptrs: Vec<*mut f32>,
    in_bufs: Vec<ClapAudioBuffer>,
    out_bufs: Vec<ClapAudioBuffer>,
}

impl AudioPorts {
    /// One stereo input and output: what a plugin without the
    /// `clap.audio-ports` extension is given.
    fn stereo(max_frames: usize) -> Self {
        Self::new(vec![2], vec![2], max_frames).expect("stereo layout")
    }

    fn new(in_channels: Vec<u32>, out_channels: Vec<u32>, max_frames: usize) -> Result<Self> {
        let main_ok = |c: Option<&u32>| c.is_some_and(|c| (1..=2).contains(c));
        if !main_ok(out_channels.first()) || !(in_channels.is_empty() || main_ok(in_channels.first())) {
            return Err(anyhow!(
                "unsupported main port layout ({} in / {} out channels)",
                in_channels.first().copied().unwrap_or(0), out_channels.first().copied().unwrap_or(0)
            ));
        }
        let blank = |ports: &[u32]| -> Vec<ClapAudioBuffer> {
            ports.iter().map(|_| ClapAudioBuffer {
                data32: std::ptr::null_mut(), data64: std::ptr::null_mut(),
                channel_count: 0, latency: 0, constant_mask: 0,
            }).collect()
        };
        Ok(Self {
            in_l: vec![0.0; max_frames],
            in_r: vec![0.0; max_frames],
            zeros: vec![0.0; max_frames],
            discard: vec![0.0; max_frames],
            in_ptrs: vec![std::ptr::null_mut(); in_channels.iter().sum::<u32>() as usize],
            out_ptrs: vec![std::ptr::null_mut(); out_channels.iter().sum::<u32>() as usize],
            in_bufs: blank(&in_channels),
            out_bufs: blank(&out_channels),
            in_channels,
            out_channels,
        })
    }

    /// One `process()` call of at most `max_frames` frames. The main input is
    /// copied first: CLAP only allows input and output to alias when the
    /// plugin declares an in-place pair, and a plugin that writes an output
    /// sample before reading the matching (or a later) input sample would
    /// otherwise read its own output. `Err`: native fault inside the plugin.
    unsafe fn process(
        &mut self,
        plugin: *const ClapPlugin,
        left: &mut [f32],
        right: &mut [f32],
        steady_time: i64,
        transport: *const ClapEventTransport,
        in_events: &ClapInputEvents,
    ) -> Result<(), u32> {
        let Some(process_fn) = (*plugin).process else { return Ok(()) };
        let frames = left.len().min(right.len()).min(self.in_l.len());
        match self.in_channels.first() {
            Some(1) => {
                for i in 0..frames {
                    self.in_l[i] = (left[i] + right[i]) * 0.5;
                }
            }
            Some(_) => {
                self.in_l[..frames].copy_from_slice(&left[..frames]);
                self.in_r[..frames].copy_from_slice(&right[..frames]);
            }
            None => {}
        }
        if self.in_channels.len() > 1 {
            self.zeros[..frames].fill(0.0); // a plugin may have written to it
        }

        let mut next = 0;
        for (port, &channels) in self.in_channels.iter().enumerate() {
            let first = next;
            for ch in 0..channels {
                self.in_ptrs[next] = match (port, ch) {
                    (0, 0) => self.in_l.as_mut_ptr(),
                    (0, _) => self.in_r.as_mut_ptr(),
                    _ => self.zeros.as_mut_ptr(),
                };
                next += 1;
            }
            self.in_bufs[port] = ClapAudioBuffer {
                data32: self.in_ptrs.as_mut_ptr().add(first), data64: std::ptr::null_mut(),
                channel_count: channels, latency: 0, constant_mask: 0,
            };
        }
        let mut next = 0;
        for (port, &channels) in self.out_channels.iter().enumerate() {
            let first = next;
            for ch in 0..channels {
                self.out_ptrs[next] = match (port, ch) {
                    (0, 0) => left.as_mut_ptr(),
                    (0, _) => right.as_mut_ptr(),
                    _ => self.discard.as_mut_ptr(),
                };
                next += 1;
            }
            self.out_bufs[port] = ClapAudioBuffer {
                data32: self.out_ptrs.as_mut_ptr().add(first), data64: std::ptr::null_mut(),
                channel_count: channels, latency: 0, constant_mask: 0,
            };
        }

        let mut out_evts = ClapOutputEvents { ctx: std::ptr::null_mut(), try_push: Some(evts_try_push) };
        let proc_data = ClapProcess {
            steady_time,
            frames_count       : frames as u32,
            transport,
            audio_inputs       : self.in_bufs.as_ptr(),
            audio_outputs      : self.out_bufs.as_mut_ptr(),
            audio_inputs_count : self.in_bufs.len() as u32,
            audio_outputs_count: self.out_bufs.len() as u32,
            in_events,
            out_events         : &mut out_evts,
        };
        guard_native(&mut || {
            process_fn(plugin, &proc_data);
        })?;
        if self.out_channels[0] == 1 {
            right[..frames].copy_from_slice(&left[..frames]);
        }
        Ok(())
    }
}

// ── Public processor type ────────────────────────────────────────────────────

/// A loaded and activated CLAP plugin instance, ready for audio processing.
///
/// Drop order matters:
///   plugin callbacks (stop/deactivate/destroy) must run BEFORE the library is
///   unloaded, so `_lib` is declared LAST — Rust drops fields in declaration order.
pub struct ClapProcessor {
    plugin    : RawPlugin,
    state_ext : Option<*const ClapPluginState>,
    gui_ext   : Option<*const ClapPluginGui>,
    latency_ext: Option<*const ClapPluginLatency>,
    params_ext: Option<*const ClapPluginParams>,
    /// Counted `clap_entry` use; dropped after the plugin is destroyed and
    /// before the library.
    _entry    : EntryRef,
    /// `max_frames_count` negotiated with the plugin via `activate()`. The
    /// CLAP host contract forbids calling `process()` with more frames than
    /// this — the audio callback's actual block size can exceed it at
    /// runtime (see audio::manager's `BufferSize::Default`), so
    /// `process_stereo` must chunk to this size rather than pass the raw
    /// block through (see the identical fix already applied to vst3.rs).
    max_frames: u32,
    sample_rate: f64,
    ports     : AudioPorts,
    /// Host parameter edits waiting for the audio thread; delivered as
    /// input events with the next `process()`.
    pending_params: PendingParams,
    /// Audio-thread scratch for those (pre-allocated).
    param_scratch: Vec<(u32, f64)>,
    param_events: Vec<ClapEventParamValue>,
    /// `start_processing` runs lazily on the audio thread.
    processing_started: bool,
    main_thread: Arc<MainThreadTarget>,
    _host     : Box<HostBox>,     // must outlive `plugin`
    _lib      : libloading::Library, // unloaded LAST
}

unsafe impl Send for ClapProcessor {}

impl ClapProcessor {
    /// Load a `.clap` file and initialise the first plugin for audio processing.
    pub fn load(path: &str, sample_rate: f64, block_size: usize) -> Result<Self> {
        Self::load_index(path, 0, sample_rate, block_size)
    }

    /// Loads the `index`-th plugin of the file's factory (a `.clap` file can
    /// contain several plugins).
    pub fn load_index(path: &str, index: u32, sample_rate: f64, block_size: usize) -> Result<Self> {
        unsafe {
            // DLL load → entry init → factory create run under the shared
            // library-load lock (see plugins::core::LIBRARY_LOAD_LOCK);
            // plugin init/activate run outside it.
            let load_guard = crate::plugins::core::LIBRARY_LOAD_LOCK.lock();
            let lib = crate::plugins::core::load_plugin_library(std::path::Path::new(path))
                .map_err(|e| anyhow!("Failed to load CLAP '{}': {}", path, e))?;

            // Resolve `clap_entry` export.
            let entry_sym: libloading::Symbol<*const ClapPluginEntry> = lib
                .get(b"clap_entry\0")
                .map_err(|_| anyhow!("'{}' has no clap_entry export", path))?;
            let entry = &**entry_sym;

            if entry.clap_version.major != 1 {
                return Err(anyhow!(
                    "Unsupported CLAP major version {} in '{}'",
                    entry.clap_version.major, path
                ));
            }

            // Build a pinned host struct (Box keeps it at a stable address).
            let name = CString::new("ReLightHost").unwrap();
            let vend = CString::new("ReLightHost").unwrap();
            let url  = CString::new("https://github.com").unwrap();
            let ver  = CString::new(env!("CARGO_PKG_VERSION")).unwrap();

            let main_thread = MainThreadTarget::new();
            let host_box = Box::new(HostBox {
                host: ClapHost {
                    clap_version     : ClapVersion { major: 1, minor: 0, revision: 0 },
                    host_data        : Arc::into_raw(Arc::clone(&main_thread)) as *mut c_void,
                    name             : name.as_ptr(),
                    vendor           : vend.as_ptr(),
                    url              : url.as_ptr(),
                    version          : ver.as_ptr(),
                    get_extension    : Some(host_get_extension),
                    request_restart  : Some(host_request_restart),
                    request_process  : Some(host_request_process),
                    request_callback : Some(host_request_callback),
                },
                _name: name, _vend: vend, _url: url, _ver: ver,
            });

            // Initialise entry (only if no other user of this file already did).
            let path_cs = CString::new(path).unwrap_or_default();
            let entry_ref = EntryRef::acquire(path, &path_cs, entry.init, entry.deinit)
                .ok_or_else(|| anyhow!("clap_entry.init() failed for '{}'", path))?;

            // Get the plugin factory.
            let get_factory = entry.get_factory
                .ok_or_else(|| anyhow!("'{}' has no get_factory", path))?;
            let factory = get_factory(CLAP_PLUGIN_FACTORY_ID.as_ptr() as *const c_char)
                as *const ClapPluginFactory;
            if factory.is_null() {
                return Err(anyhow!("'{}' has no CLAP plugin factory", path));
            }

            let count_fn = (*factory).get_plugin_count
                .ok_or_else(|| anyhow!("factory has no get_plugin_count in '{}'", path))?;
            let count = count_fn(factory);
            if index >= count {
                return Err(anyhow!("'{}' has no plugin #{} ({} found)", path, index, count));
            }

            let desc_fn = (*factory).get_plugin_descriptor
                .ok_or_else(|| anyhow!("factory has no get_plugin_descriptor"))?;
            let desc = desc_fn(factory, index);
            if desc.is_null() {
                return Err(anyhow!("null plugin descriptor in '{}'", path));
            }

            let plugin_id = (*desc).id;
            let name_str = if (*desc).name.is_null() { path.to_string() }
                else { CStr::from_ptr((*desc).name).to_string_lossy().into_owned() };

            // Create the plugin instance.
            let create_fn = (*factory).create
                .ok_or_else(|| anyhow!("factory has no create fn"))?;
            let plugin = create_fn(factory, &host_box.host as *const ClapHost, plugin_id);
            if plugin.is_null() {
                return Err(anyhow!("factory.create() returned null for '{}'", name_str));
            }
            main_thread.attach(plugin);
            drop(load_guard);

            // init → activate → start_processing
            // Detach before destroy: a queued on_main_thread callback must
            // not run on the freed plugin.
            let destroy = |why: &str| {
                main_thread.detach();
                if let Some(d) = (*plugin).destroy { d(plugin); }
                anyhow!("plugin.{}() failed for '{}'", why, name_str)
            };
            if let Some(f) = (*plugin).init {
                if !f(plugin) {
                    return Err(destroy("init"));
                }
            }
            let bs = block_size as u32;
            let max_frames = bs.max(4096);
            let get_ext = (*plugin).get_extension;

            // Audio ports are fixed while the plugin is active: ask before
            // activating. Without the extension, one stereo in and out.
            let ports_ext = get_ext
                .map(|f| f(plugin, CLAP_EXT_AUDIO_PORTS.as_ptr() as *const c_char) as *const ClapPluginAudioPorts)
                .filter(|p| !p.is_null());
            let ports = match ports_ext {
                Some(ext) => AudioPorts::new(query_ports(plugin, ext, true), query_ports(plugin, ext, false), max_frames as usize),
                None => Ok(AudioPorts::stereo(max_frames as usize)),
            };
            let ports = match ports {
                Ok(p) => p,
                Err(e) => {
                    let _ = destroy("audio-ports");
                    return Err(anyhow!("'{}': {}", name_str, e));
                }
            };
            if let Some(f) = (*plugin).activate {
                if !f(plugin, sample_rate, 1, max_frames) {
                    return Err(destroy("activate"));
                }
            }

            // Cache optional extension pointers.
            let state_ext = get_ext.and_then(|f| {
                let p = f(plugin, CLAP_EXT_STATE.as_ptr() as *const c_char);
                if p.is_null() { None } else { Some(p as *const ClapPluginState) }
            });
            let latency_ext = get_ext.and_then(|f| {
                let p = f(plugin, CLAP_EXT_LATENCY.as_ptr() as *const c_char);
                if p.is_null() { None } else { Some(p as *const ClapPluginLatency) }
            });
            let gui_ext = get_ext.and_then(|f| {
                let p = f(plugin, CLAP_EXT_GUI.as_ptr() as *const c_char);
                if p.is_null() { None } else { Some(p as *const ClapPluginGui) }
            });
            let params_ext = get_ext.and_then(|f| {
                let p = f(plugin, CLAP_EXT_PARAMS.as_ptr() as *const c_char);
                if p.is_null() { None } else { Some(p as *const ClapPluginParams) }
            });

            log::info!("CLAP processor ready for '{}'", name_str);
            Ok(Self {
                plugin    : RawPlugin(plugin),
                state_ext,
                gui_ext,
                latency_ext,
                params_ext,
                _entry    : entry_ref,
                max_frames,
                sample_rate,
                ports,
                pending_params: PendingParams::default(),
                param_scratch: Vec::with_capacity(PENDING_CAPACITY),
                param_events: Vec::with_capacity(PENDING_CAPACITY),
                processing_started: false,
                main_thread,
                _host     : host_box,
                _lib      : lib,
            })
        }
    }

    /// Process a stereo buffer in-place through the CLAP plugin.
    ///
    /// Chunks to `max_frames` (the `max_frames_count` negotiated via
    /// `activate()`) — the CLAP host contract forbids exceeding it per
    /// call, and the real-time callback's block size can vary at runtime
    /// and exceed what was negotiated at load time.
    ///
    /// `Err(code)`: a native fault inside the plugin — never call it again.
    pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) -> Result<bool, u32> {
        let total = left.len().min(right.len());
        let max_frames = self.max_frames.max(1) as usize;

        // Host parameter edits since the last block go with the first
        // chunk. Both vecs have PENDING_CAPACITY, so nothing reallocates.
        self.param_scratch.clear();
        self.pending_params.try_drain_into(&mut self.param_scratch);
        self.param_events.clear();
        self.param_events.extend(self.param_scratch.iter().map(|&(id, value)| param_value_event(id, value)));

        let mut offset = 0;
        while offset < total {
            let n = (total - offset).min(max_frames);
            let done = self.process_chunk(&mut left[offset..offset + n], &mut right[offset..offset + n], offset);
            self.param_events.clear();
            done?;
            offset += n;
        }
        Ok(true)
    }

    /// `offset`: samples into the host block (for the transport position).
    fn process_chunk(&mut self, left: &mut [f32], right: &mut [f32], offset: usize) -> Result<(), u32> {
        unsafe {
            start_processing_once(self.plugin.0, &mut self.processing_started);
            let pos = transport::position() + offset as i64;
            let transport = transport_event(pos, self.sample_rate);
            let in_events = input_events(&self.param_events);
            self.ports.process(self.plugin.0, left, right, pos, &transport, &in_events)
        }
    }

    /// `clap_plugin.reset()`: clears delay lines / tails after the plugin sat
    /// bypassed. An audio-thread call in CLAP (unlike the VST equivalents).
    pub fn reset(&mut self) -> Result<(), u32> {
        let plugin = self.plugin.0;
        match unsafe { (*plugin).reset } {
            Some(f) if self.processing_started => guard_native(&mut || unsafe { f(plugin) }),
            _ => Ok(()),
        }
    }

    /// Queue for host parameter edits (plain values, see [`Self::read_parameters`]).
    pub fn pending_params(&self) -> PendingParams {
        self.pending_params.clone()
    }

    /// (plugin, latency extension) for [`Self::read_latency`], like
    /// [`Self::state_handles`].
    pub fn latency_handles(&self) -> Option<(usize, usize)> {
        self.latency_ext.map(|ext| (self.plugin.0 as usize, ext as usize))
    }

    /// Latency the plugin reports (CLAP `latency` extension). Main thread.
    ///
    /// # Safety
    /// As for [`Self::save_state`], with handles from [`Self::latency_handles`].
    pub unsafe fn read_latency(plugin: usize, ext: usize) -> u32 {
        let ext = ext as *const ClapPluginLatency;
        (*ext).get.map(|f| f(plugin as *const ClapPlugin)).unwrap_or(0)
    }

    /// (plugin, params extension) for [`Self::read_parameters`], like
    /// [`Self::state_handles`].
    pub fn params_handles(&self) -> Option<(usize, usize)> {
        self.params_ext.map(|ext| (self.plugin.0 as usize, ext as usize))
    }

    /// The plugin's visible, writable parameters with their current values,
    /// in the plugin's own (plain) range, and its text for each. Main thread.
    ///
    /// # Safety
    /// As for [`Self::save_state`], with handles from [`Self::params_handles`].
    pub unsafe fn read_parameters(plugin: usize, ext: usize) -> Vec<ParameterView> {
        let (plugin_ptr, ext_ptr) = (plugin as *const ClapPlugin, ext as *const ClapPluginParams);
        let (Some(count), Some(get_info)) = ((*ext_ptr).count, (*ext_ptr).get_info) else { return Vec::new() };
        let mut out = Vec::new();
        for index in 0..count(plugin_ptr) {
            let mut info: ClapParamInfo = std::mem::zeroed();
            if !get_info(plugin_ptr, index, &mut info) || info.flags & (CLAP_PARAM_IS_HIDDEN | CLAP_PARAM_IS_READONLY) != 0 {
                continue;
            }
            info.name[CLAP_NAME_SIZE - 1] = 0;
            let mut value = info.default_value;
            if let Some(get_value) = (*ext_ptr).get_value {
                get_value(plugin_ptr, info.id, &mut value);
            }
            // A stepped parameter takes whole values only.
            let span = info.max_value - info.min_value;
            let stepped = info.flags & CLAP_PARAM_IS_STEPPED != 0 && span >= 1.0 && span <= u32::MAX as f64;
            out.push(ParameterView {
                param: PluginParameter {
                    id: info.id,
                    name: CStr::from_ptr(info.name.as_ptr()).to_string_lossy().into_owned(),
                    value,
                    min: info.min_value,
                    max: info.max_value,
                    default: info.default_value,
                },
                text: Self::param_text(plugin, ext, info.id, value),
                unit: String::new(), // CLAP's text carries the unit
                steps: if stepped { span.round() as u32 } else { 0 },
            });
        }
        out
    }

    /// The plugin's text for `value` (`clap_plugin_params.value_to_text`);
    /// empty if it gives none. Main thread.
    ///
    /// # Safety
    /// As for [`Self::read_parameters`].
    pub unsafe fn param_text(plugin: usize, ext: usize, param_id: u32, value: f64) -> String {
        let (plugin, ext) = (plugin as *const ClapPlugin, ext as *const ClapPluginParams);
        let Some(value_to_text) = (*ext).value_to_text else { return String::new() };
        let mut buf = [0 as c_char; CLAP_NAME_SIZE];
        if !value_to_text(plugin, param_id, value, buf.as_mut_ptr(), buf.len() as u32) {
            return String::new();
        }
        buf[CLAP_NAME_SIZE - 1] = 0;
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().trim().to_string()
    }

    /// (plugin, state extension) pointers as integers, or `None` without a
    /// state extension — so state can be saved/loaded on the main (host)
    /// thread without holding the processor mutex, like [`Self::gui_handles`].
    /// Valid while this processor lives.
    pub fn state_handles(&self) -> Option<(usize, usize)> {
        self.state_ext.map(|ext| (self.plugin.0 as usize, ext as usize))
    }

    /// Serialise plugin state (CLAP state extension `save`). Main thread.
    /// Empty when the plugin reports a failure.
    ///
    /// # Safety
    /// `plugin` and `ext` must come from [`Self::state_handles`] of a
    /// `ClapProcessor` that is still alive (not dropped) for the whole call,
    /// and this must be called on the host main thread.
    pub unsafe fn save_state(plugin: usize, ext: usize) -> Vec<u8> {
        let ext = ext as *const ClapPluginState;
        let save_fn = match (*ext).save { Some(f) => f, None => return Vec::new() };
        let mut ctx = WriteCtx(Vec::new());
        let stream  = ClapOStream { ctx: &mut ctx as *mut WriteCtx as *mut c_void, write: Some(state_write_cb) };
        // A failed save may have written part of a state: never hand that
        // out as the plugin's state.
        if !save_fn(plugin as *const ClapPlugin, &stream) {
            return Vec::new();
        }
        ctx.0
    }

    /// Restore plugin state (CLAP state extension `load`). Main thread.
    ///
    /// # Safety
    /// Same preconditions as [`Self::save_state`]: live `plugin`/`ext` from
    /// [`Self::state_handles`], called on the host main thread.
    pub unsafe fn load_state(plugin: usize, ext: usize, data: &[u8]) {
        if data.is_empty() { return; }
        let ext = ext as *const ClapPluginState;
        let load_fn = match (*ext).load { Some(f) => f, None => return };
        let mut ctx = ReadCtx { ptr: data.as_ptr(), len: data.len(), pos: 0 };
        let stream  = ClapIStream { ctx: &mut ctx as *mut ReadCtx as *mut c_void, read: Some(state_read_cb) };
        load_fn(plugin as *const ClapPlugin, &stream);
    }

    /// (plugin, gui extension) pointers as integers for the GUI code, or
    /// `None` if the plugin has no GUI. Handed out so the caller can open the
    /// editor without holding the processor mutex (the audio thread
    /// `try_lock`s it every block). Valid while this processor lives —
    /// `PluginInstance` closes the editor (`gui_open`) before dropping it.
    pub fn gui_handles(&self) -> Option<(usize, usize)> {
        self.gui_ext.map(|gui| (self.plugin.0 as usize, gui as usize))
    }
}

impl Drop for ClapProcessor {
    fn drop(&mut self) {
        // Tear down in reverse-activation order.
        // `_lib` is dropped AFTER this block (it is declared last in the struct).
        unsafe {
            let p = self.plugin.0;
            if self.processing_started {
                if let Some(f) = (*p).stop_processing { f(p); }
            }
            if let Some(f) = (*p).deactivate      { f(p); }
            self.main_thread.detach();
            if let Some(f) = (*p).destroy         { f(p); }
            // entry deinit: via `_entry`'s Drop, right after this.
        }
    }
}

// ── CLAP metadata reader (used by scanner — loads DLL briefly) ───────────────

/// Read `(name, vendor, version)` of every plugin in a `.clap` file by
/// briefly loading it. Returns `None` if the file cannot be interrogated.
pub fn read_clap_metadata(path: &std::path::Path) -> Option<Vec<(String, String, String)>> {
    unsafe {
        let lib  = crate::plugins::core::load_plugin_library(path).ok()?;
        let sym  : libloading::Symbol<*const ClapPluginEntry> = lib.get(b"clap_entry\0").ok()?;
        let entry = &**sym;

        if entry.clap_version.major != 1 { return None; }

        // init — required before calling get_factory; shared with any live
        // instance of this plugin (see EntryRef).
        let key = path.to_string_lossy().into_owned();
        let path_cs = CString::new(key.as_str()).ok()?;
        let _entry = EntryRef::acquire(&key, &path_cs, entry.init, entry.deinit)?;

        let result = (|| -> Option<Vec<(String, String, String)>> {
            let get_factory = entry.get_factory?;
            let factory = get_factory(CLAP_PLUGIN_FACTORY_ID.as_ptr() as *const c_char)
                as *const ClapPluginFactory;
            if factory.is_null() { return None; }

            let count_fn = (*factory).get_plugin_count?;
            let desc_fn = (*factory).get_plugin_descriptor?;
            let mut out = Vec::new();
            for index in 0..count_fn(factory) {
                let desc    = desc_fn(factory, index);
                if desc.is_null() { continue; }

                let rs = |ptr: *const c_char| -> String {
                    if ptr.is_null() { String::new() }
                    else { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
                };

                let name    = rs((*desc).name);
                let vendor  = rs((*desc).vendor);
                let version = rs((*desc).version);

                let name = if name.is_empty() {
                    path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string()
                } else { name };

                out.push((name, vendor, version));
            }
            (!out.is_empty()).then_some(out)
        })();

        result
    }
}

#[cfg(test)]
mod entry_ref_tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    static INITS: AtomicU32 = AtomicU32::new(0);
    static DEINITS: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn fake_init(_: *const c_char) -> bool { INITS.fetch_add(1, Ordering::SeqCst); true }
    unsafe extern "C" fn fake_deinit() { DEINITS.fetch_add(1, Ordering::SeqCst); }
    unsafe extern "C" fn failing_init(_: *const c_char) -> bool { false }

    #[test]
    fn entry_is_initialised_once_and_deinitialised_after_the_last_user() {
        let path = CString::new("C:/Fake/Shared.clap").unwrap();
        let a = EntryRef::acquire("C:/Fake/Shared.clap", &path, Some(fake_init), Some(fake_deinit)).unwrap();
        let b = EntryRef::acquire("C:/Fake/Shared.clap", &path, Some(fake_init), Some(fake_deinit)).unwrap();
        assert_eq!(INITS.load(Ordering::SeqCst), 1);
        drop(a);
        assert_eq!(DEINITS.load(Ordering::SeqCst), 0, "second instance still alive");
        drop(b);
        assert_eq!(DEINITS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_init_is_not_counted() {
        let path = CString::new("C:/Fake/Broken.clap").unwrap();
        assert!(EntryRef::acquire("C:/Fake/Broken.clap", &path, Some(failing_init), None).is_none());
        assert!(EntryRef::acquire("C:/Fake/Broken.clap", &path, Some(failing_init), None).is_none());
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// One-sample delay: out[i] = in[i-1]. Wrong if input and output alias.
    unsafe extern "C" fn delay_process(_: *const ClapPlugin, p: *const ClapProcess) -> i32 {
        let p = &*p;
        let frames = p.frames_count as usize;
        for ch in 0..2 {
            let input = *(*p.audio_inputs).data32.add(ch);
            let output = *(*p.audio_outputs).data32.add(ch);
            for i in 0..frames {
                *output.add(i) = if i == 0 { 0.0 } else { *input.add(i - 1) };
            }
        }
        0
    }

    static STARTS: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn count_start(_: *const ClapPlugin) -> bool { STARTS.fetch_add(1, Ordering::SeqCst); true }

    fn fake_plugin() -> ClapPlugin {
        let mut p: ClapPlugin = unsafe { std::mem::zeroed() };
        p.process = Some(delay_process);
        p.start_processing = Some(count_start);
        p
    }

    /// Runs one block with no events and no transport.
    unsafe fn run(ports: &mut AudioPorts, plugin: &ClapPlugin, l: &mut [f32], r: &mut [f32]) -> Result<(), u32> {
        let events = Vec::new();
        ports.process(plugin, l, r, 0, std::ptr::null(), &input_events(&events))
    }

    #[test]
    fn plugin_sees_an_unmodified_input_buffer() {
        let plugin = fake_plugin();
        let mut ports = AudioPorts::stereo(8);
        let (mut l, mut r) = ([1.0f32, 2.0, 3.0, 4.0], [-1.0f32, -2.0, -3.0, -4.0]);
        unsafe { run(&mut ports, &plugin, &mut l, &mut r) }.unwrap();
        assert_eq!(l, [0.0, 1.0, 2.0, 3.0]);
        assert_eq!(r, [0.0, -1.0, -2.0, -3.0]);
    }

    /// Mono main in/out plus a stereo sidechain in and a stereo aux out:
    /// out0 = in0 + sidechain L + sidechain R; the aux out gets 9.0.
    unsafe extern "C" fn sidechain_process(_: *const ClapPlugin, p: *const ClapProcess) -> i32 {
        let p = &*p;
        assert_eq!((p.audio_inputs_count, p.audio_outputs_count), (2, 2));
        let (main_in, side) = (&*p.audio_inputs, &*p.audio_inputs.add(1));
        let (main_out, aux) = (&*p.audio_outputs, &*p.audio_outputs.add(1));
        assert_eq!((main_in.channel_count, side.channel_count, main_out.channel_count, aux.channel_count), (1, 2, 1, 2));
        for i in 0..p.frames_count as usize {
            *(*main_out.data32).add(i) = *(*main_in.data32).add(i) + *(*side.data32).add(i) + *(*side.data32.add(1)).add(i);
            *(*aux.data32).add(i) = 9.0;
            *(*aux.data32.add(1)).add(i) = 9.0;
        }
        0
    }

    #[test]
    fn mono_main_ports_and_extra_ports_are_served() {
        let mut plugin = fake_plugin();
        plugin.process = Some(sidechain_process);
        let mut ports = AudioPorts::new(vec![1, 2], vec![1, 2], 8).unwrap();
        for _ in 0..2 {
            let (mut l, mut r) = ([1.0f32, 0.5, 0.0, -1.0], [0.0f32, 0.5, 1.0, -1.0]);
            unsafe { run(&mut ports, &plugin, &mut l, &mut r) }.unwrap();
            assert_eq!(l, [0.5, 0.5, 0.5, -1.0], "(L+R)/2 in, silent sidechain");
            assert_eq!(r, l, "mono out on both sides");
        }
    }

    #[test]
    fn layouts_that_cannot_be_served_are_rejected() {
        assert!(AudioPorts::new(vec![2], vec![], 8).is_err(), "no output port");
        assert!(AudioPorts::new(vec![2], vec![6], 8).is_err(), "surround main out");
        let e = AudioPorts::new(vec![4, 2], vec![2], 8).err().unwrap().to_string();
        assert!(e.contains("4 in / 2 out"), "{e}");
        assert!(AudioPorts::new(vec![], vec![2], 8).is_ok(), "no input port (generator)");
        assert!(AudioPorts::new(vec![2, 8], vec![2, 8], 8).is_ok(), "extra ports of any width");
    }

    type Seen = (u32, u32, f64, i64, u32, f64, i64);
    static SEEN: parking_lot::Mutex<Option<Seen>> = parking_lot::Mutex::new(None);
    unsafe extern "C" fn inspect_process(_: *const ClapPlugin, p: *const ClapProcess) -> i32 {
        let p = &*p;
        let events = &*p.in_events;
        let count = events.size.unwrap()(events);
        let ev = &*(events.get.unwrap()(events, 0) as *const ClapEventParamValue);
        assert!(events.get.unwrap()(events, count).is_null());
        let t = &*p.transport;
        *SEEN.lock() = Some((count, ev.param_id, ev.value, p.steady_time, t.flags, t.tempo, t.song_pos_beats));
        0
    }

    #[test]
    fn parameter_edits_and_the_transport_reach_process() {
        let mut plugin = fake_plugin();
        plugin.process = Some(inspect_process);
        let mut ports = AudioPorts::stereo(8);
        let events = vec![param_value_event(42, 0.75)];
        assert_eq!((events[0].header.size, events[0].header.type_, events[0].note_id), (56, 5, -1));
        let transport = transport_event(96_000, 48_000.0);
        assert_eq!((transport.header.size, transport.header.type_), (104, 9));
        assert_eq!((transport.song_pos_seconds, transport.bar_start, transport.bar_number), (2 << 31, 4 << 31, 1));
        let (mut l, mut r) = ([0.0f32; 4], [0.0f32; 4]);
        unsafe { ports.process(&plugin, &mut l, &mut r, 96_000, &transport, &input_events(&events)) }.unwrap();
        // 31: tempo, beats, seconds, time signature valid + playing. 4 beats = 2 s at 120 BPM.
        assert_eq!(*SEEN.lock(), Some((1, 42, 0.75, 96_000, 31, 120.0, 4 << 31)));
    }

    unsafe extern "C" fn faulting_process(_: *const ClapPlugin, _: *const ClapProcess) -> i32 {
        std::ptr::write_volatile(std::hint::black_box(8usize) as *mut u32, 1);
        0
    }

    #[cfg(all(target_os = "windows", target_env = "msvc"))]
    #[test]
    fn an_access_violation_in_process_is_returned_not_fatal() {
        let mut plugin = fake_plugin();
        plugin.process = Some(faulting_process);
        let mut ports = AudioPorts::stereo(8);
        let (mut l, mut r) = ([0.5f32; 4], [0.5f32; 4]);
        assert_eq!(unsafe { run(&mut ports, &plugin, &mut l, &mut r) }, Err(0xC000_0005));
    }

    unsafe extern "C" fn two_ports(_: *const ClapPlugin, is_input: bool) -> u32 { if is_input { 2 } else { 1 } }
    unsafe extern "C" fn port_info(_: *const ClapPlugin, index: u32, is_input: bool, info: *mut ClapAudioPortInfo) -> bool {
        (*info).channel_count = if is_input && index == 0 { 1 } else { 2 };
        true
    }

    #[test]
    fn port_channel_counts_are_read_from_the_extension() {
        let plugin = fake_plugin();
        let ext = ClapPluginAudioPorts { count: Some(two_ports), get: Some(port_info) };
        unsafe {
            assert_eq!(query_ports(&plugin, &ext, true), [1, 2]);
            assert_eq!(query_ports(&plugin, &ext, false), [2]);
        }
    }

    unsafe extern "C" fn three_params(_: *const ClapPlugin) -> u32 { 3 }
    unsafe extern "C" fn param_info(_: *const ClapPlugin, index: u32, info: *mut ClapParamInfo) -> bool {
        let info = &mut *info;
        info.id = 100 + index;
        info.flags = [0, CLAP_PARAM_IS_HIDDEN, CLAP_PARAM_IS_STEPPED][index as usize];
        for (d, s) in info.name.iter_mut().zip(b"Gain\0") { *d = *s as c_char; }
        (info.min_value, info.max_value, info.default_value) = (-24.0, 24.0, 0.0);
        true
    }
    unsafe extern "C" fn param_value(_: *const ClapPlugin, id: u32, out: *mut f64) -> bool {
        *out = id as f64 - 100.0;
        true
    }

    unsafe extern "C" fn param_text(_: *const ClapPlugin, id: u32, value: f64, out: *mut c_char, capacity: u32) -> bool {
        let text = format!("{value:.1} dB\0");
        if id == 100 || text.len() > capacity as usize {
            return false;
        }
        std::ptr::copy_nonoverlapping(text.as_ptr() as *const c_char, out, text.len());
        true
    }

    #[test]
    fn parameters_are_listed_with_their_plain_range_value_text_and_steps() {
        let plugin = fake_plugin();
        let ext = ClapPluginParams {
            count: Some(three_params), get_info: Some(param_info), get_value: Some(param_value),
            value_to_text: Some(param_text), _text_to_value: std::ptr::null(), _flush: std::ptr::null(),
        };
        let (p, e) = (&plugin as *const ClapPlugin as usize, &ext as *const ClapPluginParams as usize);
        let params = unsafe { ClapProcessor::read_parameters(p, e) };
        assert_eq!(params.iter().map(|v| (v.param.id, v.param.name.as_str(), v.param.value, v.param.min, v.param.max)).collect::<Vec<_>>(),
            [(100, "Gain", 0.0, -24.0, 24.0), (102, "Gain", 2.0, -24.0, 24.0)], "hidden parameter skipped");
        assert_eq!(params.iter().map(|v| (v.text.as_str(), v.steps)).collect::<Vec<_>>(),
            [("", 0), ("2.0 dB", 48)], "no text when the plugin refuses; whole steps when stepped");
        assert_eq!(unsafe { ClapProcessor::param_text(p, e, 102, -6.0) }, "-6.0 dB");
        let no_text = ClapPluginParams { value_to_text: None, ..ext };
        assert_eq!(unsafe { ClapProcessor::param_text(p, &no_text as *const ClapPluginParams as usize, 102, -6.0) }, "");
    }

    #[test]
    fn start_processing_runs_once_on_the_processing_thread() {
        let plugin = fake_plugin();
        let mut started = false;
        unsafe {
            start_processing_once(&plugin, &mut started);
            start_processing_once(&plugin, &mut started);
        }
        assert!(started);
        assert_eq!(STARTS.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod main_thread_tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    static CALLS: AtomicU32 = AtomicU32::new(0);
    static CALL_THREAD: parking_lot::Mutex<Option<std::thread::ThreadId>> = parking_lot::Mutex::new(None);
    unsafe extern "C" fn on_main(_: *const ClapPlugin) {
        CALLS.fetch_add(1, Ordering::SeqCst);
        *CALL_THREAD.lock() = Some(std::thread::current().id());
    }

    #[test]
    fn request_callback_runs_on_the_plugin_host_thread_until_detached() {
        let mut plugin: ClapPlugin = unsafe { std::mem::zeroed() };
        plugin.on_main_thread = Some(on_main);
        let target = MainThreadTarget::new();
        target.attach(&plugin);
        let host = crate::core::host_thread::run_blocking(|| std::thread::current().id());

        Arc::clone(&target).request();
        crate::core::host_thread::run_blocking(|| ()); // flush the posted callback
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(*CALL_THREAD.lock(), Some(host), "the plugin's main thread is the host thread");

        target.detach();
        Arc::clone(&target).request();
        crate::core::host_thread::run_blocking(|| ());
        assert_eq!(CALLS.load(Ordering::SeqCst), 1, "no callback after the plugin is gone");
    }
}
