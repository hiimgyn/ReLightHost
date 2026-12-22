//! Device sample formats and the conversions at the device edge. Everything
//! inside the engine is `f32`; a WASAPI exclusive stream or an ASIO driver
//! may want integers. Little-endian only (every format either API names here
//! is LSB-first). Pure, allocation-free.

use crate::audio::mixer::StereoFrame;

/// How one sample sits in a device buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    /// 32-bit IEEE float.
    F32,
    /// 32-bit integer, all bits valid (`ASIOSTInt32LSB`).
    I32,
    /// 24 valid bits left-justified in a 32-bit container (WASAPI "24-in-32").
    I24In32,
    /// 24-bit integer packed in 3 bytes (`ASIOSTInt24LSB`, WASAPI 24-bit PCM).
    I24,
    /// 16-bit integer.
    I16,
}

const I24_MAX: f32 = 8_388_607.0;

/// `[-1, 1]` to a full-range `i32`, clipped. Scaled in `f64`: `i32::MAX` is
/// not exact in `f32` and would turn `-1.0` into `i32::MIN` instead of the
/// symmetric `i32::MIN + 1`.
pub fn f32_to_i32(v: f32) -> i32 {
    (v.clamp(-1.0, 1.0) as f64 * i32::MAX as f64) as i32
}

pub fn i32_to_f32(v: i32) -> f32 {
    v as f32 / i32::MAX as f32
}

/// `[-1, 1]` to a 24-bit integer (in an `i32`), rounded and clipped to
/// ±8 388 607.
pub fn f32_to_i24(v: f32) -> i32 {
    (v.clamp(-1.0, 1.0) * I24_MAX).round() as i32
}

pub fn i24_to_f32(v: i32) -> f32 {
    v as f32 / 8_388_608.0
}

/// `[-1, 1]` to `i16`, rounded and clipped to ±32 767.
pub fn f32_to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16
}

pub fn i16_to_f32(v: i16) -> f32 {
    v as f32 / 32_768.0
}

impl SampleFormat {
    /// Bytes one sample takes in the device buffer.
    pub const fn bytes(self) -> usize {
        match self {
            Self::F32 | Self::I32 | Self::I24In32 => 4,
            Self::I24 => 3,
            Self::I16 => 2,
        }
    }

    /// Writes `v` into `out`, which must be exactly [`Self::bytes`] long.
    #[inline]
    pub fn encode(self, v: f32, out: &mut [u8]) {
        match self {
            Self::F32 => out.copy_from_slice(&v.to_le_bytes()),
            Self::I32 => out.copy_from_slice(&f32_to_i32(v).to_le_bytes()),
            Self::I24In32 => out.copy_from_slice(&(f32_to_i24(v) << 8).to_le_bytes()),
            Self::I24 => out.copy_from_slice(&f32_to_i24(v).to_le_bytes()[..3]),
            Self::I16 => out.copy_from_slice(&f32_to_i16(v).to_le_bytes()),
        }
    }

