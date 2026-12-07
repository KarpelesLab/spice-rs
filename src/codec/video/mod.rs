//! Video stream decoders (`VP8`, behind the `vp8` cargo feature).
//!
//! A [`VideoDecoder`] holds the state of one stream (reference frames,
//! probabilities): create one per stream with [`new_decoder`] and feed it
//! every frame of the stream in order, one `STREAM_DATA` payload per call.
//! It returns the frame to show as a top-down BGRA [`Pixmap`].
//!
//! # Colour conversion
//!
//! VP8 signals no colour matrix, so the GStreamer default that
//! spice-server's encoder (and spice-gtk's decoder) use applies: limited
//! range, BT.601 up to 576 lines, BT.709 above. Chroma is upsampled by
//! replication (nearest).
//!
//! # Limits
//!
//! Frames larger than [`MAX_PIXELS`] are refused before the decoder
//! allocates them.

use crate::wire::consts::VideoCodecType;
use crate::{Error, Pixmap, Result};

#[cfg(feature = "vp8")]
mod vp8;

/// Largest frame (in pixels) a video decoder accepts: 4096 × 4096.
pub const MAX_PIXELS: u64 = 1 << 24;

/// A stateful decoder for the frames of one video stream.
pub trait VideoDecoder: Send {
    /// Decodes the next frame of the stream. Returns the picture to show,
    /// or `None` when the frame produces none (a hidden reference frame).
    ///
    /// # Errors
    ///
    /// [`Error::Codec`](crate::Error::Codec) for a corrupt or undecodable
    /// frame (including an inter frame without a key frame before it, or a
    /// frame larger than [`MAX_PIXELS`]). The decoder stays usable: the
    /// stream decodes again at the next key frame.
    fn decode(&mut self, frame: &[u8]) -> Result<Option<Pixmap>>;
}

/// The codecs this build decodes itself.
pub const fn is_supported(codec: VideoCodecType) -> bool {
    cfg!(feature = "vp8") && codec.0 == VideoCodecType::VP8.0
}

/// A new decoder for a stream of `codec`, or `None` if this build does not
/// decode it ([`is_supported`]).
pub fn new_decoder(codec: VideoCodecType) -> Option<Box<dyn VideoDecoder>> {
    match codec {
        #[cfg(feature = "vp8")]
        VideoCodecType::VP8 => Some(Box::new(vp8::Vp8::new())),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// YUV 4:2:0 -> BGRA
// ---------------------------------------------------------------------------

/// YUV → RGB matrix.
#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Matrix {
    Bt601,
    Bt709,
}

#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
impl Matrix {
    /// `(Kr, Kb)`.
    const fn kr_kb(self) -> (f64, f64) {
        match self {
            Matrix::Bt601 => (0.299, 0.114),
            Matrix::Bt709 => (0.2126, 0.0722),
        }
    }

    /// The GStreamer default for a frame `height` lines tall: BT.601 up to
    /// 576 lines, BT.709 above (`gst_video_info_set_format` colorimetry).
    const fn default_for(height: u32) -> Self {
        if height > 576 {
            Matrix::Bt709
        } else {
            Matrix::Bt601
        }
    }
}

/// Fixed-point fraction bits of [`Coeffs`].
#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
const FRAC: u32 = 16;
#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
const HALF: i32 = 1 << (FRAC - 1);

/// Fixed-point conversion factors: `Y' = (Y - y_off) * y_mul`,
/// `R = Y' + rv*Cr`, `G = Y' - gu*Cb - gv*Cr`, `B = Y' + bu*Cb`.
#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Coeffs {
    y_off: i32,
    y_mul: i32,
    rv: i32,
    gu: i32,
    gv: i32,
    bu: i32,
}

#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
const fn fixed(v: f64) -> i32 {
    let s = v * (1u32 << FRAC) as f64;
    (if s < 0.0 { s - 0.5 } else { s + 0.5 }) as i32
}

#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
impl Coeffs {
    const fn new(matrix: Matrix, full_range: bool) -> Self {
        let (y_off, ys, cs) = if full_range {
            (0, 1.0, 1.0)
        } else {
            (16, 255.0 / 219.0, 255.0 / 224.0)
        };
        let (kr, kb) = matrix.kr_kb();
        let kg = 1.0 - kr - kb;
        Coeffs {
            y_off,
            y_mul: fixed(ys),
            rv: fixed(2.0 * (1.0 - kr) * cs),
            gu: fixed(2.0 * kb * (1.0 - kb) / kg * cs),
            gv: fixed(2.0 * kr * (1.0 - kr) / kg * cs),
            bu: fixed(2.0 * (1.0 - kb) * cs),
        }
    }

