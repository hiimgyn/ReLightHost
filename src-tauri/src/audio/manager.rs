use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;
use std::sync::Mutex;
use anyhow::Result;
use ringbuf::{HeapRb, traits::Split};

use crate::audio::types::{AudioStatus, AudioConfig};
use crate::audio::device::AudioDevice;
use crate::audio::vu_meter::VUMeter;
use crate::audio::backend::{asio, wasapi};
use crate::audio::mixer::{LegInfo, MixerState, StereoFrame};

/// One side of a monitoring session's INPUT leg, in the "bridged" case
/// (every case except full-duplex same-ASIO-device).
enum BridgedInput {
    Asio(asio::AsioDuplexStream),
    // Held only for its `Drop` impl (stops the capture thread) — never read
    // directly, hence the lint below.
    #[allow(dead_code)]
    Wasapi(wasapi::WasapiCaptureStream),
}

/// One side of a monitoring session's OUTPUT leg — either the primary
/// hardware output (bridged case) or the secondary virtual/monitor mirror
/// device.
enum BridgedOutput {
    Asio(asio::AsioDuplexStream),
    // Held only for its `Drop` impl (stops the render thread) — never read
    // directly, hence the lint below.
    #[allow(dead_code)]
    Wasapi(wasapi::WasapiRenderStream),
}

/// Wraps a freshly-started ASIO leg (from `start_duplex`/`start_input_only`/
/// `start_output_only`) for the window between it succeeding and it being
/// safely stored in the final `ActiveBackend` value — i.e. while
/// `toggle_monitoring` may still run OTHER fallible/panicking setup (most
/// notably `backend::wasapi::start_capture`/`start_render`'s
/// `std::thread::spawn`, which panics rather than returning `Err` if the OS
/// refuses to create the thread).
///
/// Without this, a panic unwinding through that later setup would drop an
/// already-successful `AsioDuplexStream` implicitly via plain field-drop
/// glue — WITHOUT `ASIO_LIFECYCLE_LOCK` held — reopening the exact
/// use-after-free/race that lock exists to close (see `backend/asio.rs`'s
/// doc comments). This is the "`Option<Driver>` + locking `Drop`" fallback
/// form `AsioDuplexStream`'s own doc comment already names as the
/// alternative to documentation-only discipline, applied at the point
/// where panic-safety actually needs it instead of inside `AsioDuplexStream`
/// itself (which would need the same treatment for every field).
struct AsioGuard(Option<asio::AsioDuplexStream>);

impl Drop for AsioGuard {
    fn drop(&mut self) {
        if let Some(stream) = self.0.take() {
            asio::stop(stream);
        }
    }
}

impl AsioGuard {
    /// Extracts the guarded stream once it's safe to hand to its final,
    /// permanent home (an `ActiveBackend` about to be stored in
    /// `MonitoringStreams`). Takes the value out of `self.0` FIRST, so the
    /// implicit `Drop` that still runs on `self` at the end of this method
    /// sees `None` and is a safe no-op — no `mem::forget` needed.
    fn into_inner(mut self) -> asio::AsioDuplexStream {
        self.0.take().expect("AsioGuard::into_inner called on an already-emptied guard")
    }
}

/// Mirrors `BridgedInput`, but holds a marker instead of the guarded ASIO
/// stream (which lives in `toggle_monitoring`'s `asio_guard` local until
/// every other panicking setup step has finished — see `AsioGuard`'s doc
/// comment). The WASAPI variant already holds its final, safe-to-drop
/// stream directly since `WasapiCaptureStream` stops safely via its own
/// `Drop` impl and needs no such protection.
enum PendingBridgedInput {
    Asio,
    Wasapi(wasapi::WasapiCaptureStream),
}

/// Output counterpart of [`PendingBridgedInput`].
enum PendingBridgedOutput {
    Asio,
    Wasapi(wasapi::WasapiRenderStream),
}

/// Mirrors `ActiveBackend` during the same panic-risk window described on
/// [`AsioGuard`].
enum PendingBackend {
    AsioDuplex,
    Bridged {
        input: PendingBridgedInput,
        output: Option<PendingBridgedOutput>,
    },
}

/// Which backend combination is currently driving monitoring.
///
/// `AsioDuplex` is the single-driver full-duplex case (same ASIO device for
/// input and output) — one `bufferSwitch` callback serves both directions.
/// `Bridged` is every other case (pure WASAPI, or one ASIO side paired with
/// one WASAPI side) — input and output run as two independent registrations
/// connected by a `ringbuf::HeapRb`. Two different ASIO drivers for
/// input+output is rejected outright before either side is started (see
/// `toggle_monitoring`) — the ASIO SDK only supports one loaded driver per
/// process, so that combination can never reach this enum at all.
///
/// IMPORTANT: `asio::AsioDuplexStream` has no lock-safe `Drop` impl by
/// design (see its doc comment in `backend/asio.rs`) — every path that
/// replaces or discards a value holding one of these variants MUST call
/// `backend::asio::stop()` on it explicitly first. `MonitoringStreams::teardown`
/// is the only place that is allowed to consume this enum for exactly that
/// reason — see its doc comment.
enum ActiveBackend {
    AsioDuplex(asio::AsioDuplexStream),
    Bridged {
        input: BridgedInput,
        output: Option<BridgedOutput>,
    },
}

/// Holds every live stream for the current monitoring session.
struct MonitoringStreams {
    backend: ActiveBackend,
    /// Optional secondary mirror device (e.g. VB-Audio Virtual Cable),
    /// mirroring the already-processed audio from whichever leg above runs
    /// the mixer stage. WASAPI only: ASIO allows only one loaded driver per
    /// process (see `backend/asio.rs`), so this can never itself be a second
    /// ASIO driver while `backend` above is already using one — and
    /// `toggle_monitoring` doesn't track a separate one-driver slot for the
    /// case where `backend` is pure WASAPI either.
    // Held only for its `Drop` impl (stops the render thread) — never read
    // directly, hence the lint below.
    #[allow(dead_code)]
    virtual_output: Option<wasapi::WasapiRenderStream>,
}

impl MonitoringStreams {
    /// Whether an ASIO driver serves any leg (see `AudioManager::housekeeping`).
    fn has_asio(&self) -> bool {
        matches!(
            self.backend,
            ActiveBackend::AsioDuplex(_)
                | ActiveBackend::Bridged { input: BridgedInput::Asio(_), .. }
                | ActiveBackend::Bridged { output: Some(BridgedOutput::Asio(_)), .. }
        )
    }

    /// Tears down every stream. Calls `backend::asio::stop()` explicitly on
    /// any ASIO-backed leg rather than relying on `Drop` — required by
    /// `AsioDuplexStream`'s documented contract (see `backend/asio.rs`):
    /// letting it drop implicitly would run its teardown WITHOUT
    /// `ASIO_LIFECYCLE_LOCK` held, reopening the exact SDK race that lock
    /// exists to close. WASAPI streams stop safely via their own `Drop`
    /// impl, so simply letting them (and `self.virtual_output`) drop at the
    /// end of this function is correct for them.
    fn teardown(self) {
        let MonitoringStreams { backend, virtual_output: _ } = self;
        match backend {
            ActiveBackend::AsioDuplex(stream) => asio::stop(stream),
            ActiveBackend::Bridged { input, output } => {
                if let BridgedInput::Asio(stream) = input {
                    asio::stop(stream);
                }
                if let Some(BridgedOutput::Asio(stream)) = output {
                    asio::stop(stream);
                }
                // Any `Wasapi(_)` variant, and `output: None`, drop safely here.
            }
        }
        // `virtual_output` (a `WasapiRenderStream`, or `None`) drops safely
        // here too — bound above only to spell out that it's intentionally
        // left untouched, not to keep it alive any longer.
    }
}

/// Signature for the plugin-chain processing callback.
/// Called per audio block with non-interleaved L/R buffers.
/// Mirrors LightHost's AudioProcessorGraph routing: INPUT → chain → OUTPUT.
type ProcessChainFn = Box<dyn Fn(&mut [f32], &mut [f32]) + Send + 'static>;

