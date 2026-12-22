//! Child side of the sandbox: this process hosts exactly one plugin with
//! the ordinary in-process processor, on its own plugin host thread
//! (core::host_thread — message pump included, so the editor is simply a
//! top-level window of this process), and serves the host's audio blocks
//! and control requests until told to quit or the host goes away.

use std::fs::{File, OpenOptions};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{HANDLE, HWND, WAIT_TIMEOUT};
use windows_sys::Win32::System::Diagnostics::Debug::{SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, SetEvent, TerminateProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

use super::ipc::{self, Handle, Mapping};
use super::proto::{self, op, Block, Frame, LoadSpec};
use crate::core::host_thread::run_blocking as on_host;
use crate::plugins::core::transport;
use crate::plugins::processor::clap::ClapProcessor;
use crate::plugins::processor::vst2::Vst2Processor;
use crate::plugins::processor::vst3::{Vst3Access, Vst3Processor};
use crate::plugins::processor::vst3_host::PendingParams;
use crate::plugins::types::PluginFormat;

/// The plugin, as `PluginInstance` holds it in-process: the processor
/// behind a mutex the audio thread only `try_lock`s, everything else
/// through handles used on the plugin host thread.
enum Plugin {
    Vst3(Mutex<Option<Vst3Processor>>, Vst3Access),
    Vst2(Mutex<Option<Vst2Processor>>),
    Clap(Mutex<Option<ClapProcessor>>, PendingParams),
}

struct Hosted {
    plugin: Plugin,
    block: Block,
    gui_open: Arc<AtomicBool>,
    gui_hwnd: Arc<AtomicIsize>,
    /// CLAP: run `reset()` on the audio thread before the next block.
    stale_reset: AtomicBool,
}

static HOSTED: OnceLock<Arc<Hosted>> = OnceLock::new();

/// The plugin reported an edit made in its own editor; `watch` tells the host.
static EDITED: AtomicBool = AtomicBool::new(false);

/// This process's log: a file next to the host's, opened on the first
/// record so a child with nothing to report leaves no file.
struct FileLog {
    path: PathBuf,
    file: Mutex<Option<File>>,
    level: log::LevelFilter,
}

impl log::Log for FileLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut file = self.file.lock();
        if file.is_none() {
            *file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
        }
        if let Some(file) = file.as_mut() {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
            let _ = writeln!(file, "[{now}][{}][{}][sandbox pid {}] {}", record.level(), record.target(), std::process::id(), record.args());
        }
    }

    fn flush(&self) {}
}

/// Warnings and errors unless `RELIGHT_SANDBOX_LOG` names another level.
fn init_log(path: &str) {
    let level = std::env::var("RELIGHT_SANDBOX_LOG").ok().and_then(|l| l.parse().ok()).unwrap_or(log::LevelFilter::Warn);
    let logger = Box::leak(Box::new(FileLog { path: PathBuf::from(path), file: Mutex::new(None), level }));
    if log::set_logger(logger).is_ok() {
        log::set_max_level(level);
    }
}

/// Ends this process at once, skipping plugin and DLL teardown — for when
/// the host is gone or the plugin's state is no longer trustworthy.
fn exit_now(code: u32) -> ! {
    unsafe { TerminateProcess(GetCurrentProcess(), code) };
    std::process::abort()
}

/// Child-process main: never returns.
pub fn run(base: &str, parent_pid: u32) -> ! {
    unsafe {
        // A crashing plugin must end this process, not park it behind an
        // error-reporting dialog.
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
        windows_sys::Win32::Media::timeBeginPeriod(1);
    }
    if let Err(e) = serve(base, parent_pid) {
        eprintln!("sandbox child: {e:#}");
        exit_now(2);
    }
    std::process::exit(0)
}

