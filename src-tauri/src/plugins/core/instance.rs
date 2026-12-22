use std::sync::Arc;
use parking_lot::{Mutex, RwLock};
use arc_swap::ArcSwap;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};
use crate::plugins::types::{ParameterView, PluginInfo, PluginInstanceInfo, PluginParameter, PluginFormat};
use crate::plugins::processor::clap::ClapProcessor;
use crate::plugins::processor::vst2::Vst2Processor;
use crate::plugins::processor::vst3::{Vst3Access, Vst3Processor};
use crate::plugins::processor::vst3_host::PendingParams;
use crate::plugins::sandbox::{SandboxControl, SandboxedProcessor, CHILD_GONE};
use crate::plugins::core::fade::{db_to_gain, DelayResize, DryDelay, Fade};
use relight_addon_api::{AddonDescriptor, AddonProcessor, AddonStatus};
use crate::plugins::crash_protection::{self, SharedCrashProtection};
use anyhow::{Error, Result};
use rayon::prelude::*;

/// Upper bound a non-audio caller waits for a processor mutex the audio
/// callback holds for the duration of one block.
const STATE_LOCK_TIMEOUT: Duration = Duration::from_millis(50);

/// Longest dry delay line (samples per channel), whatever latency a plugin
/// claims: 2^21 is 10 s at 192 kHz.
const MAX_DRY_DELAY: u32 = 1 << 21;

/// The two states of a plugin's A/B comparison. The live plugin holds the
/// active slot's state; the other slot's is parked here.
#[derive(Default)]
struct AbSlots {
    b_active: bool,
    /// State of the slot that is not live (None: never set — it starts as
    /// a copy of the live one).
    parked: Option<Vec<u8>>,
}

impl AbSlots {
    /// Switches slots: parks `live` (the plugin's state now) and returns
    /// the state to load into the plugin, if the other slot has one.
    fn toggle(&mut self, live: Vec<u8>) -> Option<Vec<u8>> {
        self.b_active = !self.b_active;
        self.parked.replace(live)
    }

    /// Copies `live` to the other slot.
    fn copy_to_other(&mut self, live: Vec<u8>) {
        self.parked = Some(live);
    }
}

/// `value` within `lo..=hi`, or `default` when it is not a number.
fn clamp_or(value: f32, lo: f32, hi: f32, default: f32) -> f32 {
    if value.is_finite() { value.clamp(lo, hi) } else { default }
}

/// Overwrites the block with its dry copy.
fn copy_dry(dry_l: &[f32], dry_r: &[f32], left: &mut [f32], right: &mut [f32]) {
    let n = dry_l.len().min(left.len());
    left[..n].copy_from_slice(&dry_l[..n]);
    let n = dry_r.len().min(right.len());
    right[..n].copy_from_slice(&dry_r[..n]);
}

/// Represents a loaded plugin instance with an optional real audio processor.
///
/// Mirrors LightHost's per-node model in AudioProcessorGraph:
///   instance_id  ↔  node id
///   processor.process_stereo  ↔  AudioPlugin::processBlock
///   processor.get_state/set_state  ↔  getStateInformation/setStateInformation
pub struct PluginInstance {
    instance_id:    String,
    plugin_info:    PluginInfo,
    /// User-set display name; None means use plugin_info.name.
    display_name:   RwLock<Option<String>>,
    bypassed:       Arc<AtomicBool>,
    parameters:     Arc<RwLock<Vec<PluginParameter>>>,
    /// VST3 audio processor (vst3-rs), in-process. Present when format == VST3.
    vst3_processor: Mutex<Option<Vst3Processor>>,
    /// VST3 handles for everything but process(), taken once at load so a
    /// state save, parameter edit or editor open never touches the
    /// processor mutex (a contended mutex costs the audio thread a block).
    vst3_access: Option<Vst3Access>,
    /// VST2 audio processor (vst-rs) — present when format == VST.
    vst2_processor: Mutex<Option<Vst2Processor>>,
    /// CLAP audio processor — present when format == CLAP.
    clap_processor: Mutex<Option<ClapProcessor>>,
    /// "Isolate": the plugin runs in a child process (plugins::sandbox)
    /// instead of in one of the three processors above, so a crash in it
    /// ends that child, not the app. Saved with the chain.
    isolated: bool,
    /// The child's audio side — present when `isolated` and it loaded.
    sandbox: Mutex<Option<SandboxedProcessor>>,
    /// The child's control side (state, parameters, editor…): never needs
    /// the mutex above, and blocks only the caller.
    sandbox_ctl: Option<SandboxControl>,
    /// Add-on descriptor — present when format == Builtin and the id is known.
    addon: Option<&'static AddonDescriptor>,
    /// Add-on DSP. Only the audio thread (try_lock), un-bypass reset and
    /// Drop take this lock; params, meters and latency go through the
    /// atomics below so a control thread never makes the audio thread skip a block.
    addon_proc: Mutex<Option<Box<dyn AddonProcessor>>>,
    /// Latest value per param id (f32 bits); `param_dirty` bit i = id i changed.
    param_values: [AtomicU32; 64],
    param_dirty: AtomicU64,
    /// Meter values (f32 bits) written by the audio thread after each block.
    meter_values: [AtomicU32; 8],
    /// Latency the plugin reports, cached so a status poll never takes a
    /// processor mutex: read at load and after a state restore (VST3, CLAP),
    /// published by the audio thread after each block (VST2, add-ons).
    latency: Arc<AtomicU32>,
    /// Dry/wet crossfade and the dry signal's delay line (audio thread
    /// only; the lock is never contended).
    fade: Mutex<(Fade, DryDelay)>,
    /// Brings the delay line to the reported latency (`sync_dry_delay`).
    dry_resize: DelayResize,
    /// Wet share of the output, 0..=1 (f32 bits).
    mix: AtomicU32,
    /// Output trim in dB (f32 bits).
    gain_db: AtomicU32,
    /// A/B comparison slots.
    ab: Mutex<AbSlots>,
    /// Set by the audio thread once a bypass has faded out and it no longer
    /// calls the plugin — whose delay lines then go stale.
    skipped: AtomicBool,
    /// CLAP: run `reset()` on the audio thread before the next block.
    stale_reset: AtomicBool,
    /// Exception code of a native fault caught inside the plugin (0 = none).
    /// Once set the plugin is never called again, from any thread.
    fault_code: AtomicU32,
    /// CLAP: host parameter edits for the audio thread.
    clap_pending: Option<PendingParams>,
    /// `AddonStatus` packed by `pack_status`, published after each block.
    addon_status: AtomicU64,
    /// Last state blob successfully read from (or written to) the plugin.
    /// Returned by `get_state_binary` when a live read isn't possible right
    /// now (processor busy) so an
    /// autosave never overwrites real state with nothing.
    last_state:     RwLock<Option<Vec<u8>>>,
    /// Track if GUI window is currently open (prevents multiple windows)
    gui_open:       Arc<AtomicBool>,
    /// HWND (as isize) of the open GUI window; 0 when none.
    /// Set by the GUI thread after CreateWindowExW, cleared on exit.
    /// Lets Drop post WM_CLOSE so the GUI thread finishes before
    /// Vst3Processor::drop calls terminate() — prevents STATUS_ACCESS_VIOLATION.
    gui_hwnd:       Arc<AtomicIsize>,
    /// Crash protection state
    crash_protection: SharedCrashProtection,
    /// Why no processor could be created (load failure, unknown add-on,
    /// unsupported rate) — survives a crash-protection reset.
    load_error: Option<String>,
    /// Set by the audio thread when the crash limit is hit; the event is
    /// emitted from a normal thread (see `get_crash_statuses`).
    crash_notice_pending: AtomicBool,
    /// Before/after level history for the plugin GUI's waveform.
    scope: crate::plugins::core::scope::Scope,
}

impl PluginInstance {
    /// Create a new plugin instance.
    ///
    /// `sample_rate` and `block_size` are used to initialize the VST3 audio
    /// processor — matching LightHost's `deviceManager.initialise` values passed
    /// to `formatManager.createPluginInstance`.
    pub fn new(plugin_info: PluginInfo, sample_rate: f64, block_size: usize) -> Result<Self> {
        Self::new_with(plugin_info, sample_rate, block_size, false)
    }

    /// [`Self::new`]; `isolated`: host the plugin in its own process
    /// (ignored for add-ons, which are part of the app).
    pub fn new_with(plugin_info: PluginInfo, sample_rate: f64, block_size: usize, isolated: bool) -> Result<Self> {
        let isolated = isolated && plugin_info.format != PluginFormat::Builtin;
        let instance_id = format!("instance_{}", next_instance_id());

        log::info!("{} Creating plugin instance: {} ({})", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name, instance_id);

        // Load the appropriate audio processor for the plugin format.
        // Failure is non-fatal; the instance still works in pass-through mode
        // and shows the error on its card (`load_error`).
        // Every plugin is created on the plugin host thread: JUCE binds its
        // message thread to the creating thread, and CLAP init/activate are
        // main-thread calls (see core::host_thread).
        let mut load_error: Option<String> = None;
        // Isolated: the child process loads it (on its own host thread) —
        // a crash in there, load included, is this `Err`, nothing more. No
        // crash marker either: the marker is for crashes that take the app
        // down.
        let sandbox = if isolated {
            match SandboxedProcessor::load(plugin_info.format, &plugin_info.path, plugin_info.sub_index, sample_rate, block_size) {
                Ok(proc) => {
                    log::info!("{} Isolated processor ready for '{}' (child pid {})", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name, proc.child_pid());
                    Some(proc)
                }
                Err(e) => {
                    log::warn!("{} Isolated processor failed for '{}': {e}", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name);
                    load_error = Some(e.to_string());
                    None
                }
            }
        } else {
            None
        };
        let vst3_processor = if plugin_info.format == PluginFormat::VST3 && !isolated {
            // Marked active BEFORE the call, not after a successful return:
            // the whole point of this marker is to survive a *native* crash
            // (access violation, heap corruption) inside Vst3Processor::load()
            // itself — createInstance/initialize() are exactly the calls a
            // fragile plugin can crash inside, and a crash there never
            // reaches an `Ok(proc) =>` arm to mark itself active after the
            // fact. A clean `Err` (ordinary load failure, not a crash) clears
            // the marker right back below — only a crash leaves it stuck for
            // take_unclean_exit_plugins() to find on next launch.
            crate::core::crash_marker::mark_active(&plugin_info.path);
            match on_host(|| Vst3Processor::load_class(&plugin_info.path, plugin_info.sub_index, sample_rate, block_size)) {
                Ok(proc) => {
                    log::info!("{} VST3 processor ready for '{}'", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name);
                    Some(proc)
                }
                Err(e) => {
                    log::warn!("{} VST3 audio processor failed for '{}': {}", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name, e);
                    crate::core::crash_marker::mark_inactive(&plugin_info.path);
                    load_error = Some(e.to_string());
                    None
                }
            }
        } else {
            None
        };

        let vst2_processor = if plugin_info.format == PluginFormat::VST && !isolated {
            match on_host(|| Vst2Processor::load(&plugin_info.path, sample_rate, block_size)) {
                Ok(proc) => {
                    log::info!("{} VST2 processor ready for '{}'", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name);
                    Some(proc)
                }
                Err(e) => {
                    log::warn!("{} VST2 audio processor failed for '{}': {}", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name, e);
                    load_error = Some(e.to_string());
                    None
                }
            }
        } else {
            None
        };

        let clap_processor = if plugin_info.format == PluginFormat::CLAP && !isolated {
            match on_host(|| ClapProcessor::load_index(&plugin_info.path, plugin_info.sub_index, sample_rate, block_size)) {
                Ok(proc) => {
                    log::info!("{} CLAP processor ready for '{}'", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name);
                    Some(proc)
                }
                Err(e) => {
                    log::warn!("{} CLAP audio processor failed for '{}': {}", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name, e);
                    load_error = Some(e.to_string());
                    None
                }
            }
        } else {
            None
        };

        let addon = if plugin_info.format == PluginFormat::Builtin {
            crate::plugins::addons::find(&plugin_info.path)
        } else {
            None
        };
        let initial_params = addon.map(crate::plugins::addons::initial_params).unwrap_or_default();
        let param_values: [AtomicU32; 64] = std::array::from_fn(|_| AtomicU32::new(0));
        let addon_proc = addon.and_then(|d| {
            let mut proc = (d.create)(sample_rate as f32);
            if proc.is_some() {
                log::info!("{} Built-in processor ready for '{}'", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name);
            } else {
                log::warn!("{} Built-in '{}' ({}) unavailable at {} Hz", crate::core::threading::thread_prefix("plugin/create"), plugin_info.name, plugin_info.path, sample_rate);
            }
            // Defaults go straight to the processor (nothing dirty) so it matches the frontend.
            for (i, spec) in d.params.iter().enumerate() {
                param_values[i].store(spec.default.to_bits(), Ordering::Relaxed);
                if let Some(ref mut p) = proc {
                    p.set_parameter(spec.id, spec.default);
                }
            }
            proc
        });
        let latency = match (&addon_proc, &vst2_processor) {
            (Some(p), _) => p.latency_samples(),
            (_, Some(p)) => p.latency_samples(),
            _ => 0, // VST3 / CLAP: `refresh_latency` below
        };
        let clap_pending = clap_processor.as_ref().map(|p| p.pending_params());
        let addon_status = addon_proc.as_ref().map_or(0, |p| pack_status(p.status()));

        let load_error = if plugin_info.format == PluginFormat::Builtin && addon.is_none() {
            Some(format!("add-on '{}' is not available in this version", plugin_info.path))
        } else if plugin_info.format == PluginFormat::Builtin && addon_proc.is_none() {
            // NoiseSuppressorGui and DeepFilterNetGui key their rate alert on "needs 48000 Hz".
            Some(format!("'{}' cannot run at {} Hz (needs 48000 Hz) — passing audio through", plugin_info.name, sample_rate))
        } else {
            load_error.map(|err| load_error_message(&plugin_info, &err))
        };
        let crash_protection = crash_protection::create_shared();
        if let Some(e) = &load_error {
            crash_protection.lock().status = crash_protection::PluginStatus::Error(e.clone());
        }

        let this = Self {
            instance_id,
            plugin_info,
            display_name:      RwLock::new(None),
            bypassed:          Arc::new(AtomicBool::new(false)),
            parameters:        Arc::new(RwLock::new(initial_params)),
            vst3_access:       vst3_processor.as_ref().map(|p| p.access()),
            vst3_processor:    Mutex::new(vst3_processor),
            vst2_processor:    Mutex::new(vst2_processor),
            clap_processor:    Mutex::new(clap_processor),
            isolated,
            sandbox_ctl:       sandbox.as_ref().map(|p| p.control()),
            sandbox:           Mutex::new(sandbox),
            addon,
            addon_proc:        Mutex::new(addon_proc),
            param_values,
            param_dirty:       AtomicU64::new(0),
            meter_values:      std::array::from_fn(|_| AtomicU32::new(0)),
            latency:           Arc::new(AtomicU32::new(latency)),
            fade:              Mutex::new((Fade::new(sample_rate), DryDelay::new(0))),
            dry_resize:        DelayResize::new(0),
            mix:               AtomicU32::new(1.0f32.to_bits()),
            gain_db:           AtomicU32::new(0.0f32.to_bits()),
            ab:                Mutex::new(AbSlots::default()),
            skipped:           AtomicBool::new(false),
            stale_reset:       AtomicBool::new(false),
            fault_code:        AtomicU32::new(0),
            clap_pending,
            addon_status:      AtomicU64::new(addon_status),
            last_state:        RwLock::new(None),
            gui_open:          Arc::new(AtomicBool::new(false)),
            gui_hwnd:          Arc::new(AtomicIsize::new(0)),
            crash_protection,
            load_error,
            crash_notice_pending: AtomicBool::new(false),
            scope: crate::plugins::core::scope::Scope::new((sample_rate / 100.0).round() as usize),
        };
        if this.addon.is_none() {
            this.refresh_parameters();
        }
        // Also sizes the dry delay line, before the instance joins the chain.
        this.refresh_latency();
        Ok(this)
    }

