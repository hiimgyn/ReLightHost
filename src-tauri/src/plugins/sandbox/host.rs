//! Host side of the sandbox: launches the child, drives the shared audio
//! block from the audio thread and the control pipe from everywhere else.

use std::fs::File;
use std::ops::Deref;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use super::ipc::{self, Handle, Mapping};
use super::proto::{self, op, Block, Frame, LoadSpec};
use crate::plugins::types::{ParameterView, PluginFormat};

/// `Err` code of [`SandboxedProcessor::process_stereo`] when the child is
/// gone without an exit code of its own to report (a crashed child's exit
/// code is its exception code, e.g. 0xC0000005, and is passed on as is).
pub const CHILD_GONE: u32 = 0xE0FF_0001;

/// The child has started and opened its pipes.
const HELLO_TIMEOUT_MS: u32 = 30_000;
/// Loader-style plugins take up to half a minute just to hand out their
/// factory (see the scanner's probe timeout).
const LOAD_TIMEOUT: Duration = Duration::from_secs(120);
const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// A plugin may show a licence dialog inside its editor's `attached()`.
const EDITOR_TIMEOUT: Duration = Duration::from_secs(60);
/// Clean exit (editor close ≤ 3 s + plugin teardown) before the kill.
const QUIT_TIMEOUT_MS: u32 = 5_000;

struct Ctl {
    tx: File,
    rx: Receiver<Frame>,
    next_id: u32,
    /// A request that timed out and whose reply has not arrived: the child
    /// is still busy with it and is not reading the pipe.
    abandoned: Option<u32>,
}

struct Shared {
    block: Block,
    _map: Mapping,
    request: Handle,
    done: Handle,
    /// The child's process handle (owned by `child`, which lives as long).
    process: usize,
    pid: u32,
    child: Mutex<Child>,
    ctl: Mutex<Ctl>,
    closed: AtomicBool,
    /// Edits the plugin reported from its own editor ([`proto::EVENT_EDITED`]).
    edits: Arc<AtomicU32>,
}

impl Shared {
    fn process(&self) -> HANDLE {
        self.process as HANDLE
    }

