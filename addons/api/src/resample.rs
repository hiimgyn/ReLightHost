//! Streaming polyphase windowed-sinc resampler, and `Resampled`: a wrapper
//! that runs a fixed-rate add-on at any host rate. Real-time safe: every
//! buffer is allocated in the constructors.
use std::collections::VecDeque;

use crate::{AddonProcessor, AddonStatus};

/// Sinc zero crossings on each side of the kernel, at the lower of the two rates.
const ZERO_CROSSINGS: usize = 32;
/// Kaiser window shape: about 80 dB of stopband attenuation.
const KAISER_BETA: f64 = 8.0;
/// -6 dB point as a fraction of the lower rate's Nyquist. With the window
/// above the transition is ±8 % around it: flat to 0.84 (18.5 kHz at
/// 44.1 kHz), stopband from Nyquist.
const CUTOFF: f64 = 0.92;
/// Most polyphase branches (the reduced numerator of to/from) a table is
/// built for: 44.1k/88.2k/96k/192k ↔ 48k need 160 at most.
const MAX_PHASES: usize = 1024;

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Modified Bessel function I0 (power series; converges fast for x ≤ 8).
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, q) = (1.0, 1.0, x * x / 4.0);
    for k in 1..64 {
        term *= q / (k * k) as f64;
        sum += term;
    }
    sum
}

/// One channel, `from` Hz → `to` Hz. Output `m` is the input signal at time
/// `m · from / to` input samples exactly (a zero-phase kernel); it is
/// *emitted* `half_width` input samples later, once the kernel's future
/// half has arrived. An `eager` one instead emits from the first input on
/// (always `ceil(k · to / from)` outputs after `k` inputs) and delays the
/// signal by `half_width` input samples.
pub struct Resampler {
    /// `phases` rows of `width` taps, oldest input first.
    taps: Vec<f32>,
    width: usize,
    phases: usize,
    step: usize,
    /// Fraction of an input sample (in 1/`phases`) of the next output.
    phase: usize,
    /// Inputs still to arrive before the next output can be made.
    wait: usize,
    /// `wait` of a fresh stream: `half_width + 1`, or 1 if eager.
    wait0: usize,
    /// The last `width` inputs, written twice so they read as one slice.
    hist: Vec<f32>,
    pos: usize,
}

impl Resampler {
    /// `None` if the ratio needs more than `MAX_PHASES` branches.
    pub fn new(from: u32, to: u32) -> Option<Self> {
        if from == 0 || to == 0 {
            return None;
        }
        let g = gcd(from as usize, to as usize);
        let (phases, step) = (to as usize / g, from as usize / g);
        if phases > MAX_PHASES {
            return None;
        }
        // Kernel in input samples: cutoff and length follow the lower rate.
        let scale = (to as f64 / from as f64).min(1.0);
        let half = ((ZERO_CROSSINGS as f64 / scale).ceil() as usize).next_multiple_of(4);
        let width = 2 * half;
        let c = CUTOFF * scale;
        let kernel = |tau: f64| {
            let x = std::f64::consts::PI * c * tau;
            let sinc = if x.abs() < 1e-12 { 1.0 } else { x.sin() / x };
            let r = tau / half as f64;
            if r.abs() >= 1.0 { 0.0 } else { c * sinc * bessel_i0(KAISER_BETA * (1.0 - r * r).sqrt()) }
        };
        let mut taps = Vec::with_capacity(phases * width);
        for p in 0..phases {
            // Tap t weighs input i + t − half + 1 for an output at i + p/phases.
            let row: Vec<f64> = (0..width).map(|t| kernel(p as f64 / phases as f64 - (t as f64 - half as f64 + 1.0))).collect();
            let sum: f64 = row.iter().sum(); // unity DC gain in every branch
            taps.extend(row.iter().map(|v| (v / sum) as f32));
        }
        Some(Self { taps, width, phases, step, phase: 0, wait: half + 1, wait0: half + 1, hist: vec![0.0; 2 * width], pos: 0 })
    }

    /// See the type's docs. Only for a fresh resampler.
    pub fn eager(mut self) -> Self {
        (self.wait, self.wait0) = (1, 1);
        self
    }

    /// Input samples between an output's time and its emission.
    pub fn half_width(&self) -> usize { self.width / 2 }

    pub fn reset(&mut self) {
        self.hist.fill(0.0);
        self.pos = 0;
        self.phase = 0;
        self.wait = self.wait0;
    }

