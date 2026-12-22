/// Voice Designer — seven-stage built-in voice processor.
///
/// Signal chain: **High-pass → Gate → 3-Band EQ → De-esser → Saturation → Doubler → Limiter**
///
/// # Parameters
/// | ID | Name     | Range        | Default | Stage       |
/// |----|----------|--------------|---------|-------------|
/// | 0  | Low      | −12 … +12 dB |   0.0   | EQ 200 Hz   |
/// | 1  | Mid      | −12 … +12 dB |   0.0   | EQ 2 kHz    |
/// | 2  | High     | −12 … +12 dB |   0.0   | EQ 8 kHz    |
/// | 3  | Drive    |  0.0 … 1.0   |   0.0   | Saturation  |
/// | 4  | Width    |  0.0 … 1.0   |   0.0   | Doubler     |
/// | 5  | Ceiling  | −12 … 0 dB   |   0.0   | Limiter     |
/// | 6  | High-pass| 20 … 200 Hz  |  20.0   | High-pass (20 = off) |
/// | 7  | De-ess   |  0.0 … 1.0   |   0.0   | De-esser (0 = off)   |
/// | 8  | Gate Threshold | −80 … 0 dB | −80.0 | Gate (−80 = off)     |
/// | 9  | Gate Range     | 0 … 40 dB  |  20.0 | Gate: most it turns down |
///
/// The limiter looks ahead 1.5 ms, which is the add-on's latency.
use relight_addon_api::dsp::{finite_or_zero, glide, one_pole, Biquad};
use relight_addon_api::{AddonDescriptor, AddonProcessor, ParamSpec, Scale};

const fn p(id: u32, name: &'static str, min: f32, max: f32, default: f32, unit: &'static str, scale: Scale) -> ParamSpec {
    ParamSpec { id, name, min, max, default, unit, scale, step: 0.0, choices: &[] }
}

pub const ID: &str = "builtin::voice";

static ADDON_PARAMS: &[ParamSpec] = &[
    p(0, "Low", -12.0, 12.0, 0.0, "dB", Scale::Db),
    p(1, "Mid", -12.0, 12.0, 0.0, "dB", Scale::Db),
    p(2, "High", -12.0, 12.0, 0.0, "dB", Scale::Db),
    p(3, "Drive", 0.0, 1.0, 0.0, "", Scale::Linear),
    p(4, "Width", 0.0, 1.0, 0.0, "", Scale::Linear),
    p(5, "Ceiling", -12.0, 0.0, 0.0, "dB", Scale::Db),
    p(6, "High-pass", HPF_OFF, 200.0, HPF_OFF, "Hz", Scale::Log),
    p(7, "De-ess", 0.0, 1.0, 0.0, "", Scale::Linear),
    p(8, "Gate Threshold", GATE_OFF, 0.0, GATE_OFF, "dB", Scale::Db),
    p(9, "Gate Range", 0.0, GATE_MAX_RANGE, 20.0, "dB", Scale::Db),
];
static ADDON_METERS: &[&str] = &["limiter_gr_db", "gate_gr_db"];

pub static ADDON: AddonDescriptor = AddonDescriptor {
    id: ID,
    name: "Voice Designer",
    category: "Voice",
    version: 1,
    params: ADDON_PARAMS,
    meters: ADDON_METERS,
    sample_rates: &[],
    create: |sr| Some(Box::new(Voice::new(sr))),
    migrate: None,
};
const _: () = assert!(relight_addon_api::check_params(ADDON_PARAMS, ADDON_METERS));

const P_LOW:     u32 = 0;
const P_MID:     u32 = 1;
const P_HIGH:    u32 = 2;
const P_DRIVE:   u32 = 3;
const P_WIDTH:   u32 = 4;
const P_CEILING: u32 = 5;
const P_HPF:     u32 = 6;
const P_DEESS:   u32 = 7;
const P_GATE:    u32 = 8;
const P_GATE_RANGE: u32 = 9;
const N_PARAMS: usize = 10;

/// High-pass frequency that means "off" (the parameter's minimum).
const HPF_OFF: f32 = 20.0;

// ── Gate ──────────────────────────────────────────────────────────────────────
// Downward expander, 2:1: a signal d dB under the threshold is turned down
// d dB more, at most Range. The detector is the louder channel's peak
// (stereo-linked). Once the level reaches the threshold the gate is fully
// open and stays so until the level has been 3 dB under it for the hold
// time, so a level hovering at the threshold doesn't chatter.

/// Threshold that means "off" (the parameter's minimum).
const GATE_OFF: f32 = -80.0;
const GATE_MAX_RANGE: f32 = 40.0;
const GATE_ATTACK_MS: f32 = 1.5;
const GATE_HOLD_MS: f32 = 100.0;
const GATE_RELEASE_MS: f32 = 200.0;
/// Detector decay: long enough to ride over the gaps between a low voice's peaks.
const GATE_DETECT_MS: f32 = 30.0;
/// The hold only runs down below this fraction of the threshold (−3 dB).
const GATE_HYSTERESIS: f32 = 0.708;