pub struct AudioManager {
    config:     Arc<RwLock<AudioConfig>>,
    status:     Arc<RwLock<AudioStatus>>,
    last_update: Arc<RwLock<Instant>>,
    monitoring:  Mutex<Option<MonitoringStreams>>,
    /// Plugin chain callback — set by lib.rs after AppState is built.
    process_fn:  Arc<Mutex<Option<ProcessChainFn>>>,
    /// VU meter for output level monitoring
    pub(crate) vu_meter: Arc<VUMeter>,
    /// Output mute — when true the output callback writes silence.
    muted:       Arc<AtomicBool>,
    /// Loopback — when true, captures system output and mixes into the output.
    loopback_enabled: Arc<AtomicBool>,
    /// Real DSP load percentage stored as f32 bits (updated each audio block).
    dsp_load_u32: Arc<AtomicU32>,
    /// Serializes concurrent config changes (device/sample-rate/buffer-size)
    /// to prevent interleaved stop/start cycles from leaving monitoring undefined.
    config_lock: Mutex<()>,
    /// Glitch counters, in frames, reset on every stream start. Underruns: the
    /// bridge ring could not feed the output leg. Overruns: a capture leg (or
    /// the virtual mirror) found its ring full. Trimmed: a backlog too large
    /// to resample away was dropped (see `drift`).
    underrun_count: Arc<AtomicU64>,
    overrun_count: Arc<AtomicU64>,
    trimmed_frames: Arc<AtomicU64>,
    /// Last ASIO callback count seen by `housekeeping`, and when it changed.
    asio_watch: Mutex<(u64, Instant)>,
    /// Whether the active WASAPI leg (see `get_status`) negotiated exclusive
    /// mode. Updated only at `toggle_monitoring` time.
    exclusive_mode_active: Arc<RwLock<bool>>,
    /// Set when a WASAPI leg fell back from exclusive to shared mode.
    /// Updated only at `toggle_monitoring` time.
    wasapi_fallback_reason: Arc<RwLock<Option<String>>>,
    /// Rate the running stream actually uses (an ASIO driver may refuse the
    /// configured one); 0 when not monitoring.
    effective_rate: AtomicU32,
    /// Try WASAPI exclusive mode first (AppConfig::wasapi_exclusive).
    wasapi_exclusive: AtomicBool,
    /// Set by the WASAPI capture thread when the input device fails; picked
    /// up (and monitoring stopped) by `housekeeping`.
    stream_failed: Arc<AtomicBool>,
    /// Set by a monitor/virtual output thread whose device failed. Not
    /// fatal: `housekeeping` restarts without that leg.
    output_failed: Arc<AtomicBool>,
    /// A configured monitor/virtual WASAPI device was absent at the last
    /// start; `housekeeping` restarts once it is back.
    missing_leg: AtomicBool,
    /// Last automatic reconnect attempt after a device loss.
    last_reconnect: Mutex<Option<Instant>>,
    /// Set by Windows when endpoints change (see `wasapi::watch_devices`).
    device_events: Arc<wasapi::DeviceEvents>,
    /// Use the Windows default device in place of the configured WASAPI
    /// one, and move with it (AppConfig::follow_default_input/_output).
    follow_default_input: AtomicBool,
    follow_default_output: AtomicBool,
    /// What the running stream opened; empty when not monitoring.
    running_legs: Mutex<RunningLegs>,
}

/// The WASAPI endpoints a running stream holds, and the devices it was
/// started for.
#[derive(Default)]
struct RunningLegs {
    /// Raw endpoint id of the capture leg (`None`: ASIO input).
    input: Option<String>,
    /// Raw endpoint ids of the monitor and virtual render legs.
    outputs: Vec<String>,
    /// Input/output ids `effective_config` named when the stream started.
    followed: (Option<String>, Option<String>),
}

impl AudioManager {
    pub fn new() -> Self {
        Self {
            config:           Arc::new(RwLock::new(AudioConfig::default())),
            status:           Arc::new(RwLock::new(AudioStatus::default())),
            last_update:      Arc::new(RwLock::new(Instant::now())),
            monitoring:       Mutex::new(None),
            process_fn:       Arc::new(Mutex::new(None)),
            vu_meter:         Arc::new(VUMeter::new()),
            muted:            Arc::new(AtomicBool::new(false)),
            loopback_enabled: Arc::new(AtomicBool::new(false)),
            dsp_load_u32:     Arc::new(AtomicU32::new(0)),
            config_lock:      Mutex::new(()),
            underrun_count:   Arc::new(AtomicU64::new(0)),
            overrun_count:    Arc::new(AtomicU64::new(0)),
            trimmed_frames:   Arc::new(AtomicU64::new(0)),
            asio_watch:       Mutex::new((0, Instant::now())),
            exclusive_mode_active: Arc::new(RwLock::new(false)),
            wasapi_fallback_reason: Arc::new(RwLock::new(None)),
            effective_rate:   AtomicU32::new(0),
            wasapi_exclusive: AtomicBool::new(false),
            stream_failed:    Arc::new(AtomicBool::new(false)),
            output_failed:    Arc::new(AtomicBool::new(false)),
            missing_leg:      AtomicBool::new(false),
            last_reconnect:   Mutex::new(None),
            device_events:    Arc::new(wasapi::DeviceEvents::default()),
            follow_default_input:  AtomicBool::new(false),
            follow_default_output: AtomicBool::new(false),
            running_legs:     Mutex::new(RunningLegs::default()),
        }
    }

    /// The flags Windows sets when endpoints change; handed to
    /// `wasapi::watch_devices` by the housekeeping thread.
    pub fn device_events(&self) -> Arc<wasapi::DeviceEvents> {
        Arc::clone(&self.device_events)
    }

    /// Takes effect the next time monitoring starts.
    pub fn set_follow_default(&self, input: bool, output: bool) {
        self.follow_default_input.store(input, Ordering::Relaxed);
        self.follow_default_output.store(output, Ordering::Relaxed);
    }

    /// The configuration a stream is started with: the saved one, with a
    /// followed leg's device replaced by the current Windows default.
    fn effective_config(&self) -> AudioConfig {
        let mut config = self.config.read().clone();
        if self.follow_default_input.load(Ordering::Relaxed) {
            config.input_device_id = followed(config.input_device_id, AudioDevice::default_input_device_id);
        }
        if self.follow_default_output.load(Ordering::Relaxed) {
            config.output_device_id = followed(config.output_device_id, AudioDevice::default_output_device_id);
        }
        config
    }

    /// Builds a fresh `MixerState` sharing this manager's process/VU/mute/
    /// loopback/DSP-load state — the same fields every backend's output leg
    /// needs, differing only in `output_is_asio` (which flips the mute/
    /// loopback gate polarity — see `mixer::main_output_gate_open`).
    fn build_mixer_state(&self, output_is_asio: bool) -> MixerState {
        MixerState {
            process_fn: Arc::clone(&self.process_fn),
            vu_meter: Arc::clone(&self.vu_meter),
            muted: Arc::clone(&self.muted),
            loopback_enabled: Arc::clone(&self.loopback_enabled),
            dsp_load_u32: Arc::clone(&self.dsp_load_u32),
            output_is_asio,
            underrun_count: Arc::clone(&self.underrun_count),
            overrun_count: Arc::clone(&self.overrun_count),
            trimmed_frames: Arc::clone(&self.trimmed_frames),
            // Only output legs run a mixer stage.
            stream_failed: Arc::clone(&self.output_failed),
        }
    }

    fn reset_glitch_counters(&self) {
        self.underrun_count.store(0, Ordering::Relaxed);
        self.overrun_count.store(0, Ordering::Relaxed);
        self.trimmed_frames.store(0, Ordering::Relaxed);
    }

    /// Register the plugin-chain callback.
    pub fn set_process_callback<F>(&self, f: F)
    where
        F: Fn(&mut [f32], &mut [f32]) + Send + 'static,
    {
        *self.process_fn.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
    }