    /// Reads the sample in `b`, which must be exactly [`Self::bytes`] long.
    #[inline]
    pub fn decode(self, b: &[u8]) -> f32 {
        match self {
            Self::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            Self::I32 => i32_to_f32(i32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            Self::I24In32 => i24_to_f32(i32::from_le_bytes([b[0], b[1], b[2], b[3]]) >> 8),
            // Into the top three bytes, then an arithmetic shift: sign-extends.
            Self::I24 => i24_to_f32(i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8),
            Self::I16 => i16_to_f32(i16::from_le_bytes([b[0], b[1]])),
        }
    }
}

/// Writes one processed block to an interleaved device buffer of `channels`
/// channels: L/R on the first two, silence on any others; a mono device gets
/// the L/R average. Whatever of `out` lies past the block, or all of it with
/// the gate closed, is silence (all-zero bytes are silence in every format).
pub fn write_device_frames(out: &mut [u8], format: SampleFormat, channels: usize, left: &[f32], right: &[f32], gate_open: bool) {
    let live = if gate_open { left.len().min(right.len()) } else { 0 };
    let b = format.bytes();
    for (i, frame) in out.chunks_exact_mut(b * channels.max(1)).enumerate() {
        if i >= live {
            frame.fill(0);
        } else if channels <= 1 {
            format.encode((left[i] + right[i]) * 0.5, frame);
        } else {
            format.encode(left[i], &mut frame[..b]);
            format.encode(right[i], &mut frame[b..2 * b]);
            frame[2 * b..].fill(0);
        }
    }
}

/// Reads an interleaved device buffer of `channels` channels as stereo
/// frames: the first two channels, or a mono device's one channel on both
/// sides.
pub fn read_device_frames(data: &[u8], format: SampleFormat, channels: usize) -> impl Iterator<Item = StereoFrame> + '_ {
    let b = format.bytes();
    data.chunks_exact(b * channels.max(1)).map(move |frame| {
        let l = format.decode(&frame[..b]);
        [l, if channels <= 1 { l } else { format.decode(&frame[b..2 * b]) }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use SampleFormat::*;

    const ALL: [SampleFormat; 5] = [F32, I32, I24In32, I24, I16];

    #[test]
    fn integer_conversions_clip_and_stay_symmetric() {
        assert_eq!((f32_to_i16(1.0), f32_to_i16(-1.0), f32_to_i16(0.0)), (i16::MAX, -i16::MAX, 0));
        assert_eq!((f32_to_i16(7.5), f32_to_i16(-7.5)), (i16::MAX, -i16::MAX), "over-range clips, never wraps");
        assert_eq!((f32_to_i24(1.0), f32_to_i24(-1.0)), (8_388_607, -8_388_607));
        assert_eq!((f32_to_i24(2.0), f32_to_i24(-2.0)), (8_388_607, -8_388_607));
        assert_eq!((f32_to_i32(1.0), f32_to_i32(-1.0), f32_to_i32(0.0)), (i32::MAX, i32::MIN + 1, 0));
        assert_eq!(f32_to_i32(f32::INFINITY), i32::MAX);
        assert_eq!(f32_to_i16(f32::NAN), 0, "NaN must not become full scale");
        assert_eq!(i16_to_f32(i16::MIN), -1.0);
        assert_eq!(i24_to_f32(-8_388_608), -1.0);
        assert!((i32_to_f32(i32::MAX) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn every_format_round_trips_within_its_resolution() {
        for format in ALL {
            let mut buf = [0xAAu8; 4];
            let bytes = &mut buf[..format.bytes()];
            // Two steps: one for rounding, one for the 2^n - 1 encode scale.
            let step = if format == I16 { 2.0 / 32_768.0 } else { 2.0 / 8_388_608.0 };
            for v in [0.0f32, 0.25, -0.25, 0.999, -0.999, 1.0, -1.0] {
                format.encode(v, bytes);
                assert!((format.decode(bytes) - v).abs() <= step, "{format:?} {v} -> {}", format.decode(bytes));
            }
            format.encode(3.0, bytes);
            if format != F32 {
                assert!((format.decode(bytes) - 1.0).abs() <= step, "{format:?} clips");
            }
        }
    }

    #[test]
    fn byte_layouts_are_what_the_device_expects() {
        let mut b3 = [0u8; 3];
        I24.encode(-1.0, &mut b3);
        assert_eq!(b3, [0x01, 0x00, 0x80], "packed 24-bit, little-endian, two's complement");
        assert_eq!(I24.decode(&[0xFF, 0xFF, 0xFF]), -1.0 / 8_388_608.0, "sign-extended");
        let mut b4 = [0u8; 4];
        I24In32.encode(1.0, &mut b4);
        assert_eq!(b4, [0x00, 0xFF, 0xFF, 0x7F], "24 valid bits left-justified, low byte zero");
        let mut b2 = [0u8; 2];
        I16.encode(0.5, &mut b2);
        assert_eq!(i16::from_le_bytes(b2), 16_384);
    }

    fn decode_all(buf: &[u8], format: SampleFormat) -> Vec<f32> {
        buf.chunks_exact(format.bytes()).map(|b| format.decode(b)).collect()
    }

    #[test]
    fn a_mono_device_gets_the_average_and_a_stereo_one_the_pair() {
        let (l, r) = ([0.5f32, 1.0], [-0.5f32, 0.0]);
        let mut mono = [0xAAu8; 3 * 4];
        write_device_frames(&mut mono, F32, 1, &l, &r, true);
        assert_eq!(decode_all(&mono, F32), [0.0, 0.5, 0.0], "L/R average, then silence past the block");
        let mut stereo = [0xAAu8; 6 * 4];
        write_device_frames(&mut stereo, F32, 2, &l, &r, true);
        assert_eq!(decode_all(&stereo, F32), [0.5, -0.5, 1.0, 0.0, 0.0, 0.0]);
        write_device_frames(&mut stereo, F32, 2, &l, &r, false);
        assert_eq!(stereo, [0u8; 24], "gate closed");
        write_device_frames(&mut mono, F32, 1, &l, &r, false);
        assert_eq!(mono, [0u8; 12]);
    }

    #[test]
    fn extra_device_channels_are_silent_on_write_and_ignored_on_read() {
        let (l, r) = ([0.5f32], [-0.5f32]);
        let mut surround = [0xAAu8; 2 * 6 * 2];
        write_device_frames(&mut surround, I16, 6, &l, &r, true);
        let got = decode_all(&surround, I16);
        assert_eq!(&got[..2], [0.5, -0.5]);
        assert!(got[2..].iter().all(|&s| s == 0.0), "channels 3-6 and the frame past the block");
        assert_eq!(read_device_frames(&surround, I16, 6).collect::<Vec<_>>(), [[0.5, -0.5], [0.0, 0.0]]);
        let mut mono = [0u8; 2];
        I16.encode(0.25, &mut mono);
        assert_eq!(read_device_frames(&mono, I16, 1).collect::<Vec<_>>(), [[0.25, 0.25]], "mono reads as both sides");
    }
}