/// Returns `Ok` after a clean quit; `Err` only for a failed start-up.
fn serve(base: &str, parent_pid: u32) -> Result<()> {
    if !proto::valid_base(base) {
        bail!("bad object name");
    }
    let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid) };
    if parent.is_null() {
        bail!("host process {parent_pid} not found");
    }
    let map = Mapping::open(&ipc::shm_name(base)).context("shared memory")?;
    let block = unsafe { Block::attach(map.ptr, map.len) }.ok_or_else(|| anyhow!("shared memory has an unknown layout"))?;
    std::mem::forget(map); // mapped for the life of the process
    let request = ipc::open_event(&ipc::request_event_name(base)).context("request event")?;
    let done = ipc::open_event(&ipc::done_event_name(base)).context("done event")?;
    let mut rx = File::open(ipc::request_pipe_name(base)).context("request pipe")?;
    let tx = Arc::new(Mutex::new(OpenOptions::new().write(true).open(ipc::reply_pipe_name(base)).context("reply pipe")?));

    // No autosave worker in this process: a plugin's "my state changed"
    // callback (they all end in this request) is passed on to the host.
    crate::core::autosave::forward_requests_to(|| EDITED.store(true, Ordering::Release));
    let (parent, events) = (parent as usize, tx.clone());
    std::thread::Builder::new().name("sandbox-watch".into()).spawn(move || watch(parent as HANDLE, block, &events))?;
    unsafe { SetEvent(done.0) }; // hello: both pipes are open

    let mut audio = Some((request, done));
    loop {
        // The host closing its end (or sending garbage) ends the child.
        let Ok(frame) = proto::read_frame(&mut rx) else { exit_now(0) };
        if frame.op == op::QUIT {
            quit();
            return Ok(());
        }
        let reply = catch_unwind(AssertUnwindSafe(|| handle(&frame, block, &mut audio)));
        let (kind, payload) = match reply {
            Ok(Ok(payload)) => (proto::REPLY_OK, payload),
            Ok(Err(e)) => {
                log::warn!("request {} failed: {e:#}", frame.op);
                (proto::REPLY_ERR, format!("{e:#}").into_bytes())
            }
            Err(_) => {
                log::error!("request {} panicked", frame.op);
                (proto::REPLY_ERR, b"the plugin host panicked".to_vec())
            }
        };
        if proto::write_frame(&mut *tx.lock(), frame.id, kind, &payload).is_err() {
            exit_now(0);
        }
    }
}

/// Dies with the host (whatever the other threads are stuck in), and
/// meanwhile mirrors what the host reads lock-free from the shared block.
fn watch(parent: HANDLE, block: Block, events: &Mutex<File>) -> ! {
    loop {
        if unsafe { WaitForSingleObject(parent, 100) } != WAIT_TIMEOUT {
            exit_now(0);
        }
        // At most one notice per tick, however many edits there were.
        if EDITED.swap(false, Ordering::AcqRel) && proto::write_frame(&mut *events.lock(), 0, proto::EVENT_EDITED, &[]).is_err() {
            exit_now(0);
        }
        let Some(hosted) = HOSTED.get() else { continue };
        block.set_editor_open(hosted.gui_open.load(Ordering::Acquire));
        if let Plugin::Vst3(_, access) = &hosted.plugin {
            // restartComponent(kLatencyChanged): re-read on the host thread.
            if access.take_latency_changed() {
                let access = access.clone();
                crate::core::host_thread::post(move || block.set_latency(access.latency_samples()));
            }
        }
    }
}

fn hosted() -> Result<&'static Arc<Hosted>> {
    HOSTED.get().ok_or_else(|| anyhow!("no plugin loaded"))
}

