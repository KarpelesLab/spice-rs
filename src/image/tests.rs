//! Image dispatch tests: hand-built message bodies for every image type
//! (using the codec fixtures in `testdata/` as payloads), cache behaviour and
//! hostile input.

use super::*;
use crate::wire::Writer;
use crate::wire::consts::BitmapFmt;
use crate::wire::consts::ImageType;

/// Offset of the image inside the test message bodies (something must
/// precede it, as in a real draw message).
const OFF: u32 = 7;

fn fixture(path: &str) -> Vec<u8> {
    std::fs::read(format!("{}/testdata/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// The palette `testdata/lz/lzgen.c` encoded with.
fn lz_fixture_palette() -> Vec<u32> {
    let mut p: Vec<u32> = (0..256u32)
        .map(|i| (i.wrapping_mul(0x0010_2030).wrapping_add(0x0005_0709)) & 0x00ff_ffff)
        .collect();
    p[0] = 0;
    p[1] = 0x00ff_ffff;
    p
}

/// A message body with junk before the image, which starts at [`OFF`].
fn start(id: u64, ty: ImageType, flags: ImageFlags, w: u32, h: u32) -> Writer {
    let mut wr = Writer::new();
    wr.bytes(&[0xee; OFF as usize]);
    wr.u64(id).u8(ty.0).u8(flags.0).u32(w).u32(h);
    wr
}

/// How a palettized test image carries its palette.
enum Pal {
    None,
    Inline(Palette),
    Cached(u64),
}

/// Writes the `pal` union; returns the position of a pointer to patch.
fn write_pal(wr: &mut Writer, pal: &Pal) -> Option<usize> {
    match pal {
        Pal::None => {
            wr.u32(0);
            None
        }
        Pal::Cached(id) => {
            wr.u64(*id);
            None
        }
        Pal::Inline(_) => {
            let at = wr.len();
            wr.u32(0);
            Some(at)
        }
    }
}

/// Appends the inline palette at the end of the message and points to it.
fn finish_pal(mut wr: Writer, at: Option<usize>, pal: &Pal) -> Vec<u8> {
    if let (Some(at), Pal::Inline(p)) = (at, pal) {
        let pos = wr.len() as u32;
        wr.u64(p.unique).u16(p.entries.len() as u16);
        for e in &p.entries {
            wr.u32(*e);
        }
        wr.patch_u32(at, pos);
    }
    wr.into_vec()
}

#[allow(clippy::too_many_arguments)]
fn bitmap_msg(
    id: u64,
    flags: ImageFlags,
    fmt: BitmapFmt,
    bflags: BitmapFlags,
    w: u32,
    h: u32,
    stride: u32,
    pal: &Pal,
    data: &[u8],
) -> Vec<u8> {
    let mut wr = start(id, ImageType::BITMAP, flags, w, h);
    wr.u8(fmt.0).u8(bflags.0).u32(w).u32(h).u32(stride);
    let at = write_pal(&mut wr, pal);
    wr.bytes(data);
    finish_pal(wr, at, pal)
}

fn lz_plt_msg(id: u64, flags: ImageFlags, bflags: BitmapFlags, pal: &Pal, data: &[u8]) -> Vec<u8> {
    let h = lz::header(data).unwrap();
    let mut wr = start(id, ImageType::LZ_PLT, flags, h.width, h.height);
    wr.u8(bflags.0).u32(data.len() as u32);
    let at = write_pal(&mut wr, pal);
    wr.bytes(data);
    finish_pal(wr, at, pal)
}

/// An image whose payload is `BinaryData` (`data_size` + bytes).
fn binary_msg(id: u64, ty: ImageType, flags: ImageFlags, w: u32, h: u32, data: &[u8]) -> Vec<u8> {
    let mut wr = start(id, ty, flags, w, h);
    wr.u32(data.len() as u32).bytes(data);
    wr.into_vec()
}

fn cache_msg(id: u64, lossless: bool) -> Vec<u8> {
    let ty = if lossless {
        ImageType::FROM_CACHE_LOSSLESS
    } else {
        ImageType::FROM_CACHE
    };
    start(id, ty, ImageFlags::EMPTY, 0, 0).into_vec()
}

fn surface_msg(surface: u32) -> Vec<u8> {
    let mut wr = start(0, ImageType::SURFACE, ImageFlags::EMPTY, 0, 0);
    wr.u32(surface);
    wr.into_vec()
}

fn jpeg_alpha_msg(flags: ImageFlags, jflags: JpegAlphaFlags, jpeg: &[u8], alpha: &[u8]) -> Vec<u8> {
    let (w, h) = jpeg::decode_header(jpeg).unwrap();
    let mut wr = start(9, ImageType::JPEG_ALPHA, flags, w, h);
    wr.u8(jflags.0)
        .u32(jpeg.len() as u32)
        .u32((jpeg.len() + alpha.len()) as u32)
        .bytes(jpeg)
        .bytes(alpha);
    wr.into_vec()
}

/// An LZ `XXXA` stream made only of literal runs.
fn xxxa_stream(w: u32, h: u32, top_down: bool, alpha: &[u8]) -> Vec<u8> {
    let mut d = Vec::new();
    for v in [
        0x2020_5a4c,
        0x0001_0001,
        10,
        w,
        h,
        w * 4,
        u32::from(top_down),
    ] {
        d.extend_from_slice(&u32::to_be_bytes(v));
    }
    for run in alpha.chunks(32) {
        d.push(run.len() as u8 - 1);
        d.extend_from_slice(run);
    }
    d
}

/// A GLZ `RGB32` stream of `px` literal pixels on one row.
fn glz_stream(id: u64, px: &[[u8; 3]]) -> Vec<u8> {
    let n = px.len() as u32;
    let mut d = Vec::new();
    d.extend_from_slice(&0x2020_5a4cu32.to_be_bytes());
    d.extend_from_slice(&0x0001_0001u32.to_be_bytes());
    d.push(8 | 0x10);
    for v in [n, 1, n * 4] {
        d.extend_from_slice(&v.to_be_bytes());
    }
    d.extend_from_slice(&id.to_be_bytes());
    d.extend_from_slice(&0u32.to_be_bytes());
    for run in px.chunks(32) {
        d.push(run.len() as u8 - 1);
        for p in run {
            d.extend_from_slice(p);
        }
    }
    d
}

fn decoder() -> ImageDecoder {
    ImageDecoder::new(1 << 20, 1 << 20)
}

fn dec<'s>(
    d: &mut ImageDecoder,
    body: &[u8],
    surfaces: &'s dyn SurfaceSource,
) -> Result<DecodedImage<'s>> {
    d.decode(body, OFF, surfaces)
}

fn shared(img: &DecodedImage<'_>) -> Arc<Pixmap> {
    match &img.pixels {
        ImagePixels::Shared(p) => p.clone(),
        ImagePixels::Surface { .. } => panic!("expected a decoded image"),
    }
}

#[test]
fn bitmap_32bit_bottom_up_and_cache_hit() {
    // 2x2, stride 12 (padding), bottom-up.
    let mut data = vec![0u8; 24];
    data[..8].copy_from_slice(&[1, 2, 3, 0, 4, 5, 6, 0]); // bottom row
    data[12..20].copy_from_slice(&[7, 8, 9, 0, 10, 11, 12, 0]); // top row
    let body = bitmap_msg(
        0x42,
        ImageFlags::CACHE_ME,
        BitmapFmt::BIT32,
        BitmapFlags(0),
        2,
        2,
        12,
        &Pal::None,
        &data,
    );
    let mut d = decoder();
    let img = dec(&mut d, &body, &NoSurfaces).unwrap();
    assert!(!img.lossy);
    assert_eq!(img.descriptor.id, 0x42);
    assert_eq!(img.pixels.row(0), &[7, 8, 9, 255, 10, 11, 12, 255]);
    assert_eq!(img.pixels.row(1), &[1, 2, 3, 255, 4, 5, 6, 255]);
    assert_eq!(d.image_cache().used(), 4);

    // FROM_CACHE returns the very same allocation, not a copy.
    let hit = dec(&mut d, &cache_msg(0x42, false), &NoSurfaces).unwrap();
    assert!(Arc::ptr_eq(&shared(&img), &shared(&hit)));
    assert!(!hit.lossy);
    let hit = dec(&mut d, &cache_msg(0x42, true), &NoSurfaces).unwrap();
    assert!(Arc::ptr_eq(&shared(&img), &shared(&hit)));
    // FROM_CACHE is never re-cached (no double accounting).
    assert_eq!(d.image_cache().len(), 1);
    // Misses are errors.
    assert!(dec(&mut d, &cache_msg(0x43, false), &NoSurfaces).is_err());
    assert!(dec(&mut d, &cache_msg(0x43, true), &NoSurfaces).is_err());
}

#[test]
fn bitmap_without_cache_flag_is_not_cached() {
    let body = bitmap_msg(
        1,
        ImageFlags::EMPTY,
        BitmapFmt::BIT24,
        BitmapFlags::TOP_DOWN,
        1,
        1,
        3,
        &Pal::None,
        &[1, 2, 3],
    );
    let mut d = decoder();
    let img = dec(&mut d, &body, &NoSurfaces).unwrap();
    assert_eq!(img.pixels.data, [1, 2, 3, 255]);
    assert!(d.image_cache().is_empty());
}

#[test]
fn palette_inline_cache_and_invalidation() {
    let pal = Palette {
        unique: 77,
        entries: vec![0x00ff_0000, 0x0000_ff00],
    };
    let red = [0, 0, 0xff, 0xff];
    let green = [0, 0xff, 0, 0xff];
    let msg = |p: &Pal, bflags: BitmapFlags| {
        bitmap_msg(
            2,
            ImageFlags::EMPTY,
            BitmapFmt::BIT8,
            BitmapFlags(bflags.0 | BitmapFlags::TOP_DOWN.0),
            2,
            1,
            2,
            p,
            &[1, 0],
        )
    };
    let mut d = decoder();
    // From cache before it was cached: error.
    let from_cache = msg(&Pal::Cached(77), BitmapFlags::PAL_FROM_CACHE);
    assert!(dec(&mut d, &from_cache, &NoSurfaces).is_err());
    // Inline without PAL_CACHE_ME decodes but is not cached.
    let img = dec(
        &mut d,
        &msg(&Pal::Inline(pal.clone()), BitmapFlags(0)),
        &NoSurfaces,
    )
    .unwrap();
    assert_eq!(img.pixels.data, [green, red].concat());
    assert!(d.palette_cache().is_empty());
    // PAL_CACHE_ME, then PAL_FROM_CACHE.
    let cache_me = msg(&Pal::Inline(pal.clone()), BitmapFlags::PAL_CACHE_ME);
    dec(&mut d, &cache_me, &NoSurfaces).unwrap();
    assert_eq!(d.palette_cache().len(), 1);
    let img = dec(&mut d, &from_cache, &NoSurfaces).unwrap();
    assert_eq!(img.pixels.data, [green, red].concat());
    // INVAL_PALETTE.
    d.invalidate_palette(77);
    assert!(dec(&mut d, &from_cache, &NoSurfaces).is_err());
    // INVAL_ALL_PALETTES.
    dec(&mut d, &cache_me, &NoSurfaces).unwrap();
    d.invalidate_all_palettes();
    assert!(dec(&mut d, &from_cache, &NoSurfaces).is_err());
    // A palettized bitmap without any palette is an error.
    assert!(dec(&mut d, &msg(&Pal::None, BitmapFlags(0)), &NoSurfaces).is_err());
}

#[test]
fn quic_fixtures() {
    let mut d = decoder();
    for name in ["test1", "test2", "test3", "test4"] {
        let data = fixture(&format!("quic/{name}.quic"));
        let h = quic::header(&data).unwrap();
        let body = binary_msg(
            5,
            ImageType::QUIC,
            ImageFlags::EMPTY,
            h.width,
            h.height,
            &data,
        );
        let img = dec(&mut d, &body, &NoSurfaces).unwrap();
        assert!(
            img.pixels.data == fixture(&format!("quic/{name}.bgra")),
            "{name}"
        );
        assert!(!img.lossy);
        // Descriptor size must match the stream.
        let body = binary_msg(
            5,
            ImageType::QUIC,
            ImageFlags::EMPTY,
            h.width + 1,
            h.height,
            &data,
        );
        assert!(dec(&mut d, &body, &NoSurfaces).is_err());
    }
}

#[test]
fn lz_rgb_and_plt_fixtures() {
    let mut d = decoder();
    for name in ["rgb16", "rgb24", "rgb32", "rgb32_bottom_up", "rgba", "a8"] {
        let data = fixture(&format!("lz/{name}.lz"));
        let h = lz::header(&data).unwrap();
        let body = binary_msg(
            6,
            ImageType::LZ_RGB,
            ImageFlags::EMPTY,
            h.width,
            h.height,
            &data,
        );
        let img = dec(&mut d, &body, &NoSurfaces).unwrap();
        assert!(
            img.pixels.data == fixture(&format!("lz/{name}.bgra")),
            "{name}"
        );
    }
    // LZ_RGB with a palette stream: no palette to use.
    let plt = fixture("lz/plt8.lz");
    let h = lz::header(&plt).unwrap();
    let body = binary_msg(
        6,
        ImageType::LZ_RGB,
        ImageFlags::EMPTY,
        h.width,
        h.height,
        &plt,
    );
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());

    let pal = Palette {
        unique: 0x1234,
        entries: lz_fixture_palette(),
    };
    for name in [
        "plt1_le",
        "plt1_be",
        "plt4_le",
        "plt4_be",
        "plt8",
        "plt8_bottom_up",
    ] {
        let data = fixture(&format!("lz/{name}.lz"));
        let want = fixture(&format!("lz/{name}.bgra"));
        let body = lz_plt_msg(
            7,
            ImageFlags::EMPTY,
            BitmapFlags::PAL_CACHE_ME,
            &Pal::Inline(pal.clone()),
            &data,
        );
        let img = dec(&mut d, &body, &NoSurfaces).unwrap();
        assert!(img.pixels.data == want, "{name}");
        let body = lz_plt_msg(
            7,
            ImageFlags::EMPTY,
            BitmapFlags::PAL_FROM_CACHE,
            &Pal::Cached(0x1234),
            &data,
        );
        let img = dec(&mut d, &body, &NoSurfaces).unwrap();
        assert!(img.pixels.data == want, "{name} (cached palette)");
    }
    // NULL palette pointer for LZ_PLT.
    let body = lz_plt_msg(7, ImageFlags::EMPTY, BitmapFlags(0), &Pal::None, &plt);
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
}