struct Gate {
    env: f32,
    /// Samples the gate stays fully open for.
    hold: u32,
    gain: f32,
    hold_len: u32,
    detect: f32,
    attack: f32,
    release: f32,
}

impl Gate {
    fn new(sample_rate: f32) -> Self {
        Self {
            env: 0.0,
            hold: 0,
            gain: 1.0,
            hold_len: (GATE_HOLD_MS * 0.001 * sample_rate) as u32,
            detect: one_pole(GATE_DETECT_MS, sample_rate),
            attack: one_pole(GATE_ATTACK_MS, sample_rate),
            release: one_pole(GATE_RELEASE_MS, sample_rate),
        }
    }

    fn reset(&mut self) {
        (self.env, self.hold, self.gain) = (0.0, 0, 1.0);
    }

    /// `threshold` and `floor` (the gain at full Range) are linear; threshold 0 = off.
    #[inline]
    fn process(&mut self, l: f32, r: f32, threshold: f32, floor: f32) -> (f32, f32) {
        if threshold <= 0.0 && self.gain == 1.0 {
            return (l, r);
        }
        let peak = l.abs().max(r.abs());
        self.env = if peak > self.env { peak } else { self.env + (peak - self.env) * self.detect };
        if self.env < 1e-10 {
            self.env = 0.0; // no denormals on digital silence
        }
        if self.env >= threshold {
            self.hold = self.hold_len;
        } else if self.env < threshold * GATE_HYSTERESIS {
            self.hold = self.hold.saturating_sub(1);
        }
        let target = if self.hold > 0 { 1.0 } else { (self.env / threshold).clamp(floor, 1.0) };
        let k = if target > self.gain { self.attack } else { self.release };
        glide(&mut self.gain, target, k);
        (l * self.gain, r * self.gain)
    }
}

// ── De-esser ──────────────────────────────────────────────────────────────────
// Split band: the 5–9 kHz band (band-pass, 6.7 kHz, Q 1.7) is turned down
// while it carries more than −12 dB of the full signal's level — sibilants;
// vowels sit 20 dB and more below. Relative, so it acts the same on a quiet
// and a loud voice. y = x − (1 − g)·band: exactly x while g = 1.

const DEESS_FREQ: f64 = 6700.0;
const DEESS_Q: f64 = 1.7;
/// Band level re the full signal above which the band is turned down.
const DEESS_THRESHOLD: f32 = 0.25; // −12 dB
/// Cut at amount 1, reached 12 dB above the threshold (1 dB per dB).
const DEESS_MAX_DB: f32 = 12.0;
const DEESS_ATTACK_MS: f32 = 1.0;
const DEESS_RELEASE_MS: f32 = 60.0;

struct DeEsser {
    band_l: Biquad,
    band_r: Biquad,
    /// Peak envelopes of the band and of the full signal (louder channel).
    env_band: f32,
    env_full: f32,
    attack: f32,
    release: f32,
}

impl DeEsser {
    fn new(sample_rate: f32) -> Self {
        let mut band = Biquad::identity();
        band.set_band_pass(DEESS_FREQ.min(0.45 * sample_rate as f64), DEESS_Q, sample_rate as f64);
        let coeff = |ms: f32| (-1000.0 / (ms * sample_rate)).exp();
        Self { band_l: band, band_r: band, env_band: 0.0, env_full: 0.0, attack: coeff(DEESS_ATTACK_MS), release: coeff(DEESS_RELEASE_MS) }
    }

    fn reset(&mut self) {
        for b in [&mut self.band_l, &mut self.band_r] {
            (b.s1, b.s2) = (0.0, 0.0);
        }
        (self.env_band, self.env_full) = (0.0, 0.0);
    }

    #[inline]
    fn process(&mut self, l: f32, r: f32, amount: f32) -> (f32, f32) {
        if amount <= 0.0 {
            return (l, r);
        }
        let (bl, br) = (self.band_l.process(l), self.band_r.process(r));
        let (attack, release) = (self.attack, self.release);
        let follow = |env: &mut f32, x: f32| {
            let c = if x > *env { attack } else { release };
            *env = x + (*env - x) * c;
        };
        follow(&mut self.env_band, bl.abs().max(br.abs()));
        follow(&mut self.env_full, l.abs().max(r.abs()));
        let limit = self.env_full * DEESS_THRESHOLD;
        if self.env_band <= limit || limit < 1e-9 {
            return (l, r);
        }
        let over_db = 20.0 * (self.env_band / limit).log10();
        let cut = 1.0 - 10f32.powf(-amount * over_db.min(DEESS_MAX_DB) / 20.0);
        (l - cut * bl, r - cut * br)
    }
}

// ── 3-band EQ per channel ─────────────────────────────────────────────────────

/// Low shelf 200 Hz, peak 2 kHz (Q 0.7), high shelf 8 kHz.
struct EqChannel {
    bands: [Biquad; 3],
}

impl EqChannel {
    fn new() -> Self {
        Self { bands: [Biquad::identity(); 3] }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let [low, mid, high] = &mut self.bands;
        high.process(mid.process(low.process(x)))
    }
}