fn handle(frame: &Frame, block: Block, audio: &mut Option<(Handle, Handle)>) -> Result<Vec<u8>> {
    match frame.op {
        op::LOAD => {
            let spec: LoadSpec = serde_json::from_slice(&frame.payload).context("malformed load request")?;
            if let Some(path) = &spec.log_file {
                init_log(path);
            }
            if HOSTED.get().is_some() {
                bail!("a plugin is already loaded");
            }
            let plugin = load(&spec).inspect_err(|e| log::error!("could not load '{}': {e:#}", spec.path))?;
            let events = audio.take().ok_or_else(|| anyhow!("a plugin is already loaded"))?;
            let hosted = Arc::new(Hosted {
                plugin,
                block,
                gui_open: Arc::new(AtomicBool::new(false)),
                gui_hwnd: Arc::new(AtomicIsize::new(0)),
                stale_reset: AtomicBool::new(false),
            });
            hosted.refresh_latency();
            let _ = HOSTED.set(hosted.clone());
            let capacity = block.capacity();
            std::thread::Builder::new()
                .name("sandbox-audio".into())
                .spawn(move || audio_loop(&hosted, events.0, events.1, capacity))?;
            Ok(Vec::new())
        }
        op::GET_STATE => Ok(hosted()?.get_state()),
        op::SET_STATE => {
            let hosted = hosted()?;
            hosted.set_state(frame.payload.clone());
            hosted.refresh_latency();
            Ok(Vec::new())
        }
        op::PARAMETERS => Ok(proto::encode_parameters(&hosted()?.parameters())),
        op::SET_PARAMETER => {
            let (id, value) = proto::decode_param(&frame.payload).ok_or_else(|| anyhow!("malformed parameter request"))?;
            hosted()?.set_parameter(id, value);
            Ok(Vec::new())
        }
        op::SET_PARAMETER_TEXT => {
            let (id, value) = proto::decode_param(&frame.payload).ok_or_else(|| anyhow!("malformed parameter request"))?;
            let hosted = hosted()?;
            hosted.set_parameter(id, value);
            Ok(hosted.param_text(id, value).into_bytes())
        }
        op::CLASS_ID => Ok(match &hosted()?.plugin {
            Plugin::Vst3(_, access) => access.class_id().to_vec(),
            _ => Vec::new(),
        }),
        #[cfg(test)]
        op::TEST_EDIT => {
            crate::core::autosave::request_plugin_chain_autosave();
            Ok(Vec::new())
        }
        op::OPEN_EDITOR => {
            let hosted = hosted()?;
            hosted.open_editor(&String::from_utf8_lossy(&frame.payload))?;
            block.set_editor_open(true);
            Ok(Vec::new())
        }
        op::CLOSE_EDITOR => {
            let closed = hosted()?.close_editor(Duration::from_secs(3));
            block.set_editor_open(!closed);
            if closed { Ok(Vec::new()) } else { Err(anyhow!("the editor did not close")) }
        }
        op::RESET => {
            hosted()?.reset_processing();
            Ok(Vec::new())
        }
        other => Err(anyhow!("unknown request {other}")),
    }
}

/// Every plugin is created on the plugin host thread, as in-process.
fn load(spec: &LoadSpec) -> Result<Plugin> {
    let spec = spec.clone();
    on_host(move || {
        let LoadSpec { format, path, sub_index, sample_rate, block_size, log_file: _ } = spec;
        Ok(match format {
            PluginFormat::VST3 => {
                let proc = Vst3Processor::load_class(&path, sub_index, sample_rate, block_size)?;
                let access = proc.access();
                Plugin::Vst3(Mutex::new(Some(proc)), access)
            }
            PluginFormat::VST => Plugin::Vst2(Mutex::new(Some(Vst2Processor::load(&path, sample_rate, block_size)?))),
            PluginFormat::CLAP => {
                let proc = ClapProcessor::load_index(&path, sub_index, sample_rate, block_size)?;
                let pending = proc.pending_params();
                Plugin::Clap(Mutex::new(Some(proc)), pending)
            }
            PluginFormat::Builtin => bail!("built-in add-ons are not sandboxed"),
        })
    })
}

/// The real-time side: one block per `request` signal, answered with
/// `done`. MMCSS "Pro Audio", like the engine's own audio threads.
fn audio_loop(hosted: &Hosted, request: Handle, done: Handle, capacity: usize) -> ! {
    crate::audio::mmcss::boost_current_thread_to_pro_audio();
    let block = hosted.block;
    let (mut left, mut right) = (vec![0.0f32; capacity], vec![0.0f32; capacity]);
    let mut last_seq = 0;
    loop {
        unsafe { WaitForSingleObject(request.0, INFINITE) };
        let (seq, frames, position) = block.request(&mut left, &mut right);
        if seq == last_seq {
            continue;
        }
        last_seq = seq;
        // Plugins read the transport position from this process's clock:
        // bring it to the host's.
        let behind = position - transport::position();
        if behind > 0 {
            transport::advance(behind as usize);
        }
        let (l, r) = (&mut left[..frames], &mut right[..frames]);
        let outcome = catch_unwind(AssertUnwindSafe(|| hosted.process(l, r))).unwrap_or(Ok(false));
        block.reply(seq, outcome, l, r);
        unsafe { SetEvent(done.0) };
        if let Err(code) = outcome {
            // A native fault inside the plugin: nothing may call it again.
            exit_now(code);
        }
    }
}