#[test]
fn glz_and_zlib_glz() {
    let mut d = decoder();
    let s = glz_stream(0, &[[1, 2, 3], [4, 5, 6]]);
    let body = binary_msg(8, ImageType::GLZ_RGB, ImageFlags::CACHE_ME, 2, 1, &s);
    let img = dec(&mut d, &body, &NoSurfaces).unwrap();
    assert_eq!(img.pixels.data, [1, 2, 3, 255, 4, 5, 6, 255]);
    assert!(d.glz().contains(0));
    assert!(d.image_cache().contains(8));

    let s = glz_stream(1, &[[9, 9, 9]; 40]);
    let z = compcol::vec::compress_to_vec::<compcol::zlib::Zlib>(&s).unwrap();
    let mut wr = start(10, ImageType::ZLIB_GLZ_RGB, ImageFlags::EMPTY, 40, 1);
    wr.u32(s.len() as u32).u32(z.len() as u32).bytes(&z);
    let body = wr.into_vec();
    let img = dec(&mut d, &body, &NoSurfaces).unwrap();
    assert_eq!(img.pixels.data, [9, 9, 9, 255].repeat(40));
    assert!(d.glz().contains(1));
    d.reset();
    assert!(d.glz().is_empty() && d.image_cache().is_empty());
}

