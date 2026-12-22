//! Dry/wet crossfade for one plugin slot, so bypass on/off, crash recovery
//! and the end of a warm-up don't click — and, on the same ramp, the slot's
//! wet/dry mix and output trim. Plus the dry signal's delay line, which
//! keeps dry and wet time-aligned for a plugin with latency. Audio thread
//! only, except `DelayResize::request`.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Fade length.
const FADE_SECONDS: f64 = 0.010;

/// Output trim in dB as a linear gain (0 dB is exactly 1.0).
pub fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

pub struct Fade {
    /// Wet share: 0 = dry only, 1 = plugin output only.
    gain: f32,
    /// Gain change per sample.
    step: f32,
    /// Output trim (linear), gliding to `trim_target` in one fade length.
    trim: f32,
    trim_target: f32,
    trim_step: f32,
    /// Samples the plugin still runs unheard (see `hold`).
    hold: usize,
}

impl Fade {
    pub fn new(sample_rate: f64) -> Self {
        let samples = (sample_rate * FADE_SECONDS).round().max(1.0);
        Self { gain: 1.0, step: (1.0 / samples) as f32, trim: 1.0, trim_target: 1.0, trim_step: 0.0, hold: 0 }
    }

    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Nothing of the plugin is audible: the output is the dry signal as is.
    pub fn is_dry(&self) -> bool {
        self.gain == 0.0 && self.trim == 1.0
    }

    /// Jumps to `gain` (the plugin produced nothing to fade from); the
    /// trim belongs to the plugin's output, so it starts over from unity.
    pub fn snap(&mut self, gain: f32) {
        self.gain = gain;
        self.trim = 1.0;
        self.trim_target = 1.0;
    }

    /// Keeps the output dry for the next `samples` the plugin processes: a
    /// plugin with latency that was flushed puts out that much silence
    /// before its (delayed) signal, which must not be faded in.
    pub fn hold(&mut self, samples: usize) {
        self.hold = samples;
    }

    /// `wet` holds the plugin's output on entry and the mix on return:
    /// `(dry + (wet - dry) * gain) * trim`, with gain moving linearly toward
    /// `target` (the wet share, 0..=1) and trim toward `trim_target`, each
    /// stopping exactly there. Does nothing once gain and trim sit at 1.
    pub fn mix(&mut self, target: f32, trim_target: f32, dry: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        let (target, trim_target) = if self.hold > 0 { (0.0, 1.0) } else { (target, trim_target) };
        let [dry_l, dry_r] = dry;
        let [wet_l, wet_r] = wet;
        let n = dry_l.len().min(dry_r.len()).min(wet_l.len()).min(wet_r.len());
        self.hold = self.hold.saturating_sub(n);
        if trim_target != self.trim_target {
            self.trim_target = trim_target;
            self.trim_step = (trim_target - self.trim) * self.step;
        }
        if self.gain == 1.0 && target == 1.0 && self.trim == 1.0 && trim_target == 1.0 {
            return;
        }
        for i in 0..n {
            self.gain = if target > self.gain {
                (self.gain + self.step).min(target)
            } else {
                (self.gain - self.step).max(target)
            };
            if self.trim != self.trim_target {
                let next = self.trim + self.trim_step;
                let passed = (self.trim_target - next) * self.trim_step <= 0.0;
                self.trim = if passed { self.trim_target } else { next };
            }
            if self.gain == 0.0 {
                // Not `(wet - dry) * 0`: a NaN from the plugin must not get through.
                wet_l[i] = dry_l[i] * self.trim;
                wet_r[i] = dry_r[i] * self.trim;
            } else {
                wet_l[i] = (dry_l[i] + (wet_l[i] - dry_l[i]) * self.gain) * self.trim;
                wet_r[i] = (dry_r[i] + (wet_r[i] - dry_r[i]) * self.gain) * self.trim;
            }
        }
    }
}

/// Stereo delay line for the dry signal, as long as the plugin's latency.
/// Zero length does nothing at all.
pub struct DryDelay {
    l: Vec<f32>,
    r: Vec<f32>,
    pos: usize,
}

impl DryDelay {
    /// Allocates: never on the audio thread.
    pub fn new(samples: usize) -> Self {
        Self { l: vec![0.0; samples], r: vec![0.0; samples], pos: 0 }
    }

    pub fn samples(&self) -> usize {
        self.l.len()
    }