    /// A fresh instance of the same plugin with this one's settings: bypass,
    /// mix, trim, display name, A/B slots, parameters and binary state (the
    /// last known one if the plugin can no longer be asked).
    fn recreate(&self, sample_rate: f64, block_size: usize, isolated: bool) -> Result<Self> {
        self.request_close_gui(crate::timing::GUI_CLOSE_TIMEOUT);
        let state = self.get_state_binary();
        let fresh = Self::new_with(self.plugin_info.clone(), sample_rate, block_size, isolated)?;
        fresh.set_bypassed(self.is_bypassed());
        fresh.mix.store(self.mix.load(Ordering::Relaxed), Ordering::Relaxed);
        fresh.gain_db.store(self.gain_db.load(Ordering::Relaxed), Ordering::Relaxed);
        *fresh.display_name.write() = self.display_name.read().clone();
        {
            let ab = self.ab.lock();
            *fresh.ab.lock() = AbSlots { b_active: ab.b_active, parked: ab.parked.clone() };
        }
        // Add-on parameters; other formats carry theirs in `state`.
        if self.plugin_info.format == PluginFormat::Builtin {
            let params = self.parameters.read().clone();
            *fresh.parameters.write() = params.clone();
            for p in &params {
                fresh.set_parameter(p.id, p.value);
            }
        }
        if !state.is_empty() {
            fresh.set_state_binary(&state);
        }
        Ok(fresh)
    }

    /// Whether the plugin runs in its own process.
    pub fn is_isolated(&self) -> bool {
        self.isolated
    }

    #[cfg(test)]
    pub(crate) fn sandbox_control(&self) -> Option<&SandboxControl> {
        self.sandbox_ctl.as_ref()
    }

    /// The plugin can no longer be called: a native fault was caught inside
    /// it (its state is undefined), or its isolated process is gone.
    fn dead(&self) -> bool {
        self.fault_code.load(Ordering::Acquire) != 0
    }

    /// Get instance ID
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Set bypass state; the audio thread crossfades to it (`process_inner`)
    /// and stops calling the plugin once a bypass has faded out.
    /// Un-bypassing an add-on resets it first (under its lock) so audio
    /// queued before the bypass is not replayed. A VST3/VST2/CLAP plugin
    /// that sat unprocessed is told to flush the same way, through its
    /// format's own call.
    pub fn set_bypassed(&self, bypassed: bool) {
        if !bypassed && self.is_bypassed() {
            if self.skipped.load(Ordering::Acquire) && !self.dead() {
                // Under the processor mutex: the audio thread is not in
                // process() meanwhile (it passes dry while bypassed anyway).
                match self.plugin_info.format {
                    _ if self.sandbox_ctl.is_some() => {
                        if let Some(ctl) = &self.sandbox_ctl {
                            ctl.reset_processing();
                        }
                    }
                    PluginFormat::VST3 => on_host(|| {
                        if let Some(guard) = self.vst3_processor.try_lock_for(STATE_LOCK_TIMEOUT) {
                            if let Some(proc) = guard.as_ref() {
                                proc.reset_processing();
                            }
                        }
                    }),
                    PluginFormat::VST => on_host(|| {
                        if let Some(mut guard) = self.vst2_processor.try_lock_for(STATE_LOCK_TIMEOUT) {
                            if let Some(proc) = guard.as_mut() {
                                proc.reset_processing();
                            }
                        }
                    }),
                    // clap_plugin.reset() is an audio-thread call.
                    PluginFormat::CLAP => self.stale_reset.store(true, Ordering::Release),
                    PluginFormat::Builtin => {}
                }
            }
            // ponytail: a lock timeout un-bypasses without a reset (stale audio
            // can replay once); upgrade: flag the reset and let the audio
            // thread run it at its next lock.
            if let Some(mut guard) = self.addon_proc.try_lock_for(STATE_LOCK_TIMEOUT) {
                if let Some(proc) = guard.as_mut() {
                    proc.reset();
                }
            }
        }
        self.bypassed.store(bypassed, Ordering::Release);
    }

    /// Check if bypassed — lock-free, cheap enough to call every audio block.
    pub fn is_bypassed(&self) -> bool {
        self.bypassed.load(Ordering::Acquire)
    }

    pub fn request_close_gui(&self, timeout: Duration) -> bool {
        if let Some(ctl) = &self.sandbox_ctl {
            // The editor is the child's own window; the child closes it
            // (within 3 s) or reports that it could not.
            return !ctl.editor_open() || ctl.close_editor();
        }
        if !self.gui_open.load(Ordering::Acquire) {
            return true;
        }

        let mut close_sent = false;
        let deadline = Instant::now() + timeout;
        while self.gui_open.load(Ordering::Acquire) && Instant::now() < deadline {
            if !close_sent {
                let hwnd = self.gui_hwnd.load(Ordering::Acquire);
                if hwnd != 0 {
                    #[cfg(target_os = "windows")]
                    unsafe {
                        use windows_sys::Win32::Foundation::HWND;
                        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
                        PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
                    }
                    close_sent = true;
                }
            }
            crate::core::host_thread::wait_a_moment();
        }

        !self.gui_open.load(Ordering::Acquire)
    }

    /// Process a stereo buffer in-place through the VST3 plugin.
    ///
    /// Mirrors LightHost's chain: INPUT → plugin → OUTPUT.
    /// Uses try_lock so the audio callback never blocks waiting for the mutex.
    /// Wrapped with crash protection to prevent plugin crashes from taking down the app.
    pub fn process_stereo(&self, left: &mut [f32], right: &mut [f32]) {
        self.scope.around(left, right, |dry_l, dry_r, left, right| self.process_inner(dry_l, dry_r, left, right));
    }

    /// Wet/dry mix in percent (100 = plugin only) and output trim in dB
    /// (-24..=24); the audio thread glides to them.
    pub fn set_output(&self, mix_percent: f32, gain_db: f32) {
        self.mix.store((clamp_or(mix_percent, 0.0, 100.0, 100.0) / 100.0).to_bits(), Ordering::Relaxed);
        self.gain_db.store(clamp_or(gain_db, -24.0, 24.0, 0.0).to_bits(), Ordering::Relaxed);
    }

    /// Delay this plugin adds to the chain, in samples — bypassed or not:
    /// a bypassed plugin's dry signal is delayed by as much (`process_inner`).
    /// Never called from the audio thread.
    pub fn latency_samples(&self) -> u32 {
        // Isolated: the child keeps the shared block's value current.
        if let Some(ctl) = self.sandbox_ctl.as_ref().filter(|_| !self.dead()) {
            self.latency.store(ctl.latency_samples(), Ordering::Relaxed);
        }
        // VST2 and add-ons publish their latency from the audio thread,
        // which cannot resize the delay line itself.
        self.sync_dry_delay();
        // VST3: the plugin announced a new latency (restartComponent). Read
        // on the host thread without waiting for it — this value is one
        // status poll late.
        if let Some(access) = self.vst3_access.as_ref().filter(|a| !self.dead() && a.take_latency_changed()) {
            let (access, latency) = (access.clone(), self.latency.clone());
            crate::core::host_thread::post(move || latency.store(access.latency_samples(), Ordering::Relaxed));
        }
        self.latency.load(Ordering::Relaxed)
    }

    /// Re-reads the latency a VST3 / CLAP plugin reports (a UI-thread call)
    /// into the cache; VST2 and add-ons publish theirs from the audio thread.
    fn refresh_latency(&self) {
        let reported = match self.plugin_info.format {
            _ if self.dead() => None,
            _ if self.isolated => self.sandbox_ctl.as_ref().map(|ctl| ctl.latency_samples()),
            PluginFormat::VST3 => self.vst3_access().map(|a| on_host(move || a.latency_samples())),
            PluginFormat::CLAP => self.clap_handles(|p| p.latency_handles())
                .map(|(plugin, ext)| on_host(|| unsafe { ClapProcessor::read_latency(plugin, ext) })),
            _ => None,
        };
        if let Some(samples) = reported {
            self.latency.store(samples, Ordering::Relaxed);
        }
        self.sync_dry_delay();
    }

    /// Makes the dry delay line as long as the reported latency (allocates:
    /// control threads only; the audio thread swaps the new line in).
    fn sync_dry_delay(&self) {
        self.dry_resize.request(self.latency.load(Ordering::Relaxed).min(MAX_DRY_DELAY) as usize);
    }

    /// Add-on meter values from the last processed block (empty for non-add-ons).
    pub fn addon_meters(&self) -> Vec<f32> {
        let n = self.addon.map_or(0, |d| d.meters.len());
        self.meter_values[..n].iter().map(|m| f32::from_bits(m.load(Ordering::Relaxed))).collect()
    }

    /// (input, output) peak per 10 ms window, oldest first (≈2 s).
    pub fn scope_snapshot(&self) -> Vec<(f32, f32)> {
        self.scope.snapshot()
    }