// ── Soft-clip saturation ──────────────────────────────────────────────────────
// Parallel blend of dry and tanh-saturated wet signal.
// drive=0 → bypass, drive=1 → fully wet, pre-gain 2.2×.

#[inline]
fn saturate(x: f32, drive: f32) -> f32 {
    if drive < 0.001 { return x; }
    let pre = 1.0 + drive * 1.2;           // pre-gain 1x … 2.2x
    // ÷pre, not ÷tanh(pre): unity small-signal gain, so Drive changes how
    // hard peaks saturate rather than boosting quiet speech. At full drive a
    // −6 dBFS sine loses ~2.8 dB of peak (THD ~8 %), not 12 dB.
    let wet = (x * pre).tanh() / pre;
    x * (1.0 - drive) + wet * drive        // parallel blend
}

// ── Mono-safe widener ─────────────────────────────────────────────────────────
// L = L + w·D, R = R − w·D with D = mid delayed ~12 ms: width 0 is an exact
// identity and the mono sum L+R never changes (no comb filter on mono calls).

const DELAY_BUF: usize = 4096; // power-of-2 for masking

struct Doubler {
    buf:   Vec<f32>,
    write: usize,
    delay: usize,
}

impl Doubler {
    fn new(sample_rate: f32) -> Self {
        let delay = ((sample_rate * 0.012) as usize).clamp(1, DELAY_BUF - 1);
        Self { buf: vec![0.0f32; DELAY_BUF], write: 0, delay }
    }

    #[inline]
    fn process(&mut self, l: f32, r: f32, width: f32) -> (f32, f32) {
        // Fed even at width 0, so raising Width never replays stale audio.
        self.buf[self.write] = (l + r) * 0.5;
        self.write = (self.write + 1) & (DELAY_BUF - 1);
        let d = width * self.buf[(self.write + DELAY_BUF - self.delay) & (DELAY_BUF - 1)];
        (l + d, r - d)
    }
}

// ── Peak limiter ─────────────────────────────────────────────────────────────
// Lookahead: the audio is delayed 1.5 ms, and the gain a peak needs (ceiling /
// peak) is known that long before the peak comes out. The gain target is the
// minimum needed gain over the lookahead window, averaged over the same
// length: it ramps down linearly and arrives exactly as the peak leaves the
// delay (every minimum in that average covers the outgoing sample, so the
// average never exceeds what the sample needs). Release is a ~50 ms
// one-pole toward unity, never above the target.

const LOOKAHEAD_MS: f32 = 1.5;

struct Limiter {
    /// Rings of `lookahead + 1`, all indexed by `pos`: the delayed audio,
    /// the gain each input sample needs, and the windowed minimum of those.
    delay_l: Vec<f32>,
    delay_r: Vec<f32>,
    need: Vec<f32>,
    mins: Vec<f32>,
    pos: usize,
    /// Minimum of `need` and how many samples ago it was written.
    min: f32,
    min_age: usize,
    /// Sum of `mins`. f64: the gains are f32 no smaller than 1e-4, so every
    /// add and subtract is exact and the sum never drifts.
    sum: f64,
    gain:    f32,
    rel_coeff: f32,
}

impl Limiter {
    fn new(sample_rate: f32) -> Self {
        let len = Self::lookahead(sample_rate) + 1;
        Self {
            delay_l: vec![0.0; len],
            delay_r: vec![0.0; len],
            need: vec![1.0; len],
            mins: vec![1.0; len],
            pos: 0,
            min: 1.0,
            min_age: 0,
            sum: len as f64,
            gain:      1.0,
            rel_coeff: f32::exp(-1.0 / (0.05 * sample_rate)), // 50 ms time constant
        }
    }

    fn lookahead(sample_rate: f32) -> usize {
        ((LOOKAHEAD_MS * 0.001 * sample_rate).round() as usize).max(1)
    }

    fn reset(&mut self) {
        self.delay_l.fill(0.0);
        self.delay_r.fill(0.0);
        self.need.fill(1.0);
        self.mins.fill(1.0);
        (self.min, self.min_age, self.sum, self.gain) = (1.0, 0, self.need.len() as f64, 1.0);
    }

    #[inline]
    fn process(&mut self, l: f32, r: f32, ceiling: f32) -> (f32, f32) {
        let len = self.need.len();
        let peak = l.abs().max(r.abs());
        let need = if peak > ceiling { (ceiling / peak).max(1e-4) } else { 1.0 };

        // Sliding minimum of `need` over the last `len` samples.
        self.need[self.pos] = need;
        if need <= self.min {
            (self.min, self.min_age) = (need, 0);
        } else {
            self.min_age += 1;
            if self.min_age >= len {
                // The minimum left the window: rescan it (newest first, so a
                // tie keeps the youngest). At most once per `len` samples.
                self.min = f32::INFINITY;
                for age in 0..len {
                    let v = self.need[(self.pos + len - age) % len];
                    if v < self.min {
                        (self.min, self.min_age) = (v, age);
                    }
                }
            }
        }
        self.sum += self.min as f64 - self.mins[self.pos] as f64;
        self.mins[self.pos] = self.min;
        let target = (self.sum / len as f64) as f32;

        // Soft release toward unity, never above the target.
        self.gain = (1.0 - self.rel_coeff * (1.0 - self.gain)).min(target);

        self.delay_l[self.pos] = l;
        self.delay_r[self.pos] = r;
        self.pos = (self.pos + 1) % len;
        // The oldest entry: `len − 1` = the lookahead samples ago. The clamp
        // only catches rounding (and input over 80 dB above the ceiling).
        let out = |x: f32| (x * self.gain).clamp(-ceiling, ceiling);
        (out(self.delay_l[self.pos]), out(self.delay_r[self.pos]))
    }
}

