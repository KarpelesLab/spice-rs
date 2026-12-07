//! Valid (or nearly valid) starting inputs for each driver in `drivers.rs`,
//! built from `testdata/` fixtures and hand-assembled messages. Used as the
//! mutation base of the robustness sweep and written out as the initial
//! fuzz corpus (`SPICE_FUZZ_WRITE_SEEDS=<dir>`).

use std::sync::OnceLock;

use purecrypto::bignum::BoxedUint;
use purecrypto::rng::OsRng;
use purecrypto::rsa::BoxedRsaPrivateKey;
use spice::agent::{AgentMessage, Caps as AgentCaps, ClipboardFormat, ClipboardSelection};
use spice::wire::Writer;
use spice::wire::consts::{ImageFlags, ImageType};
use spice::wire::header::Framing;

fn fixture(path: &str) -> Vec<u8> {
    std::fs::read(format!("{}/testdata/{path}", env!("CARGO_MANIFEST_DIR")))
        .unwrap_or_else(|e| panic!("testdata/{path}: {e}"))
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

/// `u16` length-prefixed record.
fn rec(out: &mut Vec<u8>, head: &[u8], body: &[u8]) {
    out.extend_from_slice(head);
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
}

/// Seeds for driver `name`.
pub fn seeds(name: &str) -> Vec<Vec<u8>> {
    match name {
        "frame_header" => frame_header(),
        "link_reply" => link_reply(),
        "msg_display" => (100u16..=330)
            .map(|t| cat(&[&t.to_le_bytes(), &[0u8; 64]]))
            .collect(),
        "msg_main" => (101u16..=130)
            .map(|t| cat(&[&t.to_le_bytes(), &[0u8; 48]]))
            .chain(std::iter::once(cat(&[
                &103u16.to_le_bytes(),
                &[
                    1, 0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 10, 0, 0, 0, 0, 0,
                    0, 0,
                ],
                &[0, 0, 0x10, 0],
            ])))
            .collect(),
        "msg_channels" => {
            let mut v = Vec::new();
            for ch in 0u8..6 {
                for t in (1u16..=12).chain(101..=112) {
                    v.push(cat(&[&[ch], &t.to_le_bytes(), &[0u8; 24]]));
                }
            }
            v
        }
        "image_decode" => image_decode(),
        "codec_quic" => ["test1", "test2", "test3", "test4"]
            .iter()
            .map(|n| fixture(&format!("quic/{n}.quic")))
            .collect(),
        "codec_lz" => lz_fixtures()
            .into_iter()
            .map(|d| cat(&[&[2], &d]))
            .collect(),
        "codec_glz" => codec_glz(),
        "codec_lz4" => codec_lz4(),
        "codec_jpeg" => jpeg_fixtures(),
        "codec_bitmap" => codec_bitmap(),
        "agent_stream" => agent_stream(),
        "cursor" => cursor(),
        "canvas_ops" => canvas_ops(),
        // Config byte (48 kHz stereo, or 16 kHz mono) + packets.
        "codec_opus" => ["music_celt", "speech_hybrid", "speech_silk"]
            .iter()
            .flat_map(|n| {
                let p = fixture(&format!("opus/{n}.pkts"));
                [cat(&[&[4], &p]), cat(&[&[10], &p])]
            })
            .collect(),
        _ => panic!("no driver {name}"),
    }
}

fn frame_header() -> Vec<Vec<u8>> {
    let full = Framing::new(false);
    let mini = Framing::new(true);
    let ping = cat(&[&7u32.to_le_bytes(), &9u64.to_le_bytes(), &[0xab; 20]]);
    let mut v = vec![
        cat(&[&[0], &full.encode(1, 4, &ping).unwrap()]),
        cat(&[&[1], &mini.encode(0, 4, &ping).unwrap()]),
        cat(&[
            &[3],
            &mini.encode(0, 3, &[1, 0, 0, 0, 2, 0, 0, 0]).unwrap(),
            &mini.encode(0, 5, &[]).unwrap(),
        ]),
    ];
    // A full-header frame with a sub-message list: main body, then
    // sub-message (type, size, body), then the list (count, offsets).
    let main = [0x11u8; 8];
    let sub_off = main.len() as u32;
    let mut body = main.to_vec();
    body.extend_from_slice(&3u16.to_le_bytes()); // SET_ACK
    body.extend_from_slice(&8u32.to_le_bytes());
    body.extend_from_slice(&[1, 0, 0, 0, 4, 0, 0, 0]);
    let list = body.len() as u32;
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&sub_off.to_le_bytes());
    let mut hdr = Vec::new();
    hdr.extend_from_slice(&2u64.to_le_bytes());
    hdr.extend_from_slice(&101u16.to_le_bytes());
    hdr.extend_from_slice(&(body.len() as u32).to_le_bytes());
    hdr.extend_from_slice(&list.to_le_bytes());
    v.push(cat(&[&[0], &hdr, &body]));
    // The same as SPICE_MSG_LIST.
    hdr[8..10].copy_from_slice(&8u16.to_le_bytes());
    v.push(cat(&[&[0], &hdr, &body]));
    v
}