    /// `dry_*`: the block as it came in (`Scope::around`'s copy); `left` /
    /// `right` hold the same on entry and the output on return.
    fn process_inner(&self, dry_l: &mut [f32], dry_r: &mut [f32], left: &mut [f32], right: &mut [f32]) {
        // Only this (audio) thread takes the lock.
        let Some(mut slot) = self.fade.try_lock() else { return };
        let (fade, delay) = &mut *slot;
        // The dry signal is delayed by the plugin's latency, so everything
        // that leaves this slot — plugin output, bypass, a mix of the two,
        // the fallback after a fault — is equally late: a bypass toggle
        // does not move the signal in time, and a partial mix does not
        // comb-filter. A zero-latency plugin's dry signal is not touched.
        self.dry_resize.apply(delay);
        delay.process(dry_l, dry_r);
        let delayed = delay.samples() > 0;
        if self.dead() {
            // Native fault: dry for good.
            if delayed {
                copy_dry(dry_l, dry_r, left, right);
            }
            return;
        }
        let bypassed = self.is_bypassed();
        if bypassed && fade.is_dry() {
            // Faded out: pass through without calling the plugin.
            self.skipped.store(true, Ordering::Release);
            if delayed {
                copy_dry(dry_l, dry_r, left, right);
            }
            return;
        }
        if self.skipped.swap(false, Ordering::AcqRel) {
            // Flushed on un-bypass (`set_bypassed`): what comes out first
            // is its latency's worth of silence.
            fade.hold(delay.samples());
        }

        // Check if plugin is in crashed state
        if let Some(mut protection) = self.crash_protection.try_lock() {
            // Configuration error (no processor could be created): pass through.
            if matches!(protection.status, crash_protection::PluginStatus::Error(_)) {
                if delayed {
                    copy_dry(dry_l, dry_r, left, right);
                }
                return;
            }
            if !protection.is_healthy() && !protection.try_auto_recover() {
                // Crashed: bypassed (dry) until the cooldown expires, then faded back in.
                fade.snap(0.0);
                fade.hold(delay.samples());
                if delayed {
                    copy_dry(dry_l, dry_r, left, right);
                }
                return;
            }
        }

        // Dispatch to exactly one processor based on format — no fallthrough.
        // Each arm yields Ok(true) = block processed, Ok(false) = left dry
        // (lock contended, warm-up, panic), Err(code) = native fault.
        macro_rules! run_processor {
            ($guard:expr, $label:expr, |$proc:ident| $body:expr) => {
                match $guard {
                    Some(mut guard) => match guard.as_mut() {
                        Some($proc) => match crash_protection::protected_call(AssertUnwindSafe(|| $body)) {
                            Ok(outcome) => outcome,
                            Err(crash_msg) => {
                                log::error!("{} plugin crashed during processing: {}", $label, crash_msg);
                                if let Some(mut protection) = self.crash_protection.try_lock() {
                                    protection.mark_crashed(crash_msg);
                                    // Notify the frontend exactly once when the crash limit is
                                    // reached — flagged here, emitted off the audio thread by
                                    // PluginInstanceManager::get_crash_statuses (polled by the UI).
                                    if protection.crash_count == 3 {
                                        self.crash_notice_pending.store(true, Ordering::Release);
                                    }
                                }
                                Ok(false)
                            }
                        },
                        None => Ok(false),
                    },
                    None => Ok(false),
                }
            };
        }

        let outcome: Result<bool, u32> = match self.plugin_info.format {
            // A round trip to the child, bounded by one block duration.
            // `Err`: the child is gone (its exit code) — handled below like
            // a native fault, so it is never called again.
            _ if self.isolated => run_processor!(self.sandbox.try_lock(), "Isolated", |proc| proc.process_stereo(left, right)),
            PluginFormat::VST3 => run_processor!(self.vst3_processor.try_lock(), "VST3", |proc| proc.process_stereo(left, right)),
            PluginFormat::VST => run_processor!(self.vst2_processor.try_lock(), "VST2", |proc| {
                let outcome = proc.process_stereo(left, right);
                self.latency.store(proc.latency_samples(), Ordering::Relaxed); // a plain field read
                outcome
            }),
            PluginFormat::Builtin => run_processor!(self.addon_proc.try_lock(), "Built-in", |proc| {
                self.run_addon(proc.as_mut(), left, right);
                Ok(true)
            }),
            PluginFormat::CLAP => run_processor!(self.clap_processor.try_lock(), "CLAP", |proc| {
                match self.stale_reset.swap(false, Ordering::AcqRel).then(|| proc.reset()) {
                    Some(Err(code)) => Err(code),
                    _ => proc.process_stereo(left, right),
                }
            }),
        };

        // Bypass is the dry signal as is: no wet share, no trim.
        let (wet, trim) = if bypassed {
            (0.0, 1.0)
        } else {
            (f32::from_bits(self.mix.load(Ordering::Relaxed)), db_to_gain(f32::from_bits(self.gain_db.load(Ordering::Relaxed))))
        };
        match outcome {
            Ok(true) => fade.mix(wet, trim, [dry_l, dry_r], [left, right]),
            not_processed => {
                if let Err(code) = not_processed {
                    // Atomics only — no lock, log or allocation here; the
                    // status text is filled in by `protection()` off this thread.
                    self.fault_code.store(code, Ordering::Release);
                    self.crash_notice_pending.store(true, Ordering::Release);
                }
                // Nothing usable from the plugin: this block stays dry (it
                // may have been partly written) and the plugin fades back in
                // once it processes again — after its latency, which it
                // spends on what it missed.
                copy_dry(dry_l, dry_r, left, right);
                fade.snap(0.0);
                fade.hold(delay.samples());
            }
        }
    }

    /// One add-on block on the audio thread, with `addon_proc` held: apply
    /// changed params, process, publish meters and latency. No allocation.
    fn run_addon(&self, proc: &mut dyn AddonProcessor, left: &mut [f32], right: &mut [f32]) {
        // Writers store the value, then set its bit (Release). Taking the bits
        // (Acquire) before loading the values means every bit we see comes
        // with its value. A write landing after this swap re-sets its bit, so
        // it is applied next block (at worst applied twice) — never lost.
        let mut dirty = self.param_dirty.swap(0, Ordering::Acquire);
        while dirty != 0 {
            let i = dirty.trailing_zeros();
            dirty &= dirty - 1;
            proc.set_parameter(i, f32::from_bits(self.param_values[i as usize].load(Ordering::Relaxed)));
        }
        let n = self.addon.map_or(0, |d| d.meters.len());
        let mut buf = [0.0f32; 8];
        for (b, m) in buf.iter_mut().zip(&self.meter_values) {
            *b = f32::from_bits(m.load(Ordering::Relaxed));
        }
        proc.process(left, right, &mut buf[..n]);
        for (m, b) in self.meter_values.iter().zip(&buf[..n]) {
            m.store(b.to_bits(), Ordering::Relaxed);
        }
        self.latency.store(proc.latency_samples(), Ordering::Relaxed);
        self.addon_status.store(pack_status(proc.status()), Ordering::Relaxed);
    }

    /// The add-on's last published status (Ok for anything but an add-on).
    pub fn addon_status(&self) -> AddonStatus {
        unpack_status(self.addon_status.load(Ordering::Relaxed))
    }

    /// Serialize plugin state as raw bytes (mirrors LightHost's `getStateInformation`).
    ///
    /// Never called from the audio thread, so it may wait briefly for the
    /// processor mutex the audio callback holds for one block. When a live
    /// read still isn't possible (busy), returns the last known state
    /// instead of nothing. Plugin state is read on the plugin host thread
    /// (a UI/main-thread call in every format).
    pub fn get_state_binary(&self) -> Vec<u8> {
        let live = match self.plugin_info.format {
            _ if self.dead() => None,
            // Isolated: empty when the child cannot answer (busy, gone) —
            // `last_state` below then stands in, so a dead child's
            // settings survive for "Restart plugin" and the next session.
            _ if self.isolated => self.sandbox_ctl.as_ref().map(|ctl| ctl.get_state()),
            // VST3 and CLAP: saved without the processor mutex, so the audio
            // thread keeps processing meanwhile (both formats allow state
            // calls concurrently with process()).
            PluginFormat::VST3 => self.vst3_access().map(|a| on_host(move || a.get_state())),
            // ponytail: VST2 still holds the mutex across effGetChunk (a save
            // can drop a block to dry). The VST2 SDK does not say getChunk is
            // safe alongside processReplacing; go lock-free via `EffectHandle`
            // if that is confirmed.
            PluginFormat::VST => on_host(|| self.vst2_processor.try_lock_for(STATE_LOCK_TIMEOUT)
                .and_then(|mut g| g.as_mut().map(|p| p.get_state()))),
            PluginFormat::CLAP => self.clap_handles(|p| p.state_handles())
                .map(|(plugin, ext)| on_host(|| unsafe { ClapProcessor::save_state(plugin, ext) })),
            PluginFormat::Builtin => None,
        };
        match live {
            Some(state) if !state.is_empty() => {
                *self.last_state.write() = Some(state.clone());
                state
            }
            _ => self.last_state.read().clone().unwrap_or_default(),
        }
    }

    /// Restore plugin state from raw bytes (mirrors LightHost's `setStateInformation`).
    pub fn set_state_binary(&self, data: &[u8]) {
        if !data.is_empty() {
            *self.last_state.write() = Some(data.to_vec());
        }
        if self.dead() {
            return;
        }
        match self.plugin_info.format {
            _ if self.isolated => {
                if let Some(ctl) = &self.sandbox_ctl {
                    ctl.set_state(data);
                }
            }
            PluginFormat::VST3 => on_host(|| {
                if let Some(guard) = self.vst3_processor.try_lock_for(STATE_LOCK_TIMEOUT) {
                    if let Some(ref proc) = *guard {
                        proc.set_state(data);
                    }
                }
            }),
            PluginFormat::VST => on_host(|| {
                if let Some(mut guard) = self.vst2_processor.try_lock_for(STATE_LOCK_TIMEOUT) {
                    if let Some(ref mut proc) = *guard {
                        proc.set_state(data);
                    }
                }
            }),
            PluginFormat::CLAP => {
                if let Some((plugin, ext)) = self.clap_handles(|p| p.state_handles()) {
                    on_host(|| unsafe { ClapProcessor::load_state(plugin, ext, data) });
                }
            }
            PluginFormat::Builtin => {}
        }
        // A restored state can change the reported latency.
        self.refresh_latency();
    }

    /// CLAP (plugin, extension) pointers, taken under the processor mutex
    /// but used after it is released. They stay valid while `self` lives:
    /// only `Drop` removes the processor.
    fn clap_handles<T>(&self, pick: impl FnOnce(&ClapProcessor) -> Option<T>) -> Option<T> {
        self.clap_processor.try_lock_for(STATE_LOCK_TIMEOUT).and_then(|g| g.as_ref().and_then(pick))
    }

    fn vst3_access(&self) -> Option<Vst3Access> {
        self.vst3_access.clone()
    }

    /// VST3 / VST2 / CLAP: re-reads the plugin's parameter list with its
    /// current values (the plugin's own editor changes them behind our
    /// back) and returns it, with the plugin's text for each value.
    /// Add-ons: their parameters as they are.
    ///
    /// These are for the generic parameter panel only. They are not part of
    /// `get_info()` and never saved: the plugin's binary state already holds
    /// them, and some plugins declare thousands.
    pub fn refresh_parameters(&self) -> Vec<ParameterView> {
        let listed = match self.plugin_info.format {
            _ if self.dead() => None,
            // The same views the child's in-process processor lists.
            _ if self.isolated => self.sandbox_ctl.as_ref().and_then(|ctl| {
                ctl.parameters().inspect_err(|e| log::warn!("'{}': parameters not read: {e}", self.plugin_info.name)).ok()
            }),
            PluginFormat::VST3 => self.vst3_access().map(|a| on_host(move || a.parameters())),
            PluginFormat::VST => self.vst2_processor.try_lock_for(STATE_LOCK_TIMEOUT)
                .and_then(|g| g.as_ref().map(|p| p.handle()))
                .map(|handle| on_host(move || handle.parameters())),
            PluginFormat::CLAP => self.clap_handles(|p| p.params_handles())
                .map(|(plugin, ext)| on_host(|| unsafe { ClapProcessor::read_parameters(plugin, ext) })),
            PluginFormat::Builtin => None,
        };
        let mut known = self.parameters.write();
        let Some(mut listed) = listed else {
            return known.iter().cloned().map(ParameterView::from).collect();
        };
        if self.plugin_info.format == PluginFormat::VST {
            // VST2 declares no defaults: the values first listed (at load,
            // before any state is restored) stand in. Ids are indices.
            for view in &mut listed {
                if let Some(first) = known.get(view.param.id as usize) {
                    view.param.default = first.default;
                }
            }
        }
        *known = listed.iter().map(|view| view.param.clone()).collect();
        listed
    }

    /// `set_parameter`, then the plugin's own text for the value it now
    /// has (empty if it gives none, and for add-ons).
    pub fn set_parameter_with_text(&self, param_id: u32, value: f64) -> String {
        if let Some(ctl) = &self.sandbox_ctl {
            // Set and text in one round trip to the child.
            return match self.store_parameter(param_id, value) {
                Some((_, value_in_range)) if !self.dead() => ctl.set_parameter_text(param_id, value_in_range),
                _ => String::new(),
            };
        }
        self.set_parameter(param_id, value);
        let Some(param) = self.parameters.read().iter().find(|p| p.id == param_id).cloned() else { return String::new() };
        let text = match self.plugin_info.format {
            _ if self.dead() => None,
            // Normalized (min 0, max 1), as listed.
            PluginFormat::VST3 => self.vst3_access().map(|a| on_host(move || a.param_text(param_id, param.value))),
            PluginFormat::VST => self.vst2_processor.try_lock_for(STATE_LOCK_TIMEOUT)
                .and_then(|g| g.as_ref().map(|p| p.handle()))
                .map(|handle| on_host(move || handle.param_text(param_id as i32))),
            PluginFormat::CLAP => self.clap_handles(|p| p.params_handles())
                .map(|(plugin, ext)| on_host(|| unsafe { ClapProcessor::param_text(plugin, ext, param_id, param.value) })),
            PluginFormat::Builtin => None,
        };
        text.unwrap_or_default()
    }

    /// A/B: switches to the other slot. Returns whether B is now live.
    pub fn ab_toggle(&self) -> Result<bool> {
        let live = self.ab_live_state()?;
        // The lock is not held across the plugin call (`get_info` takes it).
        let (other, b_active) = {
            let mut ab = self.ab.lock();
            (ab.toggle(live), ab.b_active)
        };
        if let Some(other) = other {
            self.set_state_binary(&other);
        }
        Ok(b_active)
    }

    /// A/B: copies the live slot's state to the other slot.
    pub fn ab_copy(&self) -> Result<()> {
        let live = self.ab_live_state()?;
        self.ab.lock().copy_to_other(live);
        Ok(())
    }

    fn ab_live_state(&self) -> Result<Vec<u8>> {
        let live = if self.dead() { Vec::new() } else { self.get_state_binary() };
        if live.is_empty() {
            return Err(anyhow::anyhow!("'{}' has no state to compare", self.plugin_info.name));
        }
        Ok(live)
    }

    /// Applies a Steinberg `.vstpreset` file (its bytes) to a VST3 plugin:
    /// the 'Comp' chunk as component state, 'Cont' as controller state.
    pub fn import_vstpreset(&self, file: &[u8]) -> Result<()> {
        use crate::plugins::processor::vst3::{parse_vstpreset, vstpreset_class_matches, vstpreset_state};
        let class_id = match &self.sandbox_ctl {
            _ if self.dead() => None,
            Some(ctl) => ctl.class_id(), // None unless it hosts a VST3
            None => self.vst3_access.as_ref().map(|a| a.class_id()),
        };
        let class_id = class_id.ok_or_else(|| anyhow::anyhow!("'{}' is not a loaded VST3 plugin", self.plugin_info.name))?;
        let preset = parse_vstpreset(file).map_err(anyhow::Error::msg)?;
        if !vstpreset_class_matches(preset.class_id, &class_id) {
            return Err(anyhow::anyhow!("this preset is for another plugin (class id {})", preset.class_id));
        }
        self.set_state_binary(&vstpreset_state(&preset));
        Ok(())
    }

