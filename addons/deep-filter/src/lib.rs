use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use ringbuf::{HeapRb, HeapProd, HeapCons, traits::{Producer, Consumer, Split, Observer}};
use df::tract::{DfParams, DfTract, RuntimeParams};
use tract_core::ndarray::{Array2, ArrayView2, ArrayViewMut2};

use relight_addon_api::dsp::{finite_or_zero, glide, one_pole};
use relight_addon_api::resample::Resampled;
use relight_addon_api::{AddonDescriptor, AddonProcessor, AddonStatus, ParamSpec, Scale};

const fn p(id: u32, name: &'static str, min: f32, max: f32, default: f32, unit: &'static str, scale: Scale) -> ParamSpec {
    ParamSpec { id, name, min, max, default, unit, scale, step: 0.0, choices: &[] }
}

pub const ID: &str = "builtin::deep_filter";

/// libDF's post-filter beta, upstream default.
const POST_FILTER_DEFAULT: f32 = 0.02;

static ADDON_PARAMS: &[ParamSpec] = &[
    p(0, "Max Attenuation", 0.0, 60.0, 24.0, "dB", Scale::Db),
    p(1, "Post-filter Strength", 0.0, 0.1, POST_FILTER_DEFAULT, "", Scale::Linear),
    p(2, "Mix", 0.0, 1.0, 1.0, "", Scale::Linear),
    p(3, "Output Gain", -24.0, 12.0, 0.0, "dB", Scale::Db),
];
static ADDON_METERS: &[&str] = &["vad"];

pub static ADDON: AddonDescriptor = AddonDescriptor {
    id: ID,
    name: "AI Noise Suppressor (DeepFilterNet)",
    category: "Noise Reduction",
    version: 2,
    params: ADDON_PARAMS,
    meters: ADDON_METERS,
    sample_rates: &[],
    create,
    migrate: Some(migrate),
};
const _: () = assert!(relight_addon_api::check_params(ADDON_PARAMS, ADDON_METERS));

/// v1 → v2: the post-filter went from 0–1 (default 0.2) to libDF's own
/// 0–0.1 scale (default 0.02).
#[allow(clippy::ptr_arg)] // must match MigrateFn
fn migrate(from: u32, params: &mut Vec<(u32, f32)>) {
    if from < 2 {
        for (id, v) in params.iter_mut() {
            if *id == 1 {
                *v = (*v / 10.0).clamp(0.0, 0.1);
            }
        }
    }
}

/// The processor for a host at `sample_rate`: bare at 48 kHz (no resampler
/// in the path), resampled around the 48 kHz core at any other rate the
/// resampler supports, `None` otherwise.
fn create(sample_rate: f32) -> Option<Box<dyn AddonProcessor>> {
    if (sample_rate - MODEL_RATE).abs() <= 1.0 {
        return DeepFilterProcessor::spawn(false).map(|p| Box::new(p) as Box<dyn AddonProcessor>);
    }
    let wrapped = Resampled::new(sample_rate, MODEL_RATE as u32, || DeepFilterProcessor::spawn(true));
    if wrapped.is_none() {
        log::warn!("DeepFilterProcessor cannot run at {sample_rate} Hz — plugin will run in pass-through mode");
    }
    wrapped.map(|p| Box::new(p) as Box<dyn AddonProcessor>)
}

/// The rate the model runs at.
const MODEL_RATE: f32 = 48_000.0;
const HOP_SIZE: usize = 480; // 10ms frame at 48kHz
/// Time constant of the mix and output-gain glides.
const PARAM_SMOOTH_MS: f32 = 10.0;
const RB_CAPACITY: usize = 48000; // 1 second buffer
/// Dry→wet crossfade when the worker output resumes after an underrun (2 ms).
const XFADE: usize = 96;

const fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Time the worker gets per hop beyond one block: whole blocks covering
/// 5 ms below 480-sample blocks (inference p99 plus the 1 ms poll exceeds a
/// short block), none from 480 up. At most 480, or BacklogTrimmer (which
/// trims once occupancy stays above a block + 480) would take it back.
const fn margin(n: usize) -> usize {
    if n < HOP_SIZE { (HOP_SIZE / 2).div_ceil(n) * n } else { 0 }
}

/// Latency at block size `n`: the model's hop, one hop of input buffering
/// and the block, less what the block grid shares with the hop grid (the
/// shortest that never underruns with an instant worker), plus `margin`.
/// n = 64: 1248, 128: 1312, 256: 1440, 441: 1839, 480: 960, 512: 1440.
const fn pipeline_latency(n: usize) -> usize {
    2 * HOP_SIZE + n - gcd(n, HOP_SIZE) + margin(n)
}

/// Worker lifecycle as `status` reports it.
const LOADING: u8 = 0;
const READY: u8 = 1;
const LOAD_FAILED: u8 = 2;
const PANICKED: u8 = 3;

/// Sets `running` to false when the worker thread ends, by return or panic,
/// so `process` falls back to passing audio through. A panic is recorded in `state`.
struct StopOnDrop(Arc<AtomicBool>, Arc<AtomicU8>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.1.store(PANICKED, Ordering::Relaxed);
        }
        self.0.store(false, Ordering::Relaxed);
    }
}

/// The model as the worker drives it (libDF, or a fake in tests).
trait HopModel {
    /// One hop; the local SNR in dB, or None on an inference error.
    fn process_hop(&mut self, noisy: ArrayView2<f32>, enh: ArrayViewMut2<f32>) -> Option<f32>;
    /// Forgets all audio seen so far.
    fn restart(&mut self);
}

impl HopModel for DfTract {
    fn process_hop(&mut self, noisy: ArrayView2<f32>, enh: ArrayViewMut2<f32>) -> Option<f32> {
        self.process(noisy, enh).map_err(|e| log::warn!("DeepFilterNet inference error: {e}")).ok()
    }

    fn restart(&mut self) {
        // `init` alone keeps the STFT overlap and normalisation memory
        // (`df_states`); with them cleared it builds fresh ones.
        self.df_states.clear();
        if let Err(e) = self.init() {
            log::warn!("DeepFilterNet reset failed: {e}");
        }
    }
}

/// Identical, non-silent hops (1 s) before a stereo stream counts as a mono
/// source and the 1-channel model takes over.
const MONO_AFTER: usize = 100;
/// Hops a restarted model processes before its output is used: its STFT
/// overlap needs one, and measured against a warm model its first valid hop
/// is still ~12 dB worse (the deep filter's history is empty), the next on par.
const MONO_PRIME: usize = 2;

/// The stereo model, or — while L and R are bit-identical, as when the host
/// feeds a mono microphone to both channels — a 1-channel model whose output
/// goes to both sides (30 % less inference time). Both models delay by the
/// same hop, so nothing outside sees the switch, and each change of model is
/// a crossfade over one hop of output that both have computed.
///
/// A stream that starts identical runs mono from its first hop. One that
/// becomes identical switches after `MONO_AFTER` hops; silence counts for
/// neither, so a pause in a stereo source keeps the stereo model's memory.
/// The first hop that differs switches back.
struct MonoSwitch<M> {
    stereo: M,
    mono: M,
    is_mono: bool,
    /// Nothing processed since the last restart: the first hop picks the model.
    fresh: bool,
    /// Identical non-silent hops in a row while on the stereo model.
    same_n: usize,
    /// Hops the mono model has run alongside the stereo one.
    shadow: usize,
    /// The hop after the switch back to stereo: fade from the mono output.
    fade_in: bool,
    /// The previous hop's input, to prime the stereo model on the way back.
    last: Array2<f32>,
    scratch: Array2<f32>,
    mono_in: Array2<f32>,
    mono_out: Array2<f32>,
}

impl<M: HopModel> MonoSwitch<M> {
    fn new(stereo: M, mono: M) -> Self {
        let hop = |ch| Array2::zeros((ch, HOP_SIZE));
        Self {
            stereo,
            mono,
            is_mono: false,
            fresh: true,
            same_n: 0,
            shadow: 0,
            fade_in: false,
            last: hop(2),
            scratch: hop(2),
            mono_in: hop(1),
            mono_out: hop(1),
        }
    }

    /// The mono model on L, into `mono_out`.
    fn run_mono(&mut self, noisy: ArrayView2<f32>) -> Option<f32> {
        self.mono_in.row_mut(0).assign(&noisy.row(0));
        self.mono.process_hop(self.mono_in.view(), self.mono_out.view_mut())
    }

    /// Crossfades `enh` (the stereo model's hop) with `mono_out` over the hop.
    fn fade(&self, enh: &mut ArrayViewMut2<f32>, to_mono: bool) {
        for i in 0..HOP_SIZE {
            let t = i as f32 / HOP_SIZE as f32;
            let w = if to_mono { t } else { 1.0 - t };
            for c in 0..2 {
                enh[[c, i]] += w * (self.mono_out[[0, i]] - enh[[c, i]]);
            }
        }
    }
}