    /// Restore a previously saved AudioConfig without restarting any running streams.
    /// Call this during startup before calling toggle_monitoring.
    pub fn restore_config(&self, config: AudioConfig) {
        {
            let mut status = self.status.write();
            status.sample_rate = config.sample_rate;
            status.buffer_size = config.buffer_size;
            status.latency_ms = (config.buffer_size as f32 / config.sample_rate as f32) * 1000.0;
        }
        *self.config.write() = config;
    }

    /// Start audio engine
    pub fn start(&self) -> Result<()> {
        let config = self.config.read().clone();

        {
            let mut status = self.status.write();
            status.sample_rate = config.sample_rate;
            status.buffer_size = config.buffer_size;
            status.latency_ms = (config.buffer_size as f32 / config.sample_rate as f32) * 1000.0;
        }

        *self.last_update.write() = Instant::now();

        log::info!("{} Audio engine started: {}Hz, {} samples", crate::core::threading::thread_prefix("audio/engine"), config.sample_rate, config.buffer_size);
        Ok(())
    }

    /// Stop audio engine
    pub fn stop(&self) -> Result<()> {
        self.toggle_monitoring(false)?;
        let mut status = self.status.write();
        status.is_monitoring = false;
        status.cpu_usage = 0.0;

        log::info!("{} Audio engine stopped", crate::core::threading::thread_prefix("audio/engine"));
        Ok(())
    }

    /// Toggle real-time input monitoring (routes input device → plugin chain → output device).
    ///
    /// # ASIO note
    /// ASIO is full-duplex: input and output are driven by a single driver
    /// callback at the exact same buffer size. When the same ASIO device is
    /// selected for both input and output, `backend::asio::start_duplex`
    /// runs a single registration covering both directions. Two DIFFERENT
    /// ASIO drivers for input+output is rejected outright — the ASIO SDK
    /// only supports one loaded driver per process (see `backend/asio.rs`'s
    /// `ASIO_LIFECYCLE_LOCK` doc comment); attempting it would tear down
    /// whichever driver loaded first out from under its running callback.
    /// Every other combination (WASAPI on both sides, or one ASIO side
    /// paired with one WASAPI side) runs as two independent registrations
    /// bridged through a `ringbuf::HeapRb`.
    ///
    /// The ring buffer capacity is set to 4× the configured buffer size
    /// (stereo samples) for same-device ASIO, 8× otherwise — enough for a
    /// couple of full blocks without adding noticeable latency.
    pub fn toggle_monitoring(&self, enabled: bool) -> Result<()> {
        if !enabled {
            let mut monitoring_guard = self.monitoring.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(streams) = monitoring_guard.take() {
                streams.teardown();
            }
            *self.exclusive_mode_active.write() = false;
            *self.wasapi_fallback_reason.write() = None;
            self.effective_rate.store(0, Ordering::Relaxed);
            // A loss flagged before this stop must not auto-restart it.
            self.stream_failed.store(false, Ordering::Relaxed);
            self.output_failed.store(false, Ordering::Relaxed);
            self.missing_leg.store(false, Ordering::Relaxed);
            *self.running_legs.lock().unwrap_or_else(|e| e.into_inner()) = RunningLegs::default();
            {
                let mut status = self.status.write();
                status.is_monitoring = false;
                status.stream_error = None;
            }
            log::info!("{} Input monitoring stopped", crate::core::threading::thread_prefix("audio/monitor"));
            return Ok(());
        }
        self.start_monitoring(false)
    }