/// A real 1024-bit SPKI, so the seed reaches ticket encryption.
fn spki() -> &'static [u8] {
    static SPKI: OnceLock<Vec<u8>> = OnceLock::new();
    SPKI.get_or_init(|| {
        BoxedRsaPrivateKey::generate(1024, BoxedUint::from_u64(65537), &mut OsRng, 12)
            .public_key()
            .to_spki_der()
    })
}

fn link_reply() -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for (common, channel) in [(vec![0b1011u32], vec![0xffu32]), (vec![], vec![])] {
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(spki());
        body.extend_from_slice(&(common.len() as u32).to_le_bytes());
        body.extend_from_slice(&(channel.len() as u32).to_le_bytes());
        body.extend_from_slice(&(4 + 162 + 12u32).to_le_bytes());
        for c in common.iter().chain(&channel) {
            body.extend_from_slice(&c.to_le_bytes());
        }
        let mut s = b"REDQ".to_vec();
        s.extend_from_slice(&2u32.to_le_bytes());
        s.extend_from_slice(&2u32.to_le_bytes());
        s.extend_from_slice(&(body.len() as u32).to_le_bytes());
        s.extend_from_slice(&body);
        s.extend_from_slice(&0u32.to_le_bytes());
        v.push(cat(&[&[2], &s]));
        v.push(cat(&[&[3], &s]));
    }
    v
}

fn lz_fixtures() -> Vec<Vec<u8>> {
    [
        "a8", "plt1_be", "plt1_le", "plt4_be", "plt4_le", "plt8", "rgb16", "rgb24", "rgb32",
        "rgba", "xxxa",
    ]
    .iter()
    .map(|n| fixture(&format!("lz/{n}.lz")))
    .collect()
}

fn jpeg_fixtures() -> Vec<Vec<u8>> {
    [
        "gray",
        "nodht",
        "odd17x9",
        "optimize",
        "progressive",
        "restart",
        "rgb",
        "ycc420",
        "ycc422",
        "ycc440",
        "ycc444",
    ]
    .iter()
    .map(|n| fixture(&format!("jpeg/{n}.jpg")))
    .collect()
}

/// A GLZ `RGB32` stream of `n` literal pixels on one row, image id `id`.
fn glz_stream(id: u64, n: u32) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(&0x2020_5a4cu32.to_be_bytes());
    d.extend_from_slice(&0x0001_0001u32.to_be_bytes());
    d.push(8 | 0x10);
    for v in [n, 1, n * 4] {
        d.extend_from_slice(&v.to_be_bytes());
    }
    d.extend_from_slice(&id.to_be_bytes());
    d.extend_from_slice(&0u32.to_be_bytes());
    let mut left = n;
    while left > 0 {
        let run = left.min(32);
        d.push(run as u8 - 1);
        for i in 0..run {
            d.extend_from_slice(&[i as u8, 2, 3]);
        }
        left -= run;
    }
    d
}

fn zlib(data: &[u8]) -> Vec<u8> {
    compcol::vec::compress_to_vec::<compcol::zlib::Zlib>(data).unwrap()
}

fn codec_glz() -> Vec<Vec<u8>> {
    let mut s = 4096u16.to_le_bytes().to_vec();
    rec(&mut s, &[0], &glz_stream(0, 5));
    rec(&mut s, &[0], &glz_stream(1, 40));
    let g = glz_stream(2, 7);
    let z = zlib(&g);
    let mut zp = Vec::new();
    zp.extend_from_slice(&(g.len() as u32).to_le_bytes());
    zp.extend_from_slice(&(z.len() as u32).to_le_bytes());
    zp.extend_from_slice(&z);
    rec(&mut s, &[2], &zp);
    rec(&mut s, &[3], &[]);
    rec(&mut s, &[0], &glz_stream(0, 3));
    vec![s]
}

