use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use crate::audio::vu_meter::VUMeter;

/// One interleaved stereo frame. Ring buffers between legs carry whole
/// frames so a producer/consumer race can never split an L/R pair (which
/// used to leave the channels swapped until the next split).
pub type StereoFrame = [f32; 2];

/// What a started leg actually got from its device, in frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegInfo {
    /// Block the device runs at (ASIO buffer, WASAPI endpoint buffer/period).
    pub buffer_frames: u32,
    /// Delay this leg adds: its buffering plus what the device reports.
    pub latency_frames: u32,
}

/// Pushes `left`/`right` as frames with one ring update. Returns how many
/// frames did not fit (overruns).
pub fn push_frames(prod: &mut ringbuf::HeapProd<StereoFrame>, left: &[f32], right: &[f32]) -> u64 {
    use ringbuf::traits::Producer;
    let n = left.len().min(right.len());
    (n - prod.push_iter(left.iter().zip(right).map(|(&l, &r)| [l, r]))) as u64
}

/// Fills `left`/`right` from the bridge ring through the drift reader and
/// records what went missing in `state`'s counters.
pub fn read_frames(
    reader: &mut crate::audio::drift::DriftReader,
    cons: &mut ringbuf::HeapCons<StereoFrame>,
    left: &mut [f32],
    right: &mut [f32],
    state: &MixerState,
) {
    let stats = reader.read(cons, left, right);
    if stats.underruns > 0 {
        state.underrun_count.fetch_add(stats.underruns, Ordering::Relaxed);
    }
    if stats.trimmed > 0 {
        state.trimmed_frames.fetch_add(stats.trimmed, Ordering::Relaxed);
    }
}

/// Mirrors a processed block to the virtual-output ring, if there is one.
/// Frames that do not fit count as overruns while that ring still has a reader.
pub fn mirror_frames(virt: &mut Option<ringbuf::HeapProd<StereoFrame>>, left: &[f32], right: &[f32], state: &MixerState) {
    use ringbuf::traits::Observer;
    let Some(prod) = virt else { return };
    let dropped = push_frames(prod, left, right);
    if dropped > 0 && prod.read_is_held() {
        state.overrun_count.fetch_add(dropped, Ordering::Relaxed);
    }
}

/// Sets FTZ|DAZ in MXCSR for its lifetime and restores the caller's value
/// on drop (JUCE's `ScopedNoDenormals`). Denormals reaching an IIR/reverb
/// tail on silence cost 10–100× per op — a CPU spike exactly when the input
/// goes quiet. Scoped per block, not set once per thread, because the ASIO
/// callback runs on the driver's own thread, whose float mode isn't ours.
struct NoDenormals(#[cfg(target_arch = "x86_64")] u32);

impl NoDenormals {
    #[inline]
    fn new() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            let mut old: u32 = 0;
            // SAFETY: stmxcsr/ldmxcsr only read/write the 4-byte operand and
            // this thread's MXCSR; FTZ (bit 15) | DAZ (bit 6) change float
            // results only for subnormals.
            unsafe {
                std::arch::asm!("stmxcsr [{}]", in(reg) &mut old, options(nostack, preserves_flags));
                let new = old | 0x8040;
                std::arch::asm!("ldmxcsr [{}]", in(reg) &new, options(nostack, preserves_flags));
            }
            Self(old)
        }
        #[cfg(not(target_arch = "x86_64"))]
        Self()
    }
}

impl Drop for NoDenormals {
    #[inline]
    fn drop(&mut self) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: restores the MXCSR value saved in `new`.
        unsafe {
            std::arch::asm!("ldmxcsr [{}]", in(reg) &self.0, options(nostack, preserves_flags));
        }
    }
}

pub type AudioProcessFn =Box<dyn Fn(&mut [f32], &mut [f32]) + Send + 'static>;

pub struct MixerState {
    pub process_fn: Arc<Mutex<Option<AudioProcessFn>>>,
    pub vu_meter: Arc<VUMeter>,
    pub muted: Arc<std::sync::atomic::AtomicBool>,
    pub loopback_enabled: Arc<std::sync::atomic::AtomicBool>,
    pub dsp_load_u32: Arc<std::sync::atomic::AtomicU32>,
    pub output_is_asio: bool,
    /// Frames the bridge ring could not supply to this mixer stage's output
    /// (played as silence) — surfaced via `AudioStatus::underrun_count`.
    pub underrun_count: Arc<std::sync::atomic::AtomicU64>,
    /// Frames this stage could not push to the virtual-output ring (full).
    pub overrun_count: Arc<std::sync::atomic::AtomicU64>,
    /// Frames dropped from the bridge ring to cut a backlog too large to
    /// resample away (see `drift`).
    pub trimmed_frames: Arc<std::sync::atomic::AtomicU64>,
    /// Set by an output thread whose device failed (see `AudioManager::get_status`).
    pub stream_failed: Arc<std::sync::atomic::AtomicBool>,
}