    /// Starts monitoring. `auto` (an automatic restart) never falls back to
    /// the system default for a configured device that is gone — it would
    /// silently move the user to another mic, or monitoring onto speakers.
    fn start_monitoring(&self, auto: bool) -> Result<()> {
        // Hold the monitoring mutex for the entire setup so that a second call
        // (e.g. React StrictMode double-effect) cannot race and create duplicate
        // streams — which caused STATUS_ACCESS_VIOLATION when the first set of
        // streams was dropped mid-callback.
        let mut monitoring_guard = self.monitoring.lock().unwrap_or_else(|e| e.into_inner());
        if monitoring_guard.is_some() {
            log::info!("{} Audio stream already running — ignoring duplicate start", crate::core::threading::thread_prefix("audio/monitor"));
            return Ok(());
        }

        let config = self.effective_config();
        let mut legs = RunningLegs {
            followed: (config.input_device_id.clone(), config.output_device_id.clone()),
            ..Default::default()
        };
        let exclusive = self.wasapi_exclusive.load(Ordering::Relaxed);
        // "None (No Input)" means no input, not the default mic.
        if config.input_device_id.is_none() {
            return Err(anyhow::anyhow!("No input device selected"));
        }

        // -----------------------------------------------------------------
        // Same-ASIO-device (full-duplex insert, e.g. a Voicemeeter insert)
        // detection, and the cross-driver rejection this task adds. Both
        // operate on the RAW configured device ids (user intent) — NOT on
        // whatever a later per-leg resolution/fallback below might actually
        // resolve to, since that's a separate, per-leg concern (see the
        // `else` branch).
        // -----------------------------------------------------------------
        let input_is_asio = config.input_device_id.as_deref()
            .map(|id| id.starts_with("asio_")).unwrap_or(false);
        let output_is_asio = config.output_device_id.as_deref()
            .map(|id| id.starts_with("asio_")).unwrap_or(false);

        let in_asio_name  = config.input_device_id.as_deref().and_then(|id| id.strip_prefix("asio_"));
        let out_asio_name = config.output_device_id.as_deref().and_then(|id| id.strip_prefix("asio_"));
        let same_asio_device = input_is_asio && output_is_asio && in_asio_name == out_asio_name;

        // Correction found during Task 5's review, binding on this task: the
        // real ASIO SDK only supports ONE loaded driver per process — a
        // second, different ASIO driver for the other direction would tear
        // the first one's buffers out from under its running callback. This
        // is a real use-after-free, not a rare inconvenience a ring buffer
        // can bridge around, so it's rejected before starting anything.
        if input_is_asio && output_is_asio && !same_asio_device {
            return Err(anyhow::anyhow!(
                "ASIO does not support using two different ASIO drivers at the same time for input and output. Select the same ASIO device for both, or pair an ASIO device with a WASAPI device."
            ));
        }

        // Enumerated once and reused for every channel-count/existence
        // lookup below (including inside `AudioDevice::find_input_device`/
        // `find_output_device`/`find_asio_device_pair`, which all take this
        // cached list rather than re-enumerating themselves) —
        // `list_asio_devices()` briefly loads every registered driver to
        // query channels (see its doc comment), so caching it here avoids
        // repeating that expensive work multiple times in a single
        // `toggle_monitoring` call, and avoids the window (per Task 5's
        // known limitation) where re-enumerating temporarily excludes
        // whatever driver is currently streaming from the list. Computed up
        // front, before the virtual-mirror resolution below, so that path
        // can use it too.
        let asio_devices = if input_is_asio || output_is_asio {
            asio::list_asio_devices()
        } else {
            Vec::new()
        };

        // Every leg runs at one rate. An ASIO driver may refuse the configured
        // rate, in which case its rate wins and WASAPI legs are opened at it
        // too (shared mode converts) — two legs at different rates would
        // over/underrun the bridge ring buffer continuously.
        let asio_leg = if input_is_asio { in_asio_name } else if output_is_asio { out_asio_name } else { None };
        let rate = match asio_leg {
            Some(name) => asio::negotiate_sample_rate(name, config.sample_rate as f64).round() as u32,
            None => config.sample_rate,
        };

        // -----------------------------------------------------------------
        // Lock-free SPSC ring buffer capacity — stereo, sized by mode:
        //  • Same-ASIO full-duplex: input fires synchronously before output
        //    within the same bufferSwitch → 2 stereo frames is enough.
        //    Keep a small margin (4×) to absorb any block-size discrepancy.
        //  • Cross-device (WASAPI or ASIO+WASAPI): clocks can drift; keep
        //    the existing 8× safety margin.
        // -----------------------------------------------------------------
        // Capacity in stereo frames (the ring carries `StereoFrame`s).
        let buf_capacity = if same_asio_device {
            (config.buffer_size as usize).max(2048) * 4
        } else {
            (config.buffer_size as usize).max(4096) * 8
        };

        self.reset_glitch_counters();
        self.stream_failed.store(false, Ordering::Relaxed);
        self.output_failed.store(false, Ordering::Relaxed);
        let mut missing_leg = false;
        // What each started leg actually got, for the latency readout.
        let input_leg: Option<LegInfo>;
        let mut output_leg: Option<LegInfo> = None;
        let mut asio_buffer: Option<u32> = None;

        // -----------------------------------------------------------------
        // Virtual/monitor output mirror (e.g. VB-Audio Virtual Cable).
        // Resolved up front so its ring-buffer producer half can be threaded
        // into whichever leg below actually runs the mixer stage — the
        // consumer half is only used AFTER that leg starts successfully.
        //
        // WASAPI only: ASIO allows only one loaded driver per process (see
        // `backend/asio.rs`), so this can never itself be a second ASIO
        // driver while the primary path below is already using one, and
        // this function doesn't track a separate one-driver slot for the
        // case where the primary path is pure WASAPI either.
        // ponytail: WASAPI-only virtual mirror — add ASIO support here
        // (sharing `start_output_only`'s one-driver bookkeeping) if ever needed.
        // -----------------------------------------------------------------
        let virt_wasapi_id: Option<String> = config.virtual_output_device_id.as_deref().and_then(|id| {
            if id.starts_with("asio_") {
                log::warn!(
                    "{} Virtual output device '{}' is an ASIO device; ASIO virtual monitor mirrors are not supported (only one ASIO driver can be loaded per process). Skipping.",
                    crate::core::threading::thread_prefix("audio/monitor"), id
                );
                return None;
            }
            match AudioDevice::find_output_device(id, &asio_devices) {
                Some(resolved) => Some(resolved.strip_prefix("out_").unwrap_or(&resolved).to_string()),
                None => {
                    log::warn!("{} Virtual output device '{}' not found; skipping", crate::core::threading::thread_prefix("audio/monitor"), id);
                    missing_leg = true;
                    None
                }
            }
        });

        let (virt_producer, mut virt_consumer) = if virt_wasapi_id.is_some() {
            let virt_rb = HeapRb::<StereoFrame>::new(buf_capacity);
            let (p, c) = virt_rb.split();
            (Some(p), Some(c))
        } else {
            (None, None)
        };

        // Populated by whichever WASAPI leg(s) actually start below, used to
        // fill the two additive `AudioStatus` fields. Output takes priority
        // over input when both happen to be WASAPI (exclusive mode matters
        // most for the leg the user actually listens to). Left at `None`
        // for the full-duplex ASIO branch (no WASAPI leg exists there).
        let mut input_wasapi_result: Option<wasapi::ExclusiveModeResult> = None;
        let mut output_wasapi_result: Option<wasapi::ExclusiveModeResult> = None;

        // Holds a freshly-started ASIO leg (at most one ever exists per
        // call — enforced by the cross-driver rejection above plus the
        // bridged branch's own "at most one side is ASIO" invariant) until
        // every other fallible/panicking setup step below has finished —
        // see `AsioGuard`'s doc comment for why.
        let mut asio_guard: Option<AsioGuard> = None;
        // Set when no monitor leg runs: the virtual leg then drains the main
        // ring itself, so the chain still runs (see below).
        let mut direct_consumer: Option<ringbuf::HeapCons<StereoFrame>> = None;

        let pending: PendingBackend = if same_asio_device {
            // ---------------------------------------------------------
            // Full-duplex insert mode: one driver, one callback, both
            // directions. Failure anywhere here is fatal — there's no
            // partial/degraded mode for a single combined stream.
            // ---------------------------------------------------------
            let asio_name = in_asio_name
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("ASIO insert mode requires a device name after 'asio_' prefix"))?;
            let _ = AudioDevice::find_asio_device_pair(asio_name, &asio_devices)
                .ok_or_else(|| anyhow::anyhow!("ASIO device '{}' not found for insert mode", asio_name))?;

            let (in_channels, out_channels) = asio_devices.iter()
                .find(|d| d.name == asio_name)
                .map(|d| (d.input_channels, d.output_channels))
                .unwrap_or((2, 2));
            // Clamp the configured channel pair to what the device actually
            // has — an offset saved for a different (wider) interface must
            // not be requested against a narrower one.
            let in_chans  = channel_span(config.input_channel_offset, in_channels);
            let out_chans = channel_span(config.output_channel_offset, out_channels);

            let mixer_state = self.build_mixer_state(true);
            let stream = asio::start_duplex(
                asio_name,
                in_chans,
                out_chans,
                Some(config.buffer_size as i32),
                rate as f64,
                mixer_state,
                virt_producer,
            ).map_err(|e| anyhow::anyhow!("Failed to start ASIO full-duplex stream: {e}"))?;
            input_leg = stream.input;
            output_leg = stream.output;
            asio_buffer = stream.output.map(|leg| leg.buffer_frames);
            asio_guard = Some(AsioGuard(Some(stream)));
            PendingBackend::AsioDuplex
        } else {
            // ---------------------------------------------------------
            // Bridged: at most one side is ASIO (guaranteed by the
            // cross-driver rejection above — same name would have taken
            // the `same_asio_device` branch instead). Input failing is
            // fatal (monitoring needs an input); output failing is
            // NOT fatal — matches the old cpal-based code's behavior of
            // continuing monitoring without hardware output. An ASIO leg
            // that already started is stopped by `asio_guard`'s `Drop` if
            // a later step here returns `Err` or panics.
            //
            // The output leg starts BEFORE the input leg: starting it hands
            // over the ring's consumer even when it fails, and starting
            // first means the input can still be given a fresh ring whose
            // consumer feeds the virtual leg instead.
            // ---------------------------------------------------------
            let input_id = resolve_device(
                config.input_device_id.as_deref(),
                |id| AudioDevice::find_input_device(id, &asio_devices),
                AudioDevice::default_input_device_id,
                !auto,
            ).ok_or_else(|| anyhow::anyhow!("No input device available"))?;

            // `None` = no monitor output configured (never the default).
            let output_target = resolve_device(
                config.output_device_id.as_deref(),
                |id| AudioDevice::find_output_device(id, &asio_devices),
                AudioDevice::default_output_device_id,
                !auto,
            );
            if output_target.is_none() && config.output_device_id.as_deref().is_some_and(|id| !id.starts_with("asio_")) {
                missing_leg = true;
            }
            let output_leg_is_asio = output_target.as_deref().map(|id| id.starts_with("asio_")).unwrap_or(false);
            let mixer_state = self.build_mixer_state(output_leg_is_asio);
            let (producer, consumer) = HeapRb::<StereoFrame>::new(buf_capacity).split();

            let output = match output_target {
                Some(ref id) if id.starts_with("asio_") => {
                    let name = id.strip_prefix("asio_").unwrap_or(id.as_str());
                    let out_channels = asio_devices.iter()
                        .find(|d| d.name == name).map(|d| d.output_channels).unwrap_or(2);
                    let out_chans = channel_span(config.output_channel_offset, out_channels);
                    match asio::start_output_only(name, out_chans, Some(config.buffer_size as i32), rate as f64, consumer, mixer_state, virt_producer) {
                        Ok(stream) => {
                            output_leg = stream.output;
                            asio_buffer = stream.output.map(|leg| leg.buffer_frames);
                            asio_guard = Some(AsioGuard(Some(stream)));
                            Some(PendingBridgedOutput::Asio)
                        }
                        Err(e) => {
                            log::warn!("{} Failed to start ASIO output '{name}': {e}; continuing without hardware output", crate::core::threading::thread_prefix("audio/monitor"));
                            None
                        }
                    }
                }
                Some(ref id) => {
                    let raw = id.strip_prefix("out_").unwrap_or(id.as_str());
                    match wasapi::start_render(raw, config.buffer_size, rate, exclusive, consumer, mixer_state, virt_producer) {
                        Ok((stream, result, info)) => {
                            output_leg = Some(info);
                            output_wasapi_result = Some(result);
                            legs.outputs.push(raw.to_string());
                            Some(PendingBridgedOutput::Wasapi(stream))
                        }
                        Err(e) => {
                            log::warn!("{} Failed to start WASAPI output '{raw}': {e}; continuing without hardware output", crate::core::threading::thread_prefix("audio/monitor"));
                            None
                        }
                    }
                }
                None => None,
            };

            let producer = if output.is_some() {
                producer
            } else {
                let (p, c) = HeapRb::<StereoFrame>::new(buf_capacity).split();
                direct_consumer = Some(c);
                p
            };

            let input = if let Some(name) = input_id.strip_prefix("asio_") {
                let in_channels = asio_devices.iter()
                    .find(|d| d.name == name).map(|d| d.input_channels).unwrap_or(2);
                let in_chans = channel_span(config.input_channel_offset, in_channels);
                let stream = asio::start_input_only(name, in_chans, Some(config.buffer_size as i32), rate as f64, producer, Arc::clone(&self.overrun_count))
                    .map_err(|e| anyhow::anyhow!("Failed to start ASIO input '{name}': {e}"))?;
                input_leg = stream.input;
                asio_buffer = stream.input.map(|leg| leg.buffer_frames);
                asio_guard = Some(AsioGuard(Some(stream)));
                PendingBridgedInput::Asio
            } else {
                let raw = input_id.strip_prefix("in_").unwrap_or(&input_id);
                let (stream, result, info) = wasapi::start_capture(raw, config.buffer_size, rate, exclusive, producer, Arc::clone(&self.stream_failed), Arc::clone(&self.overrun_count))
                    .map_err(|e| anyhow::anyhow!("Failed to start WASAPI input '{raw}': {e}"))?;
                input_leg = Some(info);
                input_wasapi_result = Some(result);
                legs.input = Some(raw.to_string());
                PendingBridgedInput::Wasapi(stream)
            };
            PendingBackend::Bridged { input, output }
        };

