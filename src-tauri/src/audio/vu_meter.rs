use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::time::{Duration, Instant};
use serde::{Deserialize, Serialize};

#[inline(always)]
fn load_f32(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

#[inline(always)]
fn store_f32(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

/// VU Meter data for a single channel
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct VUChannel {
    /// Current peak level (0.0 - 1.0)
    pub peak: f32,
    /// Peak hold value (0.0 - 1.0)
    pub peak_hold: f32,
    /// RMS (Root Mean Square) level for average loudness
    pub rms: f32,
}

impl Default for VUChannel {
    fn default() -> Self {
        Self {
            peak: 0.0,
            peak_hold: 0.0,
            rms: 0.0,
        }
    }
}

/// VU Meter state for stereo audio
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VUData {
    pub left: VUChannel,
    pub right: VUChannel,
    /// Output loudness over the last 400 ms / 3 s, in LUFS (see `loudness`).
    pub momentary_lufs: f32,
    pub short_term_lufs: f32,
}

impl Default for VUData {
    fn default() -> Self {
        let floor = crate::audio::loudness::LUFS_FLOOR;
        Self { left: VUChannel::default(), right: VUChannel::default(), momentary_lufs: floor, short_term_lufs: floor }
    }
}

/// Lock-free VU meter — safe to call from the realtime audio callback.
///
/// All writable fields are stored as atomic bitwise f32 (`AtomicU32`) so
/// the audio thread never blocks. Peak hold timestamps use `AtomicI64`.
pub struct VUMeter {
    // peaks (written by audio thread, read by UI thread)
    left_peak:  AtomicU32,
    right_peak: AtomicU32,
    // smoothed RMS
    left_rms:   AtomicU32,
    right_rms:  AtomicU32,
    // peak hold value + timestamp (nanos, relative to meter creation)
    left_hold_val:  AtomicU32,
    right_hold_val: AtomicU32,
    left_hold_ns:   AtomicI64,
    right_hold_ns:  AtomicI64,

    created_at:       Instant,
    hold_duration_ns: i64, // nanos
    decay_rate:       f32,
    /// LUFS of the same signal; fed by `mixer::process_block`, which knows
    /// the sample rate.
    pub loudness: crate::audio::loudness::LoudnessMeter,
}

impl VUMeter {
    pub fn new() -> Self {
        Self {
            left_peak:      AtomicU32::new(0.0f32.to_bits()),
            right_peak:     AtomicU32::new(0.0f32.to_bits()),
            left_rms:       AtomicU32::new(0.0f32.to_bits()),
            right_rms:      AtomicU32::new(0.0f32.to_bits()),
            left_hold_val:  AtomicU32::new(0.0f32.to_bits()),
            right_hold_val: AtomicU32::new(0.0f32.to_bits()),
            left_hold_ns:   AtomicI64::new(0),
            right_hold_ns:  AtomicI64::new(0),
            created_at:     Instant::now(),
            hold_duration_ns: Duration::from_secs(3).as_nanos() as i64,
            decay_rate:     0.95,
            loudness:       crate::audio::loudness::LoudnessMeter::new(),
        }
    }

    /// Called from the realtime audio callback — zero locks, zero allocations.
    /// `now` should be `Instant::now()` captured once per audio block by the caller
    /// to avoid a second syscall inside this function.
    pub fn update(&self, left: &[f32], right: &[f32], now: Instant) {
        // Single pass per channel: accumulate peak (max abs) and sum-of-squares (for RMS) together.
        let (peak_l, sq_sum_l) = left.iter().fold((0.0f32, 0.0f32), |(peak, sq), s| {
            (peak.max(s.abs()), sq + s * s)
        });
        let (peak_r, sq_sum_r) = right.iter().fold((0.0f32, 0.0f32), |(peak, sq), s| {
            (peak.max(s.abs()), sq + s * s)
        });

        // Decay/smoothing coefficients are defined per REFERENCE_FRAMES and
        // scaled to this block's length, so the meter moves at the same speed
        // whatever the buffer size (a fixed per-block factor made it fall 16×
        // faster at 64 samples than at 1024).
        const REFERENCE_FRAMES: f32 = 1024.0;
        let blocks = left.len().max(right.len()) as f32 / REFERENCE_FRAMES;
        let decay = self.decay_rate.powf(blocks);

        // Decay then clamp new peak up
        let decayed_l = (load_f32(&self.left_peak) * decay).max(peak_l);
        let decayed_r = (load_f32(&self.right_peak) * decay).max(peak_r);
        store_f32(&self.left_peak, decayed_l);
        store_f32(&self.right_peak, decayed_r);

        // RMS smoothing
        const RMS_SMOOTH: f32 = 0.8;
        let rms_l = if !left.is_empty() { (sq_sum_l / left.len() as f32).sqrt() } else { 0.0 };
        let rms_r = if !right.is_empty() { (sq_sum_r / right.len() as f32).sqrt() } else { 0.0 };
        let smooth = RMS_SMOOTH.powf(blocks);
        store_f32(&self.left_rms,  load_f32(&self.left_rms)  * smooth + rms_l * (1.0 - smooth));
        store_f32(&self.right_rms, load_f32(&self.right_rms) * smooth + rms_r * (1.0 - smooth));

        // Peak hold using elapsed nanos since creation — caller provides `now` so
        // Instant::now() is called only once per audio block across all users.
        let now_ns = now.duration_since(self.created_at).as_nanos() as i64;

        let update_hold = |peak: f32, hold_val: &AtomicU32, hold_ns: &AtomicI64| {
            let elapsed = now_ns - hold_ns.load(Ordering::Relaxed);
            if peak > load_f32(hold_val) || elapsed > self.hold_duration_ns {
                store_f32(hold_val, peak);
                hold_ns.store(now_ns, Ordering::Relaxed);
            }
        };
        update_hold(peak_l, &self.left_hold_val,  &self.left_hold_ns);
        update_hold(peak_r, &self.right_hold_val, &self.right_hold_ns);
    }

    /// Called from the UI thread — snapshot of current values, never blocks audio.
    pub fn get_data(&self) -> VUData {
        let (momentary_lufs, short_term_lufs) = self.loudness.get();
        VUData {
            momentary_lufs,
            short_term_lufs,
            left: VUChannel {
                peak:      load_f32(&self.left_peak),
                peak_hold: load_f32(&self.left_hold_val),
                rms:       load_f32(&self.left_rms),
            },
            right: VUChannel {
                peak:      load_f32(&self.right_peak),
                peak_hold: load_f32(&self.right_hold_val),
                rms:       load_f32(&self.right_rms),
            },
        }
    }
}

impl Default for VUMeter {
    fn default() -> Self { Self::new() }
}

/// Convert linear amplitude to decibels
///
/// # Arguments
/// * `linear` - Linear amplitude (0.0 - 1.0)
///
/// # Returns
/// Decibels (-∞ to 0 dB), clamped to -60 dB minimum
#[allow(dead_code)]
pub fn to_db(linear: f32) -> f32 {
    const SILENCE_THRESHOLD: f32 = 0.00001; // -100 dB
    if linear > SILENCE_THRESHOLD {
        (20.0 * linear.log10()).max(-60.0)
    } else {
        f32::NEG_INFINITY
    }
}

/// Convert decibels to linear amplitude
#[allow(dead_code)]
pub fn from_db(db: f32) -> f32 {
    if db.is_finite() {
        10.0f32.powf(db / 20.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_vu_meter_peak_detection() {
        let vu = VUMeter::new();
        
        // Silence
        let silence = vec![0.0; 512];
        vu.update(&silence, &silence, Instant::now());
        let data = vu.get_data();
        assert!(data.left.peak < 0.001);
        assert!(data.right.peak < 0.001);

        // Full scale
        let full = vec![1.0; 512];
        vu.update(&full, &full, Instant::now());
        let data = vu.get_data();
        assert!(data.left.peak > 0.99);
        assert!(data.right.peak > 0.99);
    }
    
    #[test]
    fn decay_and_smoothing_do_not_depend_on_block_size() {
        let (big, small) = (VUMeter::new(), VUMeter::new());
        let loud = vec![0.8f32; 1024];
        let now = Instant::now();
        big.update(&loud, &loud, now);
        small.update(&loud, &loud, now);
        // The same 1024 frames of silence: one block vs sixteen.
        let silence = vec![0.0f32; 1024];
        big.update(&silence, &silence, now);
        for chunk in silence.chunks(64) {
            small.update(chunk, chunk, now);
        }
        let (b, s) = (big.get_data().left, small.get_data().left);
        assert!((b.peak - s.peak).abs() < 0.01, "peak {} vs {}", b.peak, s.peak);
        assert!((b.rms - s.rms).abs() < 0.01, "rms {} vs {}", b.rms, s.rms);
    }

    #[test]
    fn test_db_conversion() {
        assert_eq!(to_db(1.0), 0.0); // Full scale = 0 dB
        assert!(to_db(0.5) > -7.0 && to_db(0.5) < -5.0); // ~-6 dB
        assert!(to_db(0.0).is_infinite() && to_db(0.0).is_sign_negative());
        
        assert_eq!(from_db(0.0), 1.0);
        assert!((from_db(-6.0) - 0.5).abs() < 0.01);
    }
    
    #[test]
    fn test_peak_hold() {
        let vu = VUMeter::new();
        
        // Send peak
        let peak = vec![0.8; 256];
        vu.update(&peak, &peak, Instant::now());
        let data = vu.get_data();
        assert!(data.left.peak_hold > 0.75);

        // Send silence - peak hold should remain
        let silence = vec![0.0; 256];
        vu.update(&silence, &silence, Instant::now());
        let data = vu.get_data();
        assert!(data.left.peak_hold > 0.75, "Peak hold should persist");
    }
}