/// Result of processing one audio block: whether to mirror it to the
/// virtual-output producer, plus the exact `muted`/`loopback` snapshot
/// used to decide that, so the caller can reuse the SAME snapshot for the
/// main-output gate instead of re-reading the atomics (which could race
/// against a UI-thread toggle and let the two gates disagree for a block).
pub struct MixerBlockResult {
    pub mirror_to_virtual: bool,
    pub is_muted: bool,
    pub is_loopback: bool,
}

/// Runs the plugin chain in place on `left`/`right`, updates the VU meter
/// and DSP-load estimate, and resolves the mute/loopback gate. Returns
/// whether the caller should mirror this block to the virtual-output
/// producer (the caller owns that ring buffer, not this function), plus
/// the `is_muted`/`is_loopback` snapshot used to decide it.
///
/// Extracted verbatim from the original `AudioManager::toggle_monitoring`
/// output-stream closure so both the ASIO and WASAPI backends share one
/// implementation instead of two hand-kept-in-sync copies.
pub fn process_block(left: &mut [f32], right: &mut [f32], state: &MixerState, sample_rate_hz: f64) -> MixerBlockResult {
    let _no_denormals = NoDenormals::new();
    let t0 = std::time::Instant::now();
    if let Ok(guard) = state.process_fn.try_lock() {
        if let Some(ref f) = *guard {
            f(left, right);
            let dsp_ns = t0.elapsed().as_nanos() as f64;
            if sample_rate_hz > 0.0 && !left.is_empty() {
                let block_ns = left.len() as f64 / sample_rate_hz * 1_000_000_000.0;
                if block_ns > 0.0 {
                    let ratio = (dsp_ns / block_ns) * 100.0;
                    let measured = if ratio.is_finite() { ratio.clamp(0.0, 100.0) as f32 } else { 0.0 };
                    let old = f32::from_bits(state.dsp_load_u32.load(Ordering::Relaxed));
                    let smoothed = old * 0.9 + measured * 0.1;
                    state.dsp_load_u32.store(smoothed.to_bits(), Ordering::Relaxed);
                }
            }
        }
    }

    state.vu_meter.update(left, right, t0);
    state.vu_meter.loudness.update(left, right, sample_rate_hz);

    // Read mute and loopback flags once so both output paths (this
    // function's virtual-mirror decision, and the caller's main-output
    // gate) use the exact same snapshot for this block.
    let is_muted = state.muted.load(Ordering::Relaxed);
    let is_loopback = state.loopback_enabled.load(Ordering::Relaxed);

    // ASIO: main output follows mute, virtual mirror follows loopback.
    // Non-ASIO: main output follows loopback, virtual mirror follows !mute.
    // (Matches the pre-existing manager.rs gate polarity exactly.)
    let mirror_to_virtual = if state.output_is_asio { is_loopback } else { !is_muted };
    MixerBlockResult { mirror_to_virtual, is_muted, is_loopback }
}