    fn exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.process(), 0) != WAIT_TIMEOUT }
    }

    fn exit_code(&self) -> Option<u32> {
        let mut code = 0;
        (self.exited() && unsafe { GetExitCodeProcess(self.process(), &mut code) } != 0).then_some(code)
    }

    /// One request/reply on the control pipe. Never blocks past `timeout`
    /// (plus a pipe write the idle child takes at once): a reply that does
    /// not come is an error, and until it does come later calls fail
    /// straight away instead of queueing behind a busy plugin.
    fn call(&self, op: u8, payload: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        if self.closed.load(Ordering::Acquire) {
            bail!("the sandboxed plugin was shut down");
        }
        let mut ctl = self.ctl.lock();
        if let Some(old) = ctl.abandoned {
            loop {
                match ctl.rx.try_recv() {
                    Ok(frame) if frame.id == old => break,
                    Ok(_) => {}
                    Err(TryRecvError::Empty) => bail!("the sandboxed plugin is still busy with an earlier request"),
                    Err(TryRecvError::Disconnected) => bail!("the sandboxed plugin process is gone"),
                }
            }
            ctl.abandoned = None;
        }
        let id = ctl.next_id;
        ctl.next_id = ctl.next_id.wrapping_add(1);
        proto::write_frame(&mut ctl.tx, id, op, payload).map_err(|e| anyhow!("the sandboxed plugin process is gone ({e})"))?;
        let deadline = Instant::now() + timeout;
        loop {
            match ctl.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(frame) if frame.id != id => {} // answer to a request given up on
                Ok(frame) => {
                    return match frame.op {
                        proto::REPLY_OK => Ok(frame.payload),
                        proto::REPLY_ERR => Err(anyhow!("{}", String::from_utf8_lossy(&frame.payload))),
                        other => Err(anyhow!("malformed reply from the sandboxed plugin (kind {other})")),
                    };
                }
                Err(RecvTimeoutError::Timeout) => {
                    ctl.abandoned = Some(id);
                    bail!("the sandboxed plugin did not answer within {timeout:?}");
                }
                Err(RecvTimeoutError::Disconnected) => bail!("the sandboxed plugin process is gone"),
            }
        }
    }

    /// Asks the child to exit, then makes sure it has. Idempotent.
    fn shutdown(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if !self.exited() {
            {
                let mut ctl = self.ctl.lock();
                if ctl.abandoned.is_none() {
                    let id = ctl.next_id;
                    let _ = proto::write_frame(&mut ctl.tx, id, op::QUIT, &[]);
                }
            }
            unsafe { WaitForSingleObject(self.process(), QUIT_TIMEOUT_MS) };
        }
        let mut child = self.child.lock();
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Everything but `process_stereo`, callable from any thread and without
/// the processor (so no control call ever makes the audio thread skip a
/// block). Cloning is cheap. Calls block the caller for at most their
/// timeout and fail — without panicking — when the child is gone or busy.
#[derive(Clone)]
pub struct SandboxControl(Arc<Shared>);

impl SandboxControl {
    /// The plugin's state blob (same bytes the in-process processor would
    /// return). Empty when it could not be read: never store that over a
    /// good state.
    pub fn get_state(&self) -> Vec<u8> {
        self.0.call(op::GET_STATE, &[], CALL_TIMEOUT).unwrap_or_else(|e| {
            log::warn!("sandbox: get_state failed: {e}");
            Vec::new()
        })
    }

    pub fn set_state(&self, data: &[u8]) {
        if let Err(e) = self.0.call(op::SET_STATE, data, CALL_TIMEOUT) {
            log::warn!("sandbox: set_state failed: {e}");
        }
    }

    /// Latency the plugin reports, in samples (the transport itself adds
    /// none). Lock-free: the child publishes it in the shared block at
    /// load, after a state restore and when the plugin announces a change.
    pub fn latency_samples(&self) -> u32 {
        self.0.block.latency()
    }

    /// The plugin's parameters with their current values, display text,
    /// unit and steps — what the in-process processor lists.
    pub fn parameters(&self) -> Result<Vec<ParameterView>> {
        let json = self.0.call(op::PARAMETERS, &[], CALL_TIMEOUT)?;
        Ok(proto::decode_parameters(&json)?)
    }

    /// `value` in the parameter's own range as listed by [`Self::parameters`]
    /// (0..=1 for VST3 and VST2, the plain value for CLAP).
    pub fn set_parameter(&self, id: u32, value: f64) {
        if let Err(e) = self.0.call(op::SET_PARAMETER, &proto::encode_param(id, value), CALL_TIMEOUT) {
            log::warn!("sandbox: set_parameter failed: {e}");
        }
    }

    /// [`Self::set_parameter`], returning the plugin's own text for the
    /// value it now has (empty if it gives none, or on failure).
    pub fn set_parameter_text(&self, id: u32, value: f64) -> String {
        match self.0.call(op::SET_PARAMETER_TEXT, &proto::encode_param(id, value), CALL_TIMEOUT) {
            Ok(text) => String::from_utf8_lossy(&text).into_owned(),
            Err(e) => {
                log::warn!("sandbox: set_parameter failed: {e}");
                String::new()
            }
        }
    }

    /// The VST3 class id of the loaded plugin (`None` for other formats or
    /// on failure).
    pub fn class_id(&self) -> Option<[u8; 16]> {
        self.0.call(op::CLASS_ID, &[], CALL_TIMEOUT).ok()?.as_slice().try_into().ok()
    }

    /// The child's exit code once it has exited — for a crash, the
    /// exception code (0xC0000005…). `None` while it runs.
    pub fn exit_code(&self) -> Option<u32> {
        self.0.exit_code()
    }

    /// Makes the child request an autosave, as a plugin's "state changed"
    /// callback does.
    #[cfg(test)]
    pub(super) fn test_edit(&self) {
        self.0.call(op::TEST_EDIT, &[], CALL_TIMEOUT).expect("test edit");
    }

    /// How many times the plugin has reported an edit made in its own
    /// editor (each one also requests the host's autosave).
    pub fn edit_count(&self) -> u32 {
        self.0.edits.load(Ordering::Relaxed)
    }

    /// Opens the plugin's editor as a top-level window of the child
    /// process, titled `title`.
    pub fn open_editor(&self, title: &str) -> Result<()> {
        // Lets the child's window come to the front on our behalf.
        unsafe { AllowSetForegroundWindow(self.0.pid) };
        self.0.call(op::OPEN_EDITOR, title.as_bytes(), EDITOR_TIMEOUT).map(drop)
    }

    /// Closes the editor; `true` once no editor is open.
    pub fn close_editor(&self) -> bool {
        self.0.call(op::CLOSE_EDITOR, &[], CALL_TIMEOUT).is_ok() || !self.is_alive()
    }

    /// Whether the editor window is open (the user may close it at any
    /// time; this follows within ~100 ms). Lock-free.
    pub fn editor_open(&self) -> bool {
        self.is_alive() && self.0.block.editor_open()
    }

    /// Makes the plugin drop its delay lines / tails after it sat bypassed.
    pub fn reset_processing(&self) {
        if let Err(e) = self.0.call(op::RESET, &[], CALL_TIMEOUT) {
            log::warn!("sandbox: reset_processing failed: {e}");
        }
    }

    /// Whether the child process is still running.
    pub fn is_alive(&self) -> bool {
        !self.0.exited()
    }

    pub fn child_pid(&self) -> u32 {
        self.0.pid
    }
}

/// A plugin hosted in a child process. Same shape as the in-process
/// processors; the control calls are reached through `Deref` (or a
/// [`SandboxControl`] clone from [`Self::control`]). Dropping it ends the
/// child: asked to quit first, killed if it has not after 5 s.
pub struct SandboxedProcessor {
    control: SandboxControl,
    /// Number of the last request submitted.
    seq: u32,
    /// That request has not been answered (it timed out).
    outstanding: bool,
    timeout: Duration,
    /// Non-zero once the child is gone: the `Err` code, for good.
    dead: u32,
}

impl Deref for SandboxedProcessor {
    type Target = SandboxControl;
    fn deref(&self) -> &SandboxControl {
        &self.control
    }
}

impl SandboxedProcessor {
    /// Starts a child process and loads the plugin in it. Returns once the
    /// plugin is loaded; a plugin that fails or crashes while loading is an
    /// `Err` and leaves no process behind.
    pub fn load(format: PluginFormat, path: &str, sub_index: u32, sample_rate: f64, block_size: usize) -> Result<Self> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let pid = std::process::id();
        let base = format!("relight-sbx-{pid}-{}-{}", COUNTER.fetch_add(1, Ordering::Relaxed), ipc::random_suffix()?);

        let capacity = block_size.clamp(4096, proto::MAX_CAPACITY);
        let map = Mapping::create(&ipc::shm_name(&base), proto::region_len(capacity)).context("sandbox: shared memory")?;
        let block = unsafe { Block::init(map.ptr, capacity) };
        let request = ipc::create_event(&ipc::request_event_name(&base)).context("sandbox: request event")?;
        let done = ipc::create_event(&ipc::done_event_name(&base)).context("sandbox: done event")?;
        let tx = ipc::create_pipe(&ipc::request_pipe_name(&base), false).context("sandbox: request pipe")?;
        let mut replies = ipc::create_pipe(&ipc::reply_pipe_name(&base), true).context("sandbox: reply pipe")?;

        let mut child = child_command(&base, pid)?.spawn().context("sandbox: could not start the plugin process")?;
        let process = child.as_raw_handle() as HANDLE;

        // The child signals `done` once it has opened both pipes.
        let handles = [done.0, process];
        if unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, HELLO_TIMEOUT_MS) } != WAIT_OBJECT_0 {
            let _ = child.kill();
            let status = child.wait().map(|s| s.to_string()).unwrap_or_default();
            bail!("sandbox: the plugin process did not start ({status})");
        }

        // Replies are read on a thread so a call can time out; it ends when
        // the child's end of the pipe closes, i.e. when the child exits.
        let (reply_tx, rx) = mpsc::channel();
        let edits = Arc::new(AtomicU32::new(0));
        let edits_seen = edits.clone();
        std::thread::Builder::new().name("sandbox-replies".into()).spawn(move || {
            while let Ok(frame) = proto::read_frame(&mut replies) {
                if frame.op == proto::EVENT_EDITED {
                    // The plugin's state changed behind our back: save it
                    // (debounced), as the in-process callbacks do.
                    edits_seen.fetch_add(1, Ordering::Relaxed);
                    crate::core::autosave::request_plugin_chain_autosave();
                } else if reply_tx.send(frame).is_err() {
                    break;
                }
            }
        })?;

        let shared = Arc::new(Shared {
            block,
            _map: map,
            request,
            done,
            process: process as usize,
            pid: child.id(),
            child: Mutex::new(child),
            ctl: Mutex::new(Ctl { tx, rx, next_id: 1, abandoned: None }),
            closed: AtomicBool::new(false),
            edits,
        });
        // From here on an early return drops `this`, which ends the child.
        let this = Self {
            control: SandboxControl(shared),
            seq: 0,
            outstanding: false,
            timeout: proto::block_timeout(sample_rate, block_size),
            dead: 0,
        };

        let log_file = super::LOG_DIR.get().map(|dir| {
            let stem = Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let stem: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
            dir.join(format!("sandbox-{stem}-{}.log", this.child_pid())).to_string_lossy().into_owned()
        });
        let spec = LoadSpec { format, path: path.to_string(), sub_index, sample_rate, block_size, log_file };
        if let Err(e) = this.control.0.call(op::LOAD, &serde_json::to_vec(&spec)?, LOAD_TIMEOUT) {
            // Give a crashing child a moment to finish dying, for its exit code.
            unsafe { WaitForSingleObject(process, 500) };
            return Err(match this.control.0.child.lock().try_wait() {
                Ok(Some(status)) => anyhow!("the plugin crashed its sandbox process while loading ({status})"),
                _ => e,
            });
        }
        Ok(this)
    }

    /// For the calls made alongside `process_stereo`.
    pub fn control(&self) -> SandboxControl {
        self.control.clone()
    }

    /// One stereo block, in place: a synchronous round trip to the child
    /// (no added latency; two context switches). Audio thread: never
    /// blocks past the block timeout, never allocates or logs.
    ///
    /// `Ok(true)`: processed. `Ok(false)`: not processed — the child did
    /// not answer in time, is still busy with an earlier block, or the
    /// plugin itself left the block dry (warm-up); the caller keeps its dry
    /// copy (a block larger than the shared region may be partly written).
    /// `Err(code)`: the child process is gone — its exit code, which for a
    /// crash is the exception code — or the plugin faulted in it. Every
    /// later call returns the same `Err` at once.
    pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) -> Result<bool, u32> {
        if self.dead != 0 {
            return Err(self.dead);
        }
        let total = left.len().min(right.len());
        let capacity = self.control.0.block.capacity();
        let mut start = 0;
        while start < total {
            let end = (start + capacity).min(total);
            if !self.round_trip(&mut left[start..end], &mut right[start..end])? {
                return Ok(false);
            }
            start = end;
        }
        Ok(true)
    }

    fn round_trip(&mut self, left: &mut [f32], right: &mut [f32]) -> Result<bool, u32> {
        let (block, request, done, process) = {
            let shared = &self.control.0;
            (shared.block, shared.request.0, shared.done.0, shared.process())
        };
        if self.outstanding {
            // The child still owns the shared block until it answers.
            if !block.answered(self.seq) {
                let exited = unsafe { WaitForSingleObject(process, 0) } != WAIT_TIMEOUT;
                return if exited { Err(self.die(0)) } else { Ok(false) };
            }
            self.outstanding = false; // late answer: discarded
        }
        self.seq = self.seq.wrapping_add(1).max(1);
        unsafe { ResetEvent(done) };
        block.submit(self.seq, left, right, crate::plugins::core::transport::position());
        self.outstanding = true;
        unsafe { SetEvent(request) };

        let handles = [done, process];
        let deadline = Instant::now() + self.timeout;
        loop {
            let wait_ms = deadline.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000) as u32;
            match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, wait_ms) } {
                WAIT_OBJECT_0 => {
                    // `None`: a wake-up left over from a late answer.
                    if let Some(outcome) = block.collect(self.seq, left, right) {
                        self.outstanding = false;
                        return outcome.map_err(|code| self.die(code));
                    }
                }
                WAIT_TIMEOUT => return Ok(false),
                _ => return Err(self.die(0)), // the process handle, or a failed wait
            }
        }
    }

    /// Marks the child dead and returns the code to report from now on:
    /// `fault` if the child reported one, else its exit code.
    fn die(&mut self, fault: u32) -> u32 {
        let mut code = fault;
        if code == 0 {
            unsafe { GetExitCodeProcess(self.control.0.process(), &mut code) };
        }
        const STILL_ACTIVE: u32 = 259;
        self.dead = if code == 0 || code == STILL_ACTIVE { CHILD_GONE } else { code };
        self.dead
    }
}

impl Drop for SandboxedProcessor {
    fn drop(&mut self) {
        self.control.0.shutdown();
    }
}

/// `<this exe> --sandbox-child <base> <our pid>`. Under `cargo test` the
/// executable is the test harness, which is asked to run the one test
/// that acts as the child (`live::child_entry`), with the same two
/// values in an environment variable.
fn child_command(base: &str, pid: u32) -> Result<Command> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new(std::env::current_exe()?);
    #[cfg(not(test))]
    cmd.arg(super::CHILD_FLAG).arg(base).arg(pid.to_string()).stderr(Stdio::null());
    #[cfg(test)]
    cmd.args(["--exact", "plugins::sandbox::live::child_entry", "--ignored", "--nocapture"])
        .env(super::CHILD_ENV, format!("{base} {pid}"));
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).creation_flags(CREATE_NO_WINDOW);
    Ok(cmd)
}