    /// Get instance info for serialization
    pub fn get_info(&self) -> PluginInstanceInfo {
        let name = self.display_name.read()
            .clone()
            .unwrap_or_else(|| self.plugin_info.name.clone());
        PluginInstanceInfo {
            instance_id: self.instance_id.clone(),
            plugin_id: self.plugin_info.id.clone(),
            name,
            vendor: self.plugin_info.vendor.clone(),
            version: self.plugin_info.version.clone(),
            path: self.plugin_info.path.clone(),
            format: self.plugin_info.format,
            category: self.plugin_info.category.clone(),
            bypassed: self.is_bypassed(),
            // Add-on parameters only (see `refresh_parameters`).
            parameters: if self.plugin_info.format == PluginFormat::Builtin { self.parameters.read().clone() } else { Vec::new() },
            gui_open: match &self.sandbox_ctl {
                Some(ctl) => ctl.editor_open(), // a flag in the shared block
                None => self.gui_open.load(Ordering::Acquire),
            },
            sub_index: self.plugin_info.sub_index,
            mix: f32::from_bits(self.mix.load(Ordering::Relaxed)) * 100.0,
            gain_db: f32::from_bits(self.gain_db.load(Ordering::Relaxed)),
            ab_b: self.ab.lock().b_active,
            isolated: self.isolated,
        }
    }

    /// Rename this plugin instance (display name only; does not affect the plugin file).
    pub fn rename(&self, new_name: String) {
        *self.display_name.write() = if new_name.is_empty() {
            None
        } else {
            Some(new_name)
        };
    }

    /// Set a parameter (by id, in its own min..max range) and forward it to the plugin.
    pub fn set_parameter(&self, param_id: u32, value: f64) {
        let Some((normalized, value_in_range)) = self.store_parameter(param_id, value) else {
            return; // Unknown parameter — no-op
        };
        if self.dead() {
            return;
        }
        if let Some(ctl) = &self.sandbox_ctl {
            // In the listed range: normalized for VST3 / VST2, plain for CLAP.
            return ctl.set_parameter(param_id, value_in_range);
        }
        if self.isolated {
            return; // the child never loaded
        }
        // Forward to the plugin — UI-thread calls, so on the plugin host
        // thread, and without the processor mutex: dragging a slider must
        // not make the audio thread skip blocks.
        match self.plugin_info.format {
            // Controller now, processor via the parameter-change queue on
            // its next block.
            PluginFormat::VST3 => {
                if let Some(access) = self.vst3_access() {
                    on_host(move || access.set_param_normalized(param_id, normalized));
                }
            }
            // VST2 parameters are indexed and always 0..=1.
            PluginFormat::VST => {
                let handle = self.vst2_processor.try_lock_for(STATE_LOCK_TIMEOUT).and_then(|g| g.as_ref().map(|p| p.handle()));
                if let Some(handle) = handle {
                    on_host(move || handle.set_parameter(param_id as i32, normalized as f32));
                }
            }
            // An input event with the next process() call, plain value.
            PluginFormat::CLAP => {
                if let Some(pending) = &self.clap_pending {
                    pending.push(param_id, value_in_range);
                }
            }
            PluginFormat::Builtin => {}
        }
    }

    /// Records `value` (clamped to the parameter's range) as the
    /// parameter's value and, for an add-on, hands it to the audio thread.
    /// Returns (normalized, value in range); `None` for an unknown id.
    fn store_parameter(&self, param_id: u32, value: f64) -> Option<(f64, f64)> {
        {
            let mut params = self.parameters.write();
            if let Some(param) = params.iter_mut().find(|p| p.id == param_id) {
                param.value = value.clamp(param.min, param.max);
                // Add-on: hand the value to the audio thread (see `run_addon`).
                // Add-on param ids are 0..len <= 64 (`check_params`).
                if self.addon.is_some() {
                    self.param_values[param_id as usize].store((param.value as f32).to_bits(), Ordering::Relaxed);
                    self.param_dirty.fetch_or(1 << param_id, Ordering::Release);
                }
                let normalized = if param.max > param.min {
                    (param.value - param.min) / (param.max - param.min)
                } else {
                    0.0
                };
                Some((normalized, param.value))
            } else {
                None
            }
        }
    }

    /// Applies saved parameters (preset, session, autosave). `saved_version`
    /// is the `plugin_version` stored with them, not the current one.
    pub fn restore_parameters(&self, saved_version: Option<&str>, saved: &[crate::domain::preset::PresetParameter]) {
        if let Some(d) = self.addon {
            let pairs = saved.iter().map(|p| (p.id, p.value as f32)).collect();
            for (id, v) in migrated_params(d, saved_version, pairs) {
                self.set_parameter(id, crate::plugins::addons::f(v));
            }
        } else if self.plugin_info.format == PluginFormat::Builtin {
            // Add-on removed: keep what was saved so a re-save loses nothing.
            // (Its "not available" status is set in `new`.)
            *self.parameters.write() = saved
                .iter()
                .map(|p| PluginParameter { id: p.id, name: p.name.clone(), value: p.value, min: p.value, max: p.value, default: p.value })
                .collect();
        }
        // VST3 / VST2 / CLAP: nothing to replay. Their parameters are never
        // saved (see `refresh_parameters`); the binary state restored just
        // before this is the source of truth and must not be fought.
    }

    /// Open the plugin's native GUI editor using the existing VST3 processor.
    ///
    /// This reuses the same VST3 instance used for audio processing, ensuring
    /// that parameter changes in the GUI automatically sync with the audio processor.
    /// Only one GUI window can be open per instance at a time.
    pub fn open_gui(&self) -> Result<()> {
        if self.isolated {
            // Notices a child that died while no audio was running.
            drop(self.protection());
        }
        if self.dead() {
            let fix = if self.isolated { "use \"Restart plugin\"" } else { "remove it and add it again" };
            return Err(anyhow::anyhow!("'{}' crashed and stays bypassed; {fix}", self.plugin_info.name));
        }
        if let Some(ctl) = &self.sandbox_ctl {
            // A top-level window of the child process, on its host thread.
            if ctl.editor_open() {
                return Err(anyhow::anyhow!("GUI window already open for this plugin"));
            }
            return ctl.open_editor(&self.plugin_info.name);
        }
        // Check if GUI is already open
        if self.gui_open.load(Ordering::Acquire) {
            return Err(anyhow::anyhow!("GUI window already open for this plugin"));
        }

        // Set flag to prevent multiple opens
        if self.gui_open.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return Err(anyhow::anyhow!("GUI window already opening"));
        }

        let gui_flag = self.gui_open.clone();
        let crash_protection = self.crash_protection.clone();

        // ── VST3 GUI ─────────────────────────────────────────────────────────
        // Use try_lock_for with a short timeout so the Tauri command thread is
        // never blocked indefinitely when the audio callback holds the mutex.
        {
            // No processor mutex: attaching an editor can take hundreds of
            // ms, and the audio thread's try_lock would fail — dry audio —
            // meanwhile.
            if let Some((controller, reported)) = self.vst3_access.as_ref().map(|a| a.editor()) {
                let plugin_name = self.plugin_info.name.clone();
                let Some(controller) = controller else {
                    gui_flag.store(false, Ordering::Release);
                    return Err(anyhow::anyhow!("Plugin '{}' has no IEditController (GUI not supported)", plugin_name));
                };
                let gui_hwnd    = self.gui_hwnd.clone();
                // Synchronous, on the plugin host thread.
                let result = crash_protection::protected_call(AssertUnwindSafe(|| {
                    crate::plugins::gui::vst3::win::open_gui_window(&controller, reported, &plugin_name, gui_flag.clone(), gui_hwnd)
                }));
                match result {
                    Ok(Ok(())) => return Ok(()),
                    Ok(Err(e)) => {
                        gui_flag.store(false, Ordering::Release);
                        return Err(e);
                    }
                    Err(crash_msg) => {
                        log::error!("Plugin crashed during GUI opening: {}", crash_msg);
                        if let Some(mut prot) = crash_protection.try_lock() {
                            prot.mark_crashed(crash_msg.clone());
                        }
                        // Wait for any partially-started GUI thread to exit before
                        // clearing the flag, so a second open_gui call can't race it.
                        self.request_close_gui(Duration::from_secs(1));
                        gui_flag.store(false, Ordering::Release);
                        return Err(anyhow::anyhow!("Plugin crashed: {}", crash_msg));
                    }
                }
            }
        }

        // ── VST2 GUI ─────────────────────────────────────────────────────────
        {
            // As for VST3: only the handle under the processor mutex; the
            // editor opens on the plugin host thread (gui::vst2).
            let handle = match self.vst2_processor.try_lock_for(std::time::Duration::from_millis(200)) {
                Some(g) => g.as_ref().map(|p| p.editor_handle()),
                None => {
                    gui_flag.store(false, Ordering::Release);
                    return Err(anyhow::anyhow!("VST2 plugin processor busy — try again"));
                }
            };
            if let Some(handle) = handle {
                let plugin_name = self.plugin_info.name.clone();
                let gui_hwnd    = self.gui_hwnd.clone();
                match crate::plugins::gui::vst2::open_vst2_gui(handle, &plugin_name, gui_flag.clone(), gui_hwnd) {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        gui_flag.store(false, Ordering::Release);
                        return Err(e);
                    }
                }
            }
        }
        // ── CLAP GUI ────────────────────────────────────────────────────────────────────
        {
            // Only the GUI handles are taken under the processor mutex: the
            // editor is created on the plugin host thread (CLAP's main thread)
            // and that can take a while — holding the mutex meanwhile would
            // make the audio thread's try_lock fail and play dry audio.
            let handles = match self.clap_processor.try_lock_for(std::time::Duration::from_millis(200)) {
                Some(g) => g.as_ref().map(|p| p.gui_handles()),
                None => {
                    gui_flag.store(false, Ordering::Release);
                    return Err(anyhow::anyhow!("CLAP plugin processor busy — try again"));
                }
            };
            if let Some(handles) = handles {
                let plugin_name = self.plugin_info.name.clone();
                let Some((plugin_raw, gui_raw)) = handles else {
                    gui_flag.store(false, Ordering::Release);
                    return Err(anyhow::anyhow!("'{}' has no CLAP GUI extension", plugin_name));
                };
                let gui_hwnd = self.gui_hwnd.clone();
                let result = crash_protection::protected_call(AssertUnwindSafe(|| {
                    crate::plugins::gui::clap::open_clap_gui(plugin_raw, gui_raw, &plugin_name, gui_flag.clone(), gui_hwnd)
                }));
                match result {
                    Ok(Ok(())) => return Ok(()),
                    Ok(Err(e)) => {
                        gui_flag.store(false, Ordering::Release);
                        return Err(e);
                    }
                    Err(crash_msg) => {
                        log::error!("CLAP plugin crashed during GUI opening: {}", crash_msg);
                        if let Some(mut prot) = crash_protection.try_lock() {
                            prot.mark_crashed(crash_msg.clone());
                        }
                        self.request_close_gui(Duration::from_secs(1));
                        gui_flag.store(false, Ordering::Release);
                        return Err(anyhow::anyhow!("CLAP plugin crashed: {}", crash_msg));
                    }
                }
            }
        }
        // No processor loaded for this plugin (it failed to load).
        self.gui_open.store(false, Ordering::Release);
        let reason = match self.get_crash_status() {
            crash_protection::PluginStatus::Error(e) => e,
            _ => format!("'{}' is not loaded; remove it and add it again", self.plugin_info.name),
        };
        Err(anyhow::anyhow!("Cannot open the editor: {}", reason))
    }
    
    /// Get crash protection status
    pub fn get_crash_status(&self) -> crash_protection::PluginStatus {
        let status = self.protection().status.clone();
        match (&status, self.addon_status()) {
            // Loading is transient, not a failure: the chain shows it as Ok.
            (crash_protection::PluginStatus::Ok, AddonStatus::Error(m)) => crash_protection::PluginStatus::Error(m.to_string()),
            _ => status,
        }
    }
    
    /// Reset crash protection status. A load/availability error stays:
    /// nothing was loaded, so there is nothing to recover.
    pub fn reset_crash_protection(&self) {
        let mut protection = self.protection();
        protection.reset();
        if let Some(e) = &self.load_error {
            protection.status = crash_protection::PluginStatus::Error(e.clone());
        }
    }
    
    /// The crash state, with a native fault the audio thread flagged
    /// (`fault_code`) written into it — that thread only sets the atomic.
    fn protection(&self) -> parking_lot::MutexGuard<'_, crash_protection::CrashProtection> {
        let mut protection = self.crash_protection.lock();
        let mut code = self.fault_code.load(Ordering::Acquire);
        if let Some(ctl) = self.sandbox_ctl.as_ref().filter(|_| code == 0) {
            // The audio thread flags a dead child on its next block; with
            // no stream running (or a crash in the editor) this poll does.
            if let Some(exit) = ctl.exit_code() {
                code = if exit == 0 { CHILD_GONE } else { exit };
                self.fault_code.store(code, Ordering::Release);
                self.crash_notice_pending.store(true, Ordering::Release);
            }
        }
        if code != 0 && !protection.native_fault {
            if self.isolated {
                // Not `mark_native_fault`: the fault was in another process,
                // and the plugin can be started again.
                protection.native_fault = true;
                protection.mark_crashed(format!(
                    "plugin crashed (isolated) — app unaffected. Its process ended with code {code:#010X}; use \"Restart plugin\" to bring it back with its settings"
                ));
            } else {
                protection.mark_native_fault(code);
            }
        }
        protection
    }
}