// ── Voice processor ───────────────────────────────────────────────────────────

pub struct Voice {
    sample_rate: f32,
    /// Parameter targets by id (EQ in dB, drive, width, ceiling as linear
    /// gain, high-pass in Hz, de-ess amount, gate threshold and floor as
    /// linear gain).
    target: [f32; N_PARAMS],
    /// 20 ms one-pole smoothed values of `target`.
    cur:    [f32; N_PARAMS],
    smooth: f32,
    started: bool, // audio processed yet? before that, set_parameter snaps the smoothers
    // DSP state
    hp_l:    Biquad,
    hp_r:    Biquad,
    gate:    Gate,
    deess:   DeEsser,
    eq_l:    EqChannel,
    eq_r:    EqChannel,
    doubler: Doubler,
    limiter: Limiter,
}

impl Voice {
    pub fn new(sample_rate: f32) -> Self {
        let sample_rate = sample_rate.max(1.0);
        let unity = [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, HPF_OFF, 0.0, 0.0, 0.1];
        let mut this = Self {
            sample_rate,
            target: unity,
            cur:    unity,
            smooth: (-1.0 / (0.020 * sample_rate)).exp(),
            started: false,
            hp_l:    Biquad::identity(),
            hp_r:    Biquad::identity(),
            gate:    Gate::new(sample_rate),
            deess:   DeEsser::new(sample_rate),
            eq_l:    EqChannel::new(),
            eq_r:    EqChannel::new(),
            doubler: Doubler::new(sample_rate),
            limiter: Limiter::new(sample_rate),
        };
        this.set_high_pass();
        this
    }

    /// Recompute the high-pass from its smoothed frequency (12 dB/oct Butterworth).
    fn set_high_pass(&mut self) {
        self.hp_l.set_high_pass(self.cur[P_HPF as usize] as f64, std::f64::consts::FRAC_1_SQRT_2, self.sample_rate as f64);
        self.hp_r = Biquad { s1: self.hp_r.s1, s2: self.hp_r.s2, ..self.hp_l };
    }

    /// Recompute band `k` from its smoothed gain; both channels share coefficients.
    fn set_band(&mut self, k: usize) {
        let (db, sr) = (self.cur[k] as f64, self.sample_rate as f64);
        let b = &mut self.eq_l.bands[k];
        match k {
            0 => b.set_low_shelf(db, 200.0, sr),
            1 => b.set_peak(db, 2000.0, 0.7, sr),
            _ => b.set_high_shelf(db, 8000.0, sr),
        }
        let r = &mut self.eq_r.bands[k];
        *r = Biquad { s1: r.s1, s2: r.s2, ..self.eq_l.bands[k] };
    }
}

impl AddonProcessor for Voice {
    fn process(&mut self, left: &mut [f32], right: &mut [f32], meters: &mut [f32]) {
        let (mut min_gain, mut min_gate) = (1.0_f32, 1.0_f32);
        for i in 0..left.len() {
            // 0. Smoothing. EQ coefficients are recomputed per sample, but only
            //    while a band is still moving (snapped within 1e-3 dB).
            for k in 0..N_PARAMS {
                let t = self.target[k];
                if self.cur[k] != t {
                    let v = t + (self.cur[k] - t) * self.smooth;
                    let eps = if k < 3 { 1e-3 } else if k == P_HPF as usize { 1e-2 } else { 1e-6 };
                    // `v == cur`: f32 stalled short of t (worse at high sr).
                    self.cur[k] = if (v - t).abs() < eps || v == self.cur[k] { t } else { v };
                    if k < 3 { self.set_band(k); }
                    if k == P_HPF as usize { self.set_high_pass(); }
                }
            }
            let [_, _, _, drive, width, ceiling, hpf, deess, gate, gate_floor] = self.cur;
            // A non-finite sample would latch the filter states at NaN forever.
            let (mut l, mut r) = (finite_or_zero(left[i]), finite_or_zero(right[i]));
            // 1. High-pass. Always run, so its state is current the moment
            //    it is switched in; at "off" its output is not used.
            let (hl, hr) = (self.hp_l.process(l), self.hp_r.process(r));
            if hpf > HPF_OFF {
                (l, r) = (hl, hr);
            }
            // 2. Gate
            (l, r) = self.gate.process(l, r, gate, gate_floor);
            min_gate = min_gate.min(self.gate.gain);
            // 3. EQ
            l = self.eq_l.process(l);
            r = self.eq_r.process(r);
            // 4. De-esser
            (l, r) = self.deess.process(l, r, deess);
            // 5. Saturation
            l = saturate(l, drive);
            r = saturate(r, drive);
            // 6. Width
            (l, r) = self.doubler.process(l, r, width);
            // 7. Limiter
            (left[i], right[i]) = self.limiter.process(l, r, ceiling);
            min_gain = min_gain.min(self.limiter.gain);
        }
        self.started |= !left.is_empty();
        for (m, g) in meters.iter_mut().zip([min_gain, min_gate]) {
            *m = (-20.0 * g.max(1e-7).log10()).max(0.0);
        }
    }

