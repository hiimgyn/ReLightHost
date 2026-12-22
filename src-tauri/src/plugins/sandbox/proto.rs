//! What the host and the sandbox child agree on: the control-pipe framing
//! and the layout of the shared audio block. Pure — no OS calls — so it is
//! unit-tested on every target.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::time::Duration;

use crate::plugins::types::{ParameterView, PluginFormat};

// ── Control pipe ────────────────────────────────────────────────────────────

/// Largest payload either side accepts (a plugin state blob is the big one).
pub const MAX_PAYLOAD: usize = 256 << 20;

/// Requests (host → child). A reply carries the request's id and
/// [`REPLY_OK`] / [`REPLY_ERR`] (payload: UTF-8 message) as its op.
pub mod op {
    /// Payload: JSON [`super::LoadSpec`].
    pub const LOAD: u8 = 1;
    /// Reply payload: the state blob.
    pub const GET_STATE: u8 = 2;
    /// Payload: the state blob.
    pub const SET_STATE: u8 = 3;
    /// Reply payload: [`super::encode_parameters`].
    pub const PARAMETERS: u8 = 4;
    /// Payload: [`super::encode_param`].
    pub const SET_PARAMETER: u8 = 5;
    /// Payload: UTF-8 window title.
    pub const OPEN_EDITOR: u8 = 6;
    pub const CLOSE_EDITOR: u8 = 7;
    pub const RESET: u8 = 8;
    /// No reply: the child tears the plugin down and exits.
    pub const QUIT: u8 = 9;
    /// [`SET_PARAMETER`], answered with the plugin's own text for the new
    /// value (UTF-8) — a slider move in the parameter panel is one round trip.
    pub const SET_PARAMETER_TEXT: u8 = 10;
    /// Reply payload: the VST3 class id, 16 bytes (empty for other formats).
    pub const CLASS_ID: u8 = 11;
    /// Test builds: the child requests an autosave, as a plugin's
    /// "state changed" callback would.
    #[cfg(test)]
    pub const TEST_EDIT: u8 = 12;
}
/// Child → host, unasked (id 0): the plugin reported an edit made in its
/// own editor (endEdit, setDirty, restartComponent(kParamValuesChanged),
/// VST2 audioMasterAutomate / updateDisplay, CLAP state.mark_dirty) — the
/// host saves the chain.
pub const EVENT_EDITED: u8 = 0x80;
pub const REPLY_OK: u8 = 0;
pub const REPLY_ERR: u8 = 1;

#[derive(Debug, PartialEq)]
pub struct Frame {
    pub id: u32,
    pub op: u8,
    pub payload: Vec<u8>,
}

/// `[payload len u32 LE][id u32 LE][op u8][payload]`.
pub fn write_frame(w: &mut impl Write, id: u32, op: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "sandbox message too large"));
    }
    let mut head = [0u8; 9];
    head[..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    head[4..8].copy_from_slice(&id.to_le_bytes());
    head[8] = op;
    w.write_all(&head)?;
    w.write_all(payload)?;
    w.flush()
}

/// Reads one frame. A length over [`MAX_PAYLOAD`] or a stream that ends
/// early is an error; memory grows only with bytes actually received.
pub fn read_frame(r: &mut impl Read) -> io::Result<Frame> {
    let mut head = [0u8; 9];
    r.read_exact(&mut head)?;
    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "sandbox message length out of range"));
    }
    let mut payload = Vec::new();
    r.by_ref().take(len as u64).read_to_end(&mut payload)?;
    if payload.len() != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Frame { id: u32::from_le_bytes([head[4], head[5], head[6], head[7]]), op: head[8], payload })
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LoadSpec {
    pub format: PluginFormat,
    pub path: String,
    pub sub_index: u32,
    pub sample_rate: f64,
    pub block_size: usize,
    /// Where the child writes its log (created on the first record).
    #[serde(default)]
    pub log_file: Option<String>,
}

/// `ParameterView` as it crosses the pipe: the JSON it serialises to
/// (flat), read back field by field since the type itself only serialises.
#[derive(serde::Deserialize)]
struct WireParameter {
    #[serde(flatten)]
    param: crate::plugins::types::PluginParameter,
    #[serde(default)]
    text: String,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    steps: u32,
}