impl Drop for PluginInstance {
    fn drop(&mut self) {
        // If GUI teardown gets stuck, leaking processors is safer than dropping
        // while plugin UI threads may still execute through freed code/vtables.
        // The same goes for a plugin that faulted: its teardown would run
        // more of its code on undefined state.
        let gui_closed = self.request_close_gui(Duration::from_secs(3));
        // Isolated: nothing of the plugin is in this process. Dropping the
        // sandbox (with the fields, below) asks the child to quit and kills
        // it if it has not within 5 s — dead, hung or editor open alike.
        if self.sandbox_ctl.is_none() && (!gui_closed || self.dead()) {
            log::error!("Plugin GUI still open or plugin faulted; skipping processor teardown to avoid heap corruption");
            // Safety fallback: leaking the processor is better than dropping it
            // while plugin GUI thread is still alive (can trigger heap corruption).
            if let Some(proc) = self.vst3_processor.lock().take() {
                std::mem::forget(proc);
            }
            std::mem::forget(self.vst3_access.take()); // its drop would Release into the plugin
            if let Some(proc) = self.vst2_processor.lock().take() {
                std::mem::forget(proc);
            }
            if let Some(proc) = self.clap_processor.lock().take() {
                std::mem::forget(proc);
            }
            if let Some(proc) = self.addon_proc.get_mut().take() {
                std::mem::forget(proc);
            }
        }

        // Clean drop = clean shutdown for this plugin's crash marker (see
        // crash_marker docs) — a native crash never reaches here at all,
        // which is exactly how the marker tells the two apart on next launch.
        // Cleared only after terminate() (the processor's drop, inline on
        // the host thread), so a crash inside it is still attributed.
        drop(self.vst3_processor.get_mut().take());
        if self.plugin_info.format == PluginFormat::VST3 && !self.isolated {
            crate::core::crash_marker::mark_inactive(&self.plugin_info.path);
        }
    }
}

/// `AddonStatus` in one word so the audio thread publishes it without a lock
/// or allocation: bits 62-63 kind (0 Ok, 1 Loading, 2 Error, 3 fixed
/// "add-on error" with no pointer), 48-61 message length, 0-47 message
/// pointer. A message whose pointer or length doesn't fit becomes kind 3.
fn pack_status(s: AddonStatus) -> u64 {
    match s {
        AddonStatus::Ok => 0,
        AddonStatus::Loading => 1 << 62,
        AddonStatus::Error(m) => {
            let (ptr, len) = (m.as_ptr() as u64, m.len() as u64);
            if ptr >> 48 != 0 || len >> 14 != 0 {
                return 3 << 62;
            }
            (2 << 62) | (len << 48) | ptr
        }
    }
}

fn unpack_status(v: u64) -> AddonStatus {
    match v >> 62 {
        1 => AddonStatus::Loading,
        2 => {
            let (ptr, len) = ((v & ((1 << 48) - 1)) as *const u8, ((v >> 48) & 0x3fff) as usize);
            // SAFETY: a kind-2 word is only ever written by `pack_status`, from a
            // `&'static str` (pointer and length of a live, valid UTF-8 static),
            // so rebuilding it is sound. The pointer goes through an integer and
            // back with `as` casts, which relies on exposed provenance.
            AddonStatus::Error(unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(ptr, len)) })
        }
        3 => AddonStatus::Error("add-on error"),
        _ => AddonStatus::Ok,
    }
}

/// Splits job indices into (sequential, parallel) groups: flagged jobs go
/// in `sequential` unless `parallel_vst3` is true, in which case every job
/// goes in `parallel`. The loader always passes false (see
/// `load_plugins_parallel_results`).
fn split_load_groups(is_vst3: &[bool], parallel_vst3: bool) -> (Vec<usize>, Vec<usize>) {
    let mut sequential = Vec::new();
    let mut parallel = Vec::new();
    for (idx, &vst3) in is_vst3.iter().enumerate() {
        if vst3 && !parallel_vst3 {
            sequential.push(idx);
        } else {
            parallel.push(idx);
        }
    }
    (sequential, parallel)
}