    /// Feeds one sample; calls `out` for each output that became due
    /// (at most `ceil(to / from)` of them).
    #[inline]
    pub fn push(&mut self, x: f32, mut out: impl FnMut(f32)) {
        self.hist[self.pos] = x;
        self.hist[self.pos + self.width] = x;
        self.pos = (self.pos + 1) % self.width;
        self.wait -= 1;
        while self.wait == 0 {
            let window = &self.hist[self.pos..self.pos + self.width];
            let row = &self.taps[self.phase * self.width..(self.phase + 1) * self.width];
            // Eight partial sums (width is a multiple of 8) so this vectorises.
            let mut acc = [0.0f32; 8];
            for (w, t) in window.chunks_exact(8).zip(row.chunks_exact(8)) {
                for i in 0..8 {
                    acc[i] += w[i] * t[i];
                }
            }
            out(acc.iter().sum());
            self.phase += self.step;
            self.wait = self.phase / self.phases;
            self.phase %= self.phases;
        }
    }
}

/// Largest block handed to the inner processor (the add-ons size their
/// queues for 8192-sample blocks).
const MAX_INNER_BLOCK: usize = 8192;

/// Runs `inner` (built for `inner_rate`) at another host rate: host block →
/// `inner_rate` → `inner.process` → host rate. Everything `inner` does,
/// its dry/wet mix included, happens at `inner_rate`, so whatever alignment
/// it keeps there holds at any host rate. `inner` is called once per host
/// block with however many samples the block resampled to (it varies by one
/// from block to block when the ratio is not an integer, and is never
/// short at the start: the way up is `eager`).
///
/// Added latency: the two kernels' half widths — the way up delays by its
/// own, the way down emits late by its own, which `prime` covers. The whole
/// delay is `up half width + prime + inner latency · host_rate / inner_rate`.
pub struct Resampled<P> {
    pub inner: P,
    up: [Resampler; 2],
    down: [Resampler; 2],
    /// One block at `inner_rate`.
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    /// Host-rate output, `prime` zeros deep at the start so a block of any
    /// size finds its samples.
    out_l: VecDeque<f32>,
    out_r: VecDeque<f32>,
    prime: usize,
    /// host rate / inner rate.
    ratio: f64,
    /// Host samples per `inner.process` call (keeps it within `MAX_INNER_BLOCK`).
    piece: usize,
}

impl<P: AddonProcessor> Resampled<P> {
    /// `None` if the rate pair is unsupported or `make` fails (`make` is
    /// only called for a supported rate).
    pub fn new(host_rate: f32, inner_rate: u32, make: impl FnOnce() -> Option<P>) -> Option<Self> {
        if !(8_000.0..=384_000.0).contains(&host_rate) {
            return None;
        }
        let host = host_rate.round() as u32;
        let up = [Resampler::new(host, inner_rate)?.eager(), Resampler::new(host, inner_rate)?.eager()];
        let down = [Resampler::new(inner_rate, host)?, Resampler::new(inner_rate, host)?];
        let ratio = host as f64 / inner_rate as f64;
        // After k host samples the way up has emitted at least k/ratio
        // samples and the way down at least k − down.half·ratio: this
        // covers the rest.
        let prime = (down[0].half_width() as f64 * ratio).ceil() as usize;
        let piece = (((MAX_INNER_BLOCK - 2) as f64 * ratio) as usize).max(1);
        let primed = || {
            let mut q = VecDeque::with_capacity(prime + piece + 4);
            q.resize(prime, 0.0);
            q
        };
        Some(Self {
            inner: make()?,
            up,
            down,
            buf_l: Vec::with_capacity(MAX_INNER_BLOCK),
            buf_r: Vec::with_capacity(MAX_INNER_BLOCK),
            out_l: primed(),
            out_r: primed(),
            prime,
            ratio,
            piece,
        })
    }
}

impl<P: AddonProcessor> AddonProcessor for Resampled<P> {
    fn process(&mut self, l: &mut [f32], r: &mut [f32], meters: &mut [f32]) {
        let Self { inner, up, down, buf_l, buf_r, out_l, out_r, piece, .. } = self;
        let [up_l, up_r] = up;
        let [down_l, down_r] = down;
        // Non-finite input would smear over a whole kernel before `inner` sees it.
        let clean = |v: f32| if v.is_finite() { v } else { 0.0 };
        for (cl, cr) in l.chunks_mut(*piece).zip(r.chunks_mut(*piece)) {
            buf_l.clear();
            buf_r.clear();
            for (&a, &b) in cl.iter().zip(cr.iter()) {
                // `piece` keeps both within capacity: no growth here.
                up_l.push(clean(a), |y| buf_l.push(y));
                up_r.push(clean(b), |y| buf_r.push(y));
            }
            inner.process(buf_l, buf_r, meters);
            for (&a, &b) in buf_l.iter().zip(buf_r.iter()) {
                down_l.push(a, |y| out_l.push_back(y));
                down_r.push(b, |y| out_r.push_back(y));
            }
            for (a, b) in cl.iter_mut().zip(cr.iter_mut()) {
                *a = out_l.pop_front().unwrap_or(0.0);
                *b = out_r.pop_front().unwrap_or(0.0);
            }
        }
    }