        // -----------------------------------------------------------------
        // Virtual/monitor output — starts AFTER the primary backend(s), and
        // never fatal (matches the old cpal-based code's identical
        // "warn and continue without it" treatment of this device).
        // -----------------------------------------------------------------
        let virtual_output = virt_wasapi_id.and_then(|id| {
            let (consumer, mixer) = match direct_consumer {
                // No monitor leg: this leg runs the chain itself, gated by
                // mute like the mirror it replaces (`output_is_asio: true`
                // selects the follow-mute polarity of `main_output_gate_open`).
                Some(consumer) => (consumer, self.build_mixer_state(true)),
                // A pass-through `MixerState`: no plugin chain (`process_fn`
                // stays `None`, so `process_block` only relays the
                // already-processed samples this consumer receives), and a
                // gate that's always open (`output_is_asio: false` +
                // `loopback_enabled: true` constant → `main_output_gate_open`
                // returns `true` unconditionally) — this device should
                // simply play back whatever the primary leg's mixer stage
                // already decided to mirror to it, with no further gating
                // or re-processing. Uses its own throwaway VU meter/DSP-load
                // counter so this second pass doesn't smear the real ones.
                None => (virt_consumer.take()?, MixerState {
                    process_fn: Arc::new(Mutex::new(None)),
                    vu_meter: Arc::new(VUMeter::new()),
                    muted: Arc::new(AtomicBool::new(false)),
                    loopback_enabled: Arc::new(AtomicBool::new(true)),
                    dsp_load_u32: Arc::new(AtomicU32::new(0)),
                    output_is_asio: false,
                    // Throwaway counter — see this literal's other throwaway
                    // fields above; this second pass's underruns shouldn't
                    // smear the real one's count.
                    underrun_count: Arc::new(AtomicU64::new(0)),
                    overrun_count: Arc::new(AtomicU64::new(0)),
                    trimmed_frames: Arc::new(AtomicU64::new(0)),
                    // A lost mirror device is a non-fatal leg loss.
                    stream_failed: Arc::clone(&self.output_failed),
                }),
            };
            match wasapi::start_render(&id, config.buffer_size, rate, false, consumer, mixer, None) {
                Ok((stream, _result, info)) => {
                    // With no monitor leg this is the output being heard.
                    output_leg = output_leg.or(Some(info));
                    legs.outputs.push(id);
                    Some(stream)
                }
                Err(e) => {
                    log::warn!("{} Failed to start virtual output stream: {e}; continuing without it", crate::core::threading::thread_prefix("audio/monitor"));
                    None
                }
            }
        });

        // -----------------------------------------------------------------
        // Final extraction: every other fallible/panicking setup step (the
        // output leg, the virtual-mirror leg) has now finished, so it's
        // safe to move the guarded ASIO stream (if any) into its permanent
        // home. `AsioGuard::into_inner` takes the stream out before its own
        // `Drop` runs, so this never double-stops anything on this normal
        // path — see `AsioGuard`'s doc comment.
        // -----------------------------------------------------------------
        let backend: ActiveBackend = match pending {
            PendingBackend::AsioDuplex => {
                let stream = asio_guard.take()
                    .expect("PendingBackend::AsioDuplex without a guarded ASIO stream")
                    .into_inner();
                ActiveBackend::AsioDuplex(stream)
            }
            PendingBackend::Bridged { input, output } => {
                let input = match input {
                    PendingBridgedInput::Asio => BridgedInput::Asio(
                        asio_guard.take()
                            .expect("PendingBridgedInput::Asio without a guarded ASIO stream")
                            .into_inner(),
                    ),
                    PendingBridgedInput::Wasapi(stream) => BridgedInput::Wasapi(stream),
                };
                let output = match output {
                    Some(PendingBridgedOutput::Asio) => Some(BridgedOutput::Asio(
                        asio_guard.take()
                            .expect("PendingBridgedOutput::Asio without a guarded ASIO stream")
                            .into_inner(),
                    )),
                    Some(PendingBridgedOutput::Wasapi(stream)) => Some(BridgedOutput::Wasapi(stream)),
                    None => None,
                };
                ActiveBackend::Bridged { input, output }
            }
        };

        let (resolved_exclusive, resolved_fallback_reason) = output_wasapi_result
            .as_ref()
            .or(input_wasapi_result.as_ref())
            .map(|r| (r.exclusive, r.fallback_reason.clone()))
            .unwrap_or((false, None));
        *self.exclusive_mode_active.write() = resolved_exclusive;
        *self.wasapi_fallback_reason.write() = resolved_fallback_reason;