    /// Delays the block in place.
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        let len = self.l.len();
        if len == 0 {
            return;
        }
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            std::mem::swap(l, &mut self.l[self.pos]);
            std::mem::swap(r, &mut self.r[self.pos]);
            self.pos += 1;
            if self.pos == len {
                self.pos = 0;
            }
        }
    }
}

/// Hands the audio thread a delay line of a new length, and takes the old
/// one back, so the audio thread neither allocates nor frees.
// ponytail: the new line starts silent, so a latency change while bypassed
// (or mixed) drops that many samples of dry signal once; carry the old
// contents over if that is ever heard.
pub struct DelayResize {
    /// (length last requested, line for the audio thread, line it gave back).
    slot: Mutex<(usize, Option<DryDelay>, Option<DryDelay>)>,
    pending: AtomicBool,
}

impl DelayResize {
    pub fn new(samples: usize) -> Self {
        Self { slot: Mutex::new((samples, None, None)), pending: AtomicBool::new(false) }
    }

    /// Control thread: make the delay `samples` long from the audio
    /// thread's next block. Cheap when the length is unchanged.
    pub fn request(&self, samples: usize) {
        let mut slot = self.slot.lock();
        if slot.0 == samples {
            return;
        }
        // Dropping what was there (a line never picked up, the one given
        // back) frees it here.
        *slot = (samples, Some(DryDelay::new(samples)), None);
        self.pending.store(true, Ordering::Release);
    }

    /// Audio thread: swap a requested line in. One atomic load when there
    /// is none; never waits (a held lock means "next block").
    pub fn apply(&self, current: &mut DryDelay) {
        if !self.pending.load(Ordering::Acquire) {
            return;
        }
        let Some(mut slot) = self.slot.try_lock() else { return };
        if let Some(fresh) = slot.1.take() {
            // `slot.2` is empty here: `request` clears it with every new line.
            slot.2 = Some(std::mem::replace(current, fresh));
        }
        self.pending.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fades between dry = 0 and wet = 1, so the output *is* the gain curve.
    fn run(fade: &mut Fade, target: f32, blocks: usize, block: usize) -> Vec<f32> {
        let mut out = Vec::new();
        for _ in 0..blocks {
            let dry = vec![0.0f32; block];
            let (mut l, mut r) = (vec![1.0f32; block], vec![1.0f32; block]);
            fade.mix(target, 1.0, [&dry, &dry], [&mut l, &mut r]);
            assert_eq!(l, r);
            out.extend(l);
        }
        out
    }

    #[test]
    fn fade_out_and_in_are_continuous_and_end_exactly() {
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            let mut fade = Fade::new(rate);
            let len = (rate * 0.010) as usize;
            let max_step = 1.0 / len as f32 + 1e-6;

            let down = run(&mut fade, 0.0, 4, 256);
            assert!((1.0 - down[0]) <= max_step, "starts next to the previous (wet) sample");
            assert!(down.windows(2).all(|w| w[0] >= w[1] && w[0] - w[1] <= max_step), "monotonic, no jump");
            assert_eq!(fade.gain(), 0.0, "ends exactly dry at {rate}");
            assert!(down[len + 1..].iter().all(|&v| v == 0.0), "~10 ms long");
            assert!(down[len - 2] > 0.0);

            let up = run(&mut fade, 1.0, 4, 256);
            assert!(up[0] <= max_step);
            assert!(up.windows(2).all(|w| w[1] >= w[0] && w[1] - w[0] <= max_step));
            assert_eq!(fade.gain(), 1.0, "ends exactly wet at {rate}");
            assert_eq!(*up.last().unwrap(), 1.0);
        }
    }

    #[test]
    fn reversing_mid_fade_continues_from_the_current_gain() {
        let mut fade = Fade::new(48_000.0);
        let down = run(&mut fade, 0.0, 1, 100);
        let up = run(&mut fade, 1.0, 1, 100);
        assert!((up[0] - down[99]).abs() <= 2.0 / 480.0 + 1e-6);
        assert!(fade.gain() > 0.99, "back where it started: {}", fade.gain());
    }

    #[test]
    fn steady_wet_leaves_the_block_untouched() {
        let mut fade = Fade::new(48_000.0);
        let dry = [0.25f32; 8];
        let (mut l, mut r) = ([0.5f32; 8], [-0.5f32; 8]);
        fade.mix(1.0, 1.0, [&dry, &dry], [&mut l, &mut r]);
        assert_eq!((l, r), ([0.5; 8], [-0.5; 8]));
    }