    fn set_parameter(&mut self, id: u32, value: f32) { self.inner.set_parameter(id, value) }

    fn reset(&mut self) {
        self.inner.reset();
        for rs in self.up.iter_mut().chain(self.down.iter_mut()) {
            rs.reset();
        }
        for q in [&mut self.out_l, &mut self.out_r] {
            q.clear();
            q.resize(self.prime, 0.0);
        }
    }

    fn latency_samples(&self) -> u32 {
        (self.up[0].half_width() + self.prime) as u32 + (self.inner.latency_samples() as f64 * self.ratio).round() as u32
    }

    fn status(&self) -> AddonStatus { self.inner.status() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Does nothing, with no latency: the wrapper alone.
    struct Wire;
    impl AddonProcessor for Wire {
        fn process(&mut self, _: &mut [f32], _: &mut [f32], _: &mut [f32]) {}
        fn set_parameter(&mut self, _: u32, _: f32) {}
    }

    /// A 1 kHz sine through host rate → 48 kHz → host rate comes back as the
    /// same sine delayed by exactly `latency_samples()`: within 1e-3 of the
    /// ideal (-54 dB re the 0.5 amplitude) at every sample, which bounds the
    /// level error, and any frequency error or a one-sample delay error
    /// (0.5·2π·1000/44100 = 0.07 per sample) would exceed it. Block sizes
    /// from 1 up: the primed output never runs dry.
    #[test]
    fn sine_round_trip_keeps_frequency_level_and_reported_delay() {
        for rate in [44_100u32, 88_200, 96_000, 192_000] {
            for block in [1usize, 100, 441, 512, 4096] {
                let mut rs = Resampled::new(rate as f32, 48_000, || Some(Wire)).unwrap();
                let sine = |t: f64| 0.5 * (std::f64::consts::TAU * 1000.0 * t / rate as f64).sin();
                let n = rate as usize / 2;
                let mut out: Vec<f32> = (0..n).map(|t| sine(t as f64) as f32).collect();
                let mut right = out.clone();
                for (l, r) in out.chunks_mut(block).zip(right.chunks_mut(block)) {
                    rs.process(l, r, &mut []);
                }
                assert_eq!(out, right, "channels differ");
                let lat = rs.latency_samples() as usize;
                assert_eq!(lat, rs.up[0].half_width() + rs.prime, "a zero-latency inner adds nothing");
                // Skip the kernels' onset (the sine starts abruptly at t = 0).
                let from = lat + 4 * rs.up[0].width.max(rs.down[0].width);
                let err = (from..n).map(|t| (out[t] as f64 - sine((t - lat) as f64)).abs()).fold(0.0, f64::max);
                assert!(err < 1e-3, "{rate} Hz, block {block}: max error {err} at latency {lat}");
            }
        }
    }

    /// The inner processor's block is `ceil(k · 48000 / host)` long from the
    /// first host block on (DeepFilter sizes its pipeline from it).
    #[test]
    fn inner_blocks_are_full_length_from_the_first() {
        struct Sizes(Vec<usize>);
        impl AddonProcessor for Sizes {
            fn process(&mut self, l: &mut [f32], _: &mut [f32], _: &mut [f32]) { self.0.push(l.len()) }
            fn set_parameter(&mut self, _: u32, _: f32) {}
        }
        let mut rs = Resampled::new(44_100.0, 48_000, || Some(Sizes(Vec::new()))).unwrap();
        for _ in 0..50 {
            rs.process(&mut [0.0; 512], &mut [0.0; 512], &mut []);
        }
        assert_eq!(rs.inner.0[0], 558); // ceil(512 · 160 / 147)
        assert!(rs.inner.0.iter().all(|&n| n == 557 || n == 558), "{:?}", rs.inner.0);
    }

    #[test]
    fn latency_adds_the_inner_latency_at_the_host_rate() {
        struct Late;
        impl AddonProcessor for Late {
            fn process(&mut self, _: &mut [f32], _: &mut [f32], _: &mut [f32]) {}
            fn set_parameter(&mut self, _: u32, _: f32) {}
            fn latency_samples(&self) -> u32 { 960 }
        }
        let rs = Resampled::new(44_100.0, 48_000, || Some(Late)).unwrap();
        assert_eq!(rs.latency_samples() as usize, rs.up[0].half_width() + rs.prime + 882); // 960 · 44100 / 48000
    }

    #[test]
    fn odd_rates_are_refused_not_approximated() {
        assert!(Resampled::new(44_100.0, 48_000, || Some(Wire)).is_some());
        assert!(Resampled::new(47_999.0, 48_000, || Some(Wire)).is_none(), "48000 polyphase branches");
        assert!(Resampled::new(0.0, 48_000, || Some(Wire)).is_none());
    }
}