    /// The chroma terms `(r, g, b)` of a `(Cb, Cr)` pair.
    #[inline(always)]
    fn chroma(&self, u: u8, v: u8) -> (i32, i32, i32) {
        let (d, e) = (i32::from(u) - 128, i32::from(v) - 128);
        (
            self.rv * e + HALF,
            HALF - self.gu * d - self.gv * e,
            self.bu * d + HALF,
        )
    }

    #[inline(always)]
    fn put(&self, px: &mut [u8], y: u8, (r, g, b): (i32, i32, i32)) {
        let y = (i32::from(y) - self.y_off) * self.y_mul;
        px[0] = clamp8((y + b) >> FRAC);
        px[1] = clamp8((y + g) >> FRAC);
        px[2] = clamp8((y + r) >> FRAC);
        px[3] = 0xff;
    }
}

#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
#[inline(always)]
fn clamp8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// A planar 8-bit YUV 4:2:0 picture borrowed from a decoder (chroma planes
/// are `ceil(width / 2) x ceil(height / 2)`).
#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
struct Yuv420<'a> {
    width: u32,
    height: u32,
    /// Y, Cb, Cr planes.
    planes: [&'a [u8]; 3],
    /// Row stride of the luma and of the chroma planes, in bytes.
    strides: [usize; 2],
}