    #[test]
    fn mix_and_trim_glide_to_their_targets_without_a_step() {
        let mut fade = Fade::new(48_000.0);
        // dry = 0, wet = 1: output = wet share * trim.
        let block = |fade: &mut Fade, mix: f32, trim: f32| {
            let dry = [0.0f32; 256];
            let (mut l, mut r) = ([1.0f32; 256], [1.0f32; 256]);
            fade.mix(mix, trim, [&dry, &dry], [&mut l, &mut r]);
            l.to_vec()
        };
        let mut out = vec![1.0];
        for _ in 0..4 {
            out.extend(block(&mut fade, 0.5, 1.0));
        }
        assert_eq!(*out.last().unwrap(), 0.5, "50 % mix");
        for _ in 0..4 {
            out.extend(block(&mut fade, 0.5, db_to_gain(12.0)));
        }
        assert!((out.last().unwrap() - 0.5 * 3.981).abs() < 1e-3, "+12 dB trim: {}", out.last().unwrap());
        for _ in 0..4 {
            out.extend(block(&mut fade, 1.0, 1.0));
        }
        assert_eq!(*out.last().unwrap(), 1.0, "back at unity exactly");
        let max_step = 5.0 / 480.0; // per fade: gain moves at most 1, trim 3
        assert!(out.windows(2).all(|w| (w[1] - w[0]).abs() <= max_step), "zipper step");
        assert_eq!(db_to_gain(0.0), 1.0);
        assert!((db_to_gain(-6.0) - 0.501).abs() < 1e-3);
    }

    #[test]
    fn hold_keeps_the_output_dry_then_fades_in() {
        let mut fade = Fade::new(48_000.0);
        fade.snap(0.0);
        fade.hold(300);
        let dry = [0.25f32; 256];
        let mut out = Vec::new();
        for _ in 0..4 {
            let (mut l, mut r) = ([f32::NAN; 256], [1.0f32; 256]);
            if out.len() >= 512 {
                l = [1.0; 256];
            }
            fade.mix(1.0, 2.0, [&dry, &dry], [&mut l, &mut r]);
            out.extend(l);
        }
        assert!(out[..512].iter().all(|&v| v == 0.25), "dry, bit-exact, whatever the plugin puts out while held");
        assert!(out[512] > 0.25 && out[512] < 0.26, "then a fade, not a cut: {}", out[512]);
    }

    #[test]
    fn dry_delay_delays_by_its_length_and_zero_is_a_no_op() {
        let mut delay = DryDelay::new(5);
        let input: Vec<f32> = (1..=20).map(|v| v as f32).collect();
        let mut out = Vec::new();
        for chunk in input.chunks(3) {
            let (mut l, mut r) = (chunk.to_vec(), chunk.iter().map(|v| -v).collect::<Vec<_>>());
            delay.process(&mut l, &mut r);
            assert!(l.iter().zip(&r).all(|(a, b)| *a == -*b || (*a == 0.0 && *b == 0.0)));
            out.extend(l);
        }
        assert_eq!(out[..5], [0.0; 5]);
        assert_eq!(out[5..], input[..15]);

        let (mut l, mut r) = ([0.5f32, -0.0, 1e-30], [f32::MIN_POSITIVE, 3.0, -1.0]);
        let before = (l.map(f32::to_bits), r.map(f32::to_bits));
        DryDelay::new(0).process(&mut l, &mut r);
        assert_eq!((l.map(f32::to_bits), r.map(f32::to_bits)), before);
    }

    #[test]
    fn a_resize_reaches_the_audio_thread_and_the_old_line_comes_back() {
        let resize = DelayResize::new(0);
        let mut current = DryDelay::new(0);
        resize.request(0);
        resize.apply(&mut current);
        assert_eq!(current.samples(), 0, "same length: nothing to do");
        resize.request(7);
        {
            let _control_busy = resize.slot.lock();
            resize.apply(&mut current);
            assert_eq!(current.samples(), 0, "never waits for the lock");
        }
        resize.apply(&mut current);
        assert_eq!(current.samples(), 7);
        assert_eq!(resize.slot.lock().2.as_ref().map(DryDelay::samples), Some(0), "old line handed back, not freed");
        resize.request(3);
        resize.request(4); // 3 was never picked up
        assert!(resize.slot.lock().2.is_none(), "freed by the control thread");
        resize.apply(&mut current);
        assert_eq!(current.samples(), 4);
    }
}