#[test]
fn lz4_payload() {
    let raw = [10u8, 20, 30, 40].repeat(6);
    let mut blk = Vec::new();
    compcol::lz4::block::encode_block_level_dict(&[], &raw, &mut blk, 9);
    let mut p = vec![1u8, BitmapFmt::BIT32.0];
    p.extend_from_slice(&(blk.len() as u32).to_be_bytes());
    p.extend_from_slice(&blk);
    let mut d = decoder();
    let body = binary_msg(11, ImageType::LZ4, ImageFlags::EMPTY, 3, 2, &p);
    let img = dec(&mut d, &body, &NoSurfaces).unwrap();
    assert_eq!(img.pixels.data, [10, 20, 30, 255].repeat(6));
    // Wrong descriptor size.
    let body = binary_msg(11, ImageType::LZ4, ImageFlags::EMPTY, 3, 3, &p);
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
}

/// A JPEG frame whose size disagrees with the descriptor is rejected from
/// its headers, before the (frame-size-linear) decode: here a 17x9 stream
/// patched to declare 65000x4000 against a 17x9 descriptor.
#[test]
fn jpeg_frame_size_checked_before_decoding() {
    let mut jpg = fixture("jpeg/odd17x9.jpg");
    let sof = jpg
        .windows(2)
        .position(|w| w[0] == 0xff && (0xc0..=0xc2).contains(&w[1]))
        .unwrap();
    // SOFn: marker, length (2), precision (1), height (2), width (2).
    jpg[sof + 5..sof + 7].copy_from_slice(&4000u16.to_be_bytes());
    jpg[sof + 7..sof + 9].copy_from_slice(&65000u16.to_be_bytes());
    assert_eq!(jpeg::decode_header(&jpg).unwrap(), (65000, 4000));

    let start = std::time::Instant::now();
    let mut d = decoder();
    let body = binary_msg(21, ImageType::JPEG, ImageFlags::CACHE_ME, 17, 9, &jpg);
    let pre_checked = |r: Result<DecodedImage<'_>>| {
        let Err(e) = r else { panic!("must fail") };
        let e = e.to_string();
        assert!(e.contains("jpeg is 65000x4000"), "{e}");
    };
    pre_checked(dec(&mut d, &body, &NoSurfaces));
    let alpha = xxxa_stream(17, 9, true, &[0x80; 17 * 9]);
    let mut body = jpeg_alpha_msg(ImageFlags::EMPTY, JpegAlphaFlags::TOP_DOWN, &jpg, &alpha);
    // jpeg_alpha_msg takes the size from the (patched) JPEG; restore 17x9.
    let at = OFF as usize + 10;
    body[at..at + 8].copy_from_slice(&[17, 0, 0, 0, 9, 0, 0, 0]);
    pre_checked(dec(&mut d, &body, &NoSurfaces));
    assert!(start.elapsed() < std::time::Duration::from_millis(500));
    assert!(d.image_cache().is_empty());
}

