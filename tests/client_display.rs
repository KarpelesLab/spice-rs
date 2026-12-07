//! Display channel against the mock server: surfaces, draw commands with
//! real codec payloads, the image cache, streams and monitors config.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use spice::Pixmap;
use spice::client::{Client, ClientConfig};
use spice::codec::{jpeg, lz, quic};
use spice::handler::{DisplayHandler, Event, Handlers};
use spice::wire::consts::{
    BaseMsg, ChannelType, CursorMsg, DisplayMsg, DisplayMsgc, ImageCompression, ImageType,
    SurfaceFmt, VideoCodecType,
};
use spice::wire::types::{Head, Rect};
use spice::wire::writer::Writer;

const SESSION: u32 = 0x55aa;
const W: u32 = 128;
const H: u32 = 96;

fn fixture(path: &str) -> Vec<u8> {
    std::fs::read(format!("{}/testdata/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
    Rect {
        top,
        left,
        bottom,
        right,
    }
}

// --- message builders -------------------------------------------------------

fn put_rect(w: &mut Writer, r: Rect) {
    w.i32(r.top).i32(r.left).i32(r.bottom).i32(r.right);
}

fn put_clip(w: &mut Writer, clip: &[Rect]) {
    if clip.is_empty() {
        w.u8(0);
    } else {
        w.u8(1).u32(clip.len() as u32);
        for r in clip {
            put_rect(w, *r);
        }
    }
}

fn put_base(w: &mut Writer, surface: u32, bbox: Rect, clip: &[Rect]) {
    w.u32(surface);
    put_rect(w, bbox);
    put_clip(w, clip);
}

fn put_no_mask(w: &mut Writer) {
    w.u8(0).i32(0).i32(0).u32(0);
}

/// An image: descriptor and (unless cached) `u32 size` + payload.
struct Img<'a> {
    id: u64,
    ty: ImageType,
    flags: u8,
    width: u32,
    height: u32,
    payload: Option<&'a [u8]>,
}

fn put_image(w: &mut Writer, img: &Img<'_>) {
    w.u64(img.id)
        .u8(img.ty.0)
        .u8(img.flags)
        .u32(img.width)
        .u32(img.height);
    if let Some(p) = img.payload {
        w.u32(p.len() as u32).bytes(p);
    }
}

fn surface_create(id: u32, width: u32, height: u32, fmt: SurfaceFmt, primary: bool) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(id)
        .u32(width)
        .u32(height)
        .u32(fmt.0)
        .u32(u32::from(primary));
    w.into_vec()
}

fn fill(surface: u32, bbox: Rect, clip: &[Rect], color: u32) -> Vec<u8> {
    let mut w = Writer::new();
    put_base(&mut w, surface, bbox, clip);
    w.u8(1).u32(color).u16(1 << 3);
    put_no_mask(&mut w);
    w.into_vec()
}

fn copy(surface: u32, bbox: Rect, src_area: Rect, img: &Img<'_>) -> Vec<u8> {
    let mut w = Writer::new();
    put_base(&mut w, surface, bbox, &[]);
    let at = w.len();
    w.u32(0);
    put_rect(&mut w, src_area);
    w.u16(1 << 3).u8(1);
    put_no_mask(&mut w);
    let pos = w.len() as u32;
    put_image(&mut w, img);
    w.patch_u32(at, pos);
    w.into_vec()
}

/// DRAW_STROKE of a closed polygon (pixel corners), solid colour, OP_PUT.
fn stroke_closed(surface: u32, bbox: Rect, corners: &[(i32, i32)], color: u32) -> Vec<u8> {
    let mut w = Writer::new();
    put_base(&mut w, surface, bbox, &[]);
    let at = w.len();
    w.u32(0); // path pointer
    w.u8(0); // line flags: solid
    w.u8(1).u32(color); // brush
    w.u16(1 << 3).u16(0); // fore OP_PUT, back
    let pos = w.len() as u32;
    w.u32(1).u8(1 | 2 | 8).u32(corners.len() as u32); // BEGIN | END | CLOSE
    for &(x, y) in corners {
        w.i32(x * 16).i32(y * 16);
    }
    w.patch_u32(at, pos);
    w.into_vec()
}

/// DRAW_TEXT of one A1 glyph (rows bottom-up) over a solid back area.
fn text_a1(
    surface: u32,
    bbox: Rect,
    back: (Rect, u32),
    fore: u32,
    pos: (i32, i32),
    (width, rows): (u16, &[u8]),
) -> Vec<u8> {
    let mut w = Writer::new();
    put_base(&mut w, surface, bbox, &[]);
    let at = w.len();
    w.u32(0); // string pointer
    put_rect(&mut w, back.0);
    w.u8(1).u32(fore).u8(1).u32(back.1);
    w.u16(1 << 3).u16(1 << 3);
    let p = w.len() as u32;
    w.u16(1).u8(1); // one glyph, RASTER_A1
    w.i32(pos.0).i32(pos.1).i32(0).i32(0);
    w.u16(width)
        .u16((rows.len() / usize::from(width).div_ceil(8)) as u16);
    w.bytes(rows);
    w.patch_u32(at, p);
    w.into_vec()
}

fn copy_bits(surface: u32, bbox: Rect, src: (i32, i32)) -> Vec<u8> {
    let mut w = Writer::new();
    put_base(&mut w, surface, bbox, &[]);
    w.i32(src.0).i32(src.1);
    w.into_vec()
}

#[allow(clippy::too_many_arguments)]
fn stream_create(
    id: u32,
    surface: u32,
    codec: VideoCodecType,
    top_down: bool,
    width: u32,
    height: u32,
    dest: Rect,
    clip: &[Rect],
) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(surface)
        .u32(id)
        .u8(u8::from(top_down))
        .u8(codec.0)
        .u64(0)
        .u32(width)
        .u32(height)
        .u32(width)
        .u32(height);
    put_rect(&mut w, dest);
    put_clip(&mut w, clip);
    w.into_vec()
}

fn stream_data(id: u32, mm: u32, data: &[u8]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(id).u32(mm).u32(data.len() as u32).bytes(data);
    w.into_vec()
}

fn stream_data_sized(
    id: u32,
    mm: u32,
    width: u32,
    height: u32,
    dest: Rect,
    data: &[u8],
) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(id).u32(mm).u32(width).u32(height);
    put_rect(&mut w, dest);
    w.u32(data.len() as u32).bytes(data);
    w.into_vec()
}

fn activate_report(id: u32, unique: u32, window: u32, timeout_ms: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(id).u32(unique).u32(window).u32(timeout_ms);
    w.into_vec()
}

// --- expected framebuffer model ---------------------------------------------