impl<M: HopModel> HopModel for MonoSwitch<M> {
    fn process_hop(&mut self, noisy: ArrayView2<f32>, mut enh: ArrayViewMut2<f32>) -> Option<f32> {
        let same = noisy.row(0) == noisy.row(1);
        if self.fresh {
            (self.fresh, self.is_mono) = (false, same);
        }
        let snr = if self.is_mono {
            // Also on the first hop that differs: the output is one hop
            // behind, still the last identical hop's audio.
            let snr = self.run_mono(noisy);
            for c in 0..2 {
                enh.row_mut(c).assign(&self.mono_out.row(0));
            }
            if !same {
                // The stereo model missed everything since it last ran:
                // restart it and give it the previous hop and this one, so
                // its next is good (`MONO_PRIME`).
                (self.is_mono, self.fade_in, self.same_n, self.shadow) = (false, true, 0, 0);
                self.stereo.restart();
                self.stereo.process_hop(self.last.view(), self.scratch.view_mut());
                self.stereo.process_hop(noisy, self.scratch.view_mut());
            }
            snr
        } else {
            let snr = self.stereo.process_hop(noisy, enh.view_mut());
            if self.fade_in {
                // The first hop of stereo output. The mono model's version
                // of it (made from L alone) is only there to fade from.
                self.fade_in = false;
                if self.run_mono(noisy).is_some() && snr.is_some() {
                    self.fade(&mut enh, false);
                }
            }
            if !same {
                (self.same_n, self.shadow) = (0, 0);
            } else {
                self.same_n += usize::from(noisy.row(0).iter().any(|&v| v != 0.0));
                if self.same_n + MONO_PRIME > MONO_AFTER {
                    if self.shadow == 0 {
                        self.mono.restart();
                    }
                    self.shadow += 1;
                    if self.run_mono(noisy).is_some() && self.shadow > MONO_PRIME && snr.is_some() {
                        self.fade(&mut enh, true);
                        self.is_mono = true;
                    }
                }
            }
            snr
        };
        self.last.assign(&noisy);
        snr
    }

    fn restart(&mut self) {
        self.stereo.restart();
        self.mono.restart();
        (self.fresh, self.fade_in, self.same_n, self.shadow) = (true, false, 0, 0);
    }
}

/// Pushes one hop of `[wet_l, wet_r, dry_l, dry_r]` frames. The STFT
/// overlap-add makes the model's output reconstruct the *previous* hop, so
/// `prev` is its dry; without a model output (inference error) `prev` is the
/// wet too, which keeps the stream aligned. Then `prev` becomes `noisy`.
fn emit_hop(prod: &mut HeapProd<[f32; 4]>, enh: Option<&Array2<f32>>, noisy: &Array2<f32>, prev: &mut Array2<f32>) {
    let wet = enh.unwrap_or(prev);
    for i in 0..HOP_SIZE {
        let _ = prod.try_push([wet[[0, i]], wet[[1, i]], prev[[0, i]], prev[[1, i]]]);
    }
    prev.assign(noisy);
}

/// Everything the worker thread owns apart from the model.
struct Worker {
    input: HeapCons<[f32; 2]>,
    output: HeapProd<[f32; 4]>,
    /// Set by `reset` (and from creation until the model has loaded): drop
    /// the queued input and restart the model, then clear it.
    flush: Arc<AtomicBool>,
    vad_bits: Arc<AtomicU32>,
    /// LOADING until the first flush (the model is up), then READY.
    state: Arc<AtomicU8>,
    noisy: Array2<f32>,
    enh: Array2<f32>,
    prev: Array2<f32>,
}

impl Worker {
    /// A pending flush, else one hop if a full one is queued. False = idle.
    fn step(&mut self, model: &mut impl HopModel) -> bool {
        if self.flush.load(Ordering::Acquire) {
            // The audio side pushes nothing until the flag clears, so this
            // empties the input for good.
            self.input.clear();
            self.prev.fill(0.0);
            model.restart();
            let _ = self.state.compare_exchange(LOADING, READY, Ordering::Relaxed, Ordering::Relaxed);
            // Release: a hop pushed before this is visible to the audio
            // thread once it sees the flag clear, so its last drain gets it.
            self.flush.store(false, Ordering::Release);
            return true;
        }
        if self.input.occupied_len() < HOP_SIZE {
            return false;
        }
        for i in 0..HOP_SIZE {
            let [l, r] = self.input.try_pop().unwrap_or_default();
            self.noisy[[0, i]] = l;
            self.noisy[[1, i]] = r;
        }
        let snr = model.process_hop(self.noisy.view(), self.enh.view_mut());
        if let Some(snr) = snr {
            // Map SNR in dB (approx -15 to +25 dB) to VAD confidence [0.0, 1.0]
            let vad = 1.0 / (1.0 + (-(snr + 5.0) / 4.0).exp());
            self.vad_bits.store(vad.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        }
        emit_hop(&mut self.output, snr.map(|_| &self.enh), &self.noisy, &mut self.prev);
        true
    }
}

pub struct DeepFilterProcessor {
    prod_to_worker: HeapProd<[f32; 2]>,
    /// Worker output, one frame per sample: `[clean_l, clean_r, dry_l, dry_r]`
    /// — the enhanced sample together with the exact dry sample the model was
    /// fed for it, so wet/dry mixing stays in phase (see `process`).
    cons_from_worker: HeapCons<[f32; 4]>,
    /// Keeps worker-output backlog (from late inference hops) from turning
    /// into permanent extra latency.
    trimmer: relight_addon_api::rt::BacklogTrimmer,

    /// Dry copy of everything in the pipeline: the `warmup` entries, then one
    /// entry per worker output sample still to come, popped in step with
    /// `cons_from_worker`. Its length less `dry_ahead` is the latency, and it
    /// supplies the aligned dry continuation played when the worker
    /// underruns or the pipeline resyncs.
    dry_l: VecDeque<f32>,
    dry_r: VecDeque<f32>,
    /// Underrun samples played from `dry_*`, skipped from the worker output
    /// when it resumes so nothing repeats and the latency doesn't grow.
    dry_ahead: usize,
    /// `dry_*` entries to play before the first worker sample is due.
    warmup: usize,
    /// Worker samples still to play as their `dry_*` entry, then fade to wet:
    /// after a resync, the ones the model made from the priming zeros.
    dry_only: usize,
    /// Wet samples left in the dry→wet crossfade after an underrun.
    xfade: usize,
    /// Shared with the worker: see `Worker::flush`.
    flush: Arc<AtomicBool>,
    /// Waiting for the worker to finish a flush: push nothing to it, play
    /// silence (a reset) or the aligned dry (a resync, or the model's
    /// initial load).
    flushing: bool,
    /// The flush is a resync after a stall or the initial load, not a
    /// reset: keep playing dry.
    resync: bool,
    latency: u32,
    /// The block size varies by a sample from block to block (the host rate
    /// is not 48 kHz, see `create`), so block ends don't stay on the grid
    /// `pipeline_latency` counts on: the pipeline is `gcd(n, 480)` longer.
    jitter: bool,

    // Parameters (shared with worker thread)
    atten_lim_bits: Arc<AtomicU32>,
    post_filter_bits: Arc<AtomicU32>,
    mix: f32,
    output_gain: f32,
    /// `mix` and `output_gain` as applied: 10 ms glides, per sample.
    mix_s: f32,
    gain_s: f32,
    /// Audio processed yet? Before that, set_parameter snaps the glides.
    started: bool,

    // Live Metrics (reported from worker thread)
    last_vad_bits: Arc<AtomicU32>,