fn lz4_payload(format: u8, raw: &[u8]) -> Vec<u8> {
    let mut blk = Vec::new();
    compcol::lz4::block::encode_block_level_dict(&[], raw, &mut blk, 9);
    let mut p = vec![1u8, format];
    p.extend_from_slice(&(blk.len() as u32).to_be_bytes());
    p.extend_from_slice(&blk);
    p
}

fn codec_lz4() -> Vec<Vec<u8>> {
    // (format, bytes per pixel): 16, 24, 32-bit and RGBA.
    [(6u8, 2usize), (7, 3), (8, 4), (9, 4)]
        .iter()
        .map(|&(f, bpp)| {
            let raw: Vec<u8> = (0..4 * 3 * bpp).map(|i| (i * 7) as u8).collect();
            cat(&[
                &4u16.to_le_bytes(),
                &3u16.to_le_bytes(),
                &lz4_payload(f, &raw),
            ])
        })
        .collect()
}

fn codec_bitmap() -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for fmt in 1u8..=10 {
        let mut s = vec![fmt, 1];
        s.extend_from_slice(&5u16.to_le_bytes());
        s.extend_from_slice(&3u16.to_le_bytes());
        s.extend_from_slice(&20u16.to_le_bytes());
        s.push(16);
        s.extend((0..60u8).map(|i| i.wrapping_mul(37)));
        v.push(s);
    }
    v.push(zlib(&[0x5a; 128]));
    v
}

/// Message body with `OFF` junk bytes before the image descriptor.
const OFF: u8 = 5;

fn image(id: u64, ty: ImageType, flags: ImageFlags, w: u32, h: u32) -> Writer {
    let mut wr = Writer::new();
    wr.bytes(&[0xee; OFF as usize]);
    wr.u64(id).u8(ty.0).u8(flags.0).u32(w).u32(h);
    wr
}

fn binary(id: u64, ty: ImageType, w: u32, h: u32, data: &[u8]) -> Vec<u8> {
    let mut wr = image(id, ty, ImageFlags::CACHE_ME, w, h);
    wr.u32(data.len() as u32).bytes(data);
    wr.into_vec()
}

fn image_decode() -> Vec<Vec<u8>> {
    let quic = fixture("quic/test2.quic");
    let qh = spice::codec::quic::header(&quic).unwrap();
    let lz = fixture("lz/rgb24.lz");
    let lh = spice::codec::lz::header(&lz).unwrap();
    let plt = fixture("lz/plt8.lz");
    let ph = spice::codec::lz::header(&plt).unwrap();
    let jpg = fixture("jpeg/odd17x9.jpg");
    let glz = glz_stream(0, 5);

    // BITMAP 8bpp with an inline palette (pointer to the end of the body).
    let mut bm = image(1, ImageType::BITMAP, ImageFlags::CACHE_ME, 3, 2);
    bm.u8(5).u8(1).u32(3).u32(2).u32(4);
    let pal_at = bm.len();
    bm.u32(0).bytes(&[0, 1, 2, 3, 4, 5, 6, 7]);
    let pos = bm.len() as u32;
    bm.u64(77).u16(8);
    for i in 0..8u32 {
        bm.u32(i * 0x0020_2020);
    }
    bm.patch_u32(pal_at, pos);
    let bm = bm.into_vec();

    // LZ_PLT reusing the cached palette.
    let mut lp = image(
        4,
        ImageType::LZ_PLT,
        ImageFlags::CACHE_ME,
        ph.width,
        ph.height,
    );
    lp.u8(2).u32(plt.len() as u32).u64(77).bytes(&plt);
    let lp = lp.into_vec();

    let cache = image(1, ImageType::FROM_CACHE, ImageFlags(0), 0, 0).into_vec();
    let mut surf = image(0, ImageType::SURFACE, ImageFlags(0), 0, 0);
    surf.u32(0);
    let surf = surf.into_vec();

    let lz4 = lz4_payload(8, &[9; 4 * 2 * 4]);
    let z = zlib(&glz);
    let mut zg = image(12, ImageType::ZLIB_GLZ_RGB, ImageFlags::CACHE_ME, 5, 1);
    zg.u32(glz.len() as u32).u32(z.len() as u32).bytes(&z);

    let bodies = [
        bm,
        lp,
        binary(2, ImageType::QUIC, qh.width, qh.height, &quic),
        binary(3, ImageType::LZ_RGB, lh.width, lh.height, &lz),
        binary(5, ImageType::GLZ_RGB, 5, 1, &glz),
        zg.into_vec(),
        binary(6, ImageType::JPEG, 17, 9, &jpg),
        binary(7, ImageType::LZ4, 4, 2, &lz4),
        cache,
        surf,
    ];
    let mut all = 0x1000u16.to_le_bytes().to_vec();
    all.extend_from_slice(&0x1000u16.to_le_bytes());
    let mut v = Vec::new();
    for body in &bodies {
        let mut s = all[..4].to_vec();
        rec(&mut s, &[0, OFF], body);
        v.push(s);
        rec(&mut all, &[0, OFF], body);
    }
    rec(&mut all, &[0xf1, 0], &[]);
    rec(&mut all, &[0, OFF], &bodies[8]);
    v.push(all);
    v
}