/// Expected BGR of a `W`×`H` surface (alpha checked separately).
struct Model(Vec<[u8; 3]>);

impl Model {
    fn new() -> Self {
        Model(vec![[0; 3]; (W * H) as usize])
    }
    fn fill(&mut self, r: Rect, rgb: u32) {
        let c = [rgb as u8, (rgb >> 8) as u8, (rgb >> 16) as u8];
        for y in r.top.max(0)..r.bottom.min(H as i32) {
            for x in r.left.max(0)..r.right.min(W as i32) {
                self.0[(y as u32 * W + x as u32) as usize] = c;
            }
        }
    }
    fn blit(&mut self, p: &Pixmap, x0: i32, y0: i32) {
        for y in 0..p.height as i32 {
            for x in 0..p.width as i32 {
                let (dx, dy) = (x0 + x, y0 + y);
                if dx < 0 || dy < 0 || dx >= W as i32 || dy >= H as i32 {
                    continue;
                }
                let s = &p.row(y as u32)[x as usize * 4..x as usize * 4 + 3];
                self.0[(dy as u32 * W + dx as u32) as usize] = [s[0], s[1], s[2]];
            }
        }
    }
    fn copy_bits(&mut self, dest: Rect, src: (i32, i32)) {
        let old = self.0.clone();
        for y in dest.top..dest.bottom {
            for x in dest.left..dest.right {
                let (sx, sy) = (src.0 + x - dest.left, src.1 + y - dest.top);
                self.0[(y as u32 * W + x as u32) as usize] =
                    old[(sy as u32 * W + sx as u32) as usize];
            }
        }
    }
    fn check(&self, p: &Pixmap) {
        assert_eq!((p.width, p.height), (W, H));
        for y in 0..H {
            for x in 0..W {
                let px = &p.row(y)[x as usize * 4..x as usize * 4 + 4];
                assert_eq!(
                    [px[0], px[1], px[2]],
                    self.0[(y * W + x) as usize],
                    "pixel {x},{y}"
                );
                assert_eq!(px[3], 0xff, "alpha at {x},{y}");
            }
        }
    }
}

// --- harness ----------------------------------------------------------------

/// Display caps the mock server offers: everything but GL.
const SERVER_CAPS: u32 = 0xffff & !(1 << 7) & !(1 << 15);

fn connect(rec: &Arc<Recorder>) -> (Client, ServerChannel, ServerChannel) {
    let srv = MockServer::new().with_channel_caps(ChannelType::DISPLAY, vec![SERVER_CAPS]);
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(
            &mut main,
            &init(SESSION, false),
            &[chan(ChannelType::DISPLAY, 0)],
        );
        let disp = srv.accept();
        (main, disp)
    });
    let client = Client::connect(srv.connector(), PASSWORD, rec.handlers()).unwrap();
    let (main, mut disp) = script.join().unwrap();
    assert_eq!(disp.channel_type, ChannelType::DISPLAY);
    assert_eq!(disp.connection_id, SESSION);
    disp.expect(DisplayMsgc::INIT);
    disp.expect(DisplayMsgc::PREFERRED_VIDEO_CODEC_TYPE);
    (client, main, disp)
}

/// Sends a MARK and waits until it is processed (all earlier messages are).
fn sync(disp: &mut ServerChannel, rec: &Recorder) {
    let before = rec
        .all()
        .iter()
        .filter(|r| matches!(r, Rec::Mark(0)))
        .count();
    disp.send_raw(DisplayMsg::MARK.0, &[]);
    let deadline = std::time::Instant::now() + TIMEOUT;
    while rec
        .all()
        .iter()
        .filter(|r| matches!(r, Rec::Mark(0)))
        .count()
        == before
    {
        assert!(std::time::Instant::now() < deadline, "sync timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn invalidates(rec: &Recorder) -> Vec<Rect> {
    rec.all()
        .into_iter()
        .filter_map(|r| match r {
            Rec::Invalidate(0, 0, a) => Some(a),
            _ => None,
        })
        .collect()
}

fn message_errors(rec: &Recorder) -> Vec<(u16, String)> {
    rec.events()
        .into_iter()
        .filter_map(|e| match e {
            Event::MessageError {
                channel: ChannelType::DISPLAY,
                msg_type,
                error,
                ..
            } => Some((msg_type, error)),
            _ => None,
        })
        .collect()
}

fn primary(disp: &mut ServerChannel) {
    disp.send_raw(
        DisplayMsg::SURFACE_CREATE.0,
        &surface_create(0, W, H, SurfaceFmt::FMT_32_XRGB, true),
    );
}

// --- tests ------------------------------------------------------------------

#[test]
fn init_messages_and_caps() {
    let srv = MockServer::new().with_channel_caps(ChannelType::DISPLAY, vec![SERVER_CAPS]);
    let rec = Recorder::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(
            &mut main,
            &init(SESSION, false),
            &[chan(ChannelType::DISPLAY, 0)],
        );
        (main, srv.accept())
    });
    let client = Client::connect(srv.connector(), PASSWORD, rec.handlers()).unwrap();
    let (_main, mut disp) = script.join().unwrap();
    for bit in [0, 1, 2, 3, 4, 5, 6, 8, 9, 12] {
        assert!(disp.client_has_cap(bit), "cap {bit}");
    }
    for bit in [7, 11, 13, 14, 15] {
        assert!(!disp.client_has_cap(bit), "cap {bit}");
    }
    // CODEC_VP8: decoded in-crate with the `vp8` feature.
    assert_eq!(disp.client_has_cap(10), cfg!(feature = "vp8"));
    let mut want = vec![0u8];
    want.extend_from_slice(&(20i64 * 1024 * 1024).to_le_bytes());
    want.push(0);
    want.extend_from_slice(&(3i32 * 1024 * 1024).to_le_bytes());
    assert_eq!(disp.expect(DisplayMsgc::INIT), want);
    // No PREFERRED_COMPRESSION by default: the server keeps its setting.
    // Built-in VP8 is preferred to MJPEG.
    let want: &[u8] = if cfg!(feature = "vp8") {
        &[2, 2, 1]
    } else {
        &[1, 1]
    };
    assert_eq!(disp.expect(DisplayMsgc::PREFERRED_VIDEO_CODEC_TYPE), want);
    assert!(client.channels().contains(&(ChannelType::DISPLAY, 0)));
    client.close();
}

/// A display handler decoding VP8 and H.264 itself.
struct Codecs;

impl DisplayHandler for Codecs {
    fn video_codec_supported(&self, codec: VideoCodecType) -> bool {
        matches!(codec, VideoCodecType::VP8 | VideoCodecType::H264)
    }
}

