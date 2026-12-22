//! Small DSP building blocks shared by the add-ons.
use std::f64::consts::PI;

/// One-pole step per sample for a time constant of `ms` at `sample_rate`.
pub fn one_pole(ms: f32, sample_rate: f32) -> f32 { 1.0 - (-1000.0 / (ms * sample_rate)).exp() }

/// Moves `cur` toward `target` by `k`, snapping once within 1e-6 or once
/// f32 stops making progress (it stalls short of `target`).
pub fn glide(cur: &mut f32, target: f32, k: f32) {
    let v = *cur + (target - *cur) * k;
    *cur = if (target - v).abs() < 1e-6 || v == *cur { target } else { v };
}

pub fn finite_or_zero(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// Biquad filter (Transposed Direct Form II), Audio EQ Cookbook coefficients.
#[derive(Clone, Copy)]
pub struct Biquad {
    pub b0: f64, pub b1: f64, pub b2: f64,
    pub a1: f64, pub a2: f64,
    pub s1: f64, pub s2: f64,
}

impl Biquad {
    pub fn identity() -> Self {
        Self { b0: 1.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0, s1: 0.0, s2: 0.0 }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let xi = x as f64;
        let y  = self.b0 * xi + self.s1;
        self.s1 = self.b1 * xi - self.a1 * y + self.s2;
        self.s2 = self.b2 * xi - self.a2 * y;
        y as f32
    }

    // No 0 dB shortcut: at A = 1 the formulas below are already pass-through,
    // and snapping to identity coefficients while the state is loaded clicks.

    /// Audio EQ Cookbook — Low shelf, shelf slope S=1.
    pub fn set_low_shelf(&mut self, gain_db: f64, freq: f64, sr: f64) {
        let a    = 10_f64.powf(gain_db / 40.0);
        let w0   = 2.0 * PI * freq / sr;
        let cos  = w0.cos();
        let alph = w0.sin() / 2.0 * 2_f64.sqrt(); // S=1 → alpha = sin/2*sqrt(2)
        let sq   = 2.0 * a.sqrt() * alph;

        let b0 =  a * ((a + 1.0) - (a - 1.0) * cos + sq);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos);
        let b2 =  a * ((a + 1.0) - (a - 1.0) * cos - sq);
        let a0 =        (a + 1.0) + (a - 1.0) * cos + sq;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos);
        let a2 =        (a + 1.0) + (a - 1.0) * cos - sq;

        self.b0 = b0/a0; self.b1 = b1/a0; self.b2 = b2/a0;
        self.a1 = a1/a0; self.a2 = a2/a0;
    }

    /// Audio EQ Cookbook — High shelf, shelf slope S=1.
    pub fn set_high_shelf(&mut self, gain_db: f64, freq: f64, sr: f64) {
        let a    = 10_f64.powf(gain_db / 40.0);
        let w0   = 2.0 * PI * freq / sr;
        let cos  = w0.cos();
        let alph = w0.sin() / 2.0 * 2_f64.sqrt();
        let sq   = 2.0 * a.sqrt() * alph;

        let b0 =  a * ((a + 1.0) + (a - 1.0) * cos + sq);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos);
        let b2 =  a * ((a + 1.0) + (a - 1.0) * cos - sq);
        let a0 =        (a + 1.0) - (a - 1.0) * cos + sq;
        let a1 =  2.0 * ((a - 1.0) - (a + 1.0) * cos);
        let a2 =        (a + 1.0) - (a - 1.0) * cos - sq;

        self.b0 = b0/a0; self.b1 = b1/a0; self.b2 = b2/a0;
        self.a1 = a1/a0; self.a2 = a2/a0;
    }

    /// Audio EQ Cookbook — Peaking EQ.
    pub fn set_peak(&mut self, gain_db: f64, freq: f64, q: f64, sr: f64) {
        let a    = 10_f64.powf(gain_db / 40.0);
        let w0   = 2.0 * PI * freq / sr;
        let cos  = w0.cos();
        let alph = w0.sin() / (2.0 * q);

        let b0 = 1.0 + alph * a;
        let b1 = -2.0 * cos;
        let b2 = 1.0 - alph * a;
        let a0 = 1.0 + alph / a;
        let a2 = 1.0 - alph / a;

        self.b0 = b0/a0; self.b1 = b1/a0; self.b2 = b2/a0;
        self.a1 = b1/a0; self.a2 = a2/a0;
    }

    /// Audio EQ Cookbook — High-pass, 12 dB/oct (Q 0.7071 = Butterworth).
    pub fn set_high_pass(&mut self, freq: f64, q: f64, sr: f64) {
        let w0   = 2.0 * PI * freq / sr;
        let cos  = w0.cos();
        let alph = w0.sin() / (2.0 * q);
        let a0   = 1.0 + alph;

        self.b0 = (1.0 + cos) / 2.0 / a0; self.b1 = -(1.0 + cos) / a0; self.b2 = self.b0;
        self.a1 = -2.0 * cos / a0; self.a2 = (1.0 - alph) / a0;
    }

    /// Audio EQ Cookbook — Band-pass, 0 dB peak gain (and zero phase) at `freq`.
    pub fn set_band_pass(&mut self, freq: f64, q: f64, sr: f64) {
        let w0   = 2.0 * PI * freq / sr;
        let alph = w0.sin() / (2.0 * q);
        let a0   = 1.0 + alph;

        self.b0 = alph / a0; self.b1 = 0.0; self.b2 = -alph / a0;
        self.a1 = -2.0 * w0.cos() / a0; self.a2 = (1.0 - alph) / a0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// |H| in dB at `f` from the coefficients.
    fn mag_db(b: &Biquad, f: f64, sr: f64) -> f64 {
        let w = 2.0 * PI * f / sr;
        let mag2 = |c0: f64, c1: f64, c2: f64| {
            let re = c0 + c1 * w.cos() + c2 * (2.0 * w).cos();
            let im = c1 * w.sin() + c2 * (2.0 * w).sin();
            re * re + im * im
        };
        10.0 * (mag2(b.b0, b.b1, b.b2) / mag2(1.0, b.a1, b.a2)).log10()
    }

    #[test]
    fn high_pass_is_12_db_per_octave_and_band_pass_peaks_at_unity() {
        let mut b = Biquad::identity();
        b.set_high_pass(100.0, std::f64::consts::FRAC_1_SQRT_2, 48_000.0);
        assert!((mag_db(&b, 100.0, 48_000.0) + 3.01).abs() < 0.05, "corner");
        // Butterworth: -10·log10(1 + (fc/f)^4) = -12.3 dB an octave below, -24.1 dB two below.
        assert!((mag_db(&b, 50.0, 48_000.0) + 12.30).abs() < 0.1);
        assert!((mag_db(&b, 25.0, 48_000.0) + 24.10).abs() < 0.1);
        assert!(mag_db(&b, 1000.0, 48_000.0).abs() < 0.01, "passband");
        b.set_band_pass(6700.0, 1.1, 48_000.0);
        assert!(mag_db(&b, 6700.0, 48_000.0).abs() < 0.01, "band-pass peak");
        assert!(mag_db(&b, 500.0, 48_000.0) < -20.0, "band-pass skirt");
    }

    #[test]
    fn glide_reaches_the_target_exactly() {
        let (mut v, k) = (0.0f32, one_pole(10.0, 48_000.0));
        for _ in 0..48_000 {
            glide(&mut v, 0.3, k);
        }
        assert_eq!(v, 0.3);
    }
}
