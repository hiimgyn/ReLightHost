//! Clock-drift compensation for the ring between two devices.
//!
//! Two devices never run at exactly the same rate, so a ring between them
//! slowly fills or drains. [`DriftReader`] reads the ring at a ratio a hair
//! off 1.0 (cubic Hermite interpolation) steered by the ring's occupancy,
//! instead of dropping frames or inserting silence (a click each time).
//! While the occupancy is steady — both ends on one clock — the ratio is
//! exactly 1.0 and frames are copied through untouched.
//!
//! Not used where one callback serves both directions (`asio::start_duplex`):
//! there is no ring and no second clock there.

use ringbuf::traits::{Consumer, Observer};

use crate::audio::mixer::StereoFrame;

// Tuning knobs. Frame counts scale with the sample rate (see `DriftControl::new`).
/// The ratio never leaves 1 ± this (0.5 % ≈ 9 cents).
const MAX_OFFSET: f64 = 0.005;
/// Offset used to walk the read position back onto a whole frame once the
/// controller lets go, so the interpolator can be bypassed again.
const LAND_OFFSET: f64 = 1e-4;
/// Below this offset (20 ppm), with the occupancy back on target, the
/// controller lets go: the clocks are treated as one.
const MIN_OFFSET: f64 = 2e-5;
/// PI gains per window, as a fraction of the occupancy error corrected
/// (closed-loop poles at 0.6: settles in a few windows without ringing).
const KP: f64 = 0.64;
const KI: f64 = 0.16;
/// Frames the interpolator holds back (it needs two frames of lookahead).
pub const READER_DELAY_FRAMES: u32 = 2;

/// Frames of latency the ring adds on average at `rate`: the cushion the
/// controller aims for plus the interpolator's lookahead.
pub fn cushion_frames(rate: u32) -> u32 {
    DriftControl::new(rate as usize).target() as u32 + READER_DELAY_FRAMES
}

/// What to do with the ring before this block is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trim {
    None,
    /// Drop this many frames to line the ring up after a start or an
    /// underrun. Not a glitch of its own, so not counted.
    Align(usize),
    /// Drop this many frames: the backlog is too large to resample away.
    Hard(usize),
}

/// Decides the read ratio from the ring's occupancy. Pure arithmetic.
///
/// Tracks the *minimum* slack (occupancy minus the block about to be read)
/// over a window — what is truly spare, however bursty the producer is —
/// and steers it toward `target()` with a PI controller. Inside the dead
/// band the ratio is exactly 1.0.
///
/// What it sees is a staircase, not a ramp: the producer delivers whole
/// packets, so between two devices with equal periods the slack holds still
/// (ratio 1.0, bypassed) until their phases cross, then steps by one packet.
/// The controller turns each step into a few seconds of resampling. A step
/// *down* needs a packet's worth of cushion already in the ring, which only
/// a slower producer needs — so the cushion is learned: the first such step
/// underruns once, and the shortfall is added to the target from then on.
pub struct DriftControl {
    window: usize,
    margin: i64,
    elapsed: usize,
    min_slack: i64,
    underrun: bool,
    aligned: bool,
    /// Has been aligned at least once: underruns before that are start-up.
    primed: bool,
    /// Frames missed since the last clean window.
    shortfall: u64,
    /// Extra cushion learned from underruns; kept until the stream restarts.
    // ponytail: never decays, so one producer stall leaves its length as
    // latency until audio restarts. Decay it slowly if that turns out to bother.
    boost: i64,
    engaged: bool,
    integral: f64,
    offset: f64,
    land_up: bool,
}

impl DriftControl {
    /// One-second window; 2 ms of jitter margin (WASAPI periods jitter).
    pub fn new(rate: usize) -> Self {
        Self {
            window: rate.max(1),
            margin: (rate / 500).max(1) as i64,
            elapsed: 0,
            min_slack: i64::MAX,
            underrun: false,
            aligned: false,
            primed: false,
            shortfall: 0,
            boost: 0,
            engaged: false,
            integral: 0.0,
            offset: 0.0,
            land_up: true,
        }
    }

