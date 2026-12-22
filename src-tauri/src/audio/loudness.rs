//! Momentary (400 ms) and short-term (3 s) loudness of the stereo output,
//! ITU-R BS.1770 K-weighted, ungated. Fed from the audio thread next to the
//! VU meter: no locks, no allocation — all state lives in atomics, written
//! by the one thread that feeds the meter and loaded/stored once per block.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// Reported for silence and for anything quieter (BS.1770's absolute gate
/// level). Finite on purpose: JSON has no -inf.
pub const LUFS_FLOOR: f32 = -70.0;

/// 100 ms blocks: the momentary window is the last 4, short-term all 30.
const BLOCKS: usize = 30;
const MOMENTARY_BLOCKS: usize = 4;

#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

/// The two K-weighting stages (high shelf, then high-pass) for `rate`. The
/// standard only tabulates 48 kHz; these are the analog prototypes behind
/// that table, re-warped for the actual rate.
pub fn k_weighting(rate: f64) -> [Biquad; 2] {
    let shelf = {
        let (f0, gain_db, q) = (1681.974450955533, 3.999843853973347, 0.7071752369554196);
        let k = (std::f64::consts::PI * f0 / rate).tan();
        let vh = 10f64.powf(gain_db / 20.0);
        let vb = vh.powf(0.4996667741545416);
        let a0 = 1.0 + k / q + k * k;
        Biquad {
            b0: (vh + vb * k / q + k * k) / a0,
            b1: 2.0 * (k * k - vh) / a0,
            b2: (vh - vb * k / q + k * k) / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
        }
    };
    let highpass = {
        let (f0, q) = (38.13547087602444, 0.5003270373238773);
        let k = (std::f64::consts::PI * f0 / rate).tan();
        let a0 = 1.0 + k / q + k * k;
        Biquad { b0: 1.0, b1: -2.0, b2: 1.0, a1: 2.0 * (k * k - 1.0) / a0, a2: (1.0 - k / q + k * k) / a0 }
    };
    [shelf, highpass]
}

/// Loudness of a K-weighted mean square summed over L and R (both weigh 1.0).
pub fn lufs(mean_square: f64) -> f32 {
    if mean_square > 0.0 {
        ((-0.691 + 10.0 * mean_square.log10()) as f32).max(LUFS_FLOOR)
    } else {
        LUFS_FLOOR
    }
}

pub struct LoudnessMeter {
    rate: AtomicU32,
    /// Filter memory, `[channel][stage][z1, z2]` flattened (f64 bits).
    z: [AtomicU64; 8],
    /// Sum of weighted squares (both channels) in the block being filled.
    acc: AtomicU64,
    filled: AtomicU32,
    /// Mean square of each of the last `BLOCKS` blocks.
    ring: [AtomicU64; BLOCKS],
    head: AtomicU32,
    momentary: AtomicU32,
    short_term: AtomicU32,
}

impl LoudnessMeter {
    pub fn new() -> Self {
        Self {
            rate: AtomicU32::new(0),
            z: [const { AtomicU64::new(0) }; 8],
            acc: AtomicU64::new(0),
            filled: AtomicU32::new(0),
            ring: [const { AtomicU64::new(0) }; BLOCKS],
            head: AtomicU32::new(0),
            momentary: AtomicU32::new(LUFS_FLOOR.to_bits()),
            short_term: AtomicU32::new(LUFS_FLOOR.to_bits()),
        }
    }

    /// Audio thread, once per block of output.
    pub fn update(&self, left: &[f32], right: &[f32], rate: f64) {
        let rate_hz = rate.round() as u32;
        if rate_hz < 1000 {
            return;
        }
        if self.rate.swap(rate_hz, Relaxed) != rate_hz {
            self.reset();
        }
        let block_len = rate_hz / 10;
        let [shelf, highpass] = k_weighting(rate_hz as f64);
        let mut z: [f64; 8] = std::array::from_fn(|i| f64::from_bits(self.z[i].load(Relaxed)));
        let mut acc = f64::from_bits(self.acc.load(Relaxed));
        let mut filled = self.filled.load(Relaxed);

        // Transposed direct form II.
        #[inline(always)]
        fn run(f: &Biquad, z: &mut [f64], x: f64) -> f64 {
            let y = f.b0 * x + z[0];
            z[0] = f.b1 * x - f.a1 * y + z[1];
            z[1] = f.b2 * x - f.a2 * y;
            y
        }
        for (&l, &r) in left.iter().zip(right) {
            let (zl, zr) = z.split_at_mut(4);
            let (sl, sr) = (run(&shelf, &mut zl[..2], l as f64), run(&shelf, &mut zr[..2], r as f64));
            let (yl, yr) = (run(&highpass, &mut zl[2..], sl), run(&highpass, &mut zr[2..], sr));
            acc += yl * yl + yr * yr;
            filled += 1;
            if filled >= block_len {
                self.push_block(acc / block_len as f64);
                acc = 0.0;
                filled = 0;
            }
        }

        for (slot, v) in self.z.iter().zip(z) {
            slot.store(v.to_bits(), Relaxed);
        }
        self.acc.store(acc.to_bits(), Relaxed);
        self.filled.store(filled, Relaxed);
    }