#[test]
fn jpeg_is_lossy_and_cache_replace() {
    let jpg = fixture("jpeg/odd17x9.jpg");
    let want = jpeg::decode(&jpg).unwrap();
    let mut d = decoder();
    let body = binary_msg(20, ImageType::JPEG, ImageFlags::CACHE_ME, 17, 9, &jpg);
    let img = dec(&mut d, &body, &NoSurfaces).unwrap();
    assert!(img.lossy);
    assert_eq!(*img.pixels, want);
    let hit = dec(&mut d, &cache_msg(20, false), &NoSurfaces).unwrap();
    assert!(hit.lossy);
    // CACHE_REPLACE_ME with a lossy image is refused.
    let body = binary_msg(
        20,
        ImageType::JPEG,
        ImageFlags::CACHE_REPLACE_ME,
        17,
        9,
        &jpg,
    );
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
    // Lossless replacement.
    let body = bitmap_msg(
        20,
        ImageFlags::CACHE_REPLACE_ME,
        BitmapFmt::BIT32,
        BitmapFlags::TOP_DOWN,
        1,
        1,
        4,
        &Pal::None,
        &[1, 2, 3, 4],
    );
    dec(&mut d, &body, &NoSurfaces).unwrap();
    let hit = dec(&mut d, &cache_msg(20, true), &NoSurfaces).unwrap();
    assert!(!hit.lossy);
    assert_eq!(hit.pixels.data, [1, 2, 3, 255]);
    assert_eq!(d.image_cache().used(), 1);
    // Wrong descriptor size.
    let body = binary_msg(21, ImageType::JPEG, ImageFlags::EMPTY, 16, 9, &jpg);
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
}