    /// Spare frames the controller aims to keep in the ring beyond one block.
    pub fn target(&self) -> i64 {
        2 * self.margin + self.boost
    }

    /// Largest backlog resampled away rather than dropped, and the most
    /// cushion ever learned: 50 ms.
    fn limit(&self) -> i64 {
        self.window as i64 / 20
    }

    /// Ratio offset in force: read `1.0 + offset()` ring frames per output frame.
    pub fn offset(&self) -> f64 {
        self.offset
    }

    /// The block just read came up `missing` frames short.
    pub fn note_underrun(&mut self, missing: u64) {
        self.underrun = true;
        self.shortfall = self.shortfall.saturating_add(missing);
    }

    /// Call before reading `block` frames from a ring holding `occupied`.
    pub fn observe(&mut self, occupied: usize, block: usize) -> Trim {
        self.min_slack = self.min_slack.min(occupied as i64 - block as i64);
        self.elapsed += block;
        if self.elapsed < self.window {
            return Trim::None;
        }
        let min_slack = self.min_slack;
        let clean = !self.underrun;
        self.elapsed = 0;
        self.min_slack = i64::MAX;
        self.underrun = false;

        if !clean {
            self.aligned = false;
        } else if !self.aligned {
            // First clean window after a start or an underrun. A short
            // underrun in a running stream means the cushion was too small:
            // grow it. (A long one is the producer stopping, not drift.)
            if self.primed && self.shortfall as i64 <= self.limit() {
                self.boost = (self.boost + self.shortfall as i64 + self.margin).min(self.limit());
            }
            self.shortfall = 0;
            self.aligned = true;
            self.primed = true;
            // Drop a backlog in one step rather than play it off-pitch for seconds.
            let error = min_slack - self.target();
            if error > self.margin {
                return Trim::Align(error as usize);
            }
        } else if min_slack - self.target() > self.limit() {
            // Beyond what ±0.5 % removes in reasonable time.
            return Trim::Hard((min_slack - self.target()) as usize);
        }
        let error = min_slack - self.target();

        let e = error as f64;
        self.land_up = error >= 0;
        if !self.engaged && error.abs() > self.margin {
            self.engaged = true;
            self.integral = 0.0;
        }
        if self.engaged {
            let w = self.window as f64;
            let unclamped = (KP * e + KI * (self.integral + e)) / w;
            // Anti-windup: a saturated output stops integrating further out
            // (a starved ring would otherwise wind up for as long as it starves).
            if unclamped.abs() < MAX_OFFSET || (unclamped > 0.0) != (e > 0.0) {
                self.integral += e;
            }
            self.offset = ((KP * e + KI * self.integral) / w).clamp(-MAX_OFFSET, MAX_OFFSET);
            if error.abs() <= self.margin / 2 && self.offset.abs() < MIN_OFFSET {
                self.engaged = false;
                self.integral = 0.0;
                self.offset = 0.0;
            }
        }
        Trim::None
    }
}

/// Frames a read could not get (played as silence) and frames it dropped.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReadStats {
    pub underruns: u64,
    pub trimmed: u64,
}

/// Reads a ring of stereo frames at the ratio [`DriftControl`] asks for.
/// Allocation-free; always fills the whole output block.
pub struct DriftReader {
    control: DriftControl,
    /// The four frames around the read position: output lies between
    /// `hist[1]` and `hist[2]`, `pos` of the way along.
    hist: [StereoFrame; 4],
    pos: f64,
}

impl DriftReader {
    pub fn new(rate: usize) -> Self {
        Self { control: DriftControl::new(rate), hist: [[0.0; 2]; 4], pos: 0.0 }
    }