/// Resolves whether the main hardware-output path should currently be
/// silent. Callers combine this with `frame < frames_to_process` from
/// their own ring-buffer-drain bookkeeping.
pub fn main_output_gate_open(output_is_asio: bool, muted: bool, loopback: bool) -> bool {
    if output_is_asio { !muted } else { loopback }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn state(output_is_asio: bool) -> MixerState {
        MixerState {
            process_fn: std::sync::Arc::new(std::sync::Mutex::new(None)),
            vu_meter: std::sync::Arc::new(crate::audio::vu_meter::VUMeter::new()),
            muted: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            loopback_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            dsp_load_u32: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            output_is_asio,
            underrun_count: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            overrun_count: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            trimmed_frames: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            stream_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[test]
    fn push_frames_keeps_pairs_and_reports_what_did_not_fit() {
        use ringbuf::{HeapRb, traits::{Consumer, Split}};
        let (mut prod, mut cons) = HeapRb::<StereoFrame>::new(3).split();
        assert_eq!(push_frames(&mut prod, &[0.1, 0.2], &[-0.1, -0.2]), 0);
        assert_eq!(push_frames(&mut prod, &[0.3, 0.4, 0.5], &[-0.3, -0.4, -0.5]), 2, "one slot left");
        assert_eq!(cons.pop_iter().collect::<Vec<_>>(), [[0.1, -0.1], [0.2, -0.2], [0.3, -0.3]]);
    }

    #[test]
    fn mirror_overruns_count_only_while_the_ring_has_a_reader() {
        use ringbuf::{HeapRb, traits::Split};
        let s = state(false);
        let (prod, cons) = HeapRb::<StereoFrame>::new(2).split();
        let mut virt = Some(prod);
        mirror_frames(&mut virt, &[0.0; 5], &[0.0; 5], &s);
        assert_eq!(s.overrun_count.load(Ordering::Relaxed), 3);
        drop(cons); // virtual leg failed to start: nobody is listening
        mirror_frames(&mut virt, &[0.0; 5], &[0.0; 5], &s);
        assert_eq!(s.overrun_count.load(Ordering::Relaxed), 3);
        mirror_frames(&mut None, &[0.0; 5], &[0.0; 5], &s);
    }

    #[test]
    fn read_frames_counts_underruns_per_frame() {
        use ringbuf::{HeapRb, traits::{Producer, Split}};
        let s = state(false);
        let (mut prod, mut cons) = HeapRb::<StereoFrame>::new(8).split();
        prod.try_push([0.1, -0.1]).unwrap();
        let mut reader = crate::audio::drift::DriftReader::new(48_000);
        let (mut l, mut r) = ([9.0f32; 4], [9.0f32; 4]);
        read_frames(&mut reader, &mut cons, &mut l, &mut r, &s);
        assert_eq!((l, r), ([0.0, 0.0, 0.1, 0.0], [0.0, 0.0, -0.1, 0.0]));
        assert_eq!(s.underrun_count.load(Ordering::Relaxed), 3, "one underrun per missing frame, not per sample");
        assert_eq!(s.trimmed_frames.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn main_output_gate_polarity_matches_backend() {
        // ASIO: main output follows mute (open when NOT muted).
        assert!(main_output_gate_open(true, false, false));
        assert!(!main_output_gate_open(true, true, false));
        // Non-ASIO: main output follows loopback, independent of mute.
        assert!(main_output_gate_open(false, true, true));
        assert!(!main_output_gate_open(false, false, false));
    }

    #[test]
    fn asio_virtual_mirror_follows_loopback_not_mute() {
        let s = state(true);
        s.muted.store(true, Ordering::Relaxed);
        s.loopback_enabled.store(true, Ordering::Relaxed);
        let mut l = vec![0.5f32; 4];
        let mut r = vec![0.5f32; 4];
        let result = process_block(&mut l, &mut r, &s, 48_000.0);
        assert!(result.mirror_to_virtual, "ASIO output: virtual mirror must follow loopback flag, not mute");
        assert!(result.is_muted);
        assert!(result.is_loopback);
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn chain_runs_with_denormals_flushed_and_mode_is_restored_after() {
        let s = state(false);
        *s.process_fn.lock().unwrap() = Some(Box::new(|l: &mut [f32], _r: &mut [f32]| {
            l[0] *= 0.5; // MIN_POSITIVE * 0.5 is subnormal unless FTZ is on
        }));
        let mut l = vec![f32::MIN_POSITIVE];
        let mut r = vec![0.0f32];
        process_block(&mut l, &mut r, &s, 48_000.0);
        assert_eq!(l[0], 0.0, "subnormal result must be flushed inside the block");
        let after = std::hint::black_box(f32::MIN_POSITIVE) * 0.5;
        assert!(after > 0.0, "caller's float mode must be restored");
    }

    #[test]
    fn plugin_chain_runs_when_lock_uncontended() {
        let s = state(false);
        *s.process_fn.lock().unwrap() = Some(Box::new(|l: &mut [f32], r: &mut [f32]| {
            for s in l.iter_mut() { *s *= 0.5; }
            for s in r.iter_mut() { *s *= 0.5; }
        }));
        let mut l = vec![1.0f32; 4];
        let mut r = vec![1.0f32; 4];
        process_block(&mut l, &mut r, &s, 48_000.0);
        assert_eq!(l[0], 0.5);
        assert_eq!(r[0], 0.5);
    }
}