fn connect_display(handlers: Handlers, config: ClientConfig) -> (Client, ServerChannel) {
    let (client, _main, disp) = connect_display_main(handlers, config);
    (client, disp)
}

/// [`connect_display`], keeping the main channel open.
fn connect_display_main(
    handlers: Handlers,
    config: ClientConfig,
) -> (Client, ServerChannel, ServerChannel) {
    let srv = MockServer::new().with_channel_caps(ChannelType::DISPLAY, vec![SERVER_CAPS]);
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(
            &mut main,
            &init(SESSION, false),
            &[chan(ChannelType::DISPLAY, 0)],
        );
        (main, srv.accept())
    });
    let client = Client::connect_with_config(srv.connector(), PASSWORD, handlers, config).unwrap();
    let (main, mut disp) = script.join().unwrap();
    disp.expect(DisplayMsgc::INIT);
    (client, main, disp)
}

#[test]
fn preferred_compression_and_codecs() {
    // Defaults with embedder codecs: theirs first (H.264 before VP8), then
    // MJPEG.
    let (client, mut disp) = connect_display(
        Handlers::new().with_display(Arc::new(Codecs)),
        ClientConfig::new(),
    );
    assert_eq!(
        disp.expect(DisplayMsgc::PREFERRED_VIDEO_CODEC_TYPE),
        [3, 3, 2, 1]
    );
    client.close();

    // Configured: the compression is sent; codecs we cannot decode (H.265)
    // and duplicates are left out, the order is kept.
    let config = ClientConfig::new()
        .preferred_compression(Some(ImageCompression::LZ4))
        .preferred_video_codecs([
            VideoCodecType::MJPEG,
            VideoCodecType::H265,
            VideoCodecType::VP8,
            VideoCodecType::MJPEG,
        ]);
    let (client, mut disp) =
        connect_display(Handlers::new().with_display(Arc::new(Codecs)), config);
    assert_eq!(
        disp.expect(DisplayMsgc::PREFERRED_COMPRESSION),
        [ImageCompression::LZ4.0]
    );
    assert_eq!(
        disp.expect(DisplayMsgc::PREFERRED_VIDEO_CODEC_TYPE),
        [2, 1, 2]
    );
    client.close();

    // Nothing decodable configured: no codec preference is sent.
    let config = ClientConfig::new().preferred_video_codecs([VideoCodecType::VP9]);
    let (client, mut disp) = connect_display(Handlers::new(), config);
    disp.expect_silence(Duration::from_millis(200), &[]);
    client.close();

    // A built-in codec is decodable without the embedder.
    #[cfg(feature = "vp8")]
    {
        let config =
            ClientConfig::new().preferred_video_codecs([VideoCodecType::H264, VideoCodecType::VP8]);
        let (client, mut disp) = connect_display(Handlers::new(), config);
        assert_eq!(disp.expect(DisplayMsgc::PREFERRED_VIDEO_CODEC_TYPE), [1, 2]);
        client.close();
    }
}

#[test]
fn surfaces_and_draw_sequence() {
    let rec = Recorder::new();
    let (client, _main, mut disp) = connect(&rec);
    let mut model = Model::new();

    primary(&mut disp);
    rec.wait_for(|r| *r == Rec::SurfaceCreated(0, 0, W, H, SurfaceFmt::FMT_32_XRGB, true));

    // Solid fill of the whole surface, then a clipped fill.
    disp.send_raw(
        DisplayMsg::DRAW_FILL.0,
        &fill(0, rect(0, 0, W as i32, H as i32), &[], 0x0020_4060),
    );
    model.fill(rect(0, 0, W as i32, H as i32), 0x0020_4060);
    disp.send_raw(
        DisplayMsg::DRAW_FILL.0,
        &fill(
            0,
            rect(0, 0, 50, 50),
            &[rect(5, 5, 10, 10), rect(20, 20, 30, 25)],
            0x00ff_0000,
        ),
    );
    model.fill(rect(5, 5, 10, 10), 0xff_0000);
    model.fill(rect(20, 20, 30, 25), 0xff_0000);

    // QUIC image.
    let q = fixture("quic/test1.quic");
    let qp = quic::decode(&q).unwrap();
    let (qw, qh) = (qp.width as i32, qp.height as i32);
    let img = Img {
        id: 1,
        ty: ImageType::QUIC,
        flags: 0,
        width: qp.width,
        height: qp.height,
        payload: Some(&q),
    };
    disp.send_raw(
        DisplayMsg::DRAW_COPY.0,
        &copy(0, rect(40, 2, 40 + qw, 2 + qh), rect(0, 0, qw, qh), &img),
    );
    model.blit(&qp, 40, 2);

    // LZ image, cached.
    let l = fixture("lz/rgb32.lz");
    let lp = lz::decode(&l, None).unwrap();
    let (lw, lh) = (lp.width as i32, lp.height as i32);
    let img = Img {
        id: 0x77,
        ty: ImageType::LZ_RGB,
        flags: 1, // CACHE_ME
        width: lp.width,
        height: lp.height,
        payload: Some(&l),
    };
    disp.send_raw(
        DisplayMsg::DRAW_COPY.0,
        &copy(0, rect(1, 60, 1 + lw, 60 + lh), rect(0, 0, lw, lh), &img),
    );
    model.blit(&lp, 1, 60);

    // JPEG image.
    let j = fixture("jpeg/rgb.jpg");
    let jp = jpeg::decode(&j).unwrap();
    let (jw, jh) = (jp.width as i32, jp.height as i32);
    let img = Img {
        id: 2,
        ty: ImageType::JPEG,
        flags: 0,
        width: jp.width,
        height: jp.height,
        payload: Some(&j),
    };
    disp.send_raw(
        DisplayMsg::DRAW_COPY.0,
        &copy(0, rect(90, 70, 90 + jw, 70 + jh), rect(0, 0, jw, jh), &img),
    );
    model.blit(&jp, 90, 70);

    // The cached LZ image again, from the cache.
    let img = Img {
        id: 0x77,
        ty: ImageType::FROM_CACHE,
        flags: 0,
        width: lp.width,
        height: lp.height,
        payload: None,
    };
    disp.send_raw(
        DisplayMsg::DRAW_COPY.0,
        &copy(0, rect(60, 60, 60 + lw, 60 + lh), rect(0, 0, lw, lh), &img),
    );
    model.blit(&lp, 60, 60);

    // COPY_BITS (overlapping move).
    disp.send_raw(
        DisplayMsg::COPY_BITS.0,
        &copy_bits(0, rect(45, 5, 75, 25), (40, 2)),
    );
    model.copy_bits(rect(45, 5, 75, 25), (40, 2));

    sync(&mut disp, &rec);
    assert!(
        message_errors(&rec).is_empty(),
        "{:?}",
        message_errors(&rec)
    );
    assert_eq!(
        invalidates(&rec),
        vec![
            rect(0, 0, W as i32, H as i32),
            rect(5, 5, 30, 25),
            rect(40, 2, 40 + qw, 2 + qh),
            rect(1, 60, 1 + lw, 60 + lh),
            rect(90, 70, (90 + jw).min(W as i32), (70 + jh).min(H as i32)),
            rect(60, 60, 60 + lw, (60 + lh).min(H as i32)),
            rect(45, 5, 75, 25),
        ]
    );
    // What the handler saw and what the accessor returns agree.
    model.check(&rec.surfaces.lock().unwrap()[&(0, 0)]);
    model.check(&client.display_surface(0, 0).unwrap());
    assert_eq!(client.display_primary(0), Some(0));

    // Off-screen surface, then destroy it.
    disp.send_raw(
        DisplayMsg::SURFACE_CREATE.0,
        &surface_create(3, 8, 8, SurfaceFmt::FMT_32_ARGB, false),
    );
    disp.send_raw(DisplayMsg::SURFACE_DESTROY.0, &3u32.to_le_bytes());
    rec.wait_for(|r| *r == Rec::SurfaceDestroyed(0, 3));
    assert!(rec.all().contains(&Rec::SurfaceCreated(
        0,
        3,
        8,
        8,
        SurfaceFmt::FMT_32_ARGB,
        false
    )));
    assert!(client.display_surface(0, 3).is_none());

    // RESET clears the primary.
    disp.send_raw(DisplayMsg::RESET.0, &[]);
    rec.wait_for(|r| *r == Rec::DisplayReset(0));
    Model::new().check(&client.display_surface(0, 0).unwrap());
    client.close();
}

