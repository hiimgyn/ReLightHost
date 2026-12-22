//! Opt-in out-of-process plugin hosting ("Isolate").
//!
//! A [`SandboxedProcessor`] looks like the in-process processors but runs
//! the plugin in a child process (this same executable, started with
//! `--sandbox-child`), so a native crash anywhere in the plugin — its
//! editor, its own threads, load or unload — ends only that child.
//!
//! - Audio: one shared-memory region (stereo in/out + a small header) and
//!   two auto-reset events. The audio thread writes a block, signals
//!   `request` and waits for `done` for at most one block duration; a
//!   block that is not answered in time is passed dry and its late answer
//!   discarded by sequence number. The round trip is synchronous, so it
//!   adds no latency — it costs two context switches per block.
//! - Control (state, parameters, editor, reset): length-prefixed messages
//!   on a pair of one-way named pipes.
//! - The object names carry our pid, a counter and 128 random bits, and
//!   reach the child on its command line. The child watches the host
//!   process and dies with it.
//!
//! `proto` is the pure part (framing, block layout); `host` and `child`
//! are the two ends; `ipc` wraps the Win32 objects.

mod proto;

#[cfg(target_os = "windows")]
mod child;
#[cfg(target_os = "windows")]
mod host;
#[cfg(target_os = "windows")]
mod ipc;

#[cfg(target_os = "windows")]
pub use host::{SandboxControl, SandboxedProcessor, CHILD_GONE};

/// Directory the children write their logs to (see [`set_log_dir`]).
static LOG_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Where sandbox children log: one file per child,
/// `sandbox-<plugin file name>-<child pid>.log`, created only when the
/// child has something to say (warnings and errors by default;
/// `RELIGHT_SANDBOX_LOG=debug` in the environment for more). Called once
/// at app start with the app's log directory; without it children do not log.
pub fn set_log_dir(dir: std::path::PathBuf) {
    let _ = LOG_DIR.set(dir);
}

/// First argument of a sandbox child: `<exe> --sandbox-child <base> <host pid>`.
pub const CHILD_FLAG: &str = "--sandbox-child";
/// Test builds only (the test harness cannot take our arguments): the
/// same `<base> <host pid>`, for `live::child_entry`.
#[cfg(all(test, target_os = "windows"))]
const CHILD_ENV: &str = "RELIGHT_SANDBOX_CHILD";

/// `(base, host pid)` when `args` are a sandbox child's.
fn parse_child_args(args: &[String]) -> Option<(&str, u32)> {
    match args {
        [_, flag, base, pid, ..] if flag == CHILD_FLAG && proto::valid_base(base) => Some((base.as_str(), pid.parse().ok()?)),
        _ => None,
    }
}

/// Child-process entry point, called first thing in `main`: when started
/// as a sandbox child this hosts the plugin and never returns. Returns
/// `false` for a normal app start.
pub fn run_child_if_requested(args: &[String]) -> bool {
    let Some((base, host_pid)) = parse_child_args(args) else { return false };
    #[cfg(target_os = "windows")]
    child::run(base, host_pid);
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (base, host_pid);
        true
    }
}

// ── Non-Windows stubs ───────────────────────────────────────────────────────

#[cfg(not(target_os = "windows"))]
pub const CHILD_GONE: u32 = 0xE0FF_0001;

#[cfg(not(target_os = "windows"))]
#[derive(Clone)]
pub struct SandboxControl;