impl Hosted {
    fn process(&self, left: &mut [f32], right: &mut [f32]) -> Result<bool, u32> {
        // A contended lock (state restore, reset) leaves this block dry.
        match &self.plugin {
            Plugin::Vst3(proc, _) => match proc.try_lock().as_deref_mut() {
                Some(Some(p)) => p.process_stereo(left, right),
                _ => Ok(false),
            },
            Plugin::Vst2(proc) => match proc.try_lock().as_deref_mut() {
                Some(Some(p)) => {
                    let outcome = p.process_stereo(left, right);
                    self.block.set_latency(p.latency_samples()); // a plain field read
                    outcome
                }
                _ => Ok(false),
            },
            Plugin::Clap(proc, _) => match proc.try_lock().as_deref_mut() {
                Some(Some(p)) => {
                    if self.stale_reset.swap(false, Ordering::AcqRel) {
                        p.reset()?;
                    }
                    p.process_stereo(left, right)
                }
                _ => Ok(false),
            },
        }
    }

    fn get_state(self: &Arc<Self>) -> Vec<u8> {
        let this = self.clone();
        on_host(move || match &this.plugin {
            Plugin::Vst3(_, access) => access.get_state(),
            Plugin::Vst2(proc) => proc.lock().as_mut().map(|p| p.get_state()).unwrap_or_default(),
            Plugin::Clap(proc, _) => match proc.lock().as_ref().and_then(|p| p.state_handles()) {
                Some((plugin, ext)) => unsafe { ClapProcessor::save_state(plugin, ext) },
                None => Vec::new(),
            },
        })
    }

    fn set_state(self: &Arc<Self>, data: Vec<u8>) {
        let this = self.clone();
        on_host(move || match &this.plugin {
            // Under the processor mutex, as in-process: process() does not
            // run alongside setState.
            Plugin::Vst3(proc, _) => {
                if let Some(p) = proc.lock().as_ref() {
                    p.set_state(&data);
                }
            }
            Plugin::Vst2(proc) => {
                if let Some(p) = proc.lock().as_mut() {
                    p.set_state(&data);
                }
            }
            Plugin::Clap(proc, _) => {
                let handles = proc.lock().as_ref().and_then(|p| p.state_handles());
                if let Some((plugin, ext)) = handles {
                    unsafe { ClapProcessor::load_state(plugin, ext, &data) };
                }
            }
        })
    }

    /// Publishes the plugin's reported latency in the shared block.
    fn refresh_latency(self: &Arc<Self>) {
        let this = self.clone();
        let latency = on_host(move || match &this.plugin {
            Plugin::Vst3(_, access) => access.latency_samples(),
            Plugin::Vst2(proc) => proc.lock().as_ref().map_or(0, |p| p.latency_samples()),
            Plugin::Clap(proc, _) => match proc.lock().as_ref().and_then(|p| p.latency_handles()) {
                Some((plugin, ext)) => unsafe { ClapProcessor::read_latency(plugin, ext) },
                None => 0,
            },
        });
        self.block.set_latency(latency);
    }

    fn parameters(self: &Arc<Self>) -> Vec<crate::plugins::types::ParameterView> {
        let this = self.clone();
        on_host(move || match &this.plugin {
            Plugin::Vst3(_, access) => access.parameters(),
            Plugin::Vst2(proc) => {
                let handle = proc.lock().as_ref().map(|p| p.handle());
                handle.map(|h| h.parameters()).unwrap_or_default()
            }
            Plugin::Clap(proc, _) => match proc.lock().as_ref().and_then(|p| p.params_handles()) {
                Some((plugin, ext)) => unsafe { ClapProcessor::read_parameters(plugin, ext) },
                None => Vec::new(),
            },
        })
    }

    /// `value` in the parameter's listed range: normalized for VST3 / VST2.
    fn set_parameter(self: &Arc<Self>, id: u32, value: f64) {
        let this = self.clone();
        on_host(move || match &this.plugin {
            Plugin::Vst3(_, access) => access.set_param_normalized(id, value.clamp(0.0, 1.0)),
            Plugin::Vst2(proc) => {
                let handle = proc.lock().as_ref().map(|p| p.handle());
                if let Some(h) = handle {
                    h.set_parameter(id as i32, value.clamp(0.0, 1.0) as f32);
                }
            }
            // An input event with the next process() call.
            Plugin::Clap(_, pending) => pending.push(id, value),
        })
    }