#[test]
fn stroke_and_text() {
    let rec = Recorder::new();
    let (client, _main, mut disp) = connect(&rec);
    let mut model = Model::new();
    primary(&mut disp);

    // A closed rectangle outline: every edge drawn, corners included.
    disp.send_raw(
        DisplayMsg::DRAW_STROKE.0,
        &stroke_closed(
            0,
            rect(0, 0, W as i32, H as i32),
            &[(10, 10), (20, 10), (20, 15), (10, 15)],
            0x00ff_0000,
        ),
    );
    for r in [
        rect(10, 10, 21, 11),
        rect(20, 10, 21, 16),
        rect(10, 15, 21, 16),
        rect(10, 10, 11, 16),
    ] {
        model.fill(r, 0xff_0000);
    }

    // Back area, then an 8×2 A1 glyph: bottom row full, top row ends only.
    disp.send_raw(
        DisplayMsg::DRAW_TEXT.0,
        &text_a1(
            0,
            rect(0, 0, W as i32, H as i32),
            (rect(38, 38, 50, 44), 0x0000_00ff),
            0x00ff_ff00,
            (40, 40),
            (8, &[0xff, 0x81]),
        ),
    );
    model.fill(rect(38, 38, 50, 44), 0x0000_00ff);
    model.fill(rect(40, 40, 41, 41), 0xff_ff00);
    model.fill(rect(47, 40, 48, 41), 0xff_ff00);
    model.fill(rect(40, 41, 48, 42), 0xff_ff00);

    sync(&mut disp, &rec);
    assert!(
        message_errors(&rec).is_empty(),
        "{:?}",
        message_errors(&rec)
    );
    assert_eq!(
        invalidates(&rec),
        vec![rect(10, 10, 21, 16), rect(38, 38, 50, 44)]
    );
    model.check(&client.display_surface(0, 0).unwrap());

    // A malformed path is reported and drawn nothing; the channel goes on.
    let mut bad = stroke_closed(0, rect(0, 0, 8, 8), &[(1, 1), (5, 5)], 0xffffff);
    let flags_at = bad.len() - 2 * 8 - 4 - 1;
    bad[flags_at] = 16; // BEZIER without a start point
    disp.send_raw(DisplayMsg::DRAW_STROKE.0, &bad);
    sync(&mut disp, &rec);
    assert_eq!(message_errors(&rec).len(), 1);
    model.check(&client.display_surface(0, 0).unwrap());
    client.close();
}

#[test]
fn bad_commands_do_not_kill_the_channel() {
    let rec = Recorder::new();
    let (client, _main, mut disp) = connect(&rec);
    primary(&mut disp);

    // Cached image drawn fully outside the surface: still cached.
    let l = fixture("lz/rgb32.lz");
    let lp = lz::decode(&l, None).unwrap();
    let (lw, lh) = (lp.width as i32, lp.height as i32);
    let img = Img {
        id: 9,
        ty: ImageType::LZ_RGB,
        flags: 1,
        width: lp.width,
        height: lp.height,
        payload: Some(&l),
    };
    disp.send_raw(
        DisplayMsg::DRAW_COPY.0,
        &copy(
            0,
            rect(1000, 1000, 1000 + lw, 1000 + lh),
            rect(0, 0, lw, lh),
            &img,
        ),
    );
    // Unknown cache id, unknown surface, truncated message.
    let missing = Img {
        id: 10,
        ty: ImageType::FROM_CACHE,
        flags: 0,
        width: 4,
        height: 4,
        payload: None,
    };
    disp.send_raw(
        DisplayMsg::DRAW_COPY.0,
        &copy(0, rect(0, 0, 4, 4), rect(0, 0, 4, 4), &missing),
    );
    disp.send_raw(
        DisplayMsg::DRAW_FILL.0,
        &fill(7, rect(0, 0, 4, 4), &[], 0xffffff),
    );
    disp.send_raw(DisplayMsg::DRAW_FILL.0, &[1, 2, 3]);
    // The cached image is usable.
    let cached = Img {
        id: 9,
        ty: ImageType::FROM_CACHE,
        flags: 0,
        width: lp.width,
        height: lp.height,
        payload: None,
    };
    disp.send_raw(
        DisplayMsg::DRAW_COPY.0,
        &copy(0, rect(0, 0, lw, lh), rect(0, 0, lw, lh), &cached),
    );
    sync(&mut disp, &rec);

    let errs = message_errors(&rec);
    assert_eq!(errs.len(), 3, "{errs:?}");
    assert_eq!(invalidates(&rec), vec![rect(0, 0, lw, lh)]);
    let mut model = Model::new();
    model.blit(&lp, 0, 0);
    model.check(&client.display_surface(0, 0).unwrap());
    assert!(client.channels().contains(&(ChannelType::DISPLAY, 0)));
    client.close();
}