    /// Fills `left`/`right` (same length) from `cons`. Frames the ring could
    /// not supply are silence.
    pub fn read(&mut self, cons: &mut ringbuf::HeapCons<StereoFrame>, left: &mut [f32], right: &mut [f32]) -> ReadStats {
        let n = left.len().min(right.len());
        let mut stats = ReadStats::default();
        match self.control.observe(cons.occupied_len(), n) {
            Trim::None => {}
            Trim::Align(frames) => {
                cons.skip(frames);
            }
            Trim::Hard(frames) => stats.trimmed = cons.skip(frames) as u64,
        }

        let offset = self.control.offset();
        // Controller let go but the position is between two frames: walk it
        // onto a whole frame so the copy path below can take over.
        let mut landing = offset == 0.0 && self.pos != 0.0;
        let mut ratio = if landing {
            if self.control.land_up { 1.0 + LAND_OFFSET } else { 1.0 - LAND_OFFSET }
        } else {
            1.0 + offset
        };

        let (a, b) = cons.as_slices();
        let mut used = 0usize;
        if ratio == 1.0 && self.pos == 0.0 && n >= 4 && a.len() + b.len() >= n {
            // One clock: straight copy, bit for bit (two frames late).
            let at = |i: usize| if i < a.len() { a[i] } else { b[i - a.len()] };
            [left[0], right[0]] = self.hist[2];
            [left[1], right[1]] = self.hist[3];
            for (i, frame) in a.iter().chain(b.iter()).take(n - 2).enumerate() {
                left[i + 2] = frame[0];
                right[i + 2] = frame[1];
            }
            self.hist = [at(n - 4), at(n - 3), at(n - 2), at(n - 1)];
            used = n;
        } else {
            let mut src = a.iter().chain(b.iter());
            let mut advance = |hist: &mut [StereoFrame; 4]| {
                let next = match src.next() {
                    Some(frame) => {
                        used += 1;
                        *frame
                    }
                    None => {
                        stats.underruns += 1;
                        [0.0, 0.0]
                    }
                };
                *hist = [hist[1], hist[2], hist[3], next];
            };
            for i in 0..n {
                self.pos += ratio;
                while self.pos >= 1.0 {
                    advance(&mut self.hist);
                    self.pos -= 1.0;
                }
                if landing && (self.pos < 1.5 * LAND_OFFSET || self.pos > 1.0 - 1.5 * LAND_OFFSET) {
                    if self.pos > 0.5 {
                        advance(&mut self.hist);
                    }
                    self.pos = 0.0;
                    landing = false;
                    ratio = 1.0;
                }
                [left[i], right[i]] = if self.pos == 0.0 { self.hist[1] } else { hermite(&self.hist, self.pos as f32) };
            }
        }
        cons.skip(used);
        if stats.underruns > 0 {
            self.control.note_underrun(stats.underruns);
        }
        stats
    }
}