        let has_virt = virtual_output.is_some();
        self.missing_leg.store(missing_leg, Ordering::Relaxed);
        *monitoring_guard = Some(MonitoringStreams { backend, virtual_output });
        *self.running_legs.lock().unwrap_or_else(|e| e.into_inner()) = legs;
        self.effective_rate.store(rate, Ordering::Relaxed);
        // Output legs were pulling from an empty ring, and the mirror ring
        // had no reader, until every leg was up.
        self.reset_glitch_counters();
        *self.asio_watch.lock().unwrap_or_else(|e| e.into_inner()) = (asio::heartbeat(), Instant::now());
        // A single ASIO callback has no ring between input and output.
        let cushion = if same_asio_device { 0 } else { crate::audio::drift::cushion_frames(rate) };
        let buffer_size = asio_buffer
            .or(output_leg.map(|leg| leg.buffer_frames))
            .or(input_leg.map(|leg| leg.buffer_frames))
            .unwrap_or(config.buffer_size);
        {
            let mut status = self.status.write();
            status.is_monitoring = true;
            status.stream_error = None;
            status.sample_rate = rate;
            status.buffer_size = buffer_size;
            status.latency_ms = latency_ms(
                input_leg.map_or(config.buffer_size, |leg| leg.latency_frames),
                cushion,
                output_leg.map_or(0, |leg| leg.latency_frames),
                rate,
            );
        }
        log::info!(
            "{} Input monitoring started ({}Hz, {} samples{})",
            crate::core::threading::thread_prefix("audio/monitor"),
            rate,
            buffer_size,
            if has_virt { " + hardware out" } else { "" },
        );
        Ok(())
    }

    /// Takes effect the next time monitoring starts.
    pub fn set_wasapi_exclusive(&self, enabled: bool) {
        self.wasapi_exclusive.store(enabled, Ordering::Relaxed);
    }

    /// Whether the configured devices an automatic restart needs are back:
    /// the input (after a loss) or, with `legs`, the monitor and virtual
    /// outputs (after one was absent). An automatic restart never falls back
    /// to the system default (see `start_monitoring`), so this only keeps it
    /// from restarting before the device is back. An ASIO device can't be
    /// probed without loading its driver, so ASIO ids don't gate this: the
    /// restart itself is the probe.
    fn configured_devices_present(&self, legs: bool) -> bool {
        let config = self.effective_config();
        let present = |id: Option<&str>, find: fn(&str, &[asio::AsioDeviceInfo]) -> Option<String>| match id {
            Some(id) if !id.starts_with("asio_") => find(id, &[]).is_some(),
            _ => true,
        };
        if legs {
            present(config.output_device_id.as_deref(), AudioDevice::find_output_device)
                && present(config.virtual_output_device_id.as_deref(), AudioDevice::find_output_device)
        } else {
            config.input_device_id.is_some()
                && present(config.input_device_id.as_deref(), AudioDevice::find_input_device)
        }
    }

    /// Set output mute state.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
        log::info!("{} Audio output {}", crate::core::threading::thread_prefix("audio/control"), if muted { "muted" } else { "unmuted" });
    }

    /// Get current mute state.
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Enable or disable monitoring through Hardware Out.
    /// Takes effect immediately — the output callback is gated by this flag,
    /// so no stream restart is needed and toggling is glitch-free.
    pub fn set_loopback(&self, enabled: bool) -> Result<()> {
        self.loopback_enabled.store(enabled, Ordering::Relaxed);
        log::info!("{} Hardware Out monitoring {}", crate::core::threading::thread_prefix("audio/control"), if enabled { "enabled" } else { "disabled" });
        Ok(())
    }

    /// Get current loopback state.
    pub fn is_loopback_enabled(&self) -> bool {
        self.loopback_enabled.load(Ordering::Relaxed)
    }

    /// Device-loss, reconnect and ASIO-reset handling. Called about once a
    /// second on the plugin host thread (which owns the streams and has COM
    /// set up) by a backend timer — `commands::audio::ensure_housekeeping` —
    /// so it keeps running while the window is hidden and the UI stops
    /// polling. Returns whether it (re)started the stream, so the caller can
    /// bring the plugin chain to the new rate.
    pub fn housekeeping(&self) -> bool {
        let running = self.status.read().is_monitoring;
        let prefix = crate::core::threading::thread_prefix("audio/monitor");
        // Windows reported an endpoint change (and woke this tick): don't
        // sit out the 3 s retry gate, and don't wait for a stream thread to
        // find out by itself that its device is gone.
        if self.device_events.changed.swap(false, Ordering::AcqRel) {
            *self.last_reconnect.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if running {
                self.flag_lost_legs();
            }
        }
        // "Follow Windows default": the default moved off what this stream
        // was started for. Before the loss handling below — unplugging the
        // default device is both at once, and following wins.
        if self.device_events.default_changed.swap(false, Ordering::AcqRel) && running && self.followed_default_moved() {
            log::info!("{prefix} Windows default device changed — restarting on it");
            return self.restart();
        }
        // ASIO driver asked for a reset (buffer size / rate changed in its
        // own panel): rebuild the stream so audio recovers without a manual
        // restart.
        if running && asio::take_reset_request() {
            log::warn!("{prefix} ASIO driver requested a reset — restarting the stream");
            return self.restart();
        }
        // ASIO has no error callback for a lost device: its callbacks just
        // stop. Treat ~2 s without one like a failed WASAPI input.
        let has_asio = running
            && self.monitoring.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.has_asio());
        if has_asio {
            let (beat, now) = (asio::heartbeat(), Instant::now());
            let mut watch = self.asio_watch.lock().unwrap_or_else(|e| e.into_inner());
            if asio_stalled(beat, *watch, now) {
                drop(watch);
                log::warn!("{prefix} ASIO driver stopped calling back — stopping monitoring");
                let _ = self.toggle_monitoring(false);
                self.mark_lost();
                return false;
            }
            if beat != watch.0 {
                *watch = (beat, now);
            }
        }
        if self.stream_failed.swap(false, Ordering::AcqRel) {
            log::warn!("{prefix} Input device failed — stopping monitoring");
            let _ = self.toggle_monitoring(false);
            self.mark_lost();
            return false;
        }
        if self.output_failed.swap(false, Ordering::AcqRel) && running {
            // Not fatal, the same as when that leg fails to open at start:
            // keep the rest (virtual feed included) running without it.
            log::warn!("{prefix} Output device failed — restarting without it");
            return self.restart();
        }

        // Device came back (re-plugged)? At most every 3 s: resume after a
        // loss (never against a stop the user made), or restart to bring
        // back a monitor/virtual leg whose device was absent.
        let lost = self.status.read().stream_error.is_some();
        let now = Instant::now();
        let mut last = self.last_reconnect.lock().unwrap_or_else(|e| e.into_inner());
        let resume = should_try_reconnect(lost, running, *last, now);
        let restore = running && self.missing_leg.load(Ordering::Relaxed) && retry_due(*last, now);
        if !resume && !restore {
            return false;
        }
        *last = Some(now);
        drop(last);
        if !self.configured_devices_present(restore) {
            return false;
        }
        if restore {
            log::info!("{prefix} Output device is back — restarting with it");
            return self.restart();
        }
        match self.start_monitoring(true) {
            Ok(()) => {
                log::info!("{prefix} Audio device reconnected — monitoring resumed");
                true
            }
            // Still gone; nothing runs, keep reporting the loss.
            Err(_) => false,
        }
    }

    /// Raises the stream-thread failure flags for running WASAPI legs whose
    /// endpoint is no longer active, so the loss is handled this tick.
    fn flag_lost_legs(&self) {
        let active: Vec<String> = wasapi::list_wasapi_devices().into_iter().map(|d| d.id).collect();
        let legs = self.running_legs.lock().unwrap_or_else(|e| e.into_inner());
        let (input_lost, output_lost) = lost_legs(legs.input.as_deref(), &legs.outputs, &active);
        if input_lost {
            self.stream_failed.store(true, Ordering::Release);
        }
        if output_lost {
            self.output_failed.store(true, Ordering::Release);
        }
    }

    /// Whether a followed leg would now open a different device than the
    /// one the running stream was started for. Always false with both
    /// "follow" settings off.
    fn followed_default_moved(&self) -> bool {
        let config = self.effective_config();
        let legs = self.running_legs.lock().unwrap_or_else(|e| e.into_inner());
        (config.input_device_id, config.output_device_id) != legs.followed
    }

    /// Stops and restarts the stream without default-device fallback. On
    /// failure nothing runs; reported as a loss, which the reconnect retries.
    fn restart(&self) -> bool {
        let _ = self.toggle_monitoring(false);
        match self.start_monitoring(true) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("{} Audio restart failed: {e}", crate::core::threading::thread_prefix("audio/monitor"));
                self.mark_lost();
                false
            }
        }
    }

    /// Reports a device loss; the first reconnect comes no sooner than 3 s.
    fn mark_lost(&self) {
        self.status.write().stream_error =
            Some("The audio device stopped responding (unplugged or lost). Monitoring was stopped.".into());
        *self.last_reconnect.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// The start a restored session asked for did not happen — typically a
    /// driver that isn't up yet at login (Voicemeeter, ASIO). Reported like a
    /// loss, so `housekeeping` keeps retrying every 3 s, and at once when
    /// Windows reports an endpoint change, until the device opens. Stopping
    /// by hand ends it. Nothing to wait for without a configured input.
    pub fn await_device(&self) {
        if self.status.read().is_monitoring || self.effective_config().input_device_id.is_none() {
            return;
        }
        self.status.write().stream_error =
            Some("The audio device is not ready yet. Monitoring starts by itself as soon as it is.".into());
        *self.last_reconnect.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// Get current audio status. Only reads; `housekeeping` acts on losses.
    pub fn get_status(&self) -> AudioStatus {
        let mut status = self.status.read().clone();
        status.cpu_usage = f32::from_bits(self.dsp_load_u32.load(Ordering::Relaxed));
        status.is_muted = self.muted.load(Ordering::Relaxed);
        status.loopback_enabled = self.loopback_enabled.load(Ordering::Relaxed);
        status.underrun_count = self.underrun_count.load(Ordering::Relaxed);
        status.overrun_count = self.overrun_count.load(Ordering::Relaxed);
        status.trimmed_frames = self.trimmed_frames.load(Ordering::Relaxed);
        status.vst3_settling = crate::plugins::processor::vst3::is_vst3_settling();
        status.exclusive_mode_active = *self.exclusive_mode_active.read();
        status.wasapi_fallback_reason = self.wasapi_fallback_reason.read().clone();
        if status.is_monitoring {
            (status.momentary_lufs, status.short_term_lufs) = self.vu_meter.loudness.get();
        }
        status
    }

    /// The running stream's actual sample rate; `None` when not monitoring.
    pub fn running_rate(&self) -> Option<f64> {
        match self.effective_rate.load(Ordering::Relaxed) {
            0 => None,
            r => Some(r as f64),
        }
    }

    /// Sample rate plugins must be prepared at: the running stream's actual
    /// rate, or the configured one when nothing is running.
    pub fn processing_rate(&self) -> f64 {
        self.running_rate().unwrap_or(self.config.read().sample_rate as f64)
    }

    /// Get current audio configuration
    pub fn get_config(&self) -> AudioConfig {
        self.config.read().clone()
    }

    /// Get current VU meter data
    #[allow(dead_code)]
    pub fn get_vu_data(&self) -> crate::audio::vu_meter::VUData {
        self.vu_meter.get_data()
    }

    /// Expose shared VU meter handle for lock-free external polling
    pub fn vu_meter(&self) -> Arc<VUMeter> {
        Arc::clone(&self.vu_meter)
    }

    /// Set output device
    pub fn set_output_device(&self, device_id: Option<String>) -> Result<()> {
        let _guard = self.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.config.write().output_device_id = device_id;
        if self.status.read().is_monitoring {
            self.toggle_monitoring(false)?;
            self.toggle_monitoring(true)?;
        }
        Ok(())
    }

    /// Set input device
    pub fn set_input_device(&self, device_id: Option<String>) -> Result<()> {
        let _guard = self.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.config.write().input_device_id = device_id;
        if self.status.read().is_monitoring {
            self.toggle_monitoring(false)?;
            self.toggle_monitoring(true)?;
        }
        Ok(())
    }

    /// Set the input channel pair (0-based index of the first channel).
    /// Only meaningful for multi-channel (ASIO) devices; WASAPI legs always
    /// use channels 0/1 (or duplicate a mono channel to both), matching the
    /// backend's own capture/render API.
    pub fn set_input_channel_offset(&self, offset: usize) -> Result<()> {
        let _guard = self.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.config.write().input_channel_offset = offset;
        if self.status.read().is_monitoring {
            self.toggle_monitoring(false)?;
            self.toggle_monitoring(true)?;
        }
        Ok(())
    }

    /// Set the output channel pair (0-based index of the first channel).
    pub fn set_output_channel_offset(&self, offset: usize) -> Result<()> {
        let _guard = self.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.config.write().output_channel_offset = offset;
        if self.status.read().is_monitoring {
            self.toggle_monitoring(false)?;
            self.toggle_monitoring(true)?;
        }
        Ok(())
    }

    /// Set virtual output device (e.g. VB-Audio Virtual Cable / VAIO).
    /// When non-None, processed audio is mirrored to this device alongside
    /// the primary output — useful for routing to OBS / Discord while still
    /// monitoring through speakers or headphones.
    pub fn set_virtual_output_device(&self, device_id: Option<String>) -> Result<()> {
        let _guard = self.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.config.write().virtual_output_device_id = device_id;
        if self.status.read().is_monitoring {
            self.toggle_monitoring(false)?;
            self.toggle_monitoring(true)?;
        }
        Ok(())
    }

    /// Set sample rate
    pub fn set_sample_rate(&self, rate: u32) -> Result<()> {
        let _guard = self.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.config.write().sample_rate = rate;
        {
            let mut status = self.status.write();
            status.sample_rate = rate;
            status.latency_ms = (status.buffer_size as f32 / rate as f32) * 1000.0;
        }
        if self.status.read().is_monitoring {
            self.toggle_monitoring(false)?;
            self.toggle_monitoring(true)?;
        }
        Ok(())
    }

    /// Set buffer size
    pub fn set_buffer_size(&self, size: u32) -> Result<()> {
        let _guard = self.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.config.write().buffer_size = size;
        {
            let mut status = self.status.write();
            status.buffer_size = size;
            status.latency_ms = (size as f32 / status.sample_rate as f32) * 1000.0;
        }
        if self.status.read().is_monitoring {
            self.toggle_monitoring(false)?;
            self.toggle_monitoring(true)?;
        }
        Ok(())
    }
}

/// After a device loss (and only while nothing runs), retry at most every 3 s.
fn should_try_reconnect(lost: bool, running: bool, last_attempt: Option<Instant>, now: Instant) -> bool {
    lost && !running && retry_due(last_attempt, now)
}

fn retry_due(last_attempt: Option<Instant>, now: Instant) -> bool {
    last_attempt.map_or(true, |t| now.duration_since(t) >= std::time::Duration::from_secs(3))
}

/// A running ASIO stream is stalled when its callback count has not moved
/// from `seen.0` since `seen.1`, two seconds or more ago.
fn asio_stalled(beat: u64, seen: (u64, Instant), now: Instant) -> bool {
    beat == seen.0 && now.duration_since(seen.1) >= std::time::Duration::from_secs(2)
}

/// Device-to-device delay of the stream, without plugins: what the input leg
/// buffers, the cushion kept in the ring between the legs, and what the
/// output leg buffers — all in frames at `rate`.
fn latency_ms(input_frames: u32, cushion_frames: u32, output_frames: u32, rate: u32) -> f32 {
    (input_frames + cushion_frames + output_frames) as f32 / rate.max(1) as f32 * 1000.0
}

/// The device a leg opens: the configured one if present. A configured one
/// that is gone falls back to the system default only with `fallback` (a
/// manual start). `None` configured means none — never the default.
fn resolve_device(
    configured: Option<&str>,
    find: impl FnOnce(&str) -> Option<String>,
    default: impl FnOnce() -> Option<String>,
    fallback: bool,
) -> Option<String> {
    configured.and_then(|id| find(id).or_else(|| if fallback { default() } else { None }))
}

/// With "follow Windows default" on, a configured WASAPI device stands for
/// whatever the default is now. "None" stays none, an ASIO device stays, and
/// with no default at all the configured device stays.
fn followed(configured: Option<String>, default: impl FnOnce() -> Option<String>) -> Option<String> {
    match configured {
        Some(id) if !id.starts_with("asio_") => default().or(Some(id)),
        other => other,
    }
}

/// Which running WASAPI legs (`input`, any of `outputs`) are missing from
/// the `active` endpoint ids. An empty `active` list means the enumeration
/// itself failed, not that everything is gone: nothing is flagged then, and
/// the stream threads' own detection still applies.
fn lost_legs(input: Option<&str>, outputs: &[String], active: &[String]) -> (bool, bool) {
    if active.is_empty() {
        return (false, false);
    }
    let gone = |id: &str| !active.iter().any(|a| a == id);
    (input.is_some_and(gone), outputs.iter().any(|id| gone(id)))
}

/// Device channels a leg uses: the pair at `offset`, clamped to what the
/// device has, or the only channel of a mono device (read as both sides).
fn channel_span(offset: usize, device_channels: usize) -> std::ops::Range<usize> {
    let width = device_channels.clamp(1, 2);
    let start = offset.min(device_channels.saturating_sub(width));
    start..start + width
}

impl Default for AudioManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_is_attempted_only_after_a_loss_and_at_most_every_three_seconds() {
        let t0 = Instant::now();
        assert!(!should_try_reconnect(false, false, None, t0), "no loss");
        assert!(!should_try_reconnect(true, true, None, t0), "already running");
        assert!(should_try_reconnect(true, false, None, t0));
        assert!(!should_try_reconnect(true, false, Some(t0), t0 + std::time::Duration::from_secs(1)));
        assert!(should_try_reconnect(true, false, Some(t0), t0 + std::time::Duration::from_secs(3)));
    }

    #[test]
    fn an_asio_stream_is_stalled_after_two_seconds_without_a_callback() {
        let t0 = Instant::now();
        let secs = std::time::Duration::from_secs;
        assert!(!asio_stalled(7, (7, t0), t0 + secs(1)), "one quiet tick is not a loss");
        assert!(asio_stalled(7, (7, t0), t0 + secs(2)));
        assert!(!asio_stalled(8, (7, t0), t0 + secs(60)), "callbacks ran, however late the tick");
    }

    #[test]
    fn latency_is_input_plus_cushion_plus_output() {
        // WASAPI 10 ms capture period → 4 ms cushion → 22 ms endpoint buffer.
        assert_eq!(latency_ms(480, 192, 1056, 48_000), 36.0);
        // Single ASIO device: no ring.
        assert_eq!(latency_ms(256, 0, 256, 48_000), 512.0 / 48.0);
        assert_eq!(latency_ms(0, 0, 0, 0), 0.0, "no division by zero");
    }

    #[test]
    fn a_failed_startup_start_is_retried_only_with_an_input_to_wait_for() {
        let am = AudioManager::new();
        am.await_device();
        assert!(am.get_status().stream_error.is_none(), "no input configured: nothing to wait for");

        am.restore_config(AudioConfig { input_device_id: Some("asio_Not Running Yet".into()), ..am.get_config() });
        am.await_device();
        assert!(am.get_status().stream_error.is_some());
        let asked = am.last_reconnect.lock().unwrap().expect("the retry gate starts now");
        assert!(!should_try_reconnect(true, false, Some(asked), asked + std::time::Duration::from_secs(2)));
        assert!(should_try_reconnect(true, false, Some(asked), asked + std::time::Duration::from_secs(3)));

        am.toggle_monitoring(false).unwrap();
        assert!(am.get_status().stream_error.is_none(), "a stop by hand ends the waiting");
    }

    #[test]
    fn stopping_monitoring_by_hand_clears_a_device_loss() {
        let am = AudioManager::new();
        am.status.write().stream_error = Some("lost".into());
        am.toggle_monitoring(false).unwrap();
        assert!(am.get_status().stream_error.is_none(), "would otherwise auto-restart what the user stopped");
    }

    #[test]
    fn running_rate_is_only_known_while_a_stream_runs() {
        let am = AudioManager::new();
        assert_eq!(am.running_rate(), None);
        am.effective_rate.store(44_100, Ordering::Relaxed);
        assert_eq!(am.running_rate(), Some(44_100.0));
    }

    #[test]
    fn a_failed_stream_is_reported_once_and_monitoring_marked_stopped() {
        let am = AudioManager::new();
        am.status.write().is_monitoring = true;
        am.stream_failed.store(true, Ordering::Relaxed);

        assert!(!am.housekeeping());
        let status = am.get_status();
        assert!(!status.is_monitoring);
        assert!(status.stream_error.is_some());
        assert!(!am.get_status().is_monitoring, "stays stopped");
    }

    #[test]
    fn stopping_by_hand_clears_a_pending_device_failure() {
        let am = AudioManager::new();
        am.stream_failed.store(true, Ordering::Relaxed);
        am.output_failed.store(true, Ordering::Relaxed);
        am.toggle_monitoring(false).unwrap();
        am.housekeeping();
        assert!(am.get_status().stream_error.is_none(), "a stop by hand must not turn into a loss to reconnect");
    }

    #[test]
    fn none_means_no_device_and_only_a_manual_start_falls_back() {
        let found = |id: &str| (id == "here").then(|| "in_here".to_string());
        let default = || Some("in_default".to_string());
        assert_eq!(resolve_device(None, found, default, true), None, "None (No Input) is not the default mic");
        assert_eq!(resolve_device(Some("here"), found, default, false), Some("in_here".into()));
        assert_eq!(resolve_device(Some("gone"), found, default, true), Some("in_default".into()));
        assert_eq!(resolve_device(Some("gone"), found, default, false), None, "auto restart never moves devices");
    }

    #[test]
    fn following_the_default_replaces_only_a_configured_wasapi_device() {
        let default = || Some("in_default".to_string());
        assert_eq!(followed(Some("in_mic".into()), default), Some("in_default".into()));
        assert_eq!(followed(None, default), None, "None (No Input) is not the default mic");
        assert_eq!(followed(Some("asio_Driver".into()), default), Some("asio_Driver".into()));
        assert_eq!(followed(Some("in_mic".into()), || None), Some("in_mic".into()), "no default: keep the configured one");
    }

    #[test]
    fn a_stream_started_with_follow_off_never_sees_the_default_move() {
        let am = AudioManager::new();
        am.config.write().input_device_id = Some("in_mic".into());
        am.running_legs.lock().unwrap().followed = (Some("in_mic".into()), None);
        assert!(!am.followed_default_moved());
        am.running_legs.lock().unwrap().followed = (Some("in_other".into()), None);
        assert!(am.followed_default_moved(), "started for a different device than the config now names");
    }

    #[test]
    fn only_running_legs_missing_from_the_endpoint_list_are_lost() {
        let active = ["mic".to_string(), "speakers".to_string()];
        let outs = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(lost_legs(Some("mic"), &outs(&["speakers"]), &active), (false, false));
        assert_eq!(lost_legs(Some("usb-mic"), &outs(&["speakers"]), &active), (true, false));
        assert_eq!(lost_legs(Some("mic"), &outs(&["speakers", "cable"]), &active), (false, true));
        assert_eq!(lost_legs(None, &[], &active), (false, false), "ASIO-only stream: nothing to lose here");
        assert_eq!(lost_legs(Some("mic"), &outs(&["speakers"]), &[]), (false, false), "failed enumeration is not a loss");
    }

    #[test]
    fn an_endpoint_change_is_consumed_and_lifts_the_retry_gate() {
        let am = AudioManager::new();
        am.mark_lost();
        assert!(am.last_reconnect.lock().unwrap().is_some());
        am.device_events.changed.store(true, Ordering::Relaxed);
        am.device_events.default_changed.store(true, Ordering::Relaxed);
        // No input configured: the reconnect it now attempts at once finds
        // nothing to start, without touching a device.
        assert!(!am.housekeeping());
        assert!(!am.device_events.changed.load(Ordering::Relaxed));
        assert!(!am.device_events.default_changed.load(Ordering::Relaxed));
        let attempted = am.last_reconnect.lock().unwrap().expect("a reconnect was attempted");
        assert!(attempted.elapsed() < std::time::Duration::from_secs(1), "attempted now, not 3 s after the loss");
    }

    #[test]
    fn loudness_is_reported_only_while_monitoring() {
        let am = AudioManager::new();
        let tone: Vec<f32> = (0..48_000).map(|n| if n % 48 < 24 { 0.5 } else { -0.5 }).collect();
        am.vu_meter.loudness.update(&tone, &tone, 48_000.0);
        assert_eq!(am.get_status().momentary_lufs, crate::audio::loudness::LUFS_FLOOR, "stale value of a stopped stream");
        am.status.write().is_monitoring = true;
        assert!(am.get_status().momentary_lufs > -20.0);
    }

    #[test]
    fn channel_span_clamps_the_pair_and_handles_mono() {
        assert_eq!(channel_span(0, 2), 0..2);
        assert_eq!(channel_span(4, 8), 4..6);
        assert_eq!(channel_span(6, 4), 2..4, "offset saved for a wider interface");
        assert_eq!(channel_span(0, 1), 0..1, "mono device: one channel, not offset + 2");
        assert_eq!(channel_span(3, 1), 0..1);
    }
}