#[test]
fn mjpeg_stream_and_reports() {
    let rec = Recorder::new();
    let (client, _main, mut disp) = connect(&rec);
    primary(&mut disp);

    let j = fixture("jpeg/rgb.jpg");
    let jp = jpeg::decode(&j).unwrap();
    let (jw, jh) = (jp.width as i32, jp.height as i32);
    let dest = rect(10, 10, 10 + jw, 10 + jh);
    disp.send_raw(
        DisplayMsg::STREAM_CREATE.0,
        &stream_create(
            3,
            0,
            VideoCodecType::MJPEG,
            true,
            jp.width,
            jp.height,
            dest,
            &[],
        ),
    );
    disp.send_raw(
        DisplayMsg::STREAM_ACTIVATE_REPORT.0,
        &activate_report(3, 42, 2, 60_000),
    );
    let mm = client.mm_time().wrapping_add(5_000);
    disp.send_raw(DisplayMsg::STREAM_DATA.0, &stream_data(3, mm, &j));
    disp.send_raw(DisplayMsg::STREAM_DATA.0, &stream_data(3, mm + 40, &j));
    let r = disp.recv_type(DisplayMsgc::STREAM_REPORT);
    let u = |i: usize| u32::from_le_bytes(r[i * 4..i * 4 + 4].try_into().unwrap());
    assert_eq!((u(0), u(1), u(2), u(3)), (3, 42, mm, mm + 40));
    assert_eq!((u(4), u(5)), (2, 0)); // frames, drops
    assert!(u(6) as i32 > 0); // early
    assert_eq!(u(7), u32::MAX);

    // A sized frame elsewhere, bottom-up stream on a clipped area.
    let dest2 = rect(60, 40, 60 + jw, 40 + jh);
    disp.send_raw(
        DisplayMsg::STREAM_DATA_SIZED.0,
        &stream_data_sized(3, mm + 80, jp.width, jp.height, dest2, &j),
    );
    let clip = rect(0, 70, W as i32, 75);
    disp.send_raw(
        DisplayMsg::STREAM_CREATE.0,
        &stream_create(
            4,
            0,
            VideoCodecType::MJPEG,
            false,
            jp.width,
            jp.height,
            rect(0, 60, jw, 60 + jh),
            &[clip],
        ),
    );
    disp.send_raw(DisplayMsg::STREAM_DATA.0, &stream_data(4, 0, &j));
    sync(&mut disp, &rec);
    assert!(
        message_errors(&rec).is_empty(),
        "{:?}",
        message_errors(&rec)
    );

    let mut model = Model::new();
    model.blit(&jp, 10, 10);
    model.blit(&jp, 60, 40);
    let mut flipped = jp.clone();
    for y in 0..jp.height {
        flipped
            .row_mut(y)
            .copy_from_slice(jp.row(jp.height - 1 - y));
    }
    let mut full = Model::new();
    full.blit(&flipped, 0, 60);
    for y in 70..75 {
        for x in 0..jw as usize {
            model.0[y * W as usize + x] = full.0[y * W as usize + x];
        }
    }
    model.check(&client.display_surface(0, 0).unwrap());
    assert_eq!(
        invalidates(&rec),
        vec![dest, dest, dest2, rect(0, 70, jw, 75)]
    );
    match rec.wait_for(|r| matches!(r, Rec::StreamCreated(0, s) if s.stream_id == 3)) {
        Rec::StreamCreated(_, s) => {
            assert_eq!(s.codec, VideoCodecType::MJPEG);
            assert_eq!(s.dest, dest);
            assert!(s.top_down);
        }
        _ => unreachable!(),
    }

    // Unsupported codec: the report says so.
    disp.send_raw(
        DisplayMsg::STREAM_CREATE.0,
        &stream_create(
            5,
            0,
            VideoCodecType::H264,
            true,
            16,
            16,
            rect(0, 0, 16, 16),
            &[],
        ),
    );
    disp.send_raw(
        DisplayMsg::STREAM_ACTIVATE_REPORT.0,
        &activate_report(5, 7, 10, 1000),
    );
    let r = disp.recv_type(DisplayMsgc::STREAM_REPORT);
    assert_eq!(&r[..8], &[5, 0, 0, 0, 7, 0, 0, 0]);
    assert_eq!(&r[16..24], &[0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);

    disp.send_raw(DisplayMsg::STREAM_DESTROY.0, &3u32.to_le_bytes());
    rec.wait_for(|r| *r == Rec::StreamDestroyed(0, 3));
    disp.send_raw(DisplayMsg::STREAM_DESTROY_ALL.0, &[]);
    rec.wait_for(|r| *r == Rec::StreamDestroyed(0, 5));
    rec.wait_for(|r| *r == Rec::StreamDestroyed(0, 4));
    client.close();
}

#[test]
fn monitors_config() {
    let rec = Recorder::new();
    let (client, _main, mut disp) = connect(&rec);
    let head = Head {
        monitor_id: 0,
        surface_id: 0,
        width: 1024,
        height: 768,
        x: 0,
        y: 0,
        flags: 0,
    };
    let mut w = Writer::new();
    w.u16(1).u16(4);
    for v in [0u32, 0, 1024, 768, 0, 0, 0] {
        w.u32(v);
    }
    disp.send_raw(DisplayMsg::MONITORS_CONFIG.0, &w.into_vec());
    rec.wait_for(|r| *r == Rec::Monitors(0, vec![head], 4));
    // Ignored messages are reported, not fatal.
    disp.send_raw(DisplayMsg::QUALITY_INDICATOR.0, &[1]);
    rec.wait_event(|e| {
        matches!(e, Event::UnknownMessage { channel: ChannelType::DISPLAY, msg_type, .. }
            if *msg_type == DisplayMsg::QUALITY_INDICATOR.0)
    });
    client.close();
}

// --- WAIT_FOR_CHANNELS --------------------------------------------------------

fn wait_for_channels(waits: &[(ChannelType, u8, u64)]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(waits.len() as u8);
    for &(ty, id, serial) in waits {
        w.u8(ty.0).u8(id).u64(serial);
    }
    w.into_vec()
}

fn cursor_move(ch: &mut ServerChannel, x: i16, y: i16) {
    let mut w = Writer::new();
    w.i16(x).i16(y);
    ch.send_raw(CursorMsg::MOVE.0, &w.into_vec());
}

fn marks(rec: &Recorder) -> usize {
    rec.all()
        .iter()
        .filter(|r| matches!(r, Rec::Mark(0)))
        .count()
}

fn position(rec: &Recorder, want: &Rec) -> usize {
    rec.all().iter().position(|r| r == want).unwrap()
}

#[test]
fn wait_for_channels_blocks_until_serial() {
    let srv = MockServer::new().with_channel_caps(ChannelType::DISPLAY, vec![SERVER_CAPS]);
    let rec = Recorder::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(
            &mut main,
            &init(SESSION, false),
            &[chan(ChannelType::DISPLAY, 0), chan(ChannelType::CURSOR, 0)],
        );
        let mut chans = srv.accept_n(2);
        chans.sort_by_key(|c| c.channel_type);
        let cursor = chans.pop().unwrap();
        let disp = chans.pop().unwrap();
        (main, disp, cursor)
    });
    let config = ClientConfig::new().channel_wait_timeout(Duration::from_millis(1500));
    let client =
        Client::connect_with_config(srv.connector(), PASSWORD, rec.handlers(), config).unwrap();
    let (_main, mut disp, mut cursor) = script.join().unwrap();
    assert_eq!(disp.channel_type, ChannelType::DISPLAY);
    assert_eq!(cursor.channel_type, ChannelType::CURSOR);

    // Cursor frame 1 processed.
    cursor_move(&mut cursor, 1, 1);
    rec.wait_for(|r| *r == Rec::CursorMove(1, 1));

    // The display waits for cursor serial 3 before its MARK.
    disp.send_raw(
        BaseMsg::WAIT_FOR_CHANNELS.0,
        &wait_for_channels(&[(ChannelType::CURSOR, 0, 3)]),
    );
    disp.send_raw(DisplayMsg::MARK.0, &[]);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(marks(&rec), 0);
    cursor_move(&mut cursor, 2, 2);
    rec.wait_for(|r| *r == Rec::CursorMove(2, 2));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(marks(&rec), 0);
    cursor_move(&mut cursor, 3, 3);
    rec.wait_for(|r| matches!(r, Rec::Mark(0)));
    assert!(position(&rec, &Rec::CursorMove(3, 3)) < position(&rec, &Rec::Mark(0)));
    rec.wait_event(|e| {
        matches!(
            e,
            Event::WaitForChannels {
                channel: ChannelType::DISPLAY,
                ..
            }
        )
    });

    // A serial already reached, or a channel that is not connected: no
    // wait at all.
    disp.send_raw(
        BaseMsg::WAIT_FOR_CHANNELS.0,
        &wait_for_channels(&[(ChannelType::CURSOR, 0, 2), (ChannelType::DISPLAY, 7, 99)]),
    );
    let start = std::time::Instant::now();
    sync(&mut disp, &rec);
    assert!(start.elapsed() < Duration::from_millis(1000));

    // A serial never reached: the wait times out and processing goes on.
    disp.send_raw(
        BaseMsg::WAIT_FOR_CHANNELS.0,
        &wait_for_channels(&[(ChannelType::CURSOR, 0, 50)]),
    );
    let start = std::time::Instant::now();
    sync(&mut disp, &rec);
    assert!(start.elapsed() >= Duration::from_millis(1400));
    assert!(
        message_errors(&rec)
            .iter()
            .any(|(t, e)| *t == BaseMsg::WAIT_FOR_CHANNELS.0 && e.contains("timed out"))
    );

    // INVAL_ALL_PIXMAPS carries the same waits.
    disp.send_raw(
        DisplayMsg::INVAL_ALL_PIXMAPS.0,
        &wait_for_channels(&[(ChannelType::CURSOR, 0, 4)]),
    );
    disp.send_raw(DisplayMsg::MARK.0, &[]);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(marks(&rec), 3);
    cursor_move(&mut cursor, 4, 4);
    let deadline = std::time::Instant::now() + TIMEOUT;
    while marks(&rec) < 4 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(message_errors(&rec).len(), 1);
    client.close();
}

