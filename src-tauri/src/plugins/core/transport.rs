//! The host transport handed to plugins: always playing, a tempo the user
//! sets, a fixed time signature, a sample position that runs with the audio.
//! One clock for the whole chain — every plugin sees the same position for
//! a block.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// The default tempo. The tempo plugins should be told is [`tempo_bpm`].
pub const TEMPO_BPM: f64 = 120.0;
pub const MIN_TEMPO_BPM: f64 = 20.0;
pub const MAX_TEMPO_BPM: f64 = 999.0;
pub const TIME_SIG_NUM: u16 = 4;
pub const TIME_SIG_DENOM: u16 = 4;

static SAMPLE_POS: AtomicI64 = AtomicI64::new(0);
// `TEMPO_BPM.to_bits()`, spelled out: `f64::to_bits` is not const at this
// crate's minimum Rust version (the test below keeps the two in step).
static TEMPO_BITS: AtomicU64 = AtomicU64::new(0x405E_0000_0000_0000);

/// The current tempo. Lock-free: called on the audio thread per block.
pub fn tempo_bpm() -> f64 {
    f64::from_bits(TEMPO_BITS.load(Ordering::Relaxed))
}

/// `bpm` clamped to what the host accepts; `None` for NaN.
pub fn clamp_tempo(bpm: f64) -> Option<f64> {
    (!bpm.is_nan()).then(|| bpm.clamp(MIN_TEMPO_BPM, MAX_TEMPO_BPM))
}

/// Sets the tempo (clamped to 20–999 BPM; NaN is ignored) and returns the
/// tempo now in effect.
// ponytail: the musical position is samples x tempo, so it jumps when the
// tempo changes. Accumulate quarters per block if a plugin needs it continuous.
pub fn set_tempo_bpm(bpm: f64) -> f64 {
    if let Some(bpm) = clamp_tempo(bpm) {
        TEMPO_BITS.store(bpm.to_bits(), Ordering::Relaxed);
    }
    tempo_bpm()
}

/// Sample position of the block being processed.
pub fn position() -> i64 {
    SAMPLE_POS.load(Ordering::Relaxed)
}

/// Audio thread, once per block after the chain ran.
pub fn advance(frames: usize) {
    SAMPLE_POS.fetch_add(frames as i64, Ordering::Relaxed);
}

/// Position in quarter notes at the current tempo.
pub fn quarters(samples: i64, sample_rate: f64) -> f64 {
    quarters_at(samples, sample_rate, tempo_bpm())
}

fn quarters_at(samples: i64, sample_rate: f64, bpm: f64) -> f64 {
    if sample_rate <= 0.0 {
        return 0.0;
    }
    samples as f64 / sample_rate * bpm / 60.0
}

/// Quarter-note position where the bar containing `quarters` starts.
pub fn bar_start(quarters: f64) -> f64 {
    let bar_len = TIME_SIG_NUM as f64 * 4.0 / TIME_SIG_DENOM as f64;
    (quarters / bar_len).floor() * bar_len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn musical_position_follows_the_sample_position() {
        assert_eq!(quarters_at(48_000, 48_000.0, 120.0), 2.0, "1 s at 120 BPM");
        assert_eq!(quarters_at(48_000, 48_000.0, 90.0), 1.5);
        assert_eq!(quarters(0, 0.0), 0.0);
        assert_eq!(bar_start(0.0), 0.0);
        assert_eq!(bar_start(3.99), 0.0);
        assert_eq!(bar_start(9.5), 8.0);
    }

    #[test]
    fn tempo_is_clamped_to_20_through_999_and_nan_is_refused() {
        assert_eq!(clamp_tempo(140.5), Some(140.5));
        assert_eq!(clamp_tempo(1.0), Some(20.0));
        assert_eq!(clamp_tempo(5000.0), Some(999.0));
        assert_eq!(clamp_tempo(f64::INFINITY), Some(999.0));
        assert_eq!(clamp_tempo(f64::NAN), None);
        assert_eq!(TEMPO_BPM, 120.0, "the default every saved config without a tempo gets");
        assert_eq!(0x405E_0000_0000_0000u64, TEMPO_BPM.to_bits(), "TEMPO_BITS starts at the default");
    }
}