/// 4-point, 3rd-order Hermite (Catmull-Rom) between `h[1]` and `h[2]`.
#[inline]
fn hermite(h: &[StereoFrame; 4], t: f32) -> StereoFrame {
    let one = |c: usize| {
        let (ym1, y0, y1, y2) = (h[0][c], h[1][c], h[2][c], h[3][c]);
        let c1 = 0.5 * (y1 - ym1);
        let c2 = ym1 - 2.5 * y0 + 2.0 * y1 - 0.5 * y2;
        let c3 = 0.5 * (y2 - ym1) + 1.5 * (y0 - y1);
        ((c3 * t + c2) * t + c1) * t + y0
    };
    [one(0), one(1)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::{traits::{Producer, Split}, HeapCons, HeapProd, HeapRb};

    const RATE: usize = 48_000;

    fn ring() -> (HeapProd<StereoFrame>, HeapCons<StereoFrame>) {
        HeapRb::<StereoFrame>::new(32_768).split()
    }

    /// Runs `blocks` consumer blocks of `block` frames against a producer
    /// running at `producer_ratio` × the consumer's clock, delivering
    /// `burst`-frame packets of `signal(n)`. Returns the output, the stats
    /// summed over the last `tail` blocks, and the occupancy at each of them.
    fn run(
        producer_ratio: f64,
        block: usize,
        burst: usize,
        blocks: usize,
        tail: usize,
        signal: impl Fn(u64) -> f32,
    ) -> (Vec<f32>, ReadStats, Vec<usize>) {
        let (mut prod, mut cons) = ring();
        let mut reader = DriftReader::new(RATE);
        let (mut l, mut r) = (vec![0.0f32; block], vec![0.0f32; block]);
        let (mut out, mut late, mut occupancy) = (Vec::new(), ReadStats::default(), Vec::new());
        let (mut produced, mut owed) = (0u64, 0.0f64);
        for k in 0..blocks {
            owed += block as f64 * producer_ratio;
            while owed >= burst as f64 {
                for _ in 0..burst {
                    let s = signal(produced);
                    prod.try_push([s, -s]).expect("test ring overflowed");
                    produced += 1;
                }
                owed -= burst as f64;
            }
            let stats = reader.read(&mut cons, &mut l, &mut r);
            if k >= blocks - tail {
                late.underruns += stats.underruns;
                late.trimmed += stats.trimmed;
                occupancy.push(cons.occupied_len());
            }
            out.extend_from_slice(&l);
        }
        (out, late, occupancy)
    }

    #[test]
    fn equal_clocks_pass_frames_through_bit_identical() {
        // Block sizes on both sides of the bulk-copy threshold, bursty producer.
        for (block, burst) in [(256, 480), (480, 480), (3, 7), (64, 64)] {
            let signal = |n: u64| ((n * 2_654_435_761) % 65_521) as f32 / 65_521.0 - 0.5;
            let (out, late, _) = run(1.0, block, burst, 60 * RATE / block, 30 * RATE / block, signal);
            assert_eq!(late, ReadStats::default(), "block {block}");
            // Past warm-up the output is the input, delayed by a constant.
            let tail = out.len() - 30 * RATE;
            let delay = (0..20_000)
                .find(|d| (0..16).all(|i| out[tail + i] == signal((tail + i - d) as u64)))
                .expect("output is not a delayed copy of the input");
            for (i, &s) in out.iter().enumerate().skip(tail) {
                assert_eq!(s.to_bits(), signal((i - delay) as u64).to_bits(), "block {block}, frame {i}");
            }
        }
    }

    #[test]
    fn a_drifting_producer_is_followed_without_trims_or_underruns() {
        // Warm-up covers the one underrun a slower producer costs before
        // the cushion is learned: its first packet step comes within
        // 1 / drift periods (10 s at 0.1 %, 100 s at 100 ppm).
        for (ratio, seconds, warm_up) in [(1.001, 180, 60), (0.999, 180, 60), (1.0001, 400, 150), (0.9999, 400, 150)] {
            for (block, burst) in [(480, 480), (256, 480), (512, 441)] {
                let blocks = seconds * RATE / block;
                let tail = (seconds - warm_up) * RATE / block;
                let (_, late, occupancy) = run(ratio, block, burst, blocks, tail, |_| 0.0);
                assert_eq!(late, ReadStats::default(), "ratio {ratio}, block {block}, burst {burst}");
                let (min, max) = (occupancy.iter().min().unwrap(), occupancy.iter().max().unwrap());
                // After the read the ring holds the cushion plus at most a burst or so.
                assert!(*max < 2 * (block + burst) + 400, "ratio {ratio}, block {block}: occupancy grew to {max}");
                assert!(max - min < block + burst + 300, "ratio {ratio}, block {block}: occupancy wandered {min}..{max}");
            }
        }
    }

    #[test]
    fn a_sine_comes_out_without_discontinuities() {
        let freq = 1000.0f64;
        let step = std::f64::consts::TAU * freq / RATE as f64;
        for ratio in [1.001, 0.999] {
            let block = 256;
            let (out, late, _) = run(ratio, block, 480, 120 * RATE / block, 90 * RATE / block, |n| (n as f64 * step).sin() as f32);
            assert_eq!(late, ReadStats::default());
            // Largest step a sine of this frequency can take per frame, read
            // at up to 1.005×, plus a little for interpolation error.
            let limit = (step * 1.005) as f32 * 1.02;
            let steady = &out[out.len() - 90 * RATE..];
            let worst = steady.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
            assert!(worst <= limit, "ratio {ratio}: step of {worst} exceeds {limit}");
            let peak = steady.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!((0.99..=1.001).contains(&peak), "ratio {ratio}: amplitude {peak}");
        }
    }

    #[test]
    fn control_stays_at_unity_inside_the_dead_band() {
        let mut c = DriftControl::new(RATE);
        let target = c.target() as usize;
        // Slack wanders within ±margin of target: never engages, never trims.
        for k in 0..200usize {
            let slack = target + [0usize, 60, 90, 30][k % 4] - 45;
            assert_eq!(c.observe(480 + slack, 480), Trim::None);
            assert_eq!(c.offset(), 0.0);
        }
    }

    #[test]
    fn control_aligns_once_then_trims_only_a_far_backlog() {
        let mut c = DriftControl::new(RATE);
        let target = c.target() as usize;
        let mut first = Trim::None;
        for _ in 0..100 {
            first = c.observe(480 + target + 1000, 480);
        }
        assert_eq!(first, Trim::Align(1000), "start-up backlog is dropped, uncounted");
        // A moderate excess afterwards is resampled away, not dropped…
        let mut later = Trim::None;
        for _ in 0..100 {
            later = c.observe(480 + target + 1000, 480);
        }
        assert_eq!(later, Trim::None);
        assert!(c.offset() > 0.0 && c.offset() <= MAX_OFFSET);
        // …a far one (> 50 ms) is.
        for _ in 0..100 {
            later = c.observe(480 + target + 5000, 480);
        }
        assert_eq!(later, Trim::Hard(5000));
    }

    #[test]
    fn a_starved_ring_does_not_wind_the_controller_up() {
        let mut c = DriftControl::new(RATE);
        for _ in 0..100 * 60 {
            c.observe(0, 480);
            c.note_underrun(480);
        }
        assert_eq!(c.offset(), -MAX_OFFSET);
        assert!(c.integral.abs() < 2.0 * 480.0 + 1000.0, "integral wound up to {}", c.integral);
    }

    #[test]
    fn a_short_underrun_grows_the_cushion_but_a_stopped_producer_does_not() {
        let mut c = DriftControl::new(RATE);
        let base = c.target();
        let window = |c: &mut DriftControl, slack: usize, missing: u64| {
            for _ in 0..100 {
                c.observe(480 + slack, 480);
                if missing > 0 {
                    c.note_underrun(missing);
                }
            }
        };
        // Start-up starvation is not a lesson.
        window(&mut c, 0, 4);
        window(&mut c, base as usize, 0);
        window(&mut c, base as usize, 0);
        assert_eq!(c.target(), base);
        // One 300-frame shortfall in a running stream is.
        c.observe(480, 480);
        c.note_underrun(300);
        window(&mut c, 0, 0);
        window(&mut c, 0, 0);
        assert_eq!(c.target(), base + 300 + 96);
        // The producer stopping for seconds is not.
        let learned = c.target();
        window(&mut c, 0, 480);
        window(&mut c, learned as usize, 0);
        window(&mut c, learned as usize, 0);
        assert_eq!(c.target(), learned);
    }

    #[test]
    fn reader_fills_silence_and_counts_missing_frames() {
        let (mut prod, mut cons) = ring();
        let mut reader = DriftReader::new(RATE);
        for i in 1..=3 {
            prod.try_push([i as f32, -(i as f32)]).unwrap();
        }
        let (mut l, mut r) = ([9.0f32; 8], [9.0f32; 8]);
        let stats = reader.read(&mut cons, &mut l, &mut r);
        assert_eq!(stats, ReadStats { underruns: 5, trimmed: 0 }, "one per missing frame");
        assert_eq!(l, [0.0, 0.0, 1.0, 2.0, 3.0, 0.0, 0.0, 0.0]);
        assert_eq!(r, [0.0, 0.0, -1.0, -2.0, -3.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn cushion_is_the_target_plus_the_lookahead() {
        assert_eq!(cushion_frames(48_000), 2 * 96 + 2);
    }
}