// --- stream frame timing ----------------------------------------------------

#[test]
fn mjpeg_frames_wait_for_their_time() {
    let rec = Recorder::new();
    let (client, _main, mut disp) = connect(&rec);
    primary(&mut disp);
    let j = fixture("jpeg/rgb.jpg");
    let jp = jpeg::decode(&j).unwrap();
    let (jw, jh) = (jp.width as i32, jp.height as i32);
    let at = |x: i32| rect(x, 0, x + jw, jh);
    disp.send_raw(
        DisplayMsg::STREAM_CREATE.0,
        &stream_create(
            3,
            0,
            VideoCodecType::MJPEG,
            true,
            jp.width,
            jp.height,
            at(0),
            &[],
        ),
    );
    disp.send_raw(
        DisplayMsg::STREAM_ACTIVATE_REPORT.0,
        &activate_report(3, 9, 3, 60_000),
    );
    let frame = |disp: &mut ServerChannel, mm: u32, x: i32| {
        disp.send_raw(
            DisplayMsg::STREAM_DATA_SIZED.0,
            &stream_data_sized(3, mm, jp.width, jp.height, at(x), &j),
        );
    };
    let drawn = |dest: Rect| rec.wait_for(|r| *r == Rec::Invalidate(0, 0, dest));

    // Two early frames: queued, then drawn in order when due.
    let t0 = std::time::Instant::now();
    let now = client.mm_time();
    frame(&mut disp, now.wrapping_add(300), 1);
    frame(&mut disp, now.wrapping_add(500), 2);
    sync(&mut disp, &rec);
    assert!(invalidates(&rec).is_empty(), "drawn early");
    drawn(at(1));
    let e1 = t0.elapsed();
    drawn(at(2));
    let e2 = t0.elapsed();
    assert!(e1 >= Duration::from_millis(250), "{e1:?}");
    assert!(e2 >= Duration::from_millis(450), "{e2:?}");
    assert_eq!(invalidates(&rec), vec![at(1), at(2)]);

    // A late frame is drawn on arrival and counted as a drop.
    frame(&mut disp, client.mm_time().wrapping_sub(100), 3);
    sync(&mut disp, &rec);
    assert_eq!(invalidates(&rec), vec![at(1), at(2), at(3)]);
    let r = disp.recv_type(DisplayMsgc::STREAM_REPORT);
    let u = |i: usize| u32::from_le_bytes(r[i * 4..i * 4 + 4].try_into().unwrap());
    assert_eq!((u(0), u(1), u(2)), (3, 9, now.wrapping_add(300)));
    assert_eq!((u(4), u(5)), (3, 1)); // frames, drops
    assert!((u(6) as i32) < 0); // the last frame was late
    assert_eq!(u(7), u32::MAX); // no audio playing

    // A frame older than the queued one resets the queue (a drop).
    let now = client.mm_time();
    frame(&mut disp, now.wrapping_add(400), 4);
    frame(&mut disp, now.wrapping_add(200), 5);
    drawn(at(5));

    // Destroying the stream cancels its pending frames.
    frame(&mut disp, client.mm_time().wrapping_add(300), 6);
    disp.send_raw(DisplayMsg::STREAM_DESTROY.0, &3u32.to_le_bytes());
    rec.wait_for(|r| *r == Rec::StreamDestroyed(0, 3));
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(invalidates(&rec), vec![at(1), at(2), at(3), at(5)]);
    assert!(
        message_errors(&rec).is_empty(),
        "{:?}",
        message_errors(&rec)
    );
    // Frames 4, 5 and 6, frame 4 dropped by the reset.
    let r = disp.recv_type(DisplayMsgc::STREAM_REPORT);
    let u = |i: usize| u32::from_le_bytes(r[i * 4..i * 4 + 4].try_into().unwrap());
    assert_eq!((u(4), u(5)), (3, 1));
    client.close();
}