    /// Un-bypass: forget the audio from before the bypass (the 12 ms
    /// doubler line, filter, gate, de-esser and limiter state) and jump to the
    /// current settings.
    fn reset(&mut self) {
        self.doubler.buf.fill(0.0);
        for b in self.eq_l.bands.iter_mut().chain(self.eq_r.bands.iter_mut()).chain([&mut self.hp_l, &mut self.hp_r]) {
            (b.s1, b.s2) = (0.0, 0.0);
        }
        self.gate.reset();
        self.deess.reset();
        self.limiter.reset();
        self.cur = self.target;
        for k in 0..3 {
            self.set_band(k);
        }
        self.set_high_pass();
    }

    /// The limiter's lookahead.
    fn latency_samples(&self) -> u32 { Limiter::lookahead(self.sample_rate) as u32 }

    fn set_parameter(&mut self, id: u32, value: f32) {
        if !value.is_finite() { return; }
        let v = match id {
            P_LOW | P_MID | P_HIGH => value.clamp(-12.0, 12.0),
            P_DRIVE | P_WIDTH | P_DEESS => value.clamp(0.0, 1.0),
            P_HPF                  => value.clamp(HPF_OFF, 200.0),
            P_CEILING              => 10_f32.powf(value.clamp(-12.0, 0.0) / 20.0),
            P_GATE if value <= GATE_OFF => 0.0,
            P_GATE                 => 10_f32.powf(value.min(0.0) / 20.0),
            P_GATE_RANGE           => 10_f32.powf(-value.clamp(0.0, GATE_MAX_RANGE) / 20.0),
            _ => return,
        };
        let k = id as usize;
        self.target[k] = v;
        if !self.started {
            self.cur[k] = v;
            if k < 3 { self.set_band(k); }
            if id == P_HPF { self.set_high_pass(); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_keeps_quiet_signals_at_unity_and_only_squashes_peaks() {
        for drive in [0.5, 1.0] {
            let quiet = saturate(0.001, drive) / 0.001;
            assert!((quiet - 1.0).abs() < 0.01, "drive {drive}: small-signal gain {quiet}");
            assert!(saturate(1.0, drive) < 1.0, "drive {drive}: peaks saturate");
        }
    }

    #[test]
    fn width_raised_after_zero_plays_current_audio_not_stale() {
        let mut v = Voice::new(48_000.0);
        let run = |v: &mut Voice, x: f32, n: usize| {
            let (mut l, mut r) = (vec![x; n], vec![x; n]);
            v.process(&mut l, &mut r, &mut []);
            r
        };
        v.set_parameter(P_WIDTH, 1.0);
        run(&mut v, 0.5, 4800);
        v.set_parameter(P_WIDTH, 0.0);
        run(&mut v, 0.0, 4800); // width 0: the delay line must still be fed
        v.set_parameter(P_WIDTH, 1.0);
        assert!(run(&mut v, 0.0, 64).iter().all(|&s| s == 0.0), "stale audio replayed");
    }

    const SR: f32 = 48_000.0;

    fn sine(n: usize, freq: f32, amp: f32) -> Vec<f32> {
        (0..n).map(|i| amp * (std::f32::consts::TAU * freq * i as f32 / SR).sin()).collect()
    }

    /// Process both channels in 480-sample blocks; returns (L, R).
    fn render(v: &mut Voice, l: &[f32], r: &[f32]) -> (Vec<f32>, Vec<f32>) {
        let (mut l, mut r) = (l.to_vec(), r.to_vec());
        for (cl, cr) in l.chunks_mut(480).zip(r.chunks_mut(480)) {
            v.process(cl, cr, &mut [0.0]);
        }
        (l, r)
    }

    fn max_step(y: &[f32]) -> f32 {
        y.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max)
    }

    #[test]
    fn band_to_zero_db_does_not_click() {
        let x = sine(24_000 + 4_800, 100.0, 0.25);
        for band in [P_LOW, P_MID, P_HIGH] {
            for end in [0.0, 0.04] {
                let mut v = Voice::new(SR);
                v.set_parameter(band, 12.0);
                let (mut y, _) = render(&mut v, &x[..24_000], &x[..24_000]);
                v.set_parameter(band, end);
                y.extend(render(&mut v, &x[24_000..], &x[24_000..]).0);
                let before = max_step(&y[19_200..24_000]);
                let after = max_step(&y[23_999..]);
                println!("band {band} -> {end} dB: {:.3}x", after / before);
                assert!(after <= 1.5 * before, "band {band} -> {end} dB: step {after} vs {before}");
            }
        }
    }

    #[test]
    fn smoothers_reach_target_exactly_at_192k() {
        let mut v = Voice::new(192_000.0);
        render(&mut v, &[0.0; 480], &[0.0; 480]); // started: params now glide
        for (id, val) in [(P_LOW, 12.0), (P_MID, -12.0), (P_HIGH, 7.0), (P_DRIVE, 0.5), (P_WIDTH, 1.0), (P_CEILING, -12.0), (P_HPF, 200.0), (P_DEESS, 1.0), (P_GATE, -30.0), (P_GATE_RANGE, 40.0)] {
            v.set_parameter(id, val);
        }
        let x = sine(192_000, 100.0, 0.25);
        render(&mut v, &x, &x);
        assert_eq!(v.cur, v.target);
    }

    #[test]
    fn mono_sum_is_flat_at_full_width() {
        let mut s = 1u32;
        let mut noise = |n: usize| -> Vec<f32> {
            (0..n).map(|_| { s = s.wrapping_mul(1664525).wrapping_add(1013904223); ((s >> 8) as f32 / 16_777_216.0 * 2.0 - 1.0) * 0.25 }).collect()
        };
        let (l, r) = (noise(24_000), noise(24_000));
        let (mut v0, mut v1) = (Voice::new(SR), Voice::new(SR));
        v1.set_parameter(P_WIDTH, 1.0);
        let (l0, r0) = render(&mut v0, &l, &r);
        let (l1, r1) = render(&mut v1, &l, &r);
        assert!(l1 != l0 || r1 != r0, "width 1 must change the image");
        for i in 0..l.len() {
            let d = ((l1[i] + r1[i]) - (l0[i] + r0[i])).abs();
            assert!(d < 1e-6, "sample {i}: mono sum differs by {d}");
        }
    }

    #[test]
    fn full_drive_loses_at_most_3db_on_minus6_sine() {
        let amp = 10f32.powf(-6.0 / 20.0);
        let x = sine(48_000, 1000.0, amp);
        let mut v = Voice::new(SR);
        v.set_parameter(P_DRIVE, 1.0);
        let (y, _) = render(&mut v, &x, &x);
        let y = &y[24_000..]; // 24 whole cycles of 1 kHz
        let peak = y.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        let peak_db = 20.0 * (peak / amp).log10();
        let bin = |k: f64| {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (i, &s) in y.iter().enumerate() {
                let ph = std::f64::consts::TAU * k * 1000.0 * i as f64 / SR as f64;
                re += s as f64 * ph.cos();
                im += s as f64 * ph.sin();
            }
            re * re + im * im
        };
        let thd = ((2..=15).map(|k| bin(k as f64)).sum::<f64>() / bin(1.0)).sqrt();
        println!("peak {peak_db:.2} dB, THD {:.1}%", thd * 100.0);
        assert!(peak_db >= -3.0, "peak {peak_db} dB");
        assert!(thd > 0.05, "THD {thd}");
    }

    /// Steady-state level change in dB of a `freq` sine through `v`.
    fn sine_gain_db(v: &mut Voice, freq: f32) -> f32 {
        let x = sine(48_000, freq, 0.25);
        let (y, _) = render(v, &x, &x);
        let rms = |s: &[f32]| (s.iter().map(|a| a * a).sum::<f32>() / s.len() as f32).sqrt();
        20.0 * (rms(&y[24_000..]) / rms(&x[24_000..])).log10()
    }

    #[test]
    fn nan_input_does_not_latch_the_filters() {
        let mut v = Voice::new(SR);
        v.set_parameter(P_LOW, 6.0);
        v.set_parameter(P_HPF, 100.0);
        v.set_parameter(P_DEESS, 1.0);
        let mut x = sine(9_600, 1000.0, 0.25);
        (x[100], x[101], x[102]) = (f32::NAN, f32::INFINITY, f32::NEG_INFINITY);
        let (l, r) = render(&mut v, &x, &x);
        assert!(l.iter().chain(&r).all(|s| s.is_finite()), "non-finite output");
        assert!(l[4_800..].iter().any(|s| s.abs() > 0.1), "audio never came back");
    }

    /// Bursty noise at several levels and ceilings: no output sample is
    /// ever above the ceiling, and a sample the limiter has nothing to do
    /// for comes out exactly as it went in, one lookahead later.
    #[test]
    fn limiter_never_exceeds_the_ceiling() {
        let mut s = 99u32;
        let mut rnd = move || { s = s.wrapping_mul(1664525).wrapping_add(1013904223); (s >> 8) as f32 / 16_777_216.0 * 2.0 - 1.0 };
        for sr in [44_100.0, 48_000.0, 192_000.0] {
            for ceiling_db in [0.0f32, -3.0, -12.0] {
                let ceiling = 10f32.powf(ceiling_db / 20.0);
                for level in [0.1f32, 0.9, 1.0, 2.0, 8.0, 100.0, 1e6] {
                    let mut lim = Limiter::new(sr);
                    let n = 40_000;
                    // Noise in bursts of random length and gain, single-sample spikes, silence.
                    let (mut burst, mut left_in_burst) = (0.0f32, 0);
                    let x: Vec<(f32, f32)> = (0..n).map(|_| {
                        if left_in_burst == 0 {
                            left_in_burst = 1 + (rnd().abs() * 900.0) as usize;
                            burst = if rnd() > 0.0 { level * rnd().abs() } else { 0.0 };
                        }
                        left_in_burst -= 1;
                        let spike = if rnd() > 0.995 { level } else { 0.0 };
                        (burst * rnd() + spike, burst * rnd() - spike)
                    }).collect();
                    let look = Limiter::lookahead(sr);
                    for (i, &(l, r)) in x.iter().enumerate() {
                        let (yl, yr) = lim.process(l, r, ceiling);
                        assert!(yl.abs() <= ceiling + 1e-6 && yr.abs() <= ceiling + 1e-6,
                            "sr {sr}, ceiling {ceiling_db} dB, level {level}: |out| {} at {i}", yl.abs().max(yr.abs()));
                        // The gain alone holds the ceiling, not the final clamp
                        // (1e6 is past the 80 dB the gain is floored at).
                        if level <= 100.0 && i >= look {
                            let pre = x[i - look].0.abs().max(x[i - look].1.abs()) * lim.gain;
                            assert!(pre <= ceiling * (1.0 + 1e-6), "level {level}: gain lets {pre} through at {i}");
                        }
                        if level * 2.0 <= ceiling && i >= look {
                            assert_eq!((yl, yr), x[i - look], "below the ceiling the limiter is a pure delay");
                        }
                    }
                }
            }
        }
    }

    /// The gain moves ahead of a peak instead of jumping at it: on a
    /// +12 dB step the largest per-sample gain change is the 1.5 ms ramp's,
    /// where an instant attack would move the whole 0.75 in one sample.
    #[test]
    fn limiter_attack_ramps_over_the_lookahead() {
        let mut lim = Limiter::new(SR);
        let look = Limiter::lookahead(SR);
        assert_eq!(look, 72);
        let (mut prev, mut max_step) = (1.0f32, 0.0f32);
        for i in 0..4_800 {
            let x = if i < 1_000 { 0.5 } else { 4.0 };
            let (y, _) = lim.process(x, x, 1.0);
            max_step = max_step.max((lim.gain - prev).abs());
            prev = lim.gain;
            if i >= 1_000 + look {
                assert!((y - 1.0).abs() < 1e-6, "sample {i}: {y}");
            }
        }
        assert!(max_step <= 0.75 / look as f32 + 1e-6, "max gain step {max_step}");
    }

    #[test]
    fn latency_is_the_lookahead_and_the_audio_is_delayed_by_it() {
        let mut v = Voice::new(SR);
        assert_eq!(v.latency_samples(), 72); // 1.5 ms
        let mut x = vec![0.0f32; 480];
        x[10] = 0.5;
        let (y, _) = render(&mut v, &x, &x);
        assert_eq!(y.iter().position(|&s| s != 0.0), Some(10 + 72));
        assert_eq!(y[82], 0.5);
        assert_eq!(Voice::new(44_100.0).latency_samples(), 66);
    }

    #[test]
    fn high_pass_is_off_at_the_minimum_and_12_db_per_octave_above() {
        let x = sine(4_800, 50.0, 0.25);
        let off = render(&mut Voice::new(SR), &x, &x).0;
        assert_eq!(off[72..], x[..4_800 - 72], "20 Hz = off: untouched (delayed by the limiter)");
        let mut v = Voice::new(SR);
        v.set_parameter(P_HPF, 100.0);
        let low = sine_gain_db(&mut v, 50.0); // an octave below: −12.3 dB
        assert!((low + 12.3).abs() < 0.2, "50 Hz through a 100 Hz high-pass: {low} dB");
        let pass = sine_gain_db(&mut v, 1000.0);
        assert!(pass.abs() < 0.05, "1 kHz: {pass} dB");
    }

    #[test]
    fn de_esser_cuts_sibilance_band_only() {
        let x = sine(4_800, 7000.0, 0.25);
        let mut off = Voice::new(SR);
        assert_eq!(render(&mut off, &x, &x).0[72..], x[..4_800 - 72], "amount 0 = off: untouched");
        let mut v = Voice::new(SR);
        v.set_parameter(P_DEESS, 1.0);
        // A lone 7 kHz tone is all band: the full 12 dB, less the band-pass's
        // skirt and phase 300 Hz off its centre.
        let ess = sine_gain_db(&mut v, 7000.0);
        assert!((-12.5..=-9.0).contains(&ess), "7 kHz: {ess} dB");
        let mut v = Voice::new(SR);
        v.set_parameter(P_DEESS, 1.0);
        let vowel = sine_gain_db(&mut v, 500.0);
        assert!(vowel.abs() < 0.01, "500 Hz: {vowel} dB");
        let mut half = Voice::new(SR);
        half.set_parameter(P_DEESS, 0.5);
        let ess_half = sine_gain_db(&mut half, 7000.0);
        assert!(ess_half < -3.0 && ess_half > ess + 2.0, "amount 0.5: {ess_half} dB");
    }

    fn db(x: f32) -> f32 { 10f32.powf(x / 20.0) }

    #[test]
    fn gate_off_is_bit_exact_whatever_the_range() {
        let x = sine(9_600, 300.0, 0.0001); // far below any threshold
        let mut v = Voice::new(SR);
        v.set_parameter(P_GATE_RANGE, 40.0);
        v.set_parameter(P_GATE, GATE_OFF);
        assert_eq!(render(&mut v, &x, &x).0[72..], x[..9_600 - 72]);
        assert_eq!(v.gate.gain, 1.0);
    }

    /// Four seconds of a −70 dB tone (the gate closes), then a −20 dB one.
    #[test]
    fn gate_settles_at_the_range_below_and_at_unity_above_the_threshold() {
        const Q: usize = 192_000;
        let mut v = Voice::new(SR);
        v.set_parameter(P_GATE, -30.0);
        v.set_parameter(P_GATE_RANGE, 20.0);
        let mut x = sine(Q, 300.0, db(-70.0));
        x.extend(sine(48_000, 300.0, db(-20.0)));
        let (mut quiet, mut r) = (x[..Q].to_vec(), x[..Q].to_vec());
        let mut meters = [0.0; 2];
        for (cl, cr) in quiet.chunks_mut(480).zip(r.chunks_mut(480)) {
            v.process(cl, cr, &mut meters);
        }
        assert!((meters[1] - 20.0).abs() < 1e-3, "gate meter {} dB", meters[1]);
        assert_eq!(v.gate.gain, db(-20.0));
        for t in Q - 1_000..Q {
            assert_eq!(quiet[t], v.gate.gain * x[t - 72], "closed: sample {t}");
        }
        let (loud, _) = render(&mut v, &x[Q..], &x[Q..]);
        // 3 ms after the onset (two attack time constants) it is most of the way open.
        let at = 144; // sin(2π·300·t) is −0.59 there
        assert!(loud[at + 72] / x[Q + at] > 0.8, "attack too slow: {}", loud[at + 72] / x[Q + at]);
        // 50 ms after it, exactly unity.
        assert_eq!(loud[2_400 + 72..], x[Q + 2_400..Q + 48_000 - 72]);
    }

    /// 2:1 — a level 10 dB under the threshold comes out another 10 dB down.
    #[test]
    fn gate_expands_two_to_one_below_the_threshold() {
        let mut g = Gate::new(SR);
        for &s in &sine(48_000, 1000.0, db(-40.0)) {
            g.process(s, s, db(-30.0), db(-40.0));
        }
        let gr = 20.0 * g.gain.log10();
        assert!((gr + 10.0).abs() < 0.5, "{gr} dB");
    }

    /// A level wobbling ±1 dB around the threshold opens the gate once and
    /// leaves it open.
    #[test]
    fn gate_does_not_chatter_around_the_threshold() {
        let n = 96_000;
        let x: Vec<f32> = sine(n, 1000.0, 1.0)
            .iter()
            .enumerate()
            .map(|(i, s)| s * db(-30.0 + (std::f32::consts::TAU * 5.0 * i as f32 / SR).sin()))
            .collect();
        let mut g = Gate::new(SR);
        let (mut prev, mut dir, mut turns) = (1.0f32, 0.0f32, 0);
        for (i, &s) in x.iter().enumerate() {
            g.process(s, s, db(-30.0), db(-40.0));
            let d = g.gain - prev;
            if d != 0.0 {
                turns += usize::from(d.signum() != dir && dir != 0.0);
                dir = d.signum();
            }
            prev = g.gain;
            assert!(i < 4_800 || g.gain == 1.0, "sample {i}: gain {}", g.gain);
        }
        println!("gain direction changes: {turns}");
        assert!(turns <= 2, "{turns} gain direction changes");
        // Stereo-linked: one loud channel opens both.
        let mut g = Gate::new(SR);
        for _ in 0..4_800 {
            assert_eq!(g.process(0.5, 0.0001, db(-30.0), db(-40.0)), (0.5, 0.0001));
        }
    }

    #[test]
    fn low_shelf_100hz_matches_ui() {
        let mut b = Biquad::identity();
        b.set_low_shelf(12.0, 200.0, SR as f64);
        let w = std::f64::consts::TAU * 100.0 / SR as f64;
        // |H(e^jw)|² for b0 + b1 z⁻¹ + b2 z⁻², 1 + a1 z⁻¹ + a2 z⁻²
        let mag2 = |c0: f64, c1: f64, c2: f64| {
            let re = c0 + c1 * w.cos() + c2 * (2.0 * w).cos();
            let im = c1 * w.sin() + c2 * (2.0 * w).sin();
            re * re + im * im
        };
        let db = 10.0 * (mag2(b.b0, b.b1, b.b2) / mag2(1.0, b.a1, b.a2)).log10();
        println!("low shelf +12 dB at 100 Hz: {db:.4}");
        assert!((db - 11.1028).abs() < 0.01, "low shelf +12 dB at 100 Hz: {db}");
    }
}