    /// The plugin's own text for `value` of parameter `id`, as the
    /// in-process path asks for it after a set.
    fn param_text(self: &Arc<Self>, id: u32, value: f64) -> String {
        let this = self.clone();
        on_host(move || match &this.plugin {
            Plugin::Vst3(_, access) => access.param_text(id, value.clamp(0.0, 1.0)),
            Plugin::Vst2(proc) => {
                let handle = proc.lock().as_ref().map(|p| p.handle());
                handle.map(|h| h.param_text(id as i32)).unwrap_or_default()
            }
            Plugin::Clap(proc, _) => match proc.lock().as_ref().and_then(|p| p.params_handles()) {
                Some((plugin, ext)) => unsafe { ClapProcessor::param_text(plugin, ext, id, value) },
                None => String::new(),
            },
        })
    }

    fn reset_processing(self: &Arc<Self>) {
        let this = self.clone();
        on_host(move || match &this.plugin {
            Plugin::Vst3(proc, _) => {
                if let Some(p) = proc.lock().as_ref() {
                    p.reset_processing();
                }
            }
            Plugin::Vst2(proc) => {
                if let Some(p) = proc.lock().as_mut() {
                    p.reset_processing();
                }
            }
            // clap_plugin.reset() is an audio-thread call.
            Plugin::Clap(..) => this.stale_reset.store(true, Ordering::Release),
        })
    }

    /// Same calls as `PluginInstance::open_gui`; the window is a top-level
    /// window of this process, driven by the host thread's message pump.
    fn open_editor(&self, title: &str) -> Result<()> {
        if self.gui_open.swap(true, Ordering::AcqRel) {
            bail!("the editor is already open");
        }
        let (flag, hwnd) = (self.gui_open.clone(), self.gui_hwnd.clone());
        let opened = match &self.plugin {
            Plugin::Vst3(_, access) => match access.editor() {
                (Some(controller), reported) => {
                    crate::plugins::gui::vst3::win::open_gui_window(&controller, reported, title, flag, hwnd)
                }
                (None, _) => Err(anyhow!("'{title}' has no IEditController (GUI not supported)")),
            },
            Plugin::Vst2(proc) => match proc.lock().as_ref().map(|p| p.editor_handle()) {
                Some(plugin) => crate::plugins::gui::vst2::open_vst2_gui(plugin, title, flag, hwnd),
                None => Err(anyhow!("no plugin loaded")),
            },
            Plugin::Clap(proc, _) => match proc.lock().as_ref().and_then(|p| p.gui_handles()) {
                Some((plugin, gui)) => crate::plugins::gui::clap::open_clap_gui(plugin, gui, title, flag, hwnd),
                None => Err(anyhow!("'{title}' has no CLAP GUI extension")),
            },
        };
        if opened.is_err() {
            self.gui_open.store(false, Ordering::Release);
        }
        opened
    }

    /// Posts WM_CLOSE to the editor and waits for it to go; `true` once
    /// no editor is open.
    fn close_editor(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut close_sent = false;
        while self.gui_open.load(Ordering::Acquire) && Instant::now() < deadline {
            let hwnd = self.gui_hwnd.load(Ordering::Acquire);
            if !close_sent && hwnd != 0 {
                unsafe { PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0) };
                close_sent = true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        !self.gui_open.load(Ordering::Acquire)
    }
}

/// Clean exit: editor closed, plugin torn down on its own thread. If the
/// editor will not close the plugin is left as it is — the process exit
/// that follows takes it down either way.
fn quit() {
    let Some(hosted) = HOSTED.get() else { return };
    if !hosted.close_editor(Duration::from_secs(3)) {
        exit_now(0);
    }
    let hosted = hosted.clone();
    // The blocking lock waits out a block in flight; later blocks see `None`.
    on_host(move || match &hosted.plugin {
        Plugin::Vst3(proc, _) => drop(proc.lock().take()),
        Plugin::Vst2(proc) => drop(proc.lock().take()),
        Plugin::Clap(proc, _) => drop(proc.lock().take()),
    });
}