#[cfg(not(target_os = "windows"))]
impl SandboxControl {
    pub fn get_state(&self) -> Vec<u8> { Vec::new() }
    pub fn set_state(&self, _data: &[u8]) {}
    pub fn latency_samples(&self) -> u32 { 0 }
    pub fn parameters(&self) -> anyhow::Result<Vec<crate::plugins::types::ParameterView>> {
        Err(anyhow::anyhow!("Plugin isolation is only supported on Windows"))
    }
    pub fn set_parameter_text(&self, _id: u32, _value: f64) -> String { String::new() }
    pub fn class_id(&self) -> Option<[u8; 16]> { None }
    pub fn exit_code(&self) -> Option<u32> { None }
    pub fn edit_count(&self) -> u32 { 0 }
    pub fn set_parameter(&self, _id: u32, _value: f64) {}
    pub fn open_editor(&self, _title: &str) -> anyhow::Result<()> {
        Err(anyhow::anyhow!("Plugin isolation is only supported on Windows"))
    }
    pub fn close_editor(&self) -> bool { true }
    pub fn editor_open(&self) -> bool { false }
    pub fn reset_processing(&self) {}
    pub fn is_alive(&self) -> bool { false }
    pub fn child_pid(&self) -> u32 { 0 }
}

#[cfg(not(target_os = "windows"))]
pub struct SandboxedProcessor(SandboxControl);

#[cfg(not(target_os = "windows"))]
impl SandboxedProcessor {
    pub fn load(
        _format: crate::plugins::types::PluginFormat,
        _path: &str,
        _sub_index: u32,
        _sample_rate: f64,
        _block_size: usize,
    ) -> anyhow::Result<Self> {
        Err(anyhow::anyhow!("Plugin isolation is only supported on Windows"))
    }
    pub fn process_stereo(&mut self, _left: &mut [f32], _right: &mut [f32]) -> Result<bool, u32> { Ok(false) }
    pub fn control(&self) -> SandboxControl { self.0.clone() }
}

#[cfg(not(target_os = "windows"))]
impl std::ops::Deref for SandboxedProcessor {
    type Target = SandboxControl;
    fn deref(&self) -> &SandboxControl { &self.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_arguments_are_recognised() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_child_args(&args(&["app.exe", CHILD_FLAG, "relight-sbx-1-0-ab", "4242"])), Some(("relight-sbx-1-0-ab", 4242)));
        assert!(parse_child_args(&args(&["app.exe"])).is_none());
        assert!(parse_child_args(&args(&["app.exe", "--scan-one", "vst3", "x"])).is_none());
        assert!(parse_child_args(&args(&["app.exe", CHILD_FLAG, r"Global\evil", "1"])).is_none());
        assert!(parse_child_args(&args(&["app.exe", CHILD_FLAG, "relight-sbx-1-0-ab", "not-a-pid"])).is_none());
        assert!(!run_child_if_requested(&args(&["app.exe"])));
    }
}