/// Audio handler reporting a configurable output delay (0: unknown).
struct Delay(Arc<Recorder>, std::sync::atomic::AtomicU32);

impl spice::handler::AudioHandler for Delay {
    fn playback_latency(&self, latency_ms: u32) {
        self.0.push(Rec::Other(format!("latency {latency_ms}")));
    }
    fn playback_delay(&self) -> Option<u32> {
        let d = self.1.load(std::sync::atomic::Ordering::SeqCst);
        (d != 0).then_some(d)
    }
}

#[test]
fn stream_report_audio_delay() {
    use spice::wire::consts::{AudioFmt, PlaybackMsg};
    let srv = MockServer::new().with_channel_caps(ChannelType::DISPLAY, vec![SERVER_CAPS]);
    let rec = Recorder::new();
    let audio = Arc::new(Delay(rec.clone(), 0.into()));
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(
            &mut main,
            &init(SESSION, false),
            &[
                chan(ChannelType::DISPLAY, 0),
                chan(ChannelType::PLAYBACK, 0),
            ],
        );
        let mut chans = srv.accept_n(2);
        chans.sort_by_key(|c| c.channel_type);
        let pb = chans.pop().unwrap();
        let disp = chans.pop().unwrap();
        (main, disp, pb)
    });
    let handlers = rec.handlers().with_audio(audio.clone());
    let client = Client::connect(srv.connector(), PASSWORD, handlers).unwrap();
    let (_main, mut disp, mut pb) = script.join().unwrap();
    assert_eq!(pb.channel_type, ChannelType::PLAYBACK);
    primary(&mut disp);
    let j = fixture("jpeg/rgb.jpg");
    let jp = jpeg::decode(&j).unwrap();
    disp.send_raw(
        DisplayMsg::STREAM_CREATE.0,
        &stream_create(
            1,
            0,
            VideoCodecType::MJPEG,
            true,
            jp.width,
            jp.height,
            rect(0, 0, jp.width as i32, jp.height as i32),
            &[],
        ),
    );
    disp.send_raw(
        DisplayMsg::STREAM_ACTIVATE_REPORT.0,
        &activate_report(1, 1, 1, 60_000),
    );
    let report = |disp: &mut ServerChannel| {
        disp.send_raw(
            DisplayMsg::STREAM_DATA.0,
            &stream_data(1, client.mm_time(), &j),
        );
        let r = disp.recv_type(DisplayMsgc::STREAM_REPORT);
        u32::from_le_bytes(r[28..32].try_into().unwrap())
    };
    // No playback yet.
    assert_eq!(report(&mut disp), u32::MAX);

    // Playing: the server latency, or the handler's delay when it knows.
    let mut w = Writer::new();
    w.u32(2).u16(AudioFmt::S16.0).u32(48_000).u32(0);
    pb.send_raw(PlaybackMsg::START.0, &w.into_vec());
    pb.send_raw(PlaybackMsg::LATENCY.0, &150u32.to_le_bytes());
    rec.wait_for(|r| *r == Rec::Other("latency 150".into()));
    assert_eq!(report(&mut disp), 150);
    audio.1.store(42, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(report(&mut disp), 42);

    // Stopped: unknown again.
    pb.send_raw(PlaybackMsg::STOP.0, &[]);
    pb.send_raw(PlaybackMsg::LATENCY.0, &160u32.to_le_bytes());
    rec.wait_for(|r| *r == Rec::Other("latency 160".into()));
    assert_eq!(report(&mut disp), u32::MAX);
    client.close();
}

// --- built-in video codecs --------------------------------------------------

/// The frames of a `testdata/video` clip: 12 frames, key frames at 0 and 6.
///
/// Made with ffmpeg / libvpx in spice-server's realtime configuration
/// (`-c:v libvpx -b:v 400k -qmin 10 -error-resilient 1 -lag-in-frames 0
/// -deadline realtime -cpu-used 4 -g 6 -auto-alt-ref 0` on `testsrc2`; the
/// odd clip scaled to 97x61), one IVF frame per file. `last.yuv` is
/// ffmpeg's decode of the last frame (I420), `last.bgra` (even clip) its
/// BT.601 limited-range conversion with nearest chroma.
#[cfg(feature = "vp8")]
fn clip(name: &str) -> Vec<Vec<u8>> {
    (0..12)
        .map(|i| fixture(&format!("video/{name}/{i:03}.bin")))
        .collect()
}

/// BGR of an I420 picture, BT.601 limited range, nearest chroma (float).
#[cfg(feature = "vp8")]
fn i420_to_bgr(yuv: &[u8], w: usize, h: usize) -> Vec<[u8; 3]> {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (y, rest) = yuv.split_at(w * h);
    let (u, v) = rest.split_at(cw * ch);
    let mut out = Vec::new();
    for r in 0..h {
        for c in 0..w {
            let l = (f64::from(y[r * w + c]) - 16.0) * 255.0 / 219.0;
            let d = (f64::from(u[(r / 2) * cw + c / 2]) - 128.0) * 255.0 / 224.0;
            let e = (f64::from(v[(r / 2) * cw + c / 2]) - 128.0) * 255.0 / 224.0;
            let q = |x: f64| x.round().clamp(0.0, 255.0) as u8;
            out.push([
                q(l + 1.772 * d),
                q(l - 0.344_136 * d - 0.714_136 * e),
                q(l + 1.402 * e),
            ]);
        }
    }
    out
}

/// PSNR (dB) of the `w`x`h` area of `p` at `(x0, y0)` against `want`.
#[cfg(feature = "vp8")]
fn psnr(p: &Pixmap, x0: u32, y0: u32, w: u32, h: u32, want: &[[u8; 3]]) -> f64 {
    let mut se = 0.0;
    for y in 0..h {
        for x in 0..w {
            let px = &p.row(y0 + y)[(x0 + x) as usize * 4..][..4];
            assert_eq!(px[3], 0xff);
            let r = want[(y * w + x) as usize];
            for i in 0..3 {
                se += (f64::from(px[i]) - f64::from(r[i])).powi(2);
            }
        }
    }
    if se == 0.0 {
        return 99.0;
    }
    10.0 * (255.0f64.powi(2) * f64::from(w * h * 3) / se).log10()
}