#[test]
fn jpeg_alpha_composition() {
    let jpg = fixture("jpeg/odd17x9.jpg");
    let color = jpeg::decode(&jpg).unwrap();
    let (w, h) = (17u32, 9u32);
    let alpha: Vec<u8> = (0..w * h).map(|i| (i * 7) as u8).collect();
    let mut d = decoder();
    for top_down in [true, false] {
        let jflags = if top_down {
            JpegAlphaFlags::TOP_DOWN
        } else {
            JpegAlphaFlags::EMPTY
        };
        let a = xxxa_stream(w, h, top_down, &alpha);
        let body = jpeg_alpha_msg(ImageFlags::CACHE_ME, jflags, &jpg, &a);
        let img = dec(&mut d, &body, &NoSurfaces).unwrap();
        assert!(img.lossy);
        for y in 0..h {
            let src_row = if top_down { y } else { h - 1 - y };
            for x in 0..w {
                let i = (x * 4) as usize;
                let got = &img.pixels.row(y)[i..i + 4];
                assert_eq!(got[..3], color.row(y)[i..i + 3]);
                assert_eq!(
                    got[3],
                    alpha[(src_row * w + x) as usize],
                    "({x},{y}) td={top_down}"
                );
            }
        }
        assert!(
            dec(&mut d, &cache_msg(9, false), &NoSurfaces)
                .unwrap()
                .lossy
        );
        // Flag and stream orientation disagree.
        let wrong = if top_down {
            JpegAlphaFlags::EMPTY
        } else {
            JpegAlphaFlags::TOP_DOWN
        };
        let body = jpeg_alpha_msg(ImageFlags::EMPTY, wrong, &jpg, &a);
        assert!(dec(&mut d, &body, &NoSurfaces).is_err());
    }
    // Alpha plane of the wrong size.
    let a = xxxa_stream(w - 1, h, true, &alpha[..((w - 1) * h) as usize]);
    let body = jpeg_alpha_msg(ImageFlags::EMPTY, JpegAlphaFlags::TOP_DOWN, &jpg, &a);
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
    // jpeg_size larger than data_size.
    let mut body = jpeg_alpha_msg(ImageFlags::EMPTY, JpegAlphaFlags::TOP_DOWN, &jpg, &[]);
    let at = OFF as usize + ImageDescriptor::SIZE + 1;
    body[at..at + 4].copy_from_slice(&(jpg.len() as u32 + 1).to_le_bytes());
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
}