    // Worker thread lifecycle
    state: Arc<AtomicU8>,
    running: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl DeepFilterProcessor {
    /// The 48 kHz core; `None` at any other rate (`create` resamples around it).
    pub fn new(sample_rate: f32) -> Option<Self> {
        if (sample_rate - MODEL_RATE).abs() > 1.0 {
            return None;
        }
        Self::spawn(false)
    }

    /// The core with its worker thread. `jitter`: see the field.
    fn spawn(jitter: bool) -> Option<Self> {
        let (mut this, mut w) = Self::unspawned();
        this.jitter = jitter;
        let running = Arc::clone(&this.running);
        let state = Arc::clone(&this.state);
        let atten_lim = Arc::clone(&this.atten_lim_bits);
        let post_filter = Arc::clone(&this.post_filter_bits);

        // Spawn dedicated worker thread for DeepFilterNet inference
        let worker_handle = std::thread::Builder::new()
            .name("relight-deepfilter-worker".to_string())
            .spawn(move || {
                let _stop = StopOnDrop(Arc::clone(&running), Arc::clone(&state));
                // Boost thread priority on Windows
                #[cfg(target_os = "windows")]
                let _mmcss = relight_addon_api::mmcss::boost_current_thread_to_pro_audio();

                // Initialize DfTract entirely inside the worker thread (DfTract is !Send, so owning
                // it solely on this thread satisfies Rust safety guarantees with zero unsafe code).
                // Both models up front: libDF bakes the channel count into
                // the graphs, and loading one later would stall this thread
                // (and the audio it serves) for the ~0.5 s that takes.
                let params = DfParams::default();
                let load = |ch: usize| {
                    let mut r_params = RuntimeParams::default_with_ch(ch);
                    r_params.atten_lim_db = 24.0;
                    r_params.post_filter_beta = POST_FILTER_DEFAULT;
                    r_params.post_filter = true;
                    DfTract::new(params.clone(), &r_params)
                };

                let mut model = match load(2).and_then(|stereo| Ok(MonoSwitch::new(stereo, load(1)?))) {
                    Ok(m) => m,
                    Err(e) => {
                        // `_stop` makes process() pass audio through.
                        log::error!("Failed to initialize DeepFilterNet model in worker: {e}");
                        state.store(LOAD_FAILED, Ordering::Relaxed);
                        return;
                    }
                };

                // The hop buffers are reused, but libDF allocates per hop —
                // fine on this thread, never on the audio thread.
                // `atten_lim` is a *linear* factor inside DfTract — go through the
                // setters (they convert dB), and only on change (they log).
                let (mut last_atten, mut last_post) = (f32::NAN, f32::NAN);
                while running.load(Ordering::Relaxed) {
                    let current_atten = f32::from_bits(atten_lim.load(Ordering::Relaxed));
                    let current_post = f32::from_bits(post_filter.load(Ordering::Relaxed));
                    if current_atten != last_atten {
                        // Below 0.01 dB libDF switches to a zero-delay bypass,
                        // a hop out of step with every other setting.
                        model.stereo.set_atten_lim(current_atten.max(0.1));
                        model.mono.set_atten_lim(current_atten.max(0.1));
                        last_atten = current_atten;
                    }
                    if current_post != last_post {
                        model.stereo.set_pf_beta(current_post);
                        model.mono.set_pf_beta(current_post);
                        last_post = current_post;
                    }
                    if !w.step(&mut model) {
                        // Sleep briefly (1ms) to yield CPU when waiting for more audio frames
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            });

        match worker_handle {
            Ok(h) => this.worker = Some(h),
            Err(e) => {
                log::error!("Failed to spawn DeepFilterNet worker thread: {e}");
                return None;
            }
        }
        Some(this)
    }

    /// The audio side and the worker state wired to it, no thread yet. It
    /// starts out flushing: nothing is queued until the model has loaded.
    fn unspawned() -> (Self, Worker) {
        // Lock-free SPSC rings between the audio thread and the worker.
        let (prod_to_worker, input) = HeapRb::<[f32; 2]>::new(RB_CAPACITY).split();
        let (output, cons_from_worker) = HeapRb::<[f32; 4]>::new(RB_CAPACITY).split();
        let bits = |v: f32| Arc::new(AtomicU32::new(v.to_bits()));
        let flush = Arc::new(AtomicBool::new(true));
        let last_vad_bits = bits(0.0);
        let state = Arc::new(AtomicU8::new(LOADING));
        let worker = Worker {
            input,
            output,
            flush: Arc::clone(&flush),
            vad_bits: Arc::clone(&last_vad_bits),
            state: Arc::clone(&state),
            noisy: Array2::zeros((2, HOP_SIZE)),
            enh: Array2::zeros((2, HOP_SIZE)),
            prev: Array2::zeros((2, HOP_SIZE)),
        };
        let this = Self {
            prod_to_worker,
            cons_from_worker,
            // Headroom: half a hop — inference time varies from hop to hop.
            trimmer: relight_addon_api::rt::BacklogTrimmer::new(48_000, HOP_SIZE / 2),
            dry_l: VecDeque::with_capacity(RB_CAPACITY + HOP_SIZE),
            dry_r: VecDeque::with_capacity(RB_CAPACITY + HOP_SIZE),
            dry_ahead: 0,
            warmup: 0,
            dry_only: 0,
            xfade: 0,
            flush,
            flushing: true,
            resync: false,
            latency: pipeline_latency(HOP_SIZE) as u32,
            jitter: false,

            atten_lim_bits: bits(24.0),
            post_filter_bits: bits(POST_FILTER_DEFAULT),
            mix: 1.0,
            output_gain: 1.0,
            mix_s: 1.0,
            gain_s: 1.0,
            started: false,

            last_vad_bits,
            state,
            running: Arc::new(AtomicBool::new(true)),
            worker: None,
        };
        (this, worker)
    }

    /// `pipeline_latency(n)`, plus the slack a jittering block size needs.
    fn pipeline_len(&self, n: usize) -> usize {
        pipeline_latency(n) + if self.jitter { gcd(n, HOP_SIZE) } else { 0 }
    }

    /// Fresh pipeline for block size `n`, right after a flush (the worker's
    /// input is empty), `pipeline_len(n)` long from the first block:
    /// `warmup` entries cover the blocks before the first hop can be back
    /// plus the margin, then the hop the worker's first output is aligned
    /// to, then `e` zeros that also go to the worker. After a reset `dry_*`
    /// is all zeros (silence). After a resync it holds the aligned dry
    /// already queued, played as is until the model has real input. The
    /// first worker sample is due on a fixed block, so a late one is an
    /// ordinary underrun.
    fn prime(&mut self, n: usize) {
        let len = self.pipeline_len(n);
        let warmup = HOP_SIZE.div_ceil(n) * n + margin(n);
        let e = len - HOP_SIZE - warmup;
        for q in [&mut self.dry_l, &mut self.dry_r] {
            if !self.resync {
                q.clear();
            }
            // Same block size: already `len`. Otherwise keep the newest.
            while q.len() > len {
                q.pop_front();
            }
            while q.len() < len {
                q.push_front(0.0);
            }
        }
        for _ in 0..e {
            let _ = self.prod_to_worker.try_push([0.0; 2]);
        }
        self.dry_ahead = 0;
        self.warmup = warmup;
        self.dry_only = if self.resync { len - warmup } else { 0 };
        self.resync = false;
        self.xfade = 0;
        self.trimmer = relight_addon_api::rt::BacklogTrimmer::new(48_000, HOP_SIZE / 2);
    }
}

impl Drop for DeepFilterProcessor {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl AddonProcessor for DeepFilterProcessor {
    fn status(&self) -> AddonStatus {
        match self.state.load(Ordering::Relaxed) {
            LOADING => AddonStatus::Loading,
            LOAD_FAILED => AddonStatus::Error("model failed to load"),
            PANICKED => AddonStatus::Error("noise suppressor worker stopped unexpectedly"),
            _ => AddonStatus::Ok,
        }
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32], meters: &mut [f32]) {
        meters[0] = self.get_vad();
        let n = left.len().min(right.len());
        if !self.running.load(Ordering::Relaxed) {
            self.latency = 0;
            return; // the model failed to load or the worker died: pass through
        }
        if n == 0 {
            return;
        }

        // A worker stall leaves a debt of samples played dry (`dry_ahead`)
        // in `dry_*`. Past the normal pipeline + this block + 3 hops, resync
        // instead of letting it ratchet toward the 1 s ring size: flush the
        // backlog and re-prime to exactly `pipeline_latency(n)`.
        let max_pipeline = self.pipeline_len(n) + gcd(n, HOP_SIZE) + n + 3 * HOP_SIZE;
        self.started = true;
        let k = one_pole(PARAM_SMOOTH_MS, MODEL_RATE);
        if !self.flushing && self.dry_l.len() + n > max_pipeline {
            self.flush.store(true, Ordering::Release);
            self.flushing = true;
            self.resync = true;
            // The debt is played already: what is left is the aligned dry.
            self.dry_l.drain(..self.dry_ahead);
            self.dry_r.drain(..self.dry_ahead);
            self.dry_ahead = 0;
        }
        if self.flushing {
            // Load, then drain: once the flag reads clear, every hop the
            // worker pushed before clearing it is visible and goes here.
            let busy = self.flush.load(Ordering::Acquire);
            self.cons_from_worker.clear();
            if busy {
                if !self.resync && self.state.load(Ordering::Relaxed) == LOADING {
                    // The model is still loading: not silence but the dry
                    // signal, through `dry_*` as a delay line of the length
                    // the pipeline will have, so the wet fades in later
                    // without a jump in time.
                    self.resync = true;
                    let len = self.pipeline_len(n);
                    for q in [&mut self.dry_l, &mut self.dry_r] {
                        q.clear();
                        q.resize(len, 0.0);
                    }
                }
                if self.resync {
                    // `dry_*` as a delay line: the aligned dry, no gap.
                    for i in 0..n {
                        if self.dry_l.len() < self.dry_l.capacity() {
                            self.dry_l.push_back(finite_or_zero(left[i]));
                            self.dry_r.push_back(finite_or_zero(right[i]));
                        }
                    }
                    for i in 0..n {
                        glide(&mut self.mix_s, self.mix, k);
                        glide(&mut self.gain_s, self.output_gain, k);
                        left[i] = self.dry_l.pop_front().unwrap_or(0.0) * self.gain_s;
                        right[i] = self.dry_r.pop_front().unwrap_or(0.0) * self.gain_s;
                    }
                    self.latency = self.dry_l.len() as u32;
                } else {
                    left.fill(0.0);
                    right.fill(0.0);
                    self.latency = self.pipeline_len(n) as u32;
                }
                return;
            }
            self.flushing = false;
            self.prime(n);
        }

        for i in 0..n {
            // Sanitised in place: the live-input fallback below plays it.
            left[i] = finite_or_zero(left[i]);
            right[i] = finite_or_zero(right[i]);
            // `dry_*` never outgrows its preallocation (no RT allocation),
            // and only samples the worker accepted are mirrored.
            if self.dry_l.len() < self.dry_l.capacity() && self.prod_to_worker.try_push([left[i], right[i]]).is_ok() {
                self.dry_l.push_back(left[i]);
                self.dry_r.push_back(right[i]);
            }
        }

        // Every worker sample carries the exact dry sample the model was fed
        // for it, so wet/dry mixing stays in phase at any `mix` (mixing
        // against dry from a different point in time comb-filters).
        //
        // Underrun (the worker is late): play the dry continuation at the
        // current latency, not silence. When the worker catches up, the
        // samples already played dry are skipped and the wet fades back in.
        let trimmed = self.trimmer.before_pop(&mut self.cons_from_worker, n).min(self.dry_l.len());
        self.dry_l.drain(..trimmed);
        self.dry_r.drain(..trimmed);
        self.dry_ahead = self.dry_ahead.saturating_sub(trimmed);
        self.dry_only = self.dry_only.saturating_sub(trimmed);
        for i in 0..n {
            // Per sample: a per-block step in either is zipper noise.
            glide(&mut self.mix_s, self.mix, k);
            glide(&mut self.gain_s, self.output_gain, k);
            let (mix, gain) = (self.mix_s, self.gain_s);
            if self.warmup > 0 {
                // No worker sample yet: zeros after a reset, dry after a resync.
                self.warmup -= 1;
                left[i] = self.dry_l.pop_front().unwrap_or(0.0) * gain;
                right[i] = self.dry_r.pop_front().unwrap_or(0.0) * gain;
                continue;
            }
            if self.dry_ahead > 0 {
                // Every worker sample has a dry entry, so `k` never outruns `dry_*`.
                let k = self.cons_from_worker.skip(self.dry_ahead);
                self.dry_l.drain(..k);
                self.dry_r.drain(..k);
                self.dry_ahead -= k;
                self.dry_only = self.dry_only.saturating_sub(k);
                self.xfade = XFADE;
            }
            let frame = if self.dry_ahead == 0 { self.cons_from_worker.try_pop() } else { None };
            match frame {
                Some(_) if self.dry_only > 0 => {
                    // Made from the priming zeros: play the queued dry instead.
                    self.dry_only -= 1;
                    if self.dry_only == 0 {
                        self.xfade = XFADE;
                    }
                    left[i] = self.dry_l.pop_front().unwrap_or(0.0) * gain;
                    right[i] = self.dry_r.pop_front().unwrap_or(0.0) * gain;
                }
                Some([wl, wr, dl, dr]) => {
                    self.dry_l.pop_front();
                    self.dry_r.pop_front();
                    let m = mix * (1.0 - self.xfade as f32 / XFADE as f32);
                    self.xfade = self.xfade.saturating_sub(1);
                    left[i] = (dl + m * (wl - dl)) * gain;
                    right[i] = (dr + m * (wr - dr)) * gain;
                }
                None => {
                    // Past the end of the pipeline (worker stalled longer
                    // than it holds): the live input, still not silence.
                    let (dl, dr) = match (self.dry_l.get(self.dry_ahead), self.dry_r.get(self.dry_ahead)) {
                        (Some(&l), Some(&r)) => {
                            self.dry_ahead += 1;
                            (l, r)
                        }
                        _ => (left[i], right[i]),
                    };
                    left[i] = dl * gain;
                    right[i] = dr * gain;
                }
            }
        }
        self.latency = (self.dry_l.len() - self.dry_ahead) as u32;
        meters[0] = self.get_vad(); // after the block, so the meter isn't one block stale
    }

    fn set_parameter(&mut self, id: u32, value: f32) {
        match id {
            0 => {
                // Max Attenuation in dB (0.0 to 60.0)
                let val = value.clamp(0.0, 60.0);
                self.atten_lim_bits.store(val.to_bits(), Ordering::Relaxed);
            }
            1 => {
                // Post-filter strength = libDF's beta (0.0 to 0.1)
                let val = value.clamp(0.0, 0.1);
                self.post_filter_bits.store(val.to_bits(), Ordering::Relaxed);
            }
            2 => {
                // Mix (0.0 to 1.0)
                self.mix = value.clamp(0.0, 1.0);
                if !self.started {
                    self.mix_s = self.mix;
                }
            }
            3 => {
                // Output Gain (-24.0 to +12.0 dB)
                let db = value.clamp(-24.0, 12.0);
                self.output_gain = 10.0_f32.powf(db / 20.0);
                if !self.started {
                    self.gain_s = self.output_gain;
                }
            }
            _ => {}
        }
    }

    /// Drops everything queued (both rings, the dry copy, the model's
    /// memory) so un-bypassing doesn't replay stale audio. Doesn't wait for
    /// the worker: `process` plays silence until the worker has flushed
    /// (or, with the model still loading, the dry signal from here on).
    fn reset(&mut self) {
        self.flush.store(true, Ordering::Release);
        self.flushing = true;
        self.resync = false; // silence, not the stale dry
        self.dry_l.clear();
        self.dry_r.clear();
        self.mix_s = self.mix;
        self.gain_s = self.output_gain;
        self.last_vad_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    /// The pipeline length as of the last block: `pipeline_len` of the
    /// block size; underruns don't add to it.
    fn latency_samples(&self) -> u32 { self.latency }
}

impl DeepFilterProcessor {
    fn get_vad(&self) -> f32 {
        f32::from_bits(self.last_vad_bits.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod golden_helpers;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn golden_deep_filter() {
        use crate::golden_helpers::*;
        for (suffix, params) in [("default", &[][..]), ("custom", CUSTOM_DEEP)] {
            let mut df = DeepFilterProcessor::new(48000.0).unwrap();
            for &(id, v) in params {
                df.set_parameter(id, v);
            }
            // Wait for the worker after each block so timing can't change the output.
            wait_for_model(&df);
            let (mut l, mut r) = golden_input();
            for (cl, cr) in l.chunks_mut(480).zip(r.chunks_mut(480)) {
                df.process(cl, cr, &mut [0.0]);
                settle(&df);
            }
            let out: Vec<f32> = l.iter().zip(&r).flat_map(|(a, b)| [*a, *b]).collect();
            check_or_write(&format!("deep_filter_{suffix}"), &out);
        }
    }

    /// Blocks until the worker has loaded the model (its start-up flush done).
    fn wait_for_model(df: &DeepFilterProcessor) {
        let t = std::time::Instant::now();
        while df.flush.load(Ordering::Acquire) {
            assert!(t.elapsed() < Duration::from_secs(30), "model never loaded");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Blocks until the worker has turned every full hop queued so far into output.
    fn settle(df: &DeepFilterProcessor) {
        let t = std::time::Instant::now();
        loop {
            // Input first: a hop in flight has left the input but not reached the output yet.
            let queued = df.prod_to_worker.occupied_len();
            let done = df.cons_from_worker.occupied_len();
            if queued < HOP_SIZE && done == df.dry_l.len() - HOP_SIZE - queued {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "worker stalled");
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    /// Max Attenuation 0 dB must not switch libDF to its zero-delay bypass:
    /// the output stays one model hop behind, where `latency_samples` says.
    #[test]
    #[ignore]
    fn zero_attenuation_keeps_hop_alignment() {
        use crate::golden_helpers::lcg;
        let n = 256;
        let mut df = DeepFilterProcessor::new(48000.0).unwrap();
        df.set_parameter(0, 0.0);
        df.set_parameter(2, 1.0);
        wait_for_model(&df);
        let input: Vec<f32> = lcg(7, 96_000).iter().map(|v| 0.1 * v).collect();
        let mut out = Vec::with_capacity(input.len());
        let t0 = std::time::Instant::now();
        for (k, chunk) in input.chunks(n).enumerate() {
            let (mut l, mut r) = (chunk.to_vec(), chunk.to_vec());
            df.process(&mut l, &mut r, &mut [0.0]);
            out.extend(l);
            // Real-time pacing: block k+1 is due (k+1)·n samples after the start.
            let due = Duration::from_secs_f64(((k + 1) * n) as f64 / 48_000.0);
            if let Some(wait) = due.checked_sub(t0.elapsed()) {
                std::thread::sleep(wait);
            }
        }
        let lat = df.latency_samples() as usize;
        // Cross-correlate the last 0.25 s of output against the input.
        let (from, to) = (out.len() - 12_000, out.len());
        let xcorr = |lag: usize| (from..to).map(|t| out[t] * input[t - lag]).sum::<f32>();
        let best = (0..4000).max_by(|&a, &b| xcorr(a).total_cmp(&xcorr(b))).unwrap();
        eprintln!("zero attenuation: xcorr lag {best}, latency_samples {lat}");
        assert!(best.abs_diff(lat) <= 4, "xcorr lag {best} vs latency_samples {lat}");
    }

    /// After a reset the real model holds no audio from before it (libDF's
    /// rolling spectra and STFT overlap included): silence in, silence out.
    #[test]
    #[ignore]
    fn real_model_reset_leaves_nothing_behind() {
        use crate::golden_helpers::lcg;
        let mut df = DeepFilterProcessor::new(48000.0).unwrap();
        wait_for_model(&df);
        for chunk in lcg(3, 48_000).chunks(480) {
            let (mut l, mut r) = (chunk.to_vec(), chunk.to_vec());
            df.process(&mut l, &mut r, &mut [0.0]);
            settle(&df);
        }
        df.process(&mut [0.3; 480], &mut [0.3; 480], &mut [0.0]); // still queued at the reset
        df.reset();
        let mut peak = 0.0f32;
        for _ in 0..200 {
            let (mut l, mut r) = ([0.0f32; 480], [0.0f32; 480]);
            df.process(&mut l, &mut r, &mut [0.0]);
            peak = l.iter().chain(&r).fold(peak, |m, v| m.max(v.abs()));
            if df.flushing {
                std::thread::sleep(Duration::from_millis(2));
            } else {
                settle(&df);
            }
        }
        assert!(!df.flushing, "the worker never finished the flush");
        assert_eq!(peak, 0.0, "stale audio after reset");
    }

    #[test]
    fn runs_resampled_at_other_rates() {
        assert!(DeepFilterProcessor::new(44100.0).is_none(), "the bare core is 48 kHz only");
        assert!(create(12_345.0).is_none(), "no resampler for this ratio");
        let mut df = create(44_100.0).expect("44.1 kHz runs resampled");
        for _ in 0..20 {
            let (mut l, mut r) = (vec![0.05f32; 512], vec![-0.05f32; 512]);
            df.process(&mut l, &mut r, &mut [0.0]);
            assert!(l.iter().chain(&r).all(|v| v.is_finite()));
        }
        assert!(df.latency_samples() > 882, "latency {}", df.latency_samples());
    }

    /// While the model loads, the output is the input delayed by the
    /// pipeline's length — not silence — and stays exactly that when the
    /// worker comes up: no gap, no jump (the fake model's wet is the dry).
    #[test]
    fn initial_load_plays_the_aligned_dry() {
        for n in [128, 256, 480, 512] {
            let (df, w) = DeepFilterProcessor::unspawned();
            let mut h = Harness { df, w, model: PrevHop::new(2) };
            let loading = 40;
            let mut out = Vec::new();
            for k in 0..loading + 48_000 / n {
                // The worker (the model) only comes up after `loading` blocks.
                out.extend(h.ramp_block(n, k, k < loading));
                if k < loading {
                    assert_eq!(h.df.status(), AddonStatus::Loading);
                }
                assert_eq!(h.df.latency_samples() as usize, want_latency(n), "n={n} block {k}");
            }
            assert_eq!(h.df.status(), AddonStatus::Ok);
            assert_same(&out, &ideal(n, out.len()), &format!("n={n}"));
        }
    }

    /// A reset (un-bypass) while the model is still loading must not replay
    /// what the delay line held before it.
    #[test]
    fn reset_while_loading_drops_the_stale_dry() {
        let n = 256;
        let (df, w) = DeepFilterProcessor::unspawned();
        let mut h = Harness { df, w, model: PrevHop::new(2) };
        for _ in 0..20 {
            h.df.process(&mut vec![9.0f32; n], &mut vec![9.0f32; n], &mut [0.0]);
        }
        h.df.reset();
        let out: Vec<f32> = (0..40).flat_map(|k| h.ramp_block(n, k, k < 10)).collect();
        assert_same(&out, &ideal(n, out.len()), "after the reset");
    }

    /// At a host rate other than 48 kHz the block size alternates (557/558
    /// for 512 at 44.1 kHz), wherever the pipeline was primed: no underrun,
    /// constant latency, and the output is the ramp delayed by exactly it.
    #[test]
    fn jittering_block_sizes_never_underrun() {
        for (first, pattern) in [(0, [557usize, 558, 557, 557]), (1, [558, 557, 558, 558]), (0, [69, 70, 70, 70])] {
            let mut h = Harness::new();
            h.df.jitter = true;
            let (mut t, mut out, mut lat) = (0usize, Vec::new(), 0);
            for k in 0..400 {
                let n = pattern[(k + first) % 4];
                let mut l: Vec<f32> = (0..n).map(|i| (t + i + 1) as f32).collect();
                let mut r: Vec<f32> = l.iter().map(|v| -v).collect();
                h.df.process(&mut l, &mut r, &mut [0.0]);
                h.worker();
                assert_eq!(h.df.dry_ahead, 0, "{pattern:?}: underrun in block {k}");
                if k == 0 {
                    lat = h.df.latency_samples() as usize;
                    assert_eq!(lat, want_latency(n) + gcd(n, 480));
                }
                assert_eq!(h.df.latency_samples() as usize, lat, "{pattern:?}: block {k}");
                out.extend(l);
                t += n;
            }
            let want: Vec<f32> = (0..out.len()).map(|t| if t < lat { 0.0 } else { (t - lat + 1) as f32 }).collect();
            assert_same(&out, &want, &format!("{pattern:?}"));
        }
    }

    /// Mix and output gain glide per sample: a jump in either never steps
    /// the output by more than a 10 ms glide allows.
    #[test]
    fn mix_and_gain_changes_are_click_free() {
        let n = 256;
        let mut h = Harness::new();
        h.model.mute = true; // wet = silence, dry = 1.0: the output is (1 − mix) · gain
        let block = |h: &mut Harness| {
            let (mut l, mut r) = (vec![1.0f32; n], vec![1.0f32; n]);
            h.df.process(&mut l, &mut r, &mut [0.0]);
            h.worker();
            l
        };
        h.df.set_parameter(2, 0.0);
        for _ in 0..40 {
            block(&mut h);
        }
        let mut out = block(&mut h);
        assert_eq!(out[n - 1], 1.0, "settled at mix 0, gain 0 dB");
        h.df.set_parameter(2, 1.0);
        for _ in 0..10 {
            out.extend(block(&mut h));
        }
        h.df.set_parameter(2, 0.0);
        h.df.set_parameter(3, 12.0);
        for _ in 0..60 {
            out.extend(block(&mut h));
        }
        let step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        // The largest target jump here is 3.98 (gain 1 → 3.98 at mix 0); one
        // sample of a 10 ms glide moves 1/480 of it.
        assert!(step < 0.01, "max step {step}");
        assert_eq!(*out.last().unwrap(), 10f32.powf(12.0 / 20.0), "reaches the target exactly");
        assert_eq!((h.df.mix_s, h.df.gain_s), (h.df.mix, h.df.output_gain));
    }

    #[test]
    fn deep_filter_initializes_and_processes() {
        let mut df = DeepFilterProcessor::new(48000.0).expect("DeepFilterProcessor should initialize at 48kHz");
        
        // Test parameters
        df.set_parameter(0, 30.0); // max atten
        df.set_parameter(1, 0.5);  // post filter
        df.set_parameter(2, 0.8);  // mix
        df.set_parameter(3, -6.0); // gain

        // Process a block
        let mut left = vec![0.05f32; 480];
        let mut right = vec![-0.05f32; 480];
        df.process(&mut left, &mut right, &mut [0.0]);

        assert_eq!(left.len(), 480);
        assert_eq!(right.len(), 480);
        // Ensure no NaN or infinity produced
        for s in left.iter().chain(right.iter()) {
            assert!(s.is_finite(), "Output sample must be finite");
        }

        let vad = df.get_vad();
        assert!((0.0..=1.0).contains(&vad), "VAD must be in [0.0, 1.0]");
    }

    /// Speech-like test signal: syllables of a 120 Hz harmonic series (4 a
    /// second) over white noise 30 dB down.
    fn speechish(n: usize, seed: u32) -> Vec<f32> {
        use crate::golden_helpers::lcg;
        let noise = lcg(seed, n);
        (0..n)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                let tau = std::f32::consts::TAU;
                let syllable = (0.5 - 0.5 * (tau * 4.0 * t).cos()).powi(2);
                let voice: f32 = (1..=20).map(|h| (tau * 120.0 * h as f32 * t).sin() / h as f32).sum();
                0.2 * syllable * voice + 0.01 * noise[i]
            })
            .collect()
    }

    /// Fake model: its "enhanced" output is the previous hop, exactly what
    /// libDF's STFT delay gives, so the pipeline output is bit-exact.
    /// `mute` makes it output silence instead (a wet unlike the dry).
    struct PrevHop {
        prev: Array2<f32>,
        mute: bool,
        /// Hops processed.
        runs: usize,
    }

    impl PrevHop {
        fn new(channels: usize) -> Self {
            Self { prev: Array2::zeros((channels, HOP_SIZE)), mute: false, runs: 0 }
        }
    }

    impl HopModel for PrevHop {
        fn process_hop(&mut self, noisy: ArrayView2<f32>, mut enh: ArrayViewMut2<f32>) -> Option<f32> {
            self.runs += 1;
            enh.assign(&self.prev);
            if self.mute {
                enh.fill(0.0);
            }
            self.prev.assign(&noisy);
            Some(0.0)
        }
        fn restart(&mut self) {
            self.prev.fill(0.0);
        }
    }

    fn gcd(a: usize, b: usize) -> usize { if b == 0 { a } else { gcd(b, a % b) } }

    /// Inference margin below 480-sample blocks: whole blocks covering 5 ms.
    fn want_margin(n: usize) -> usize { if n < 480 { 240usize.div_ceil(n) * n } else { 0 } }

    /// The hop the model delays by, plus a hop and a block, less what the
    /// block grid shares with the hop grid, plus the inference margin.
    fn want_latency(n: usize) -> usize { 960 + n - gcd(n, 480) + want_margin(n) }

    /// The audio side driven against the real worker loop with a `PrevHop`
    /// model, run by hand between blocks (an instant worker).
    struct Harness<M = PrevHop> {
        df: DeepFilterProcessor,
        w: Worker,
        model: M,
    }

    impl Harness {
        fn new() -> Self {
            Self::with(PrevHop::new(2))
        }
    }

    impl<M: HopModel> Harness<M> {
        fn with(model: M) -> Self {
            let (df, w) = DeepFilterProcessor::unspawned();
            let mut h = Self { df, w, model };
            h.worker(); // the start-up flush: "model loaded"
            h
        }
        /// Runs the worker (flush included) until it is idle.
        fn worker(&mut self) {
            while self.w.step(&mut self.model) {}
        }
        /// Block `k` of a ramp (1, 2, 3, ... on L, negated on R), then the
        /// worker unless it is stalled. Returns L's output.
        fn ramp_block(&mut self, n: usize, k: usize, stalled: bool) -> Vec<f32> {
            let mut l: Vec<f32> = (0..n).map(|i| (k * n + i + 1) as f32).collect();
            let mut r: Vec<f32> = l.iter().map(|v| -v).collect();
            self.df.process(&mut l, &mut r, &mut [0.0]);
            if !stalled {
                self.worker();
            }
            l
        }
        fn ramp(&mut self, n: usize, blocks: usize) -> Vec<f32> {
            (0..blocks).flat_map(|k| self.ramp_block(n, k, false)).collect()
        }
    }

    /// The ramp delayed by exactly `want_latency(n)`: silence, then 1, 2, 3, ...
    fn ideal(n: usize, len: usize) -> Vec<f32> {
        let lat = want_latency(n);
        (0..len).map(|t| if t < lat { 0.0 } else { (t - lat + 1) as f32 }).collect()
    }

    fn assert_same(got: &[f32], want: &[f32], what: &str) {
        if let Some(t) = (0..got.len()).find(|&t| got[t] != want[t]) {
            let lo = t.saturating_sub(3);
            panic!("{what}: first mismatch at {t}: got {:?}, want {:?}", &got[lo..(t + 4).min(got.len())], &want[lo..(t + 4).min(want.len())]);
        }
    }

    /// Hop `k` of a stream: `mono` = both channels the same, else R = −L.
    fn hop_of(k: usize, mono: bool) -> Array2<f32> {
        Array2::from_shape_fn((2, HOP_SIZE), |(c, i)| (k * HOP_SIZE + i + 1) as f32 * if c == 1 && !mono { -1.0 } else { 1.0 })
    }

    /// Which model runs when: mono from the first hop of an identical
    /// stream, stereo from the first hop that differs, mono again only
    /// after a second of identical audio (silence doesn't count).
    #[test]
    fn mono_switch_follows_the_channels() {
        let mut m = MonoSwitch::new(PrevHop::new(2), PrevHop::new(1));
        let mut enh = Array2::zeros((2, HOP_SIZE));
        let mut k = 0;
        let step = |m: &mut MonoSwitch<PrevHop>, hop: &Array2<f32>, enh: &mut Array2<f32>| {
            m.process_hop(hop.view(), enh.view_mut());
        };
        for _ in 0..50 {
            step(&mut m, &hop_of(k, true), &mut enh);
            k += 1;
            assert!(m.is_mono);
            assert_eq!(enh.row(0), enh.row(1));
        }
        assert_eq!((m.mono.runs, m.stereo.runs), (50, 0), "an identical stream never runs the stereo model");

        step(&mut m, &hop_of(k, false), &mut enh);
        k += 1;
        assert!(!m.is_mono, "the first hop that differs switches back");
        assert_eq!(enh, hop_of(k - 2, true), "its output is still the last identical hop");
        step(&mut m, &hop_of(k, false), &mut enh);
        k += 1;
        assert_eq!(enh.row(0), hop_of(k - 2, false).row(0), "the stereo model's first hop: L exact");
        let want = hop_of(k - 2, false);
        assert_eq!(enh[[1, 0]], want[[0, 0]], "R: the fade starts from the mono output");
        let last = HOP_SIZE - 1;
        assert!((enh[[1, last]] - want[[1, last]]).abs() <= 2.0 * want[[0, last]] / HOP_SIZE as f32 + 1.0, "R: and ends a step from its own");
        step(&mut m, &hop_of(k, false), &mut enh);
        k += 1;
        assert_eq!(enh, hop_of(k - 2, false), "stereo from then on");

        // A pause: silence is identical, but says nothing about the source.
        let (mono_runs, silence) = (m.mono.runs, Array2::zeros((2, HOP_SIZE)));
        for _ in 0..3 * MONO_AFTER {
            step(&mut m, &silence, &mut enh);
        }
        assert!(!m.is_mono && m.mono.runs == mono_runs, "silence switched to mono");

        for n in 1..=MONO_AFTER + 1 {
            assert!(!m.is_mono, "switched after only {} identical hops", n - 1);
            step(&mut m, &hop_of(k, true), &mut enh);
            k += 1;
            if n > 1 {
                assert_eq!(enh, hop_of(k - 2, true), "hop {n}: exact through the switch");
            }
        }
        assert!(m.is_mono, "a second of identical audio switches to mono");
        assert_eq!(m.mono.runs, mono_runs + MONO_PRIME + 1, "the mono model is primed for {MONO_PRIME} hops only");
        let stereo_runs = m.stereo.runs;
        step(&mut m, &hop_of(k, true), &mut enh);
        assert_eq!(enh, hop_of(k - 1, true));
        assert_eq!(m.stereo.runs, stereo_runs);

        m.restart();
        step(&mut m, &hop_of(0, false), &mut enh);
        assert!(!m.is_mono, "after a restart the first hop picks the model");
    }

    /// Through the whole pipeline: the switches change neither the latency
    /// nor the alignment, and leave no gap — the output is the input delayed
    /// by exactly the latency, but for R during the one hop it fades from
    /// the mono model's output (L) to the stereo model's.
    #[test]
    fn mono_switches_keep_latency_and_alignment() {
        for n in [128, 256, 480, 512] {
            let mut h = Harness::with(MonoSwitch::new(PrevHop::new(2), PrevHop::new(1)));
            let lat = want_latency(n);
            // Identical, different from 0.5 s, identical from 1 s, different from 3 s.
            let stereo_at = |t: usize| (24_000..48_000).contains(&t) || t >= 144_000;
            let (mut out_l, mut out_r, mut modes) = (Vec::new(), Vec::new(), Vec::new());
            for k in 0..192_000 / n {
                let mut l: Vec<f32> = (0..n).map(|i| (k * n + i + 1) as f32).collect();
                let mut r: Vec<f32> = (0..n).map(|i| if stereo_at(k * n + i) { -l[i] } else { l[i] }).collect();
                h.df.process(&mut l, &mut r, &mut [0.0]);
                h.worker();
                assert_eq!(h.df.latency_samples() as usize, lat, "n={n} block {k}: latency");
                assert_eq!(h.df.dry_ahead, 0, "n={n} block {k}: underrun");
                out_l.extend(l);
                out_r.extend(r);
                modes.push(h.model.is_mono);
            }
            let mode_at = |t: usize| modes[t / n];
            assert!(mode_at(23_000), "n={n}: an identical stream starts mono");
            assert!(!mode_at(24_000 + 480 + n), "n={n}: stereo within a hop of the first sample that differs");
            assert!(!mode_at(48_000 + 100 * 480 - n - 1), "n={n}: mono again too early");
            assert!(mode_at(48_000 + 103 * 480 + n), "n={n}: not mono again after a second");
            assert!(!mode_at(144_000 + 480 + n), "n={n}: stereo again");

            assert_same(&out_l, &ideal(n, out_l.len()), &format!("n={n} L"));
            // The worker's hops start `e` priming zeros before the input (see `prime`).
            let e = lat - 480 - (480usize.div_ceil(n) * n + want_margin(n));
            let fade_hop = |t: usize| [24_000usize, 144_000].iter().any(|&d| (d + e) / 480 == (t + e) / 480);
            for (src, &got) in out_r[lat..].iter().enumerate() {
                let want = (src + 1) as f32 * if stereo_at(src) { -1.0 } else { 1.0 };
                if fade_hop(src) {
                    assert!(got.abs() <= want.abs(), "n={n}: R of input sample {src} in the fade: {got}");
                } else {
                    assert_eq!(got, want, "n={n}: R of input sample {src}");
                }
            }
        }
    }

    /// The real models through both switches: the mono model's output goes
    /// to both sides, and neither switch steps the output by more than the
    /// signal does there anyway — the same hops (a syllable's peak) from a
    /// stereo model that never switches, with 10 % for the two models'
    /// different histories.
    #[test]
    #[ignore]
    fn real_model_mono_switches_do_not_click() {
        let load = |ch: usize| {
            let mut rp = RuntimeParams::default_with_ch(ch);
            rp.atten_lim_db = 24.0;
            rp.post_filter_beta = POST_FILTER_DEFAULT;
            rp.post_filter = true;
            DfTract::new(DfParams::default(), &rp).unwrap()
        };
        let (mut m, mut plain) = (MonoSwitch::new(load(2), load(1)), load(2));
        // Syllable peaks are at hops 12.5 + 25 k: both switches land on one.
        let (to_mono, to_stereo, hops) = (112, 362, 450);
        let (a, b) = (speechish(hops * HOP_SIZE, 1), speechish(hops * HOP_SIZE, 2));
        let mut enh = Array2::zeros((2, HOP_SIZE));
        let (mut out_l, mut out_r, mut slowest) = (Vec::new(), Vec::new(), (0.0f64, 0));
        let (mut ref_l, mut ref_r) = (Vec::new(), Vec::new());
        for k in 0..hops {
            let mono = (to_mono..to_stereo).contains(&k);
            let noisy = Array2::from_shape_fn((2, HOP_SIZE), |(c, i)| if c == 0 || mono { a[k * HOP_SIZE + i] } else { b[k * HOP_SIZE + i] });
            let t = std::time::Instant::now();
            assert!(m.process_hop(noisy.view(), enh.view_mut()).is_some());
            let ms = t.elapsed().as_secs_f64() * 1e3;
            if ms > slowest.0 {
                slowest = (ms, k);
            }
            assert_eq!(m.is_mono, (to_mono + MONO_AFTER..to_stereo).contains(&k), "hop {k}");
            if m.is_mono && k > to_mono + MONO_AFTER {
                assert_eq!(enh.row(0), enh.row(1), "hop {k}: mono output differs between the sides");
            }
            out_l.extend(enh.row(0).iter().copied());
            out_r.extend(enh.row(1).iter().copied());
            assert!(plain.process_hop(noisy.view(), enh.view_mut()).is_some());
            ref_l.extend(enh.row(0).iter().copied());
            ref_r.extend(enh.row(1).iter().copied());
        }
        eprintln!("slowest hop: {:.2} ms (hop {})", slowest.0, slowest.1);
        let step = |x: &[f32], hops: std::ops::Range<usize>| {
            x[hops.start * HOP_SIZE - 1..hops.end * HOP_SIZE + 1].windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max)
        };
        // Stereo → mono fades in hop 212; mono → stereo in hop 363.
        for (what, fade) in [("to mono", to_mono + MONO_AFTER), ("to stereo", to_stereo + 1)] {
            for (side, x, plain) in [("L", &out_l, &ref_l), ("R", &out_r, &ref_r)] {
                let (at, want) = (step(x, fade - 1..fade + 2), step(plain, fade - 1..fade + 2));
                eprintln!("{what} {side}: largest step {at:.5} at the switch, {want:.5} without one");
                assert!(at <= 1.1 * want, "{what} {side}: step {at} at the switch, {want} without one");
            }
        }
    }

    #[test]
    fn large_blocks_do_not_drop_hops() {
        for n in [256, 441, 2048, 4096] {
            let mut h = Harness::new();
            let out = h.ramp(n, 150_000 / n);
            let s = out.iter().position(|&v| v != 0.0).expect("no output");
            assert_eq!(out[s], 1.0, "n={n}: the first input samples were dropped");
            let want: Vec<f32> = (1..=out.len() - s).map(|v| v as f32).collect();
            assert_same(&out[s..], &want, &format!("n={n}"));
        }
    }

    #[test]
    fn startup_never_underruns() {
        for n in [128, 256, 512, 1024] {
            let mut h = Harness::new();
            let mut out = Vec::new();
            for k in 0..48_000 / n {
                out.extend(h.ramp_block(n, k, false));
                assert_eq!(h.df.dry_ahead, 0, "n={n}: underrun in block {k}");
            }
            assert_same(&out, &ideal(n, out.len()), &format!("n={n}"));
        }
    }

    #[test]
    fn underrun_resume_neither_repeats_nor_adds_latency() {
        let n = 256;
        let mut h = Harness::new();
        let mut out = Vec::new();
        for k in 0..200 {
            out.extend(h.ramp_block(n, k, (100..103).contains(&k)));
            if k == 102 {
                assert!(h.df.dry_ahead > 0, "the stall never underran");
            }
            assert_eq!(h.df.latency_samples() as usize, want_latency(n), "block {k}");
        }
        assert_same(&out, &ideal(n, out.len()), "stall 3 blocks");
    }

    #[test]
    fn latency_reports_pipeline_length() {
        for n in [128, 256, 441, 480, 512, 1024, 2048] {
            let mut h = Harness::new();
            let at = 20_000;
            let mut out = Vec::new();
            for k in 0..60_000 / n {
                let mut l: Vec<f32> = (k * n..(k + 1) * n).map(|t| if t == at { 1.0 } else { 0.0 }).collect();
                let mut r = l.clone();
                h.df.process(&mut l, &mut r, &mut [0.0]);
                out.extend(l);
                h.worker();
            }
            let peak = out.iter().position(|&v| v == 1.0).expect("impulse lost");
            assert_eq!(peak - at, want_latency(n), "n={n}: impulse delay");
            assert_eq!(h.df.latency_samples() as usize, want_latency(n), "n={n}: reported");
        }
    }

    /// A stall long enough to overflow the pipeline cap resyncs (flush and
    /// re-prime) instead of dropping hops, so the latency comes back to
    /// exactly `want_latency` and stays there without underruns. The
    /// resync plays the aligned dry, so the ramp never has a gap or a jump.
    #[test]
    fn long_stall_resyncs_to_pipeline_latency() {
        for n in [128, 256, 512, 4096] {
            let mut h = Harness::new();
            // Drain the backlog (up to a block + margin + a hop), then overflow the 1440 + g slack.
            let stall = (n + want_margin(n) + 480 + 1440 + gcd(n, 480)) / n + 2;
            let (from, to) = (60, 60 + stall);
            let blocks = to + 96_000 / n;
            let mut out = Vec::new();
            let mut resynced = false;
            for k in 0..blocks {
                out.extend(h.ramp_block(n, k, (from..to).contains(&k)));
                resynced |= h.df.flushing;
                // One block after the stall the worker has flushed; from the next on, steady.
                if k > to {
                    assert_eq!(h.df.latency_samples() as usize, want_latency(n), "n={n} block {k}: latency");
                    assert_eq!(h.df.dry_ahead, 0, "n={n} block {k}: underrun");
                }
            }
            assert!(resynced, "n={n}: a {stall}-block stall should resync");
            assert_same(&out, &ideal(n, out.len()), &format!("n={n}: output through the stall and resync"));
        }
    }

    /// A worker that takes 5 ms per hop (release p99 inference plus the
    /// 1 ms poll), stepped on a fixed schedule: half of real time, but more
    /// than a short block. The margin means it never underruns.
    #[test]
    fn slow_real_time_worker_never_underruns() {
        for n in [64, 128, 256] {
            let mut h = Harness::new();
            let busy = 240.0f64; // samples per hop
            let mut done_at: VecDeque<f64> = VecDeque::new(); // finish time of each started hop
            let mut free = 0.0f64;
            let mut out = Vec::new();
            for k in 0..96_000 / n {
                let now = (k * n) as f64;
                while done_at.front().is_some_and(|&t| t <= now) {
                    done_at.pop_front();
                    assert!(h.w.step(&mut h.model));
                }
                out.extend(h.ramp_block(n, k, true));
                // Hops that became complete with this block start when the worker is free.
                for _ in done_at.len()..h.w.input.occupied_len() / HOP_SIZE {
                    free = free.max(now) + busy;
                    done_at.push_back(free);
                }
                assert_eq!(h.df.dry_ahead, 0, "n={n} block {k}: underrun");
            }
            assert_same(&out, &ideal(n, out.len()), &format!("n={n}"));
        }
    }

    #[test]
    fn reset_drains_pipeline() {
        let n = 256;
        let mut h = Harness::new();
        h.ramp(n, 40);
        // Stale input still queued for the worker, then the host bypasses and resets.
        let mut l = vec![5.0f32; n];
        let mut r = l.clone();
        h.df.process(&mut l, &mut r, &mut [0.0]);
        h.df.reset();
        // Audio resumes before the worker got to the flush.
        let before = h.w.input.occupied_len();
        for _ in 0..2 {
            let (mut l, mut r) = (vec![0.5f32; n], vec![0.5f32; n]);
            h.df.process(&mut l, &mut r, &mut [0.0]);
            assert!(l.iter().chain(&r).all(|&v| v == 0.0), "output while flushing: {:?}", &l[..4]);
        }
        assert_eq!(h.w.input.occupied_len(), before, "pushed to the worker while flushing");
        // A hop the worker finished just before it saw the flush.
        for _ in 0..HOP_SIZE {
            h.w.output.try_push([7.0; 4]).unwrap();
        }
        h.worker();
        let out = h.ramp(n, 48_000 / n);
        assert_same(&out, &ideal(n, out.len()), "after reset");
    }

    #[test]
    fn non_finite_input_never_reaches_worker() {
        let mut h = Harness::new();
        let mut l = vec![0.1f32; 480];
        let mut r = vec![0.1f32; 480];
        for (i, v) in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY].into_iter().enumerate() {
            l[i * 7] = v;
            r[i * 11] = v;
        }
        for _ in 0..4 {
            let (mut a, mut b) = (l.clone(), r.clone());
            h.df.process(&mut a, &mut b, &mut [0.0]);
            assert!(a.iter().chain(&b).all(|v| v.is_finite()), "non-finite output");
        }
        assert!(h.df.dry_l.iter().chain(&h.df.dry_r).all(|v| v.is_finite()), "non-finite dry");
        assert!(h.w.input.occupied_len() > 0);
        while let Some([a, b]) = h.w.input.try_pop() {
            assert!(a.is_finite() && b.is_finite(), "non-finite sample reached the worker");
        }
    }

    /// Resuming after an underrun fades from the dry continuation to the
    /// wet over 2 ms instead of switching in one sample.
    #[test]
    fn underrun_resume_crossfades_to_wet() {
        let n = 256;
        let mut h = Harness::new();
        h.model.mute = true; // wet = silence, dry = 1.0
        let block = |h: &mut Harness| {
            let (mut l, mut r) = (vec![1.0f32; n], vec![1.0f32; n]);
            h.df.process(&mut l, &mut r, &mut [0.0]);
            l
        };
        for _ in 0..20 {
            block(&mut h);
            h.worker();
        }
        for _ in 0..5 {
            block(&mut h); // worker stalled
        }
        assert!(h.df.dry_ahead > 0, "the stall never underran");
        h.worker();
        let out = block(&mut h);
        let fade = &out[..XFADE + 1];
        assert_eq!(fade[0], 1.0, "starts from the dry level");
        assert!(fade.windows(2).all(|w| w[1] < w[0]), "fades monotonically: {fade:?}");
        assert!(out[XFADE..].iter().all(|&v| v == 0.0), "fully wet after 2 ms");
    }

    #[test]
    fn inference_error_emits_previous_hop() {
        let (mut prod, mut cons) = HeapRb::<[f32; 4]>::new(2 * HOP_SIZE).split();
        let hop = |v: f32| Array2::from_shape_fn((2, HOP_SIZE), |(c, i)| v + c as f32 * 1000.0 + i as f32);
        let (noisy, mut prev) = (hop(5000.0), hop(0.0));
        emit_hop(&mut prod, None, &noisy, &mut prev);
        assert_eq!(cons.occupied_len(), HOP_SIZE);
        for i in 0..HOP_SIZE {
            let (l, r) = (i as f32, 1000.0 + i as f32);
            assert_eq!(cons.try_pop(), Some([l, r, l, r]), "sample {i}: wet and dry are the previous hop");
        }
        assert_eq!(prev, noisy, "the failed hop is the next one's dry");
    }

    #[test]
    fn worker_panic_falls_back_to_dry() {
        let mut h = Harness::new();
        let running = Arc::clone(&h.df.running);
        let state = Arc::clone(&h.df.state);
        assert_eq!(h.df.status(), AddonStatus::Ok);
        let _ = std::thread::spawn(move || {
            let _stop = StopOnDrop(running, state);
            panic!("simulated worker panic");
        })
        .join();
        let input: Vec<f32> = (0..256).map(|i| i as f32 * 0.001).collect();
        let (mut l, mut r) = (input.clone(), input.clone());
        h.df.process(&mut l, &mut r, &mut [0.0]);
        assert_eq!(l, input, "passes audio through");
        assert_eq!(h.df.latency_samples(), 0);
        assert!(matches!(h.df.status(), AddonStatus::Error(_)));
    }

    #[test]
    fn loading_until_the_model_is_ready() {
        let (df, mut w) = DeepFilterProcessor::unspawned();
        assert_eq!(df.status(), AddonStatus::Loading);
        let mut model = PrevHop::new(2);
        while w.step(&mut model) {}
        assert_eq!(df.status(), AddonStatus::Ok);
    }

    #[test]
    fn migrate_v1_post_filter() {
        let migrate = ADDON.migrate.expect("version 2 migrates the post-filter");
        assert_eq!(ADDON.version, 2);
        let mut p = vec![(0, 24.0), (1, 0.2), (2, 0.5)];
        migrate(1, &mut p);
        assert_eq!(p, [(0, 24.0), (1, 0.02), (2, 0.5)]);
        for (v1, v2) in [(1.0, 0.1), (0.0, 0.0), (0.05, 0.005)] {
            let mut p = vec![(1, v1)];
            migrate(1, &mut p);
            assert_eq!(p, [(1, v2)], "{v1}");
        }
        let mut p = vec![(1, 0.05)];
        migrate(2, &mut p);
        assert_eq!(p, [(1, 0.05)], "already v2");
    }

    /// Inference at ~60% of real time: underruns play dry, and when the
    /// debt outgrows the pipeline cap the processor resyncs (still playing
    /// dry, never silence) instead of letting the pipeline ratchet up.
    #[test]
    fn a_worker_slower_than_real_time_keeps_the_pipeline_bounded() {
        let mut h = Harness::new();
        let block = 256;
        let cap = want_latency(block) + gcd(block, 480) + block + 3 * HOP_SIZE;
        let mut resyncs = 0;
        for k in 0..2000 {
            let input: Vec<f32> = (0..block).map(|i| 0.5 + 0.1 * (((k * block + i) as f32) * 0.01).sin()).collect();
            let (mut l, mut r) = (input.clone(), input);
            let was_flushing = h.df.flushing;
            h.df.process(&mut l, &mut r, &mut [0.0]);
            resyncs += usize::from(!was_flushing && h.df.flushing);
            // Past the start-up silence (the pipeline).
            if k * block > want_latency(block) {
                assert!(l.iter().all(|&s| s > 0.3), "block {k}: gap in the output");
            }
            assert!(h.df.dry_l.len() <= cap, "block {k}: pipeline piled up to {}", h.df.dry_l.len());
            assert!(h.df.latency_samples() as usize <= want_latency(block), "block {k}: latency {}", h.df.latency_samples());
            // One step every third block (480 per 768 samples).
            if k % 3 == 0 {
                h.w.step(&mut h.model);
            }
        }
        assert!(resyncs > 0, "never resynced");
    }
}