    fn push_block(&self, mean_square: f64) {
        let head = self.head.load(Relaxed) as usize % BLOCKS;
        self.ring[head].store(mean_square.to_bits(), Relaxed);
        self.head.store(((head + 1) % BLOCKS) as u32, Relaxed);
        // Mean over the newest `n` blocks (slots not yet written are silence).
        let mean = |n: usize| (0..n).map(|i| f64::from_bits(self.ring[(head + BLOCKS - i) % BLOCKS].load(Relaxed))).sum::<f64>() / n as f64;
        self.momentary.store(lufs(mean(MOMENTARY_BLOCKS)).to_bits(), Relaxed);
        self.short_term.store(lufs(mean(BLOCKS)).to_bits(), Relaxed);
    }

    fn reset(&self) {
        for slot in self.z.iter().chain(&self.ring).chain([&self.acc]) {
            slot.store(0, Relaxed);
        }
        self.filled.store(0, Relaxed);
        self.head.store(0, Relaxed);
        self.momentary.store(LUFS_FLOOR.to_bits(), Relaxed);
        self.short_term.store(LUFS_FLOOR.to_bits(), Relaxed);
    }

    /// `(momentary, short-term)` in LUFS; any thread.
    pub fn get(&self) -> (f32, f32) {
        (f32::from_bits(self.momentary.load(Relaxed)), f32::from_bits(self.short_term.load(Relaxed)))
    }
}

impl Default for LoudnessMeter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coefficients_at_48k_are_the_ones_the_standard_tabulates() {
        let [s, h] = k_weighting(48_000.0);
        let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-6, "{a} vs {b}");
        close(s.b0, 1.53512485958697);
        close(s.b1, -2.69169618940638);
        close(s.b2, 1.19839281085285);
        close(s.a1, -1.69065929318241);
        close(s.a2, 0.73248077421585);
        close(h.a1, -1.99004745483398);
        close(h.a2, 0.99007225036621);
    }

    /// A 997 Hz sine at -20 dBFS (peak 0.1) on both channels reads -20.0
    /// LUFS: each channel's mean square is -23.01 dB, L + R at weight 1.0
    /// make -20.0, and the K-weighting gain at 997 Hz (+0.691 dB) is what
    /// the formula's -0.691 offset cancels. (EBU Tech 3341 case 1 is the
    /// same signal at -23.)
    #[test]
    fn a_997_hz_stereo_sine_at_minus_20_dbfs_reads_minus_20_lufs() {
        for rate in [44_100u32, 48_000, 96_000] {
            let meter = LoudnessMeter::new();
            let sine: Vec<f32> = (0..rate * 4)
                .map(|n| 0.1 * (2.0 * std::f64::consts::PI * 997.0 * n as f64 / rate as f64).sin() as f32)
                .collect();
            for block in sine.chunks(277) {
                meter.update(block, block, rate as f64);
            }
            let (momentary, short_term) = meter.get();
            assert!((momentary + 20.0).abs() < 0.2, "{rate} Hz: momentary {momentary}");
            assert!((short_term + 20.0).abs() < 0.2, "{rate} Hz: short-term {short_term}");
        }
    }

    #[test]
    fn silence_reads_the_floor_and_the_windows_have_their_lengths() {
        let meter = LoudnessMeter::new();
        assert_eq!(meter.get(), (LUFS_FLOOR, LUFS_FLOOR));
        let rate = 48_000.0;
        let loud = vec![0.5f32; 48_000];
        let quiet = vec![0.0f32; 48_000];
        // DC is removed by the high-pass, so use an alternating signal.
        let tone: Vec<f32> = loud.iter().enumerate().map(|(n, v)| if n % 48 < 24 { *v } else { -*v }).collect();
        meter.update(&tone, &tone, rate);
        let (m_loud, _) = meter.get();
        meter.update(&quiet, &quiet, rate);
        let (m, s) = meter.get();
        assert!(m < m_loud - 30.0, "1 s of silence empties the 400 ms window: {m}");
        assert!(s > m + 20.0, "but not the 3 s one: {s}");
        meter.update(&quiet, &quiet, 44_100.0);
        assert_eq!(meter.get(), (LUFS_FLOOR, LUFS_FLOOR), "a new rate starts over");
    }
}