#[test]
fn surface_source() {
    let mut surfaces = HashMap::new();
    let mut p = Pixmap::new(3, 2).unwrap();
    p.data[0] = 99;
    surfaces.insert(4u32, p);
    let mut d = decoder();
    let img = dec(&mut d, &surface_msg(4), &surfaces).unwrap();
    assert_eq!(img.pixels.surface_id(), Some(4));
    assert!(!img.lossy);
    assert!(std::ptr::eq(&*img.pixels, &surfaces[&4]));
    let owned = img.pixels.into_shared();
    assert_eq!(owned.data[0], 99);
    assert!(dec(&mut d, &surface_msg(5), &surfaces).is_err());
    assert!(dec(&mut d, &surface_msg(4), &NoSurfaces).is_err());
    let tree: BTreeMap<u32, Pixmap> = surfaces.into_iter().collect();
    assert!(dec(&mut d, &surface_msg(4), &tree).is_ok());
}

#[test]
fn inval_list_and_all_pixmaps() {
    let mut d = decoder();
    let one = |id| {
        bitmap_msg(
            id,
            ImageFlags::CACHE_ME,
            BitmapFmt::BIT32,
            BitmapFlags(0),
            1,
            1,
            4,
            &Pal::None,
            &[0; 4],
        )
    };
    for id in 1..=3 {
        dec(&mut d, &one(id), &NoSurfaces).unwrap();
    }
    d.invalidate(&[
        ResourceId {
            resource_type: ResourceType::PIXMAP.0,
            id: 2,
        },
        // Other resource types are ignored.
        ResourceId {
            resource_type: 0,
            id: 3,
        },
    ]);
    assert!(dec(&mut d, &cache_msg(2, false), &NoSurfaces).is_err());
    assert!(dec(&mut d, &cache_msg(1, false), &NoSurfaces).is_ok());
    assert!(dec(&mut d, &cache_msg(3, false), &NoSurfaces).is_ok());
    d.invalidate_all_pixmaps();
    assert!(d.image_cache().is_empty());
}