#[cfg(feature = "vp8")]
fn wait_invalidates(rec: &Recorder, n: usize) {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while invalidates(rec).len() < n {
        assert!(std::time::Instant::now() < deadline, "frames not drawn");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(feature = "vp8")]
#[test]
fn vp8_streams_are_decoded() {
    let rec = Recorder::new();
    let (client, _main, mut disp) = connect(&rec);
    primary(&mut disp);

    // Odd size, top-down, frames ahead of time (queued decoded), reports.
    let (w, h) = (97, 61);
    let dest = rect(5, 7, 5 + w, 7 + h);
    disp.send_raw(
        DisplayMsg::STREAM_CREATE.0,
        &stream_create(
            1,
            0,
            VideoCodecType::VP8,
            true,
            w as u32,
            h as u32,
            dest,
            &[],
        ),
    );
    disp.send_raw(
        DisplayMsg::STREAM_ACTIVATE_REPORT.0,
        &activate_report(1, 9, 13, 60_000),
    );
    let mm = client.mm_time().wrapping_add(300);
    for (i, f) in clip("vp8-odd").iter().enumerate() {
        disp.send_raw(
            DisplayMsg::STREAM_DATA.0,
            &stream_data(1, mm + i as u32 * 10, f),
        );
    }
    // A corrupt frame: reported, counted as dropped, the channel goes on.
    disp.send_raw(
        DisplayMsg::STREAM_DATA.0,
        &stream_data(1, mm + 200, &[0x50, 0x01, 0x00, 0x9d]),
    );
    let r = disp.recv_type(DisplayMsgc::STREAM_REPORT);
    let u = |i: usize| u32::from_le_bytes(r[i * 4..i * 4 + 4].try_into().unwrap());
    assert_eq!((u(0), u(1), u(2), u(3)), (1, 9, mm, mm + 200));
    assert_eq!((u(4), u(5)), (13, 1)); // frames, drops
    wait_invalidates(&rec, 12);
    let errors = message_errors(&rec);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].0, DisplayMsg::STREAM_DATA.0);
    assert!(errors[0].1.contains("vp8"), "{errors:?}");
    let want = i420_to_bgr(&fixture("video/vp8-odd/last.yuv"), 97, 61);
    let surf = client.display_surface(0, 0).unwrap();
    let db = psnr(&surf, 5, 7, 97, 61, &want);
    assert!(db > 45.0, "odd clip: {db:.1} dB");
    assert!(invalidates(&rec).iter().all(|r| *r == dest));
    disp.send_raw(DisplayMsg::STREAM_DESTROY.0, &1u32.to_le_bytes());
    rec.wait_for(|r| *r == Rec::StreamDestroyed(0, 1));

    // Even size, bottom-up, late frames (drawn on arrival).
    let (w, h) = (64, 48);
    let dest = rect(32, 24, 32 + w, 24 + h);
    disp.send_raw(
        DisplayMsg::STREAM_CREATE.0,
        &stream_create(
            2,
            0,
            VideoCodecType::VP8,
            false,
            w as u32,
            h as u32,
            dest,
            &[],
        ),
    );
    for f in clip("vp8-even") {
        disp.send_raw(DisplayMsg::STREAM_DATA.0, &stream_data(2, 0, &f));
    }
    sync(&mut disp, &rec);
    assert_eq!(message_errors(&rec).len(), 1);
    let bgra = fixture("video/vp8-even/last.bgra");
    let want: Vec<[u8; 3]> = (0..48)
        .rev()
        .flat_map(|y| bgra[y * 64 * 4..][..64 * 4].as_chunks::<4>().0.to_vec())
        .map(|p| [p[0], p[1], p[2]])
        .collect();
    let surf = client.display_surface(0, 0).unwrap();
    let db = psnr(&surf, 32, 24, 64, 48, &want);
    assert!(db > 45.0, "even clip: {db:.1} dB");

    // Each stream has its own decoder: a re-created stream starts afresh,
    // so an inter frame first is an error; its next key frame decodes.
    let even = clip("vp8-even");
    disp.send_raw(
        DisplayMsg::STREAM_CREATE.0,
        &stream_create(2, 0, VideoCodecType::VP8, true, 64, 48, dest, &[]),
    );
    disp.send_raw(DisplayMsg::STREAM_DATA.0, &stream_data(2, 0, &even[7]));
    disp.send_raw(DisplayMsg::STREAM_DATA.0, &stream_data(2, 0, &even[6]));
    let before = invalidates(&rec).len();
    sync(&mut disp, &rec);
    assert_eq!(message_errors(&rec).len(), 2);
    assert_eq!(invalidates(&rec).len(), before + 1);
    client.close();
}

/// A display handler that takes VP8 frames undecoded.
#[derive(Default)]
struct PassVp8(std::sync::Mutex<Vec<(u32, usize)>>);

impl DisplayHandler for PassVp8 {
    fn video_codec_supported(&self, codec: VideoCodecType) -> bool {
        codec == VideoCodecType::VP8
    }
    fn stream_frame(&self, _display: u8, frame: &spice::handler::StreamFrame<'_>) -> bool {
        self.0
            .lock()
            .unwrap()
            .push((frame.stream_id, frame.data.len()));
        true
    }
}

#[test]
fn embedder_codec_overrides_builtin() {
    let pass = Arc::new(PassVp8::default());
    let (client, _main, mut disp) = connect_display_main(
        Handlers::new().with_display(pass.clone()),
        ClientConfig::new(),
    );
    assert!(disp.client_has_cap(10));
    assert_eq!(
        disp.expect(DisplayMsgc::PREFERRED_VIDEO_CODEC_TYPE),
        [2, 2, 1]
    );
    disp.send_raw(
        DisplayMsg::SURFACE_CREATE.0,
        &surface_create(0, W, H, SurfaceFmt::FMT_32_XRGB, true),
    );
    disp.send_raw(
        DisplayMsg::STREAM_CREATE.0,
        &stream_create(1, 0, VideoCodecType::VP8, true, 4, 4, rect(0, 0, 4, 4), &[]),
    );
    // Not a valid VP8 frame: passed through as is, never decoded.
    disp.send_raw(DisplayMsg::STREAM_DATA.0, &stream_data(1, 0, &[1, 2, 3]));
    let deadline = std::time::Instant::now() + TIMEOUT;
    while pass.0.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "frame not passed");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(*pass.0.lock().unwrap(), [(1, 3)]);
    let surf = client.display_surface(0, 0).unwrap();
    assert!(
        surf.row(0)[..16]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == if i % 4 == 3 { 0xff } else { 0 })
    );
    client.close();
}