/// Real child processes against installed plugins. The test binary is not
/// the app, so a child is this same test harness asked to run only
/// `child_entry` (see `host::child_command`). Run with:
/// `cargo test --lib sandbox::live -- --ignored --nocapture --test-threads=1`
/// Editors are not opened here.
#[cfg(all(test, target_os = "windows"))]
mod live {
    use super::*;
    use crate::plugins::types::PluginFormat;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };

    const SUPERMASSIVE: &str = r"C:\Program Files\Common Files\VST3\Valhalla-Supermassive.vst3";
    const CLEAR: &str = r"C:\Program Files\Common Files\VST3\Supertone\Clear.vst3";
    const RATE: f64 = 48_000.0;
    const BLOCK: usize = 512;

    #[test]
    #[ignore = "the sandbox child's entry point for the live tests; does nothing unless RELIGHT_SANDBOX_CHILD is set"]
    fn child_entry() {
        let Ok(spec) = std::env::var(CHILD_ENV) else { return };
        let (base, pid) = spec.split_once(' ').expect("<base> <host pid>");
        child::run(base, pid.parse().expect("host pid"));
    }

    /// The children of these tests log into a directory of their own.
    fn log_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("relight-sbx-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        set_log_dir(dir.clone());
        dir
    }

    fn kill(pid: u32, code: u32) {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            assert!(!h.is_null());
            assert_ne!(TerminateProcess(h, code), 0);
            CloseHandle(h);
        }
        let gone = Instant::now();
        while running(pid) {
            assert!(gone.elapsed() < Duration::from_secs(5), "the killed child is still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The app's own path: an isolated plugin in the chain, through
    /// `PluginInstanceManager`. Touches nothing of an installed app: an
    /// isolated instance writes no crash marker, and autosave / app events
    /// do nothing without a running app.
    #[test]
    #[ignore = "needs Valhalla Supermassive installed; starts child processes"]
    fn an_isolated_plugin_in_the_chain_reports_its_crash_and_restarts_with_its_state() {
        use crate::plugins::core::crash_protection::PluginStatus;
        use crate::plugins::instance::PluginInstanceManager;
        use crate::plugins::types::PluginInfo;
        if !std::path::Path::new(SUPERMASSIVE).exists() {
            eprintln!("{SUPERMASSIVE} is not installed — skipping");
            return;
        }
        log_dir();
        let info = PluginInfo {
            id: "vst3::supermassive".into(),
            name: "Supermassive".into(),
            vendor: String::new(),
            version: String::new(),
            path: SUPERMASSIVE.into(),
            format: PluginFormat::VST3,
            category: String::new(),
            sub_index: 0,
        };
        let manager = PluginInstanceManager::new();
        let loaded = manager.load_plugins_parallel_results(vec![(info, true)], RATE, BLOCK, false);
        let id = loaded.into_iter().next().unwrap().expect("loads isolated");
        let inst = manager.get_instance(&id).unwrap();
        let ctl = inst.sandbox_control().expect("hosted in a child").clone();
        let pid = ctl.child_pid();
        assert!(inst.get_info().isolated && inst.is_isolated() && running(pid));

        // Audio through the chain, in real time (the first 1.5 s are the
        // VST3 processor's dry warm-up).
        let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
        let period = Duration::from_secs_f64(BLOCK as f64 / RATE);
        let (mut seed, mut changed) = (0x1234_5678u32, false);
        let stream = |blocks: u32, seed: &mut u32, l: &mut [f32], r: &mut [f32], changed: &mut bool| {
            let start = Instant::now();
            for i in 0..blocks {
                noise(seed, l);
                noise(seed, r);
                let input = l.to_vec();
                manager.process_chain_stereo(l, r);
                assert!(l.iter().chain(r.iter()).all(|s| s.is_finite()));
                *changed |= l != &input[..];
                std::thread::sleep((start + period * (i + 1)).saturating_duration_since(Instant::now()));
            }
        };
        stream(250, &mut seed, &mut l, &mut r, &mut changed);
        assert!(changed, "the isolated plugin changed the audio");
        assert!(matches!(inst.get_crash_status(), PluginStatus::Ok));

        // Parameters as the in-process path lists them, set-with-text in
        // one round trip, class id for .vstpreset, A/B through state.
        let params = inst.refresh_parameters();
        assert!(!params.is_empty());
        let with_text = params.iter().filter(|p| !p.text.is_empty()).count();
        let p = &params[0].param;
        let target = if p.value > (p.min + p.max) / 2.0 { p.min } else { p.max };
        let text = inst.set_parameter_with_text(p.id, target);
        println!("  {} parameters ({with_text} with text); '{}' {} (\"{}\") -> {target}: \"{text}\"", params.len(), p.name, p.value, params[0].text);
        assert!(with_text > 0 && !text.is_empty(), "the plugin's value text crosses the process boundary");
        std::thread::sleep(Duration::from_millis(100));
        let moved = inst.refresh_parameters().into_iter().find(|q| q.param.id == p.id).unwrap();
        assert!((moved.param.value - target).abs() < 1e-3, "the child's plugin took the value: {}", moved.param.value);
        println!("  listed afterwards: {} (\"{}\")", moved.param.value, moved.text);
        assert!(ctl.class_id().is_some(), "class id for .vstpreset import");
        let not_a_preset = inst.import_vstpreset(b"nope").unwrap_err().to_string();
        assert!(!not_a_preset.contains("not a loaded VST3"), "{not_a_preset}");
        inst.ab_copy().expect("A/B copy");
        assert!(inst.ab_toggle().expect("A/B toggle"));
        assert!(!inst.ab_toggle().expect("A/B toggle back"));
        inst.set_output(50.0, -3.0);
        assert_eq!(inst.latency_samples(), ctl.latency_samples());

        // An edit made inside the child reaches the host's autosave request.
        let before = ctl.edit_count();
        ctl.test_edit();
        let waited = Instant::now();
        while ctl.edit_count() == before {
            assert!(waited.elapsed() < Duration::from_secs(2), "the child's edit notice never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        println!("  edit notice arrived after {:?}", waited.elapsed());

        // A VST3 processor takes a parameter change with its next block;
        // only then is it in the saved state.
        stream(5, &mut seed, &mut l, &mut r, &mut changed);
        let state = inst.get_state_binary();
        assert!(!state.is_empty());

        // The child dies mid-stream.
        kill(pid, 0xC000_0005);
        stream(3, &mut seed, &mut l, &mut r, &mut changed);
        let status = inst.get_crash_status();
        println!("  after the kill: {status:?}");
        let PluginStatus::Crashed(text) = &status else { panic!("not reported as crashed: {status:?}") };
        assert!(text.contains("isolated") && text.contains("app unaffected") && text.contains("0xC0000005"), "{text}");
        assert!(manager.get_crash_statuses().iter().any(|(i, s)| *i == id && matches!(s, PluginStatus::Crashed(_))));
        assert_eq!(inst.get_state_binary(), state, "the last good state outlives the child");
        assert!(inst.open_gui().unwrap_err().to_string().contains("Restart plugin"));
        // Dead: the chain passes its input through.
        noise(&mut seed, &mut l);
        let input = l.clone();
        manager.process_chain_stereo(&mut l, &mut r);
        assert_eq!(l, input, "a dead plugin's slot is dry");
        drop(inst);

        // "Restart plugin".
        let new_id = manager.set_isolated(&id, true, RATE, BLOCK).expect("restart");
        assert!(manager.get_instance(&id).is_none());
        let inst = manager.get_instance(&new_id).unwrap();
        let ctl = inst.sandbox_control().unwrap().clone();
        let new_pid = ctl.child_pid();
        assert!(new_pid != pid && running(new_pid));
        assert!(matches!(inst.get_crash_status(), PluginStatus::Ok));
        let info = inst.get_info();
        assert!(info.isolated && (info.mix, info.gain_db) == (50.0, -3.0), "slot settings carried over");
        assert_eq!(inst.get_state_binary(), state, "back with its state");
        let restored = inst.refresh_parameters().into_iter().find(|q| q.param.id == p.id).unwrap();
        assert!((restored.param.value - target).abs() < 1e-3, "back with the changed parameter: {}", restored.param.value);
        changed = false;
        stream(250, &mut seed, &mut l, &mut r, &mut changed);
        assert!(changed, "and it processes again");

        // Dying with no audio running is noticed by the status poll alone.
        kill(new_pid, 7);
        let PluginStatus::Crashed(text) = inst.get_crash_status() else { panic!("an idle death went unnoticed") };
        assert!(text.contains("0x00000007"), "{text}");
        assert_eq!(inst.get_state_binary(), state);

        drop(inst);
        manager.clear();
        assert!(!running(new_pid));
    }

    /// Whether a process with this id is still running.
    fn running(pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if h.is_null() {
                return false;
            }
            let alive = WaitForSingleObject(h, 0) != WAIT_OBJECT_0;
            CloseHandle(h);
            alive
        }
    }

    fn noise(seed: &mut u32, out: &mut [f32]) {
        for s in out {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 17;
            *seed ^= *seed << 5;
            *s = (*seed as f32 / u32::MAX as f32 - 0.5) * 0.5;
        }
    }

    /// Load, process in real time, state + parameters, then kill the
    /// child from outside mid-stream.
    fn exercise(format: PluginFormat, path: &str, expect_latency: Option<u32>) {
        if !std::path::Path::new(path).exists() {
            eprintln!("{path} is not installed — skipping");
            return;
        }
        let started = Instant::now();
        let mut proc = SandboxedProcessor::load(format, path, 0, RATE, BLOCK).expect("load in a child");
        let pid = proc.child_pid();
        println!("{path}\n  loaded in child {pid} after {:?}; latency {} samples", started.elapsed(), proc.latency_samples());
        assert!(running(pid));
        if let Some(latency) = expect_latency {
            assert_eq!(proc.latency_samples(), latency);
        }

        let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
        let period = Duration::from_secs_f64(BLOCK as f64 / RATE);
        if format == PluginFormat::VST3 {
            // The VST3 processor passes its first 1.5 s dry (warm-up) without
            // calling the plugin: those round trips are the transport alone.
            let (warm_start, mut times) = (Instant::now(), Vec::new());
            for i in 0..150u32 {
                let t = Instant::now();
                let outcome = proc.process_stereo(&mut l, &mut r);
                if outcome == Ok(false) {
                    times.push(t.elapsed());
                }
                assert!(outcome.is_ok() && (i > 100 || outcome == Ok(false)), "warm-up block {i}: {outcome:?}");
                std::thread::sleep((warm_start + period * (i + 1)).saturating_duration_since(Instant::now()));
            }
            times.sort();
            println!("  transport alone (plugin not called): median {:?}, worst {:?}", times[times.len() / 2], times[times.len() - 1]);
        }

        // 300 blocks of noise, paced like a device callback.
        let (mut seed, mut times, mut dry, mut changed) = (0x1234_5678u32, Vec::new(), 0, false);
        let stream_start = Instant::now();
        for i in 0..300u32 {
            noise(&mut seed, &mut l);
            noise(&mut seed, &mut r);
            let input = l.clone();
            let t = Instant::now();
            let outcome = proc.process_stereo(&mut l, &mut r);
            times.push(t.elapsed());
            match outcome {
                Ok(true) => {
                    assert!(l.iter().chain(&r).all(|s| s.is_finite()), "non-finite output in block {i}");
                    changed |= l != input;
                }
                Ok(false) => {
                    dry += 1;
                    assert_eq!(l, input, "a dry block is left untouched");
                }
                Err(code) => panic!("child died in block {i}: {code:#x}"),
            }
            std::thread::sleep((stream_start + period * (i + 1)).saturating_duration_since(Instant::now()));
        }
        times.sort();
        println!("  round trip per {BLOCK}-sample block: median {:?}, worst {:?}; {dry}/300 dry", times[150], times[299]);
        assert!(changed, "the plugin changed the audio");
        assert!(dry < 30, "{dry} of 300 blocks timed out");

        let state = proc.get_state();
        assert!(!state.is_empty(), "state read");
        proc.set_state(&state);
        assert_eq!(proc.get_state(), state, "state round-trips");
        let params = proc.parameters().expect("parameters");
        assert!(!params.is_empty(), "parameters listed");
        let first = &params[0].param;
        proc.set_parameter(first.id, first.value);
        proc.reset_processing();
        println!("  state {} bytes, {} parameters (first: '{}' = {}), latency {}", state.len(), params.len(), first.name, first.value, proc.latency_samples());
        assert!(!proc.editor_open());
        assert_eq!(proc.process_stereo(&mut l, &mut r), Ok(true), "still processing after the control calls");

        // Killed from outside mid-stream.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            assert!(!h.is_null());
            assert_ne!(TerminateProcess(h, 0xDEAD), 0);
            CloseHandle(h);
        }
        let t = Instant::now();
        let mut first_err = None;
        for i in 0..200 {
            noise(&mut seed, &mut l);
            match proc.process_stereo(&mut l, &mut r) {
                Err(code) => {
                    first_err.get_or_insert((i, code, t.elapsed()));
                }
                Ok(_) => assert!(first_err.is_none(), "a dead child came back to life in call {i}"),
            }
        }
        let (calls, code, after) = first_err.expect("process_stereo never reported the dead child");
        println!("  killed: Err({code:#x}) from call {calls} ({after:?} after the kill); 200 calls took {:?}", t.elapsed());
        assert_eq!(code, 0xDEAD, "the child's exit code is reported");
        assert!(calls <= 1 && t.elapsed() < Duration::from_secs(1), "dead child detected late or calls hung");
        assert!(!proc.is_alive());
        assert!(proc.get_state().is_empty(), "control calls fail instead of hanging");
        assert!(proc.parameters().is_err());

        let t = Instant::now();
        drop(proc);
        println!("  dropped in {:?}; child running: {}", t.elapsed(), running(pid));
        assert!(!running(pid), "child process left behind");
    }

    #[test]
    #[ignore = "needs Valhalla Supermassive (VST3) installed; launches a child process"]
    fn valhalla_supermassive_runs_isolated_and_its_death_is_contained() {
        exercise(PluginFormat::VST3, SUPERMASSIVE, None);
    }

    #[test]
    #[ignore = "needs Supertone Clear (VST3) installed; launches a child process"]
    fn supertone_clear_runs_isolated_and_its_death_is_contained() {
        exercise(PluginFormat::VST3, CLEAR, Some(1726));
    }

    #[test]
    #[ignore = "needs Auburn Sounds Graillon 3 (CLAP) installed; launches a child process"]
    fn a_clap_plugin_runs_isolated_and_its_death_is_contained() {
        exercise(PluginFormat::CLAP, r"C:\Program Files\Common Files\CLAP\Auburn Sounds Graillon 3.clap", None);
    }

    #[test]
    #[ignore = "launches a child process"]
    fn a_failed_load_is_an_error_and_a_clean_drop_leaves_no_process() {
        let logs = log_dir();
        let err = SandboxedProcessor::load(PluginFormat::VST3, r"C:\does\not\exist.vst3", 0, RATE, BLOCK).err().expect("load must fail");
        println!("missing plugin: {err}");
        assert!(err.to_string().contains("not found"), "the child's own error comes back: {err}");
        // The child said so in its own log file, named after plugin and pid.
        let log = std::fs::read_dir(&logs).unwrap().flatten().map(|e| e.path()).find(|p| {
            p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("sandbox-exist-")) && p.extension().is_some_and(|x| x == "log")
        });
        let text = std::fs::read_to_string(log.expect("the child wrote a log file")).unwrap();
        println!("child log: {}", text.trim());
        assert!(text.contains("[ERROR]") && text.contains("could not load"), "{text}");
        let _ = std::fs::remove_dir_all(&logs);
        assert!(SandboxedProcessor::load(PluginFormat::Builtin, "builtin::x", 0, RATE, BLOCK).is_err());

        if !std::path::Path::new(SUPERMASSIVE).exists() {
            return;
        }
        // No crash: the child quits by itself when asked.
        let proc = SandboxedProcessor::load(PluginFormat::VST3, SUPERMASSIVE, 0, RATE, BLOCK).expect("load");
        let (pid, control) = (proc.child_pid(), proc.control());
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        let t = Instant::now();
        drop(proc);
        let mut code = u32::MAX;
        unsafe {
            GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
        }
        println!("clean drop took {:?}, child exit code {code}", t.elapsed());
        assert!(!running(pid));
        assert_eq!(code, 0, "the child exited by itself (a kill would be exit code 1)");
        assert!(t.elapsed() < Duration::from_secs(4), "the child had to be killed");
        assert!(control.get_state().is_empty(), "a control handle that outlives the processor just fails");
    }
}