#[test]
fn cache_eviction_bounded_by_capacity() {
    // A server overflowing the announced size cannot grow the cache.
    let mut d = ImageDecoder::new(10, 1 << 16);
    for id in 0..5 {
        let body = bitmap_msg(
            id,
            ImageFlags::CACHE_ME,
            BitmapFmt::BIT32,
            BitmapFlags(0),
            2,
            2,
            8,
            &Pal::None,
            &[0; 16],
        );
        dec(&mut d, &body, &NoSurfaces).unwrap();
    }
    assert!(d.image_cache().used() <= 10);
    assert!(d.image_cache().contains(4) && d.image_cache().contains(3));
    assert!(!d.image_cache().contains(0));
}

#[test]
fn hostile_offsets_sizes_and_types() {
    let mut d = decoder();
    let good = binary_msg(1, ImageType::QUIC, ImageFlags::EMPTY, 1, 1, &[0; 8]);
    assert!(d.decode(&good, good.len() as u32 + 1, &NoSurfaces).is_err());
    assert!(d.decode(&good, u32::MAX, &NoSurfaces).is_err());
    assert!(d.decode(&[], 0, &NoSurfaces).is_err());
    // Unknown / reserved image types.
    for ty in [2u8, 3, 99, 110, 255] {
        let body = start(1, ImageType(ty), ImageFlags::EMPTY, 1, 1).into_vec();
        assert!(dec(&mut d, &body, &NoSurfaces).is_err(), "type {ty}");
    }
    // data_size past the end.
    let mut wr = start(1, ImageType::QUIC, ImageFlags::EMPTY, 1, 1);
    wr.u32(u32::MAX).bytes(&[0; 16]);
    assert!(dec(&mut d, &wr.into_vec(), &NoSurfaces).is_err());
    // Bitmap stride * height overflowing / past the end.
    let body = bitmap_msg(
        1,
        ImageFlags::EMPTY,
        BitmapFmt::BIT32,
        BitmapFlags(0),
        u32::MAX,
        u32::MAX,
        u32::MAX,
        &Pal::None,
        &[0; 64],
    );
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
    // Huge dimensions with a stride of 0 (zero data bytes needed).
    let body = bitmap_msg(
        1,
        ImageFlags::CACHE_ME,
        BitmapFmt::BIT32,
        BitmapFlags(0),
        1 << 20,
        1 << 20,
        0,
        &Pal::None,
        &[],
    );
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
    // Palette pointer out of bounds, and a lying palette count.
    let mut body = bitmap_msg(
        1,
        ImageFlags::EMPTY,
        BitmapFmt::BIT8,
        BitmapFlags::TOP_DOWN,
        1,
        1,
        1,
        &Pal::Inline(Palette {
            unique: 1,
            entries: vec![0; 2],
        }),
        &[0],
    );
    let ptr_at = OFF as usize + ImageDescriptor::SIZE + 14;
    let good_ptr = u32::from_le_bytes(body[ptr_at..ptr_at + 4].try_into().unwrap());
    let past_end = body.len() as u32 + 10;
    body[ptr_at..ptr_at + 4].copy_from_slice(&past_end.to_le_bytes());
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
    body[ptr_at..ptr_at + 4].copy_from_slice(&good_ptr.to_le_bytes());
    assert!(dec(&mut d, &body, &NoSurfaces).is_ok());
    let n_at = good_ptr as usize + 8;
    body[n_at..n_at + 2].copy_from_slice(&u16::MAX.to_le_bytes());
    assert!(dec(&mut d, &body, &NoSurfaces).is_err());
}