fn agent_stream() -> Vec<Vec<u8>> {
    let caps = AgentCaps::client_default();
    let msgs = [
        AgentMessage::ClipboardGrab {
            selection: ClipboardSelection::CLIPBOARD,
            serial: None,
            formats: vec![ClipboardFormat::UTF8_TEXT],
        },
        AgentMessage::Clipboard {
            selection: ClipboardSelection::CLIPBOARD,
            format: ClipboardFormat::UTF8_TEXT,
            data: b"hello".to_vec(),
        },
        AgentMessage::AnnounceCapabilities {
            request: true,
            caps: caps.clone(),
        },
        AgentMessage::MaxClipboard { max: 4096 },
        AgentMessage::ClientDisconnected,
    ];
    let mut stream = Vec::new();
    for m in &msgs {
        stream.extend_from_slice(&m.encode(&caps).unwrap());
    }
    let mut v = Vec::new();
    for chunk in [7usize, 20, 255] {
        let mut s = caps.words()[0].to_le_bytes().to_vec();
        s.extend_from_slice(&0u16.to_le_bytes());
        for c in stream.chunks(chunk) {
            s.push(c.len() as u8);
            s.extend_from_slice(c);
        }
        v.push(s);
    }
    v
}

fn cursor_header(w: &mut Writer, unique: u64, ty: u8, wd: u16, ht: u16) {
    w.u64(unique).u8(ty).u16(wd).u16(ht).u16(1).u16(1);
}

fn cursor() -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    // (type, data length for 4x4): ALPHA, MONO, COLOR4, COLOR8, COLOR16,
    // COLOR24, COLOR32.
    for (ty, len) in [
        (0u8, 64usize),
        (1, 8),
        (2, 8 + 64 + 4),
        (3, 16 + 1024 + 4),
        (4, 32 + 4),
        (5, 48 + 4),
        (6, 64 + 4),
    ] {
        let data: Vec<u8> = (0..len).map(|i| (i * 13) as u8).collect();
        let mut s = vec![16u8, 64];
        // INIT (101) caching it, SET (103) from cache, INVAL_ONE, raw decode.
        let mut init = Writer::new();
        init.i16(3).i16(4).u16(0).u16(0).u8(1).u16(2);
        cursor_header(&mut init, 9, ty, 4, 4);
        init.bytes(&data);
        rec(&mut s, &[1], init.as_slice());
        let mut set = Writer::new();
        set.i16(1).i16(1).u8(1).u16(4);
        cursor_header(&mut set, 9, ty, 4, 4);
        rec(&mut s, &[3], set.as_slice());
        rec(&mut s, &[7], &9u64.to_le_bytes());
        let mut raw = Writer::new();
        cursor_header(&mut raw, 1, ty, 4, 4);
        raw.bytes(&data);
        rec(&mut s, &[0], raw.as_slice());
        v.push(s);
    }
    v
}

fn canvas_ops() -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for op in 0u8..20 {
        let mut s = vec![op, 0];
        s.extend((0..120u8).map(|i| i.wrapping_mul(29).wrapping_add(op) % 23));
        s.extend_from_slice(&[op | 0x80, 0]);
        s.extend((0..120u8).map(|i| i.wrapping_mul(17) % 11));
        v.push(s);
    }
    v
}