pub fn encode_parameters(list: &[ParameterView]) -> Vec<u8> {
    serde_json::to_vec(list).unwrap_or_else(|_| b"[]".to_vec())
}

pub fn decode_parameters(json: &[u8]) -> serde_json::Result<Vec<ParameterView>> {
    let wire: Vec<WireParameter> = serde_json::from_slice(json)?;
    Ok(wire.into_iter().map(|w| ParameterView { param: w.param, text: w.text, unit: w.unit, steps: w.steps }).collect())
}

pub fn encode_param(id: u32, value: f64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..4].copy_from_slice(&id.to_le_bytes());
    out[4..].copy_from_slice(&value.to_le_bytes());
    out
}

pub fn decode_param(payload: &[u8]) -> Option<(u32, f64)> {
    let (id, value) = payload.split_first_chunk::<4>()?;
    Some((u32::from_le_bytes(*id), f64::from_le_bytes(value.try_into().ok()?)))
}

/// Object names derive from one base, `relight-sbx-<pid>-<n>-<random hex>`,
/// handed to the child on its command line. Anything else is refused, so
/// an argument can never name an unrelated object.
pub fn valid_base(base: &str) -> bool {
    base.starts_with("relight-sbx-") && base.len() <= 96 && base.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// How long the audio thread waits for the child to answer one block: the
/// block's own duration (past that the device has underrun anyway), within
/// 2..=50 ms.
pub fn block_timeout(sample_rate: f64, block_size: usize) -> Duration {
    let secs = if sample_rate > 0.0 { block_size as f64 / sample_rate } else { 0.0 };
    Duration::from_secs_f64(secs.clamp(0.002, 0.050))
}

// ── Shared audio block ──────────────────────────────────────────────────────

const MAGIC: u32 = 0x5842_4C52; // "RLBX"
const VERSION: u32 = 1;
/// Frames per round trip; larger host blocks are sent in pieces.
pub const MAX_CAPACITY: usize = 1 << 16;

const DRY: u32 = 0;
const PROCESSED: u32 = 1;
const FAULT: u32 = 2;

/// Start of the shared region; four `capacity`-long f32 channels follow
/// (in L, in R, out L, out R). A fresh mapping is all zeroes.
#[repr(C)]
struct Header {
    magic: u32,
    version: u32,
    capacity: u32,
    _reserved0: u32,
    /// Host: number of the request in the in-channels (never 0).
    req_seq: AtomicU32,
    /// Child: number of the request the out-channels / status answer.
    done_seq: AtomicU32,
    frames: AtomicU32,
    status: AtomicU32,
    fault: AtomicU32,
    /// Child: latency the plugin reports, in samples.
    latency: AtomicU32,
    /// Child: 1 while the plugin's editor window is open.
    editor_open: AtomicU32,
    _reserved1: u32,
    /// Host: transport sample position of the request.
    transport: AtomicI64,
    _reserved2: u64,
}
const HEADER_LEN: usize = 64;
const _: () = assert!(std::mem::size_of::<Header>() == HEADER_LEN);

pub const fn region_len(capacity: usize) -> usize {
    HEADER_LEN + capacity * 4 * std::mem::size_of::<f32>()
}

/// One side's view of the shared region. The exchange is strictly
/// one-at-a-time: the host submits request N only once N-1 was answered
/// (or never submits again), so each channel has one writer at any time.
#[derive(Clone, Copy)]
pub struct Block {
    base: *mut u8,
    capacity: usize,
}
// The region is shared between processes anyway; access goes through
// atomics and raw copies.
unsafe impl Send for Block {}
unsafe impl Sync for Block {}

impl Block {
    /// Host: stamps a fresh (zeroed) region.
    ///
    /// # Safety
    /// `base` is 8-aligned and valid for `region_len(capacity)` bytes for
    /// as long as the block (or a copy) is used.
    pub unsafe fn init(base: *mut u8, capacity: usize) -> Self {
        let h = base as *mut Header;
        (*h).magic = MAGIC;
        (*h).version = VERSION;
        (*h).capacity = capacity as u32;
        Self { base, capacity }
    }

    /// Child: checks the stamp and that the mapped `len` holds what the
    /// header claims.
    ///
    /// # Safety
    /// `base` is 8-aligned and valid for `len` bytes for as long as the
    /// block (or a copy) is used.
    pub unsafe fn attach(base: *mut u8, len: usize) -> Option<Self> {
        if len < HEADER_LEN {
            return None;
        }
        let h = &*(base as *const Header);
        let capacity = h.capacity as usize;
        let fits = (1..=MAX_CAPACITY).contains(&capacity) && region_len(capacity) <= len;
        (h.magic == MAGIC && h.version == VERSION && fits).then_some(Self { base, capacity })
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    fn header(&self) -> &Header {
        unsafe { &*(self.base as *const Header) }
    }

    fn channel(&self, index: usize) -> *mut f32 {
        unsafe { self.base.add(HEADER_LEN + index * self.capacity * std::mem::size_of::<f32>()) as *mut f32 }
    }

    /// Host: writes request `seq` (at most `capacity` frames are taken).
    pub fn submit(&self, seq: u32, left: &[f32], right: &[f32], transport: i64) {
        let n = left.len().min(right.len()).min(self.capacity);
        unsafe {
            std::ptr::copy_nonoverlapping(left.as_ptr(), self.channel(0), n);
            std::ptr::copy_nonoverlapping(right.as_ptr(), self.channel(1), n);
        }
        let h = self.header();
        h.frames.store(n as u32, Ordering::Relaxed);
        h.transport.store(transport, Ordering::Relaxed);
        h.req_seq.store(seq, Ordering::Release);
    }

    /// Host: whether request `seq` has been answered.
    pub fn answered(&self, seq: u32) -> bool {
        self.header().done_seq.load(Ordering::Acquire) == seq
    }

    /// Host: the answer to request `seq`, or `None` while there is none
    /// (a wake-up for an older request). `Ok(true)`: `left`/`right` now
    /// hold the output. `Ok(false)`: the child left the block dry, nothing
    /// was written. `Err`: the plugin faulted in the child.
    pub fn collect(&self, seq: u32, left: &mut [f32], right: &mut [f32]) -> Option<Result<bool, u32>> {
        if !self.answered(seq) {
            return None;
        }
        let h = self.header();
        Some(match h.status.load(Ordering::Relaxed) {
            PROCESSED => {
                let n = left.len().min(right.len()).min(self.capacity);
                unsafe {
                    std::ptr::copy_nonoverlapping(self.channel(2), left.as_mut_ptr(), n);
                    std::ptr::copy_nonoverlapping(self.channel(3), right.as_mut_ptr(), n);
                }
                Ok(true)
            }
            FAULT => Err(h.fault.load(Ordering::Relaxed)),
            _ => Ok(false),
        })
    }

    /// Child: copies the current request's input out and returns
    /// `(seq, frames, transport position)`. `frames` never exceeds the
    /// capacity or either slice, whatever the header says.
    pub fn request(&self, left: &mut [f32], right: &mut [f32]) -> (u32, usize, i64) {
        let h = self.header();
        let seq = h.req_seq.load(Ordering::Acquire);
        let n = (h.frames.load(Ordering::Relaxed) as usize).min(self.capacity).min(left.len()).min(right.len());
        unsafe {
            std::ptr::copy_nonoverlapping(self.channel(0), left.as_mut_ptr(), n);
            std::ptr::copy_nonoverlapping(self.channel(1), right.as_mut_ptr(), n);
        }
        (seq, n, h.transport.load(Ordering::Relaxed))
    }

    /// Child: publishes the answer to request `seq`.
    pub fn reply(&self, seq: u32, outcome: Result<bool, u32>, left: &[f32], right: &[f32]) {
        let h = self.header();
        match outcome {
            Ok(true) => {
                let n = left.len().min(right.len()).min(self.capacity);
                unsafe {
                    std::ptr::copy_nonoverlapping(left.as_ptr(), self.channel(2), n);
                    std::ptr::copy_nonoverlapping(right.as_ptr(), self.channel(3), n);
                }
                h.status.store(PROCESSED, Ordering::Relaxed);
            }
            Ok(false) => h.status.store(DRY, Ordering::Relaxed),
            Err(code) => {
                h.fault.store(code, Ordering::Relaxed);
                h.status.store(FAULT, Ordering::Relaxed);
            }
        }
        h.done_seq.store(seq, Ordering::Release);
    }

    pub fn latency(&self) -> u32 {
        self.header().latency.load(Ordering::Relaxed)
    }

    pub fn set_latency(&self, samples: u32) {
        self.header().latency.store(samples, Ordering::Relaxed);
    }

    pub fn editor_open(&self) -> bool {
        self.header().editor_open.load(Ordering::Relaxed) != 0
    }

    pub fn set_editor_open(&self, open: bool) {
        self.header().editor_open.store(open as u32, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_back_to_back() {
        let mut wire = Vec::new();
        write_frame(&mut wire, 7, op::SET_STATE, b"state-bytes").unwrap();
        write_frame(&mut wire, 8, op::GET_STATE, b"").unwrap();
        let mut r = &wire[..];
        assert_eq!(read_frame(&mut r).unwrap(), Frame { id: 7, op: op::SET_STATE, payload: b"state-bytes".to_vec() });
        assert_eq!(read_frame(&mut r).unwrap(), Frame { id: 8, op: op::GET_STATE, payload: Vec::new() });
        assert!(read_frame(&mut r).is_err(), "end of stream is an error, not a frame");
    }

    #[test]
    fn malformed_frames_are_errors_not_panics_or_huge_allocations() {
        // Claims 4 GiB.
        let huge = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0, op::SET_STATE];
        assert_eq!(read_frame(&mut &huge[..]).unwrap_err().kind(), io::ErrorKind::InvalidData);
        // Claims 100 bytes, delivers 3.
        let mut short = Vec::new();
        write_frame(&mut short, 1, op::SET_STATE, &[0; 100]).unwrap();
        short.truncate(12);
        assert_eq!(read_frame(&mut &short[..]).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        // Cut inside the header.
        assert!(read_frame(&mut &short[..5]).is_err());
    }

    #[test]
    fn payloads_round_trip_and_reject_wrong_sizes() {
        assert_eq!(decode_param(&encode_param(42, -0.75)), Some((42, -0.75)));
        assert_eq!(decode_param(&[0; 11]), None);
        assert_eq!(decode_param(&[0; 13]), None);

        let spec = LoadSpec { format: PluginFormat::VST3, path: r"C:\a b\ü.vst3".into(), sub_index: 2, sample_rate: 44_100.0, block_size: 256, log_file: None };
        let json = serde_json::to_vec(&spec).unwrap();
        assert_eq!(serde_json::from_slice::<LoadSpec>(&json).unwrap(), spec);
        assert!(serde_json::from_slice::<LoadSpec>(b"{\"format\":\"vst3\"}").is_err());

        let param = crate::plugins::types::PluginParameter { id: 9, name: "Mix".into(), value: 0.25, min: 0.0, max: 1.0, default: 0.5 };
        let list = vec![ParameterView { param, text: "25".into(), unit: "%".into(), steps: 4 }];
        let back = decode_parameters(&encode_parameters(&list)).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), serde_json::to_string(&list).unwrap());
        assert!(decode_parameters(b"[{\"id\":1}]").is_err());
        assert!(decode_parameters(b"not json").is_err());
    }

    #[test]
    fn only_our_own_object_names_are_accepted() {
        assert!(valid_base("relight-sbx-1234-0-00ff00ff00ff00ff00ff00ff00ff00ff"));
        assert!(!valid_base(r"relight-sbx-1\..\Global\x"));
        assert!(!valid_base("something-else"));
        assert!(!valid_base(&format!("relight-sbx-{}", "a".repeat(200))));
    }

    #[test]
    fn the_wait_for_a_block_follows_its_duration_within_bounds() {
        assert_eq!(block_timeout(48_000.0, 480), Duration::from_millis(10));
        assert_eq!(block_timeout(48_000.0, 16), Duration::from_millis(2), "floor");
        assert_eq!(block_timeout(44_100.0, 1 << 16), Duration::from_millis(50), "ceiling");
        assert_eq!(block_timeout(0.0, 512), Duration::from_millis(2));
    }

    /// A zeroed, 8-aligned region like a fresh mapping.
    fn region(capacity: usize) -> Vec<u64> {
        vec![0u64; region_len(capacity).div_ceil(8)]
    }

    #[test]
    fn a_block_goes_there_and_back() {
        let mut mem = region(8);
        let host = unsafe { Block::init(mem.as_mut_ptr() as *mut u8, 8) };
        let child = unsafe { Block::attach(mem.as_mut_ptr() as *mut u8, region_len(8)) }.expect("stamped region");

        host.submit(1, &[1.0, 2.0, 3.0], &[4.0, 5.0, 6.0], 960);
        let (mut l, mut r) = ([0.0f32; 8], [0.0f32; 8]);
        assert!(host.collect(1, &mut l, &mut r).is_none(), "not answered yet");

        let (seq, n, pos) = child.request(&mut l, &mut r);
        assert_eq!((seq, n, pos), (1, 3, 960));
        assert_eq!((&l[..3], &r[..3]), (&[1.0, 2.0, 3.0][..], &[4.0, 5.0, 6.0][..]));
        child.reply(seq, Ok(true), &[10.0, 20.0, 30.0], &[40.0, 50.0, 60.0]);

        let (mut out_l, mut out_r) = ([0.0f32; 3], [0.0f32; 3]);
        assert_eq!(host.collect(1, &mut out_l, &mut out_r), Some(Ok(true)));
        assert_eq!((out_l, out_r), ([10.0, 20.0, 30.0], [40.0, 50.0, 60.0]));
    }

    #[test]
    fn a_late_reply_is_never_taken_for_the_next_request() {
        let mut mem = region(4);
        let block = unsafe { Block::init(mem.as_mut_ptr() as *mut u8, 4) };
        let (mut l, mut r) = ([0.5f32; 4], [0.5f32; 4]);

        // Request 1 times out on the host; the child answers it afterwards.
        block.submit(1, &l, &r, 0);
        assert!(!block.answered(1));
        block.reply(1, Ok(true), &[9.0; 4], &[9.0; 4]);
        // The host sees request 1 answered (so it may submit again) and
        // submits 2: the old answer is not request 2's.
        assert!(block.answered(1));
        block.submit(2, &l, &r, 4);
        assert_eq!(block.collect(2, &mut l, &mut r), None);
        assert_eq!(l, [0.5; 4], "nothing copied from the stale answer");

        block.reply(2, Ok(false), &[], &[]);
        assert_eq!(block.collect(2, &mut l, &mut r), Some(Ok(false)));
        assert_eq!(l, [0.5; 4], "a dry answer leaves the block untouched");

        block.submit(3, &l, &r, 8);
        block.reply(3, Err(0xC000_0005), &[], &[]);
        assert_eq!(block.collect(3, &mut l, &mut r), Some(Err(0xC000_0005)));
    }

    #[test]
    fn a_corrupt_header_cannot_reach_past_the_region() {
        let mut mem = region(4);
        let base = mem.as_mut_ptr() as *mut u8;
        assert!(unsafe { Block::attach(base, region_len(4)) }.is_none(), "unstamped");
        let block = unsafe { Block::init(base, 4) };
        assert!(unsafe { Block::attach(base, region_len(4) - 1) }.is_none(), "mapping smaller than claimed");
        assert!(unsafe { Block::attach(base, 8) }.is_none());

        // A frame count beyond the capacity is clamped on both sides.
        block.submit(1, &[1.0; 4], &[1.0; 4], 0);
        block.header().frames.store(u32::MAX, Ordering::Relaxed);
        let (mut l, mut r) = ([0.0f32; 16], [0.0f32; 16]);
        assert_eq!(block.request(&mut l, &mut r).1, 4);
        block.reply(1, Ok(true), &[2.0; 16], &[2.0; 16]);
        assert_eq!(block.collect(1, &mut l, &mut r), Some(Ok(true)));
        assert_eq!((&l[..4], l[4]), (&[2.0f32; 4][..], 0.0), "only `capacity` frames come back");

        block.set_latency(1726);
        block.set_editor_open(true);
        assert_eq!((block.latency(), block.editor_open()), (1726, true));
    }
}