/// One valid body per image type, for truncation and mutation tests.
fn corpus() -> Vec<Vec<u8>> {
    let jpg = fixture("jpeg/odd17x9.jpg");
    let alpha = xxxa_stream(17, 9, true, &[0x80; 17 * 9]);
    let pal = Pal::Inline(Palette {
        unique: 3,
        entries: lz_fixture_palette(),
    });
    let quic = fixture("quic/test2.quic");
    let qh = quic::header(&quic).unwrap();
    let rgb = fixture("lz/rgb24.lz");
    let rh = lz::header(&rgb).unwrap();
    let mut blk = Vec::new();
    compcol::lz4::block::encode_block_level_dict(&[], &[7; 24], &mut blk, 9);
    let mut lz4p = vec![0u8, BitmapFmt::BIT24.0];
    lz4p.extend_from_slice(&(blk.len() as u32).to_be_bytes());
    lz4p.extend_from_slice(&blk);
    let glz = glz_stream(0, &[[1, 2, 3]; 5]);
    let z = compcol::vec::compress_to_vec::<compcol::zlib::Zlib>(&glz).unwrap();
    let mut zw = start(12, ImageType::ZLIB_GLZ_RGB, ImageFlags::CACHE_ME, 5, 1);
    zw.u32(glz.len() as u32).u32(z.len() as u32).bytes(&z);
    vec![
        bitmap_msg(
            1,
            ImageFlags::CACHE_ME,
            BitmapFmt::BIT8,
            BitmapFlags::PAL_CACHE_ME,
            3,
            2,
            4,
            &pal,
            &[0, 1, 2, 3, 4, 5, 6, 7],
        ),
        binary_msg(
            2,
            ImageType::QUIC,
            ImageFlags::CACHE_ME,
            qh.width,
            qh.height,
            &quic,
        ),
        binary_msg(
            3,
            ImageType::LZ_RGB,
            ImageFlags::CACHE_ME,
            rh.width,
            rh.height,
            &rgb,
        ),
        lz_plt_msg(
            4,
            ImageFlags::CACHE_ME,
            BitmapFlags::PAL_CACHE_ME,
            &pal,
            &fixture("lz/plt4_be.lz"),
        ),
        binary_msg(5, ImageType::GLZ_RGB, ImageFlags::CACHE_ME, 5, 1, &glz),
        zw.into_vec(),
        binary_msg(6, ImageType::JPEG, ImageFlags::CACHE_ME, 17, 9, &jpg),
        jpeg_alpha_msg(ImageFlags::CACHE_ME, JpegAlphaFlags::TOP_DOWN, &jpg, &alpha),
        binary_msg(7, ImageType::LZ4, ImageFlags::CACHE_ME, 4, 2, &lz4p),
        cache_msg(1, false),
        cache_msg(2, true),
        surface_msg(0),
    ]
}

#[test]
fn corpus_decodes_and_truncations_error() {
    let mut surfaces = HashMap::new();
    surfaces.insert(0u32, Pixmap::new(2, 2).unwrap());
    let corpus = corpus();
    let mut d = decoder();
    for (i, body) in corpus.iter().enumerate() {
        dec(&mut d, body, &surfaces).unwrap_or_else(|e| panic!("corpus {i}: {e}"));
    }
    for (i, body) in corpus.iter().enumerate() {
        for cut in 0..body.len() {
            let mut d = decoder();
            // Must not panic; most prefixes are errors.
            let r = dec(&mut d, &body[..cut], &surfaces);
            if cut < OFF as usize + ImageDescriptor::SIZE {
                assert!(r.is_err(), "corpus {i} cut {cut}");
            }
        }
    }
}

#[test]
fn deterministic_mutations_never_panic() {
    let mut surfaces = HashMap::new();
    surfaces.insert(0u32, Pixmap::new(2, 2).unwrap());
    let corpus = corpus();
    let mut d = decoder();
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    for round in 0..3000 {
        let mut body = corpus[round % corpus.len()].clone();
        // Bias mutations towards the descriptor and payload headers.
        for _ in 0..1 + rnd() % 4 {
            let span = if rnd() % 2 == 0 {
                body.len().min(OFF as usize + 64)
            } else {
                body.len()
            };
            let at = (rnd() as usize) % span;
            body[at] = match rnd() % 4 {
                0 => 0,
                1 => 0xff,
                _ => rnd() as u8,
            };
        }
        let _ = dec(&mut d, &body, &surfaces);
        if round % 500 == 0 {
            d.reset();
        }
    }
    // Caches stay within bounds.
    assert!(d.image_cache().used() <= d.image_cache().capacity());
}