/// Waits (bounded) until `arc` is referenced only by the caller, i.e. the
/// audio thread has finished the block that was using the chain snapshot it
/// came from. arc-swap converts readers' outstanding debts into real
/// references during `store`/`swap`, so `strong_count` sees them.
fn wait_until_unshared<T>(arc: &Arc<T>) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while Arc::strong_count(arc) > 1 {
        if Instant::now() >= deadline {
            log::warn!("Removed plugin chain entry still referenced after 1 s; dropping anyway");
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Manager for all plugin instances — lock-free RCU for audio processing.
pub struct PluginInstanceManager {
    instances: ArcSwap<Vec<Arc<PluginInstance>>>,
    modify_lock: Mutex<()>,
    /// Sample rate the current chain was created with (None = no plugin
    /// loaded yet). Block size isn't tracked: every processor already
    /// chunks to the max block it was prepared with.
    prepared_rate: Mutex<Option<f64>>,
}

impl PluginInstanceManager {
    pub fn new() -> Self {
        Self {
            instances: ArcSwap::from_pointee(Vec::new()),
            modify_lock: Mutex::new(()),
            prepared_rate: Mutex::new(None),
        }
    }

    /// Load a plugin and create an instance.
    ///
    /// `sample_rate` / `block_size` are forwarded to the VST3 processor for
    /// `setupProcessing`, matching LightHost's `graph.getSampleRate()` /
    /// `graph.getBlockSize()` passed to `createPluginInstance`.
    pub fn load_plugin(&self, plugin_info: PluginInfo, sample_rate: f64, block_size: usize) -> Result<String> {
        let instance = Arc::new(PluginInstance::new(plugin_info, sample_rate, block_size)?);
        let instance_id = instance.instance_id().to_string();
        let _guard = self.modify_lock.lock();
        *self.prepared_rate.lock() = Some(sample_rate);
        let current = self.instances.load();
        let mut list = (**current).clone();
        list.push(instance);
        self.instances.store(Arc::new(list));
        Ok(instance_id)
    }

    /// Load many plugins for preset/session restore. Preserves chain order.
    ///
    /// VST3, VST2 and CLAP plugins are created one at a time on the plugin
    /// host thread; add-ons are created in parallel on Rayon. `parallel_vst3`
    /// (`ConfigManager::get_parallel_vst3_loading`) is kept so the saved
    /// setting survives, but no longer changes anything — see below.
    ///
    /// Return value aligns 1:1 with `infos`: `Ok(id)` on success, `Err` when
    /// that plugin failed to construct (same semantics as skipping a failed
    /// `load_plugin` in a loop).
    ///
    /// Why not parallel: JUCE (and other frameworks) bind their message
    /// thread to the thread that creates the plugin, and every later editor
    /// or controller call must come from that thread — the plugin host
    /// thread (see core::host_thread). Creating plugins on Rayon workers
    /// would split that identity (the Xvox/Clear crashes), and a worker
    /// waiting on the busy host thread in `on_host` would deadlock.
    pub fn load_plugins_parallel_results(
        &self,
        // Each with its saved "isolated" flag.
        infos: Vec<(PluginInfo, bool)>,
        sample_rate: f64,
        block_size: usize,
        parallel_vst3: bool,
    ) -> Vec<Result<String, Error>> {
        let n = infos.len();
        if n == 0 {
            return Vec::new();
        }
        *self.prepared_rate.lock() = Some(sample_rate);
        if n == 1 {
            let (info, isolated) = infos.into_iter().next().unwrap();
            let name = info.name.clone();
            let result = match PluginInstance::new_with(info, sample_rate, block_size, isolated) {
                Ok(p) => {
                    let arc = Arc::new(p);
                    let id = arc.instance_id().to_string();
                    let _guard = self.modify_lock.lock();
                    let current = self.instances.load();
                    let mut list = (**current).clone();
                    list.push(arc);
                    self.instances.store(Arc::new(list));
                    Ok(id)
                }
                Err(e) => Err(e),
            };
            // See the multi-plugin path below for why this is a separate
            // event from the ones `fetchChain()` reacts to.
            crate::app_events::emit_plugin_chain_changed("restore_progress", Some(&name));
            return vec![result];
        }

        #[derive(Clone)]
        struct Job {
            idx: usize,
            info: PluginInfo,
            isolated: bool,
            /// Not a built-in: must be created on the plugin host thread.
            on_host: bool,
        }

        let jobs: Vec<Job> = infos
            .into_iter()
            .enumerate()
            .map(|(idx, (info, isolated))| {
                let on_host = info.format != PluginFormat::Builtin;
                Job { idx, info, isolated, on_host }
            })
            .collect();

        let mut slots: Vec<Option<Result<Arc<PluginInstance>, Error>>> = (0..n).map(|_| None).collect();

        // Progress feedback for the frontend's "Preparing plugins... N/total"
        // indicator. The manager's own instance list (what `fetchChain()`
        // reads) only gets these plugins appended once the WHOLE batch below
        // finishes, so it can't show incremental progress on its own — a
        // sequentially-loaded heavy VST3 (e.g. a plugin that loads its own
        // multi-second ML model in initialize()) would otherwise leave the
        // restore screen looking frozen for its entire load time. This event
        // fires per-plugin, independently of the batch commit, specifically
        // so the frontend can count it live instead of waiting.
        let needs_host: Vec<bool> = jobs.iter().map(|j| j.on_host).collect();
        // Every VST3/VST2/CLAP plugin is created here, on the plugin host
        // thread, whatever `parallel_vst3` says: JUCE binds its message
        // thread to the thread that creates the plugin (an editor/controller
        // driven from any other thread crashes: Xvox, Clear), and CLAP
        // init/activate are main-thread calls. Only add-ons go to Rayon —
        // a worker creating a plugin would wait on this (busy) thread in
        // `on_host` and deadlock. See the doc comment above.
        let _ = parallel_vst3;
        let (sequential_idx, parallel_idx) = split_load_groups(&needs_host, false);

        for &idx in &sequential_idx {
            let j = &jobs[idx];
            slots[j.idx] = Some(PluginInstance::new_with(j.info.clone(), sample_rate, block_size, j.isolated).map(Arc::new));
            crate::app_events::emit_plugin_chain_changed("restore_progress", Some(&j.info.name));
        }

        let parallel_jobs: Vec<Job> = parallel_idx.iter().map(|&idx| jobs[idx].clone()).collect();
        if !parallel_jobs.is_empty() {
            let filled: Vec<(usize, Result<Arc<PluginInstance>, Error>)> = parallel_jobs
                .into_par_iter()
                .map(|j| {
                    let idx = j.idx;
                    let name = j.info.name.clone();
                    let r = PluginInstance::new_with(j.info, sample_rate, block_size, j.isolated).map(Arc::new);
                    crate::app_events::emit_plugin_chain_changed("restore_progress", Some(&name));
                    (idx, r)
                })
                .collect();
            for (idx, r) in filled {
                slots[idx] = Some(r);
            }
        }

        let mut to_extend = Vec::new();
        let mut out = Vec::with_capacity(n);
        for (i, slot) in slots.into_iter().enumerate() {
            let r = slot.unwrap_or_else(|| Err(anyhow::anyhow!("internal: empty plugin slot {}", i)));
            match r {
                Ok(arc) => {
                    let id = arc.instance_id().to_string();
                    to_extend.push(arc);
                    out.push(Ok(id));
                }
                Err(e) => out.push(Err(e)),
            }
        }

        let _guard = self.modify_lock.lock();
        let current = self.instances.load();
        let mut list = (**current).clone();
        list.extend(to_extend);
        self.instances.store(Arc::new(list));
        out
    }

    /// Remove a plugin instance
    pub fn remove_instance(&self, instance_id: &str) -> Result<()> {
        // Proactively close GUI before removal to prevent teardown races.
        if let Some(inst) = self.get_instance(instance_id) {
            if inst.gui_open.load(Ordering::Acquire)
                && !inst.request_close_gui(Duration::from_secs(3))
            {
                return Err(anyhow::anyhow!(
                    "Cannot remove plugin: GUI did not close in time"
                ));
            }
        }

        // Extract the Arc while holding the modify lock, but do NOT drop it
        // inside the lock. PluginInstance::drop() can block waiting for GUI
        // cleanup if a window was just closed.
        let instance = {
            let _guard = self.modify_lock.lock();
            let current = self.instances.load();
            let mut list = (**current).clone();
            let pos = list
                .iter()
                .position(|i| i.instance_id() == instance_id)
                .ok_or_else(|| anyhow::anyhow!("Instance not found: {}", instance_id))?;
            let inst = list.remove(pos);
            self.instances.store(Arc::new(list));
            log::info!("Removed plugin instance: {}", instance_id);
            inst
            // modify lock drops here
        };
        // PluginInstance::drop() runs here, outside the lock — and only
        // after the audio thread has let go of the old chain snapshot, so
        // the drop (file I/O, GUI wait, plugin teardown) never lands on it.
        wait_until_unshared(&instance);
        drop(instance);
        Ok(())
    }

    /// Total delay the chain adds, in samples (plugins run in series).
    pub fn chain_latency_samples(&self) -> u32 {
        self.instances.load().iter().map(|i| i.latency_samples()).sum()
    }

    /// Get all instances
    pub fn get_instances(&self) -> Vec<PluginInstanceInfo> {
        self.instances
            .load()
            .iter()
            .map(|i| i.get_info())
            .collect()
    }

    /// Get all instances as their `Arc` handles, preserving chain order.
    /// Lets callers pair each instance with its `PluginInstanceInfo` by index
    /// (single pass) instead of looking each one up again by id.
    pub fn get_instances_arc(&self) -> Vec<Arc<PluginInstance>> {
        (**self.instances.load()).clone()
    }

    pub fn get_crash_statuses(&self) -> Vec<(String, crash_protection::PluginStatus)> {
        self.instances
            .load()
            .iter()
            .map(|i| {
                if i.crash_notice_pending.swap(false, Ordering::AcqRel) {
                    crate::app_events::emit_plugin_chain_changed("crash_limit_exceeded", Some(i.instance_id()));
                }
                (i.instance_id().to_string(), i.get_crash_status())
            })
            .collect()
    }

    /// Get specific instance
    pub fn get_instance(&self, instance_id: &str) -> Option<Arc<PluginInstance>> {
        self.instances
            .load()
            .iter()
            .find(|i| i.instance_id() == instance_id)
            .cloned()
    }

    /// Process stereo audio in-place through the entire plugin chain.
    ///
    /// Mirrors LightHost's `loadActivePlugins` graph routing:
    ///   INPUT → (non-bypassed) plugin 1 → plugin 2 → … → OUTPUT
    /// Real-time safety: 100% Lock-Free RCU pointer load (O(1), ~2-5ns).
    /// Audio thread NEVER blocks, waits, or drops audio due to UI operations.
    #[inline(always)]
    pub fn process_chain_stereo(&self, left: &mut [f32], right: &mut [f32]) {
        let instances = self.instances.load();
        for instance in instances.iter() {
            instance.process_stereo(left, right);
        }
        crate::plugins::core::transport::advance(left.len().min(right.len()));
    }

    /// Re-creates every plugin at `sample_rate` when the chain was prepared
    /// at a different one — plugins bake the rate in at load (VST3
    /// `setupProcessing`, VST2 `effSetSampleRate`, CLAP `activate`, built-in
    /// coefficients). Keeps order, bypass, display name, parameters and
    /// binary state. Returns whether a reload happened.
    ///
    /// Plugins are created one at a time on the calling thread (same as a
    /// sequential session restore); a plugin that fails to load at the new
    /// rate is dropped from the chain with a warning.
    // ponytail: full reload rather than per-format re-setup — one code path
    // that is correct for all four formats; add in-place re-setup if reload
    // time on large chains becomes a complaint.
    pub fn reprepare_if_rate_changed(&self, sample_rate: f64, block_size: usize) -> bool {
        let _guard = self.modify_lock.lock();
        {
            let mut prepared = self.prepared_rate.lock();
            if self.instances.load().is_empty() {
                *prepared = Some(sample_rate);
                return false;
            }
            if *prepared == Some(sample_rate) {
                return false;
            }
            *prepared = Some(sample_rate);
        }

        let old_list = self.instances.load_full();
        let mut new_list = Vec::with_capacity(old_list.len());
        for old in old_list.iter() {
            match old.recreate(sample_rate, block_size, old.isolated) {
                Ok(fresh) => new_list.push(Arc::new(fresh)),
                Err(e) => log::warn!("Reload at {sample_rate} Hz dropped '{}': {e}", old.plugin_info.name),
            }
        }

        let old = self.instances.swap(Arc::new(new_list));
        drop(old_list);
        wait_until_unshared(&old);
        drop(old);
        log::info!("Plugin chain reloaded at {sample_rate} Hz");
        true
    }

    /// Re-creates one plugin in place — in its own process (`isolated`) or
    /// in this one — keeping its position, settings and state. Also how an
    /// isolated plugin whose process died is started again ("Restart
    /// plugin"): its last known state comes from `get_state_binary`'s
    /// fallback. Returns the new instance id.
    pub fn set_isolated(&self, instance_id: &str, isolated: bool, sample_rate: f64, block_size: usize) -> Result<String> {
        let old = self.get_instance(instance_id).ok_or_else(|| anyhow::anyhow!("Instance not found: {}", instance_id))?;
        if old.plugin_info.format == PluginFormat::Builtin {
            return Err(anyhow::anyhow!("'{}' is part of the app and cannot be isolated", old.plugin_info.name));
        }
        // Built before the swap, outside the modify lock: loading can take
        // many seconds, and the old instance keeps playing meanwhile.
        let fresh = Arc::new(old.recreate(sample_rate, block_size, isolated)?);
        let new_id = fresh.instance_id().to_string();
        let old = {
            let _guard = self.modify_lock.lock();
            let mut list = (**self.instances.load()).clone();
            let pos = position_of(&list, instance_id)?;
            let old = std::mem::replace(&mut list[pos], fresh);
            self.instances.store(Arc::new(list));
            old
        };
        // Dropped here, once the audio thread has let go of it.
        wait_until_unshared(&old);
        drop(old);
        log::info!("Plugin instance {instance_id} re-created as {new_id} (isolated: {isolated})");
        Ok(new_id)
    }

    /// Clear all instances
    pub fn clear(&self) {
        let old = {
            let _guard = self.modify_lock.lock();
            self.instances.swap(Arc::new(Vec::new()))
        };
        // Same reason as remove_instance: drop here, never on the audio thread.
        // The reader holds the old Vec (not each instance), so wait on it.
        wait_until_unshared(&old);
        drop(old);
    }

    /// Moves `instance_id` to `to_index`. The id is resolved under the
    /// modify lock, so a chain change since the UI's snapshot can't move
    /// the wrong plugin.
    pub fn reorder(&self, instance_id: &str, to_index: usize) -> Result<()> {
        let _guard = self.modify_lock.lock();
        let current = self.instances.load();
        let mut list = (**current).clone();
        let len = list.len();
        let from_index = position_of(&list, instance_id)?;
        if to_index >= len {
            return Err(anyhow::anyhow!("Index out of bounds: to={}, len={}", to_index, len));
        }
        let item = list.remove(from_index);
        list.insert(to_index, item);
        self.instances.store(Arc::new(list));
        log::info!("Reordered plugin chain: {} -> {}", from_index, to_index);
        Ok(())
    }

    /// Swaps two instances, resolved by id under the modify lock.
    pub fn swap(&self, first_id: &str, second_id: &str) -> Result<()> {
        let _guard = self.modify_lock.lock();
        let current = self.instances.load();
        let mut list = (**current).clone();
        let first_index = position_of(&list, first_id)?;
        let second_index = position_of(&list, second_id)?;
        if first_index == second_index {
            return Ok(());
        }
        list.swap(first_index, second_index);
        self.instances.store(Arc::new(list));
        log::info!("Swapped plugin chain: {} <-> {}", first_index, second_index);
        Ok(())
    }
}

impl Default for PluginInstanceManager {
    fn default() -> Self {
        Self::new()
    }
}


fn position_of(list: &[Arc<PluginInstance>], instance_id: &str) -> Result<usize> {
    list.iter()
        .position(|i| i.instance_id() == instance_id)
        .ok_or_else(|| anyhow::anyhow!("Instance not found: {}", instance_id))
}

/// User-facing status text for a plugin whose processor failed to load.
fn load_error_message(info: &PluginInfo, err: &str) -> String {
    if !std::path::Path::new(&info.path).exists() {
        format!(
            "'{}' is not installed (file not found: {}), reinstall it; settings are kept",
            info.name, info.path
        )
    } else {
        format!("'{}' failed to load: {} — passing audio through", info.name, err)
    }
}

/// Runs `f` on the plugin host thread — every VST3 call but process() is a
/// UI-thread call, and the UI thread is the one that created the plugin —
/// and waits for it. Inline when already there.
fn on_host<'a, R: Send + 'static>(f: impl FnOnce() -> R + Send + 'a) -> R {
    let f: Box<dyn FnOnce() -> R + Send + 'a> = Box::new(f);
    // SAFETY: run_blocking returns only after the job has run (or been
    // dropped unrun), so whatever `f` borrows outlives it.
    let f: Box<dyn FnOnce() -> R + Send + 'static> = unsafe { std::mem::transmute(f) };
    crate::core::host_thread::run_blocking(f)
}

/// Process-unique instance id suffix (a counter — ids only need to be
/// unique within one run; presets identify plugins by path, not by id).
fn next_instance_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!("{:016x}", COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// Saved `(id, value)` pairs brought up to the add-on's current version.
/// Non-numeric or missing saved version counts as 1.
fn migrated_params(d: &AddonDescriptor, saved_version: Option<&str>, mut saved: Vec<(u32, f32)>) -> Vec<(u32, f32)> {
    let from = saved_version.and_then(|v| v.parse::<u32>().ok()).unwrap_or(1);
    if let (true, Some(migrate)) = (from < d.version, d.migrate) {
        migrate(from, &mut saved);
    }
    saved
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn on_host_runs_borrowing_work_on_the_host_thread() {
        let caller = std::thread::current().id();
        let mut seen = Vec::new();
        let host = on_host(|| {
            seen.push(1); // borrows a caller local
            std::thread::current().id()
        });
        assert_eq!(seen, [1]);
        assert_ne!(host, caller);
        assert_eq!(host, crate::core::host_thread::run_blocking(|| std::thread::current().id()));
    }

    #[test]
    fn reorder_and_swap_follow_ids_not_stale_indices() {
        let manager = PluginInstanceManager::new();
        let info = compressor().plugin_info.clone();
        let a = manager.load_plugin(info.clone(), 48_000.0, 512).unwrap();
        let b = manager.load_plugin(info.clone(), 48_000.0, 512).unwrap();
        let c = manager.load_plugin(info, 48_000.0, 512).unwrap();
        // The UI saw [a, b, c]; `a` was removed before its "move b" arrived.
        manager.remove_instance(&a).unwrap();
        manager.reorder(&b, 1).unwrap();
        let ids = |m: &PluginInstanceManager| m.get_instances().into_iter().map(|i| i.instance_id).collect::<Vec<_>>();
        assert_eq!(ids(&manager), [c.clone(), b.clone()]);
        manager.swap(&b, &c).unwrap();
        assert_eq!(ids(&manager), [b.clone(), c]);
        assert!(manager.reorder(&a, 0).is_err(), "removed plugin");
    }

    #[test]
    fn missing_plugin_file_shows_a_reinstall_error() {
        let info = PluginInfo {
            name: "Gone".into(),
            path: "C:/definitely/not/here/Gone.dll".into(),
            format: PluginFormat::VST, // VST3 would touch the real crash-marker file
            ..compressor().plugin_info.clone()
        };
        let inst = PluginInstance::new(info, 48_000.0, 512).unwrap();
        match inst.get_crash_status() {
            crash_protection::PluginStatus::Error(e) => assert!(e.contains("not installed"), "{e}"),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    fn compressor() -> Arc<PluginInstance> {
        let info = PluginInfo {
            id: "builtin::compressor".into(),
            name: "Compressor".into(),
            vendor: String::new(),
            version: String::new(),
            path: relight_addon_compressor::ID.into(),
            format: PluginFormat::Builtin,
            category: String::new(),
            sub_index: 0,
        };
        Arc::new(PluginInstance::new(info, 48_000.0, 512).unwrap())
    }

    #[test]
    fn builtin_that_cannot_run_at_this_rate_reports_error_and_passes_audio_through() {
        let info = PluginInfo {
            path: relight_addon_deep_filter::ID.into(),
            format: PluginFormat::Builtin,
            ..compressor().plugin_info.clone()
        };
        // 4 kHz: below what the add-on's resampler accepts (44.1 kHz runs resampled).
        let inst = PluginInstance::new(info, 4_000.0, 512).unwrap();
        assert!(matches!(inst.get_crash_status(), crash_protection::PluginStatus::Error(_)));
        let (mut l, mut r) = (vec![0.25f32; 32], vec![-0.25f32; 32]);
        inst.process_stereo(&mut l, &mut r);
        assert_eq!((l[31], r[31]), (0.25, -0.25));
        assert!(matches!(inst.get_crash_status(), crash_protection::PluginStatus::Error(_)), "status must survive processing");
    }

    #[test]
    fn unknown_addon_says_unavailable_and_reset_keeps_it() {
        let info = PluginInfo { path: "builtin::gone".into(), ..compressor().plugin_info.clone() };
        let inst = PluginInstance::new(info, 44_100.0, 512).unwrap();
        let status = |i: &PluginInstance| match i.get_crash_status() {
            crash_protection::PluginStatus::Error(e) => e,
            s => format!("{s:?}"),
        };
        let want = "add-on 'builtin::gone' is not available in this version";
        assert_eq!(status(&inst), want, "not a sample-rate problem");
        inst.reset_crash_protection();
        assert_eq!(status(&inst), want, "reset must not clear an availability error");
    }

    struct FakeAddon(Arc<AtomicU32>);
    impl AddonProcessor for FakeAddon {
        fn process(&mut self, _: &mut [f32], _: &mut [f32], m: &mut [f32]) {
            m.fill(0.0);
        }
        fn set_parameter(&mut self, _: u32, _: f32) {}
        fn status(&self) -> AddonStatus {
            match self.0.load(Ordering::Relaxed) {
                0 => AddonStatus::Loading,
                1 => AddonStatus::Ok,
                _ => AddonStatus::Error("noise suppressor worker stopped unexpectedly"),
            }
        }
    }

    #[test]
    fn status_packing_round_trips_without_recursing() {
        for st in [AddonStatus::Ok, AddonStatus::Loading, AddonStatus::Error("model failed to load")] {
            assert_eq!(unpack_status(pack_status(st)), st);
        }
        let long: &'static str = Box::leak("x".repeat(1 << 14).into_boxed_str());
        assert_eq!(unpack_status(pack_status(AddonStatus::Error(long))), AddonStatus::Error("add-on error"));
        assert_eq!(unpack_status(3 << 62), AddonStatus::Error("add-on error"));
    }

    #[test]
    fn deep_filter_worker_panic_shows_error() {
        let code = Arc::new(AtomicU32::new(0));
        let inst = compressor();
        *inst.addon_proc.lock() = Some(Box::new(FakeAddon(Arc::clone(&code))));
        let (mut l, mut r) = (vec![0.0f32; 32], vec![0.0f32; 32]);
        inst.process_stereo(&mut l, &mut r);
        assert_eq!(inst.addon_status(), AddonStatus::Loading);
        assert!(matches!(inst.get_crash_status(), crash_protection::PluginStatus::Ok), "loading is not a crash");
        code.store(1, Ordering::Relaxed);
        inst.process_stereo(&mut l, &mut r);
        assert_eq!(inst.addon_status(), AddonStatus::Ok);
        code.store(2, Ordering::Relaxed); // the worker panicked
        inst.process_stereo(&mut l, &mut r);
        match inst.get_crash_status() {
            crash_protection::PluginStatus::Error(e) => assert_eq!(e, "noise suppressor worker stopped unexpectedly"),
            s => panic!("status {s:?}"),
        }
    }

    #[test]
    fn scope_shows_the_plugin_input_and_output_levels() {
        let inst = compressor();
        inst.set_parameter(4, 12.0); // +12 dB makeup, signal stays under threshold
        let (mut l, mut r) = (vec![0.1f32; 480], vec![0.1f32; 480]);
        inst.process_stereo(&mut l, &mut r);
        let snap = inst.scope_snapshot();
        assert_eq!(snap.len(), 1);
        assert!((snap[0].0 - 0.1).abs() < 1e-3, "pre {}", snap[0].0);
        assert!((snap[0].1 - 0.398).abs() < 0.01, "post {}", snap[0].1);
    }

    #[test]
    fn every_addon_loads_and_processes() {
        let mut s = 12345u32;
        for d in crate::plugins::addons::ADDONS {
            let info = crate::plugins::addons::plugin_info(d);
            let inst = PluginInstance::new(info, 48_000.0, 480).unwrap();
            // Sentinels: values each add-on's real meters cannot take (vad 0..=1, in_db <= -6,
            // limiter_gr_db >= 0), so the per-add-on asserts below prove the meter was published.
            inst.meter_values[0].store((-1.0f32).to_bits(), Ordering::Relaxed);
            inst.meter_values[1].store(1.0f32.to_bits(), Ordering::Relaxed); // gate_db is always <= 0
            inst.meter_values[2].store(1.0f32.to_bits(), Ordering::Relaxed); // compressor out_db is always <= 0
            for _ in 0..200 {
                let mut noise = || {
                    (0..480).map(|_| { s = s.wrapping_mul(1664525).wrapping_add(1013904223); (s >> 8) as f32 / 16_777_216.0 - 0.5 }).collect::<Vec<f32>>()
                };
                let (mut l, mut r) = (noise(), noise());
                inst.process_stereo(&mut l, &mut r);
                assert!(l.iter().chain(&r).all(|v| v.is_finite()), "{}", d.id);
            }
            let want = match d.id {
                "builtin::noise_suppressor" | "builtin::deep_filter" => 960, // deep_filter: 960 + n − gcd(n, 480), no margin at n = 480
                "builtin::voice" => 72, // limiter lookahead, 1.5 ms
                _ => 0,
            };
            assert_eq!(inst.latency_samples(), want, "{}", d.id);
            match d.id {
                "builtin::noise_suppressor" => {
                    let meters = inst.addon_meters();
                    assert_eq!(meters.len(), 2, "{}", d.id);
                    assert!((0.0..=1.0).contains(&meters[0]), "{}: vad {} never published", d.id, meters[0]);
                    assert!(meters[1].is_finite() && meters[1] <= 0.0, "{}: gate_db {}", d.id, meters[1]);
                }
                "builtin::deep_filter" => {
                    let meters = inst.addon_meters();
                    assert_eq!(meters.len(), 1, "{}", d.id);
                    assert!((0.0..=1.0).contains(&meters[0]), "{}: vad {} never published", d.id, meters[0]);
                }
                "builtin::compressor" => {
                    let m = inst.addon_meters();
                    assert_eq!(m.len(), 3, "{}", d.id);
                    assert!(m[0] <= -6.0, "{}: in_db {} never published", d.id, m[0]);
                    assert!(m[1].is_finite() && m[1] >= 0.0 && m[1] != 1.0, "{}: gr_db {}", d.id, m[1]);
                    assert!(m[2] <= 0.0, "{}: out_db {} never published", d.id, m[2]);
                }
                "builtin::voice" => {
                    let m = inst.addon_meters();
                    assert_eq!(m.len(), 2, "{}", d.id); // limiter and gate reduction, dB
                    assert!(m[0].is_finite() && m[0] >= 0.0, "{}: limiter_gr_db {} never published", d.id, m[0]);
                }
                other => panic!("no meter check for {other}"),
            }
        }
    }

    #[test]
    fn chain_latency_sums_the_plugins_bypassed_or_not() {
        let manager = PluginInstanceManager::new();
        let ns = PluginInfo {
            path: relight_addon_noise_suppressor::ID.into(),
            ..compressor().plugin_info.clone()
        };
        let ns_id = manager.load_plugin(ns, 48_000.0, 512).unwrap();
        manager.load_plugin(compressor().plugin_info.clone(), 48_000.0, 512).unwrap();
        assert_eq!(manager.chain_latency_samples(), 960); // noise suppressor: 2 RNNoise frames
        // A bypassed plugin delays its dry signal by its latency.
        manager.get_instance(&ns_id).unwrap().set_bypassed(true);
        assert_eq!(manager.chain_latency_samples(), 960);
    }

    #[test]
    fn get_state_falls_back_to_last_known_state_when_live_read_is_unavailable() {
        let inst = compressor();
        *inst.last_state.write() = Some(vec![1, 2, 3]);
        assert_eq!(inst.get_state_binary(), vec![1, 2, 3]);
    }

    fn noise_suppressor() -> Arc<PluginInstance> {
        let info = crate::plugins::addons::plugin_info(&relight_addon_noise_suppressor::ADDON);
        Arc::new(PluginInstance::new(info, 48_000.0, 512).unwrap())
    }

    #[test]
    fn set_parameter_never_needs_the_processor_lock() {
        let inst = compressor();
        let guard = inst.addon_proc.lock();
        inst.set_parameter(4, 30.0); // Makeup Gain +30 dB
        drop(guard);

        // 0.001 is far below threshold → output = input × makeup (≈31.6×).
        let (mut l, mut r) = (vec![0.001f32; 64], vec![0.001f32; 64]);
        inst.process_stereo(&mut l, &mut r);
        assert!(l[63] > 0.02, "makeup gain never reached the processor: {}", l[63]);
    }

    #[test]
    fn latency_and_meters_read_without_the_lock() {
        let inst = noise_suppressor();
        let _guard = inst.addon_proc.lock();
        assert_eq!(inst.latency_samples(), 960);
        assert_eq!(inst.addon_meters().len(), 2);
    }

    #[test]
    fn knob_moves_never_skip_an_addon_block() {
        let inst = compressor();
        inst.set_parameter(4, 12.0);
        let (mut l, mut r) = (vec![0.1f32; 4800], vec![0.1f32; 4800]);
        inst.process_stereo(&mut l, &mut r); // 100 ms warm-up: envelope settles below threshold

        let start = Arc::new(std::sync::Barrier::new(2));
        let knob = {
            let (inst, start) = (Arc::clone(&inst), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                for i in 0..10_000 {
                    inst.set_parameter(4, 6.0 + (i % 25) as f64); // makeup ∈ [6, 30] dB
                }
            })
        };
        let (lo, hi) = (0.1 * 10f32.powf(6.0 / 20.0), 0.1 * 10f32.powf(30.0 / 20.0));
        start.wait();
        for block in 0..2_000 {
            let (mut l, mut r) = ([0.1f32; 64], [0.1f32; 64]);
            inst.process_stereo(&mut l, &mut r);
            assert!(l.iter().chain(&r).all(|v| (lo..=hi).contains(v)), "block {block} skipped the add-on: {l:?}");
        }
        knob.join().unwrap();
    }

    #[test]
    fn unbypass_does_not_replay_stale_audio() {
        let inst = noise_suppressor();
        inst.set_parameter(0, 0.0); // mix 0: dry path only
        for _ in 0..4 {
            let (mut l, mut r) = ([0.5f32; 256], [0.5f32; 256]);
            inst.process_stereo(&mut l, &mut r);
        }
        inst.set_bypassed(true);
        inst.set_bypassed(false);
        let (mut out_l, mut out_r) = (Vec::new(), Vec::new());
        for _ in 0..4 {
            let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
            inst.process_stereo(&mut l, &mut r);
            out_l.extend(l);
            out_r.extend(r);
        }
        let stale = out_l.iter().chain(&out_r).filter(|&&v| v != 0.0).count();
        assert_eq!(stale, 0, "{stale} of 2048 samples replayed pre-bypass audio");
    }

    #[test]
    fn bypass_toggle_crossfades_instead_of_cutting() {
        let inst = compressor();
        inst.set_parameter(4, 12.0); // +12 dB makeup: wet = 0.398 for dry = 0.1
        run(&inst, 0.1, 40);
        let wet = *run(&inst, 0.1, 1).last().unwrap();
        assert!((wet - 0.398).abs() < 0.01, "{wet}");
        // One L sample per frame across a block boundary-heavy stretch.
        let left = |inst: &PluginInstance, blocks| {
            let mut out = Vec::new();
            for _ in 0..blocks {
                let (mut l, mut r) = ([0.1f32; 64], [0.1f32; 64]);
                inst.process_stereo(&mut l, &mut r);
                out.extend(l);
            }
            out
        };
        let max_step = (wet - 0.1) / 480.0 * 1.5;

        inst.set_bypassed(true);
        let down = left(&inst, 12);
        assert!((wet - down[0]) <= max_step, "cut at bypass: {wet} -> {}", down[0]);
        assert!(down.windows(2).all(|w| w[0] >= w[1] && w[0] - w[1] <= max_step), "click while fading out");
        assert_eq!(*down.last().unwrap(), 0.1, "ends exactly dry");
        assert!(inst.skipped.load(Ordering::Acquire), "plugin no longer called once faded out");

        inst.set_bypassed(false);
        let up = left(&inst, 12);
        assert!(up[0] - 0.1 <= max_step, "cut at un-bypass: {}", up[0]);
        assert!(up.windows(2).all(|w| w[1] >= w[0] && w[1] - w[0] <= max_step), "click while fading in");
        assert!((up.last().unwrap() - wet).abs() < 1e-4, "ends fully wet");
    }

    /// A plugin that delays by its (reported) latency; `reset` empties it,
    /// as a real plugin's flush does.
    struct FakeLatency(DryDelay);
    impl AddonProcessor for FakeLatency {
        fn process(&mut self, l: &mut [f32], r: &mut [f32], m: &mut [f32]) {
            m.fill(0.0);
            self.0.process(l, r);
        }
        fn set_parameter(&mut self, _: u32, _: f32) {}
        fn reset(&mut self) {
            self.0 = DryDelay::new(self.0.samples());
        }
        fn latency_samples(&self) -> u32 {
            self.0.samples() as u32
        }
    }

    #[test]
    fn bypassing_a_plugin_with_latency_does_not_move_the_signal_in_time() {
        const N: usize = 1726;
        let inst = compressor();
        *inst.addon_proc.lock() = Some(Box::new(FakeLatency(DryDelay::new(N))));
        let mut seed = 7u32;
        let (mut input, mut output) = (Vec::new(), Vec::new());
        let mut run = |blocks: usize| {
            for _ in 0..blocks {
                let dry: Vec<f32> = (0..256).map(|_| { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as f32 / 16_777_216.0 - 0.5 }).collect();
                let (mut l, mut r) = (dry.clone(), dry.clone());
                inst.process_stereo(&mut l, &mut r);
                assert_eq!(l, r);
                input.extend(dry);
                output.extend(l);
            }
            output.len()
        };
        run(1); // the fake publishes its latency with its first block…
        assert_eq!(inst.latency_samples(), N as u32); // …and the status poll sizes the dry delay
        let active = run(24);
        inst.set_bypassed(true);
        assert_eq!(inst.latency_samples(), N as u32, "bypass does not change the reported latency");
        let bypassed = run(24);
        assert!(inst.skipped.load(Ordering::Acquire), "plugin no longer called");
        inst.set_bypassed(false);
        let back = run(24);
        inst.set_output(50.0, 0.0); // half dry: comb-filters unless the dry half is as late as the wet one
        let mixed = run(24);

        // Where the output best matches the input, per stretch.
        let lag = |from: usize, to: usize| {
            let corr = |lag: usize| (from..to).map(|n| output[n] * input[n - lag]).sum::<f32>();
            (0..2 * N).max_by(|a, b| corr(*a).total_cmp(&corr(*b))).unwrap()
        };
        let settled = 256 + 2 * N;
        assert_eq!(lag(settled, active), N, "active");
        assert_eq!(lag(active, bypassed), N, "bypassed: the dry signal is as late as the plugin's");
        assert_eq!(lag(bypassed, back), N, "active again");
        assert_eq!(lag(back, mixed), N, "half mix");
        // Stronger: across both crossfades the output is the input N samples
        // ago, sample for sample — no gap while the flushed plugin refills.
        let worst = (settled..mixed).map(|n| (output[n] - input[n - N]).abs()).fold(0.0, f32::max);
        assert!(worst < 1e-6, "off by {worst}");
    }

    #[test]
    fn bypassing_a_zero_latency_plugin_is_a_bit_exact_pass_through() {
        let inst = compressor();
        inst.set_parameter(4, 12.0);
        inst.set_output(50.0, 6.0);
        run(&inst, 0.1, 8);
        inst.set_bypassed(true);
        run(&inst, 0.1, 8); // fades out
        assert!(inst.skipped.load(Ordering::Acquire));
        assert_eq!(inst.latency_samples(), 0);
        let mut seed = 99u32;
        for _ in 0..8 {
            let mut noise = || (0..256).map(|_| { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as f32 / 16_777_216.0 - 0.5 }).collect::<Vec<f32>>();
            let (l, r) = (noise(), noise());
            let (mut out_l, mut out_r) = (l.clone(), r.clone());
            inst.process_stereo(&mut out_l, &mut out_r);
            let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
            assert_eq!((bits(&out_l), bits(&out_r)), (bits(&l), bits(&r)));
        }
    }

    #[test]
    fn mix_and_trim_shape_the_output_and_bad_values_are_clamped() {
        let inst = compressor();
        inst.set_parameter(4, 12.0); // wet = 0.398 for dry = 0.1
        run(&inst, 0.1, 40);
        inst.set_output(50.0, 6.0);
        // Left channel only: consecutive samples.
        let out: Vec<f32> = run(&inst, 0.1, 8).chunks(512).flat_map(|block| block[..256].to_vec()).collect();
        let want = (0.1 + 0.398) / 2.0 * 1.995;
        assert!((out.last().unwrap() - want).abs() < 0.01, "{} vs {want}", out.last().unwrap());
        assert!(out.windows(2).all(|w| (w[1] - w[0]).abs() < 0.01), "glides, no step");
        let info = inst.get_info();
        assert_eq!((info.mix, info.gain_db), (50.0, 6.0));

        inst.set_output(150.0, -99.0);
        assert_eq!((inst.get_info().mix, inst.get_info().gain_db), (100.0, -24.0));
        inst.set_output(f32::NAN, f32::INFINITY);
        assert_eq!((inst.get_info().mix, inst.get_info().gain_db), (100.0, 0.0));
        assert!((run(&inst, 0.1, 8).last().unwrap() - 0.398).abs() < 0.01, "defaults: the plugin's output as is");
    }

    #[test]
    fn ab_slots_swap_states_and_b_starts_as_a_copy_of_a() {
        let mut ab = AbSlots::default();
        assert_eq!(ab.toggle(b"a1".to_vec()), None, "B never set: the plugin keeps A's state");
        assert!(ab.b_active);
        assert_eq!(ab.toggle(b"b1".to_vec()), Some(b"a1".to_vec()), "back to A as it was left");
        assert!(!ab.b_active);
        assert_eq!(ab.toggle(b"a2".to_vec()), Some(b"b1".to_vec()));
        ab.copy_to_other(b"b2".to_vec()); // live is B: copy B -> A
        assert_eq!(ab.toggle(b"b2".to_vec()), Some(b"b2".to_vec()));
    }

    #[test]
    fn ab_and_vstpreset_import_refuse_a_plugin_without_state() {
        let inst = compressor(); // an add-on: parameters, no binary state
        assert!(inst.ab_toggle().is_err());
        assert!(inst.ab_copy().is_err());
        assert!(!inst.get_info().ab_b, "a refused toggle changes nothing");
        assert!(inst.import_vstpreset(b"VST3").is_err());
    }

    struct PanicsOnce(bool);
    impl AddonProcessor for PanicsOnce {
        fn process(&mut self, l: &mut [f32], _: &mut [f32], _: &mut [f32]) {
            l.fill(9.0);
            if !std::mem::replace(&mut self.0, true) {
                panic!("add-on bug");
            }
        }
        fn set_parameter(&mut self, _: u32, _: f32) {}
    }

    #[test]
    fn a_crashed_block_is_passed_dry_not_half_written() {
        let inst = compressor();
        *inst.addon_proc.lock() = Some(Box::new(PanicsOnce(false)));
        let (mut l, mut r) = ([0.25f32; 32], [-0.25f32; 32]);
        inst.process_stereo(&mut l, &mut r);
        assert_eq!((l, r), ([0.25; 32], [-0.25; 32]));
        assert!(matches!(inst.get_crash_status(), crash_protection::PluginStatus::Crashed(_)));
    }

    #[test]
    fn a_native_fault_bypasses_the_plugin_for_good() {
        let inst = compressor();
        inst.set_parameter(4, 12.0);
        *inst.last_state.write() = Some(vec![7]);
        // What the audio thread does when `guard_native` reports a fault.
        inst.fault_code.store(0xC000_0005, Ordering::Release);

        match inst.get_crash_status() {
            crash_protection::PluginStatus::Crashed(m) => assert!(m.contains("0xC0000005"), "{m}"),
            s => panic!("status {s:?}"),
        }
        inst.reset_crash_protection();
        assert!(matches!(inst.get_crash_status(), crash_protection::PluginStatus::Crashed(_)), "reset must not revive it");
        inst.crash_protection.lock().last_crash_time = Some(Instant::now() - Duration::from_secs(60));
        assert!(run(&inst, 0.1, 4).iter().all(|&v| v == 0.1), "dry, also after the recovery cooldown");
        assert_eq!(inst.get_state_binary(), vec![7], "state is not read from a faulted plugin");
        assert!(inst.open_gui().is_err());
    }

    #[test]
    fn third_party_parameters_are_not_part_of_the_saved_chain_info() {
        let info = PluginInfo { format: PluginFormat::VST, path: "C:/definitely/not/here/Gone.dll".into(), ..compressor().plugin_info.clone() };
        let inst = PluginInstance::new(info, 48_000.0, 512).unwrap();
        *inst.parameters.write() = vec![PluginParameter { id: 0, name: "Cutoff".into(), value: 0.5, min: 0.0, max: 1.0, default: 0.5 }];
        assert!(inst.get_info().parameters.is_empty(), "binary state is the source of truth");
        assert_eq!(inst.refresh_parameters().len(), 1, "still listed for the parameter panel");
        assert_eq!(inst.set_parameter_with_text(0, 0.5), "", "nothing loaded: no text, no call into a plugin");
        inst.restore_parameters(None, &[crate::domain::preset::PresetParameter { id: 0, name: "Cutoff".into(), value: 0.9 }]);
        assert_eq!(inst.refresh_parameters()[0].param.value, 0.5, "saved values are not replayed over the state");
    }

    fn addon(d: &AddonDescriptor) -> Arc<PluginInstance> {
        Arc::new(PluginInstance::new(crate::plugins::addons::plugin_info(d), 48_000.0, 512).unwrap())
    }

    /// Runs `x` for `blocks` blocks of 256; returns every output sample.
    fn run(inst: &PluginInstance, x: f32, blocks: usize) -> Vec<f32> {
        let mut out = Vec::new();
        for _ in 0..blocks {
            let (mut l, mut r) = ([x; 256], [x; 256]);
            inst.process_stereo(&mut l, &mut r);
            out.extend(l);
            out.extend(r);
        }
        out
    }

    #[test]
    fn voice_unbypass_does_not_replay_the_doubler() {
        let inst = addon(&relight_addon_voice::ADDON);
        inst.set_parameter(4, 1.0); // full width: the 12 ms doubler line is audible
        run(&inst, 0.5, 8);
        inst.set_bypassed(true);
        inst.set_bypassed(false);
        let stale = run(&inst, 0.0, 4).iter().filter(|&&v| v != 0.0).count();
        assert_eq!(stale, 0, "{stale} samples replayed pre-bypass audio");
    }

    #[test]
    fn compressor_unbypass_starts_from_a_fresh_envelope() {
        let inst = compressor();
        run(&inst, 0.9, 8); // loud: the envelope sits far above threshold
        inst.set_bypassed(true);
        inst.set_bypassed(false);
        let out = run(&inst, 0.01, 1); // −40 dBFS: below threshold, unity gain
        assert!(out.iter().all(|v| (v - 0.01).abs() < 1e-6), "stale gain reduction: {}", out[0]);
    }

    /// Stands in for the audio thread: holds the chain snapshot (as
    /// `process_chain_stereo` does for a whole block) while `run` executes.
    fn with_reader_holding_chain(manager: &Arc<PluginInstanceManager>, run: impl FnOnce()) {
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let reader = {
            let manager = Arc::clone(manager);
            std::thread::spawn(move || {
                let _chain = manager.instances.load();
                held_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(50));
            })
        };
        held_rx.recv().unwrap();
        run();
        reader.join().unwrap();
    }

    #[test]
    fn reprepare_reloads_the_chain_at_a_new_rate_keeping_user_settings() {
        let manager = PluginInstanceManager::new();
        let old_id = manager.load_plugin(compressor().plugin_info.clone(), 48_000.0, 512).unwrap();
        let old = manager.get_instance(&old_id).unwrap();
        old.set_parameter(4, 12.0);
        old.set_bypassed(true);
        old.set_output(25.0, 3.0);
        old.rename("Vocal comp".into());
        drop(old);

        assert!(!manager.reprepare_if_rate_changed(48_000.0, 512), "same rate must not reload");
        assert!(manager.reprepare_if_rate_changed(44_100.0, 512));

        let chain = manager.get_instances();
        assert_eq!(chain.len(), 1);
        assert_ne!(chain[0].instance_id, old_id);
        assert!(chain[0].bypassed);
        assert_eq!(chain[0].name, "Vocal comp");
        assert_eq!((chain[0].mix, chain[0].gain_db), (25.0, 3.0));
        assert_eq!(chain[0].parameters.iter().find(|p| p.id == 4).unwrap().value, 12.0);
        assert!(!manager.reprepare_if_rate_changed(44_100.0, 512));
    }

    #[test]
    fn remove_instance_drops_the_plugin_on_the_caller_not_the_reader() {
        let manager = Arc::new(PluginInstanceManager::new());
        let id = manager.load_plugin(compressor().plugin_info.clone(), 48_000.0, 512).unwrap();
        let weak = Arc::downgrade(&manager.get_instance(&id).unwrap());

        with_reader_holding_chain(&manager, || {
            manager.remove_instance(&id).unwrap();
            assert!(weak.upgrade().is_none(), "instance still alive after remove — its last ref (and Drop) is left to the reader");
        });
    }

    #[test]
    fn clear_drops_plugins_on_the_caller_not_the_reader() {
        let manager = Arc::new(PluginInstanceManager::new());
        let id = manager.load_plugin(compressor().plugin_info.clone(), 48_000.0, 512).unwrap();
        let weak = Arc::downgrade(&manager.get_instance(&id).unwrap());

        with_reader_holding_chain(&manager, || {
            manager.clear();
            assert!(weak.upgrade().is_none(), "instance still alive after clear — its last ref (and Drop) is left to the reader");
        });
    }
}

#[cfg(test)]
mod parallel_flag_tests {
    use super::split_load_groups;

    #[test]
    fn flag_off_routes_all_vst3_to_sequential() {
        let is_vst3 = vec![true, false, true, false];
        let (seq, par) = split_load_groups(&is_vst3, false);
        assert_eq!(seq, vec![0, 2]);
        assert_eq!(par, vec![1, 3]);
    }

    #[test]
    fn flag_on_routes_everything_to_parallel() {
        let is_vst3 = vec![true, false, true, false];
        let (seq, par) = split_load_groups(&is_vst3, true);
        assert!(seq.is_empty());
        assert_eq!(par, vec![0, 1, 2, 3]);
    }

    #[test]
    fn empty_input_produces_empty_groups_either_way() {
        let is_vst3: Vec<bool> = vec![];
        assert_eq!(split_load_groups(&is_vst3, false), (vec![], vec![]));
        assert_eq!(split_load_groups(&is_vst3, true), (vec![], vec![]));
    }

    #[test]
    fn single_vst3_job_respects_the_flag() {
        let is_vst3 = vec![true];
        assert_eq!(split_load_groups(&is_vst3, false), (vec![0], vec![]));
        assert_eq!(split_load_groups(&is_vst3, true), (vec![], vec![0]));
    }

    #[test]
    fn migrate_runs_only_from_older_versions() {
        use relight_addon_api::{AddonDescriptor, ParamSpec, Scale};
        #[allow(clippy::ptr_arg)] // must match MigrateFn
        fn double(_from: u32, p: &mut Vec<(u32, f32)>) {
            for x in p.iter_mut() {
                x.1 *= 2.0;
            }
        }
        static P: [ParamSpec; 1] = [ParamSpec { id: 0, name: "p", min: 0.0, max: 10.0, default: 0.0, unit: "", scale: Scale::Linear, step: 0.0, choices: &[] }];
        static D: AddonDescriptor = AddonDescriptor {
            id: "t", name: "t", category: "", version: 2, params: &P, meters: &[], sample_rates: &[],
            create: |_| None, migrate: Some(double),
        };
        let run = |v: Option<&str>| super::migrated_params(&D, v, vec![(0, 1.0)]);
        assert_eq!(run(Some("2.8.0")), vec![(0, 2.0)]);
        assert_eq!(run(Some("1")), vec![(0, 2.0)]);
        assert_eq!(run(None), vec![(0, 2.0)]);
        assert_eq!(run(Some("2")), vec![(0, 1.0)]);
        assert_eq!(run(Some("3")), vec![(0, 1.0)]);
    }
}
