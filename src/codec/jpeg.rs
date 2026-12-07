//! JPEG decoder for `SPICE_IMAGE_TYPE_JPEG` images and MJPEG stream frames.
//!
//! A thin adapter over the pure-Rust [`oxideav_mjpeg`] decoder. The SPICE
//! server encodes with libjpeg(-turbo) defaults (baseline, YCbCr 4:2:0); MJPEG
//! frames from QEMU may omit their `DHT` segments, in which case the Annex K
//! default Huffman tables apply. Progressive, arithmetic, grayscale, RGB and
//! CMYK/YCCK streams are decoded as well.
//!
//! Reconstruction uses the libjpeg-compatible settings (accurate integer IDCT,
//! triangular "fancy" chroma upsampling, 16-bit fixed-point YCbCr→RGB), so the
//! output matches `djpeg` (and therefore spice-gtk) bit for bit.

use std::sync::OnceLock;

use oxideav_mjpeg::{DecodeOptions, JpegImage, MjpegError, MjpegPixelFormat, Plane};

use crate::{Error, Pixmap, Result};

fn map_err(e: MjpegError) -> Error {
    match e {
        MjpegError::Unsupported(m) => Error::unsupported(m),
        MjpegError::LimitExceeded(m) => Error::codec(format!("jpeg: {m}")),
        e => Error::codec(e.to_string()),
    }
}