/// Converts `img` to an opaque top-down BGRA pixmap.
#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
fn to_bgra(img: &Yuv420<'_>, matrix: Matrix, full_range: bool) -> Result<Pixmap> {
    let (w, h) = (img.width as usize, img.height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let fits = |p: &[u8], stride: usize, pw: usize, ph: usize| {
        ph == 0
            || (stride >= pw
                && (ph - 1)
                    .checked_mul(stride)
                    .and_then(|n| n.checked_add(pw))
                    .is_some_and(|n| n <= p.len()))
    };
    if !fits(img.planes[0], img.strides[0], w, h)
        || !fits(img.planes[1], img.strides[1], cw, ch)
        || !fits(img.planes[2], img.strides[1], cw, ch)
    {
        return Err(Error::codec("video: decoded planes too short"));
    }
    let mut out = Pixmap::new(img.width, img.height)
        .ok_or_else(|| Error::codec("video: frame too large"))?;
    if w == 0 || h == 0 {
        return Ok(out);
    }
    let k = Coeffs::new(matrix, full_range);
    let stride = out.stride;
    for (row, o) in out.data.chunks_exact_mut(stride).enumerate() {
        let ys = row * img.strides[0];
        let cs = (row / 2) * img.strides[1];
        convert_row(
            &mut o[..w * 4],
            &img.planes[0][ys..ys + w],
            &img.planes[1][cs..cs + cw],
            &img.planes[2][cs..cs + cw],
            &k,
        );
    }
    Ok(out)
}

/// One row: one chroma pair per two pixels.
#[cfg_attr(not(feature = "vp8"), allow(dead_code))]
#[inline]
fn convert_row(o: &mut [u8], y: &[u8], u: &[u8], v: &[u8], k: &Coeffs) {
    let pairs = o
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(y.as_chunks::<2>().0)
        .zip(u.iter().zip(v));
    for ((px, yy), (&u, &v)) in pairs {
        let c = k.chroma(u, v);
        k.put(&mut px[..4], yy[0], c);
        k.put(&mut px[4..], yy[1], c);
    }
    if y.len() % 2 == 1
        && let (Some(&yl), Some(&ul), Some(&vl)) = (y.last(), u.last(), v.last())
    {
        let n = o.len();
        k.put(&mut o[n - 4..], yl, k.chroma(ul, vl));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(y: u8, u: u8, v: u8, m: Matrix, full: bool) -> [u8; 4] {
        let p = to_bgra(
            &Yuv420 {
                width: 1,
                height: 1,
                planes: [&[y], &[u], &[v]],
                strides: [1, 1],
            },
            m,
            full,
        )
        .unwrap();
        p.data[..4].try_into().unwrap()
    }

    #[test]
    fn range_extremes() {
        for m in [Matrix::Bt601, Matrix::Bt709] {
            assert_eq!(one(16, 128, 128, m, false), [0, 0, 0, 0xff]);
            assert_eq!(one(235, 128, 128, m, false), [255, 255, 255, 0xff]);
            assert_eq!(one(126, 128, 128, m, false), [128, 128, 128, 0xff]);
            assert_eq!(one(0, 128, 128, m, true), [0, 0, 0, 0xff]);
            assert_eq!(one(255, 128, 128, m, true), [255, 255, 255, 0xff]);
        }
    }

    #[test]
    fn primaries() {
        let near = |px: [u8; 4], want: [u8; 3]| {
            (0..3).all(|i| px[i].abs_diff(want[i]) <= 2) && px[3] == 0xff
        };
        // GStreamer's videoconvert encodes pure red as (81, 90, 240) in
        // BT.601 and (63, 102, 240) in BT.709 (limited range).
        assert!(near(one(81, 90, 240, Matrix::Bt601, false), [0, 0, 255]));
        assert!(near(one(63, 102, 240, Matrix::Bt709, false), [0, 0, 255]));
        // BT.601 limited blue and green.
        assert!(near(one(41, 240, 110, Matrix::Bt601, false), [255, 0, 0]));
        assert!(near(one(145, 54, 34, Matrix::Bt601, false), [0, 255, 0]));
        // BT.709 limited green; full-range BT.601 (JFIF) red.
        assert!(near(one(173, 42, 26, Matrix::Bt709, false), [0, 255, 0]));
        assert!(near(one(76, 85, 255, Matrix::Bt601, true), [0, 0, 255]));
    }

    #[test]
    fn default_matrix_follows_gstreamer() {
        assert_eq!(Matrix::default_for(576), Matrix::Bt601);
        assert_eq!(Matrix::default_for(577), Matrix::Bt709);
    }

    /// Straightforward per-pixel reference of the conversion.
    fn reference(img: &Yuv420<'_>, m: Matrix) -> Vec<u8> {
        let mut out = Vec::new();
        for y in 0..img.height as usize {
            for x in 0..img.width as usize {
                let yy = img.planes[0][y * img.strides[0] + x];
                let u = img.planes[1][(y / 2) * img.strides[1] + x / 2];
                let v = img.planes[2][(y / 2) * img.strides[1] + x / 2];
                out.extend_from_slice(&one(yy, u, v, m, false));
            }
        }
        out
    }

    #[test]
    fn odd_sizes_and_strides() {
        let mut seed = 7u32;
        let mut rnd = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) as u8
        };
        for (w, h) in [(1usize, 1usize), (7, 5), (8, 3), (2, 1), (97, 61)] {
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let (ys, cs) = (w + 3, cw + 1);
            let yp: Vec<u8> = (0..ys * h).map(|_| rnd()).collect();
            let up: Vec<u8> = (0..cs * ch).map(|_| rnd()).collect();
            let vp: Vec<u8> = (0..cs * ch).map(|_| rnd()).collect();
            let img = Yuv420 {
                width: w as u32,
                height: h as u32,
                planes: [&yp, &up, &vp],
                strides: [ys, cs],
            };
            for m in [Matrix::Bt601, Matrix::Bt709] {
                let p = to_bgra(&img, m, false).unwrap();
                assert_eq!((p.width, p.height), (w as u32, h as u32));
                assert_eq!(p.data, reference(&img, m), "{w}x{h}");
            }
        }
    }

    #[test]
    fn short_planes_are_errors() {
        let img = Yuv420 {
            width: 4,
            height: 4,
            planes: [&[0u8; 15], &[0; 4], &[0; 4]],
            strides: [4, 2],
        };
        assert!(to_bgra(&img, Matrix::Bt601, false).is_err());
        let img = Yuv420 {
            planes: [&[0u8; 16], &[0; 3], &[0; 4]],
            ..img
        };
        assert!(to_bgra(&img, Matrix::Bt601, false).is_err());
        let img = Yuv420 {
            planes: [&[0u8; 16], &[0; 4], &[0; 4]],
            strides: [3, 2],
            ..img
        };
        assert!(to_bgra(&img, Matrix::Bt601, false).is_err());
        let img = Yuv420 {
            width: 0,
            height: 0,
            planes: [&[], &[], &[]],
            strides: [0, 0],
        };
        assert_eq!(to_bgra(&img, Matrix::Bt601, false).unwrap().data, []);
    }

    #[test]
    fn supported_codecs() {
        for c in [
            VideoCodecType::MJPEG,
            VideoCodecType::H264,
            VideoCodecType::VP9,
            VideoCodecType::H265,
        ] {
            assert!(!is_supported(c));
            assert!(new_decoder(c).is_none());
        }
        assert_eq!(
            new_decoder(VideoCodecType::VP8).is_some(),
            cfg!(feature = "vp8")
        );
    }
}