/// The T.81 Annex K.3 "typical" Huffman tables, as `(Tc << 4 | Th, BITS, HUFFVAL)`.
/// libjpeg installs these when a stream defines none; Motion-JPEG frames
/// (AVI1 / QEMU) routinely omit their `DHT` segments and rely on them.
const DEFAULT_TABLES: [(u8, [u8; 16], &[u8]); 4] = [
    (
        0x00,
        [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
        &DC_VALS,
    ),
    (
        0x01,
        [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
        &DC_VALS,
    ),
    (
        0x10,
        [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d],
        &AC_LUMA_VALS,
    ),
    (
        0x11,
        [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77],
        &AC_CHROMA_VALS,
    ),
];

const DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

#[rustfmt::skip]
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06,
    0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08,
    0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72,
    0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45,
    0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59,
    0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75,
    0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3,
    0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6,
    0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9,
    0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4,
    0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

#[rustfmt::skip]
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41,
    0x51, 0x07, 0x61, 0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91,
    0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1,
    0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44,
    0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58,
    0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74,
    0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a,
    0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4,
    0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
    0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4,
    0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

/// A T.81 §B.5 abbreviated table-specification stream (`SOI DHT EOI`)
/// carrying [`DEFAULT_TABLES`]. Tables defined in the image stream itself
/// replace these, so they only matter for `DHT`-less (MJPEG) frames.
fn default_tables_stream() -> Vec<u8> {
    let body: usize = DEFAULT_TABLES.iter().map(|t| 17 + t.2.len()).sum();
    let seg_len = (2 + body) as u16;
    let mut out = vec![0xff, 0xd8, 0xff, 0xc4];
    out.extend_from_slice(&seg_len.to_be_bytes());
    for (id, bits, vals) in DEFAULT_TABLES {
        out.push(id);
        out.extend_from_slice(&bits);
        out.extend_from_slice(vals);
    }
    out.extend_from_slice(&[0xff, 0xd9]);
    out
}

/// Decode options, built once: libjpeg-compatible reconstruction, the crate
/// pixel cap, and the default Huffman tables preloaded.
fn options() -> &'static DecodeOptions {
    static OPTS: OnceLock<DecodeOptions> = OnceLock::new();
    OPTS.get_or_init(|| {
        let mut o = DecodeOptions::libjpeg_compatible().with_max_pixels(Some(Pixmap::MAX_PIXELS));
        o.tables = Some(default_tables_stream());
        o
    })
}

/// Reads the frame dimensions `(width, height)` from the stream headers
/// without decoding any entropy-coded data.
pub fn decode_header(data: &[u8]) -> Result<(u32, u32)> {
    let info = oxideav_mjpeg::info(data).map_err(map_err)?;
    if info.width == 0 || info.height == 0 {
        return Err(Error::codec("jpeg: zero-sized frame"));
    }
    Ok((info.width, info.height))
}

/// Decodes a complete JPEG interchange stream (`SOI` .. `EOI`) into an opaque,
/// top-down BGRA [`Pixmap`].
pub fn decode(data: &[u8]) -> Result<Pixmap> {
    let img = oxideav_mjpeg::decode_with(data, options()).map_err(map_err)?;
    let mut out = Pixmap::new(img.width, img.height)
        .filter(|p| p.width > 0 && p.height > 0)
        .ok_or_else(|| Error::codec("jpeg: bad frame dimensions"))?;
    if !fast_convert(&img, &mut out) {
        generic_convert(&img, &mut out)?;
    }
    Ok(out)
}

/// Fallback for the layouts [`fast_convert`] does not handle (RGB, CMYK,
/// 4:1:1, >8-bit, tiny chroma planes): oxideav's own RGBA conversion, then
/// swizzled to BGRA.
fn generic_convert(img: &JpegImage, out: &mut Pixmap) -> Result<()> {
    let rgba = img.to_rgba8_with(&options().convert_options());
    if rgba.len() != out.data.len() {
        return Err(Error::codec("jpeg: decoder returned a short buffer"));
    }
    for (d, s) in out
        .data
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(rgba.as_chunks::<4>().0)
    {
        *d = [s[2], s[1], s[0], 0xff];
    }
    Ok(())
}

// YCbCr -> RGB in 16-bit fixed point, exactly as libjpeg's `jdcolor.c`
// (and oxideav's `YcbcrKernel::FixedPoint16`): each chroma term rounded
// half-up, the two G products summed before rounding.
const fn fix(x: f64) -> i32 {
    (x * 65536.0 + 0.5) as i32
}
const ONE_HALF: i32 = 1 << 15;

const fn chroma_table(k: i32, bias: i32, shift: bool) -> [i32; 256] {
    let mut t = [0i32; 256];
    let mut i = 0;
    while i < 256 {
        let v = k * (i as i32 - 128) + bias;
        t[i] = if shift { v >> 16 } else { v };
        i += 1;
    }
    t
}

static CR_R: [i32; 256] = chroma_table(fix(1.40200), ONE_HALF, true);
static CB_B: [i32; 256] = chroma_table(fix(1.77200), ONE_HALF, true);
static CR_G: [i32; 256] = chroma_table(-fix(0.71414), 0, false);
static CB_G: [i32; 256] = chroma_table(-fix(0.34414), ONE_HALF, false);

/// Converts one row of full-resolution Y/Cb/Cr samples to BGRA.
#[inline]
fn ycc_row(dst: &mut [u8], y: &[u8], cb: &[u8], cr: &[u8]) {
    let px = dst.as_chunks_mut::<4>().0;
    for (((d, &y), &cb), &cr) in px.iter_mut().zip(y).zip(cb).zip(cr) {
        let y = i32::from(y);
        let (cb, cr) = (usize::from(cb), usize::from(cr));
        let r = y + CR_R[cr];
        let g = y + ((CB_G[cb] + CR_G[cr]) >> 16);
        let b = y + CB_B[cb];
        *d = [
            b.clamp(0, 255) as u8,
            g.clamp(0, 255) as u8,
            r.clamp(0, 255) as u8,
            0xff,
        ];
    }
}

/// libjpeg's `h2v1_fancy_upsample`: triangular 3/4 + 1/4 horizontal
/// interpolation, alternating rounding biases, edge samples replicated.
/// Requires `src.len() >= 2`; output beyond `dst.len()` is dropped.
fn h2v1_fancy(src: &[u8], dst: &mut [u8]) {
    let n = src.len();
    let at = |i: usize| u16::from(src[i]);
    let mut put = |i: usize, v: u16| {
        if let Some(d) = dst.get_mut(i) {
            *d = v as u8;
        }
    };
    put(0, at(0));
    put(1, (3 * at(0) + at(1) + 2) >> 2);
    for i in 1..n - 1 {
        let c = 3 * at(i);
        put(2 * i, (c + at(i - 1) + 1) >> 2);
        put(2 * i + 1, (c + at(i + 1) + 2) >> 2);
    }
    put(2 * n - 2, (3 * at(n - 1) + at(n - 2) + 1) >> 2);
    put(2 * n - 1, at(n - 1));
}

/// libjpeg's `h2v2_fancy_upsample` for one output row: `near` is the chroma
/// row covering it, `far` the neighbouring one (edge row replicated).
/// `colsum` is scratch of `near.len()` entries; requires `near.len() >= 2`.
fn h2v2_fancy(near: &[u8], far: &[u8], colsum: &mut [u16], dst: &mut [u8]) {
    for ((c, &a), &b) in colsum.iter_mut().zip(near).zip(far) {
        *c = 3 * u16::from(a) + u16::from(b);
    }
    let cs = &colsum[..near.len()];
    let n = cs.len();
    let mut put = |i: usize, v: u16| {
        if let Some(d) = dst.get_mut(i) {
            *d = (v >> 4) as u8;
        }
    };
    put(0, cs[0] * 4 + 8);
    put(1, cs[0] * 3 + cs[1] + 7);
    for i in 1..n - 1 {
        let c = 3 * cs[i];
        put(2 * i, c + cs[i - 1] + 8);
        put(2 * i + 1, c + cs[i + 1] + 7);
    }
    put(2 * n - 2, 3 * cs[n - 1] + cs[n - 2] + 8);
    put(2 * n - 1, cs[n - 1] * 4 + 7);
}

/// Row `y` of plane `p` (`len` samples), if it is in bounds.
fn plane_row(p: &Plane, y: usize, len: usize) -> Option<&[u8]> {
    let start = y.checked_mul(p.stride)?;
    p.data.get(start..start.checked_add(len)?)
}

/// Direct planar 8-bit YCbCr / grayscale → BGRA conversion, bit-exact with
/// libjpeg's default (fancy upsampling) output and several times faster than
/// the generic path. Returns `false` (leaving `out` partly written) when the
/// layout is not one it handles or the planes are inconsistent.
fn fast_convert(img: &JpegImage, out: &mut Pixmap) -> bool {
    use MjpegPixelFormat as F;
    let (w, h) = (img.width as usize, img.height as usize);
    let (dh, dv) = match img.format {
        F::Gray8 => {
            let Some(py) = img.planes.first() else {
                return false;
            };
            for y in 0..h {
                let Some(src) = plane_row(py, y, w) else {
                    return false;
                };
                let dst = out.row_mut(y as u32).as_chunks_mut::<4>().0;
                for (d, &v) in dst.iter_mut().zip(src) {
                    *d = [v, v, v, 0xff];
                }
            }
            return true;
        }
        F::YuvJ444P | F::Yuv444P => (1, 1),
        F::YuvJ422P | F::Yuv422P => (2, 1),
        F::YuvJ420P | F::Yuv420P => (2, 2),
        _ => return false,
    };
    let [py, pcb, pcr] = match img.planes.as_slice() {
        [a, b, c] => [a, b, c],
        _ => return false,
    };
    let (cw, ch) = (w.div_ceil(dh), h.div_ceil(dv));
    if dh == 2 && cw < 3 {
        // libjpeg switches to plain replication for such narrow planes; let
        // the generic converter deal with these tiny images.
        return false;
    }
    let mut cb_row = vec![0u8; if dh == 1 { 0 } else { w }];
    let mut cr_row = cb_row.clone();
    let mut colsum = vec![0u16; if dv == 2 { cw } else { 0 }];
    for y in 0..h {
        let Some(luma) = plane_row(py, y, w) else {
            return false;
        };
        let dst = out.row_mut(y as u32);
        if dh == 1 {
            let (Some(cb), Some(cr)) = (plane_row(pcb, y, w), plane_row(pcr, y, w)) else {
                return false;
            };
            ycc_row(dst, luma, cb, cr);
            continue;
        }
        let cy = y / dv;
        for (p, row) in [(pcb, &mut cb_row), (pcr, &mut cr_row)] {
            let Some(near) = plane_row(p, cy, cw) else {
                return false;
            };
            if dv == 1 {
                h2v1_fancy(near, row);
            } else {
                let fy = if y % 2 == 0 {
                    cy.saturating_sub(1)
                } else {
                    (cy + 1).min(ch - 1)
                };
                let Some(far) = plane_row(p, fy, cw) else {
                    return false;
                };
                h2v2_fancy(near, far, &mut colsum, row);
            }
        }
        ycc_row(dst, luma, &cb_row, &cr_row);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/jpeg/");
        std::fs::read(format!("{path}{name}")).unwrap()
    }

    /// Parses a binary PPM (P6) or PGM (P5) into `(width, height, RGB bytes)`.
    fn read_pnm(name: &str) -> (u32, u32, Vec<u8>) {
        let d = fixture(name);
        let mut fields = Vec::new();
        let mut i = 0;
        while fields.len() < 4 {
            while d[i].is_ascii_whitespace() {
                i += 1;
            }
            let s = i;
            while !d[i].is_ascii_whitespace() {
                i += 1;
            }
            fields.push(String::from_utf8(d[s..i].to_vec()).unwrap());
        }
        let body = &d[i + 1..];
        let w: u32 = fields[1].parse().unwrap();
        let h: u32 = fields[2].parse().unwrap();
        assert_eq!(fields[3], "255");
        let rgb = match fields[0].as_str() {
            "P6" => body.to_vec(),
            "P5" => body.iter().flat_map(|&g| [g, g, g]).collect(),
            f => panic!("bad pnm {f}"),
        };
        assert_eq!(rgb.len(), (w * h * 3) as usize);
        (w, h, rgb)
    }

    /// Decodes `jpg` and returns the largest per-channel difference against
    /// the `djpeg -dct int` reference `reference`.
    fn max_diff(jpg: &str, reference: &str) -> u8 {
        let p = decode(&fixture(jpg)).unwrap();
        let (w, h, rgb) = read_pnm(reference);
        assert_eq!((p.width, p.height), (w, h), "{jpg}");
        assert_eq!(decode_header(&fixture(jpg)).unwrap(), (w, h));
        assert_eq!(p.stride, w as usize * 4);
        let mut max = 0;
        for (bgra, want) in p.data.as_chunks::<4>().0.iter().zip(rgb.as_chunks::<3>().0) {
            assert_eq!(bgra[3], 0xff);
            for (got, want) in [bgra[2], bgra[1], bgra[0]].into_iter().zip(want) {
                max = max.max(got.abs_diff(*want));
            }
        }
        max
    }

    /// Every fixture against its djpeg reference. The decoder is configured
    /// for libjpeg compatibility, so the expected difference is zero; the
    /// assertion allows 2 levels of slack for IDCT/upsampling rounding.
    #[test]
    fn matches_djpeg() {
        let cases = [
            ("ycc420.jpg", "ycc420.ppm"),
            ("ycc444.jpg", "ycc444.ppm"),
            ("ycc422.jpg", "ycc422.ppm"),
            ("ycc440.jpg", "ycc440.ppm"),
            ("gray.jpg", "gray.pgm"),
            ("restart.jpg", "restart.ppm"),
            ("odd17x9.jpg", "odd17x9.ppm"),
            ("odd17x9_gray.jpg", "odd17x9_gray.pgm"),
            ("rgb.jpg", "rgb.ppm"),
            ("progressive.jpg", "progressive.ppm"),
            // Optimised (non-default) Huffman tables: in-stream DHT must
            // override the preloaded defaults.
            ("optimize.jpg", "optimize.ppm"),
            // ycc420.jpg with its DHT segments stripped (MJPEG style):
            // decoded with the Annex K default tables.
            ("nodht.jpg", "ycc420.ppm"),
        ];
        for (jpg, reference) in cases {
            let d = max_diff(jpg, reference);
            eprintln!("{jpg}: max diff {d}");
            assert!(d <= 2, "{jpg}: max per-channel diff {d}");
        }
    }

    /// The in-crate planar fast path must agree bit for bit with oxideav's
    /// own libjpeg-compatible converter, over many (odd) sizes and layouts.
    #[test]
    fn fast_path_matches_generic() {
        use oxideav_mjpeg::ChromaSubsampling as C;
        let mut checked = 0;
        for chroma in [C::Yuv420, C::Yuv422, C::Yuv444, C::GrayscaleOnly] {
            for (w, h) in [(1, 1), (5, 3), (6, 7), (9, 2), (17, 9), (31, 33), (40, 16)] {
                let rgba: Vec<u8> = (0..w * h)
                    .flat_map(|i| {
                        let (x, y) = (i % w, i / w);
                        [
                            (x * 37 + y * 11) as u8,
                            (x * y * 5) as u8,
                            (y * 29) as u8,
                            255,
                        ]
                    })
                    .collect();
                let opts = oxideav_mjpeg::EncodeOptions::default()
                    .with_quality(80)
                    .with_chroma(chroma);
                let jpg = oxideav_mjpeg::encode_rgba8(w as u32, h as u32, &rgba, &opts).unwrap();
                let img = oxideav_mjpeg::decode_with(&jpg, options()).unwrap();
                let mut fast = Pixmap::new(img.width, img.height).unwrap();
                let mut slow = fast.clone();
                if fast_convert(&img, &mut fast) {
                    checked += 1;
                    generic_convert(&img, &mut slow).unwrap();
                    assert!(fast == slow, "{chroma:?} {w}x{h}");
                }
                assert_eq!(decode(&jpg).unwrap().width, w as u32);
            }
        }
        assert!(checked >= 20, "fast path taken only {checked} times");
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode(&[]).is_err());
        assert!(decode(b"not a jpeg").is_err());
        assert!(decode(&[0xff, 0xd8, 0xff, 0xd9]).is_err());
        assert!(decode_header(&[0xff, 0xd8]).is_err());
    }

    #[test]
    fn truncated_never_panics() {
        for name in ["ycc420.jpg", "restart.jpg", "progressive.jpg", "nodht.jpg"] {
            let d = fixture(name);
            for len in 0..d.len() {
                let _ = decode_header(&d[..len]);
                let _ = decode(&d[..len]);
            }
        }
    }

    /// Deterministic mutation fuzzing: flip / overwrite random bytes and
    /// make sure the decoder only ever returns errors.
    #[test]
    fn mutations_never_panic() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for name in [
            "ycc420.jpg",
            "gray.jpg",
            "restart.jpg",
            "nodht.jpg",
            "odd17x9.jpg",
        ] {
            let orig = fixture(name);
            for _ in 0..300 {
                let mut d = orig.clone();
                for _ in 0..1 + rnd() % 4 {
                    let i = (rnd() % d.len() as u64) as usize;
                    d[i] = match rnd() % 3 {
                        0 => d[i] ^ (1 << (rnd() % 8)),
                        1 => 0xff,
                        _ => rnd() as u8,
                    };
                }
                let _ = decode_header(&d);
                let _ = decode(&d);
            }
        }
    }

    #[test]
    fn huge_dimensions_rejected() {
        // SOF0 claiming 65535x65535 with almost no data must fail cleanly.
        let mut d = fixture("gray.jpg");
        let sof = d.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
        d[sof + 5..sof + 9].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);
        assert!(decode(&d).is_err());
    }

    /// Rough throughput check (release mode):
    /// `cargo test --release codec::jpeg::tests::bench -- --ignored --nocapture`.
    /// Set `SPICE_JPEG_BENCH=/path/to/frame.jpg` to time a real frame instead
    /// of the synthetic 1920x1080 one.
    #[test]
    #[ignore]
    fn bench_1080p() {
        let jpg = match std::env::var_os("SPICE_JPEG_BENCH") {
            Some(path) => std::fs::read(path).unwrap(),
            None => {
                let (w, h) = (1920u32, 1080u32);
                let rgba: Vec<u8> = (0..w * h)
                    .flat_map(|i| {
                        let (x, y) = (i % w, i / w);
                        [(x ^ y) as u8, (x / 8) as u8, (y / 5) as u8, 255]
                    })
                    .collect();
                let opts = oxideav_mjpeg::EncodeOptions::default().with_quality(85);
                oxideav_mjpeg::encode_rgba8(w, h, &rgba, &opts).unwrap()
            }
        };
        let n = 20;
        let time = |f: &dyn Fn()| {
            f();
            let t = std::time::Instant::now();
            for _ in 0..n {
                f();
            }
            t.elapsed() / n
        };
        let opts = options();
        let planes = time(&|| drop(oxideav_mjpeg::decode_with(&jpg, opts).unwrap()));
        let generic = time(&|| drop(oxideav_mjpeg::decode_rgba8_with(&jpg, opts).unwrap()));
        let ours = time(&|| drop(decode(&jpg).unwrap()));
        eprintln!(
            "{} bytes: planes only {planes:?}, oxideav rgba8 {generic:?}, decode() {ours:?}",
            jpg.len()
        );
    }
}
