//! Cursor channel runtime against the mock server.

mod common;

use common::*;
use spice::client::Client;
use spice::handler::{CursorImage, Event};
use spice::pixmap::Pixmap;
use spice::wire::consts::{ChannelType, CursorFlags, CursorMsg, CursorType};
use spice::wire::writer::Writer;

/// Returns the client, then the main and cursor server channels (keep
/// main alive: dropping it ends the session).
fn connect(
    srv: &MockServer,
    rec: &std::sync::Arc<Recorder>,
) -> (Client, ServerChannel, ServerChannel) {
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(&mut main, &init(5, false), &[chan(ChannelType::CURSOR, 0)]);
        let cursor = srv.accept();
        assert_eq!(cursor.channel_type, ChannelType::CURSOR);
        (main, cursor)
    });
    let client = Client::connect(srv.connector(), PASSWORD, rec.handlers()).unwrap();
    let (main, cursor) = script.join().unwrap();
    (client, main, cursor)
}

/// A `Cursor` structure: flags, then (unless `NONE`) header and data.
fn cursor(w: &mut Writer, flags: CursorFlags, shape: Option<(u64, CursorType, u16, u16, &[u8])>) {
    w.u16(flags.0);
    if let Some((unique, ty, width, height, data)) = shape {
        w.u64(unique).u8(ty.0).u16(width).u16(height).u16(1).u16(0);
        w.bytes(data);
    }
}

fn set(
    ch: &mut ServerChannel,
    visible: bool,
    flags: CursorFlags,
    shape: Option<(u64, CursorType, u16, u16, &[u8])>,
) {
    let mut w = Writer::new();
    w.i16(3).i16(4).u8(visible as u8);
    cursor(&mut w, flags, shape);
    ch.send_raw(CursorMsg::SET.0, &w.into_vec());
}

fn from_cache(ch: &mut ServerChannel, unique: u64) {
    set(
        ch,
        true,
        CursorFlags::FROM_CACHE,
        Some((unique, CursorType::ALPHA, 2, 1, &[])),
    );
}

fn mv(ch: &mut ServerChannel, x: i16, y: i16) {
    let mut w = Writer::new();
    w.i16(x).i16(y);
    ch.send_raw(CursorMsg::MOVE.0, &w.into_vec());
}

const ALPHA: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

fn alpha_image() -> CursorImage {
    let mut p = Pixmap::new(2, 1).unwrap();
    p.data.copy_from_slice(&ALPHA);
    CursorImage {
        hot_x: 1,
        hot_y: 0,
        pixels: p,
    }
}

/// MONO 8x1, AND = 0, XOR = 1: opaque white.
fn mono_image() -> CursorImage {
    let mut p = Pixmap::new(8, 1).unwrap();
    p.data.fill(0xff);
    CursorImage {
        hot_x: 1,
        hot_y: 0,
        pixels: p,
    }
}

fn cursor_recs(rec: &Recorder) -> Vec<Rec> {
    rec.all()
        .into_iter()
        .filter(|r| !matches!(r, Rec::Event(_)))
        .collect()
}

fn message_errors(rec: &Recorder) -> usize {
    rec.events()
        .iter()
        .filter(
            |e| matches!(e, Event::MessageError { channel, .. } if *channel == ChannelType::CURSOR),
        )
        .count()
}

#[test]
fn cursor_messages_and_cache() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, _main, mut ch) = connect(&srv, &rec);
    assert!(client.channels().contains(&(ChannelType::CURSOR, 0)));

    // INIT: position, trail, then a cached ALPHA shape.
    let mut w = Writer::new();
    w.i16(10).i16(20).u16(0).u16(0).u8(1);
    cursor(
        &mut w,
        CursorFlags::CACHE_ME,
        Some((7, CursorType::ALPHA, 2, 1, &ALPHA)),
    );
    ch.send_raw(CursorMsg::INIT.0, &w.into_vec());
    // From the cache.
    from_cache(&mut ch, 7);
    // Miss: error, previous cursor kept (no handler call).
    from_cache(&mut ch, 99);
    // Invisible SET still caches.
    set(
        &mut ch,
        false,
        CursorFlags::CACHE_ME,
        Some((8, CursorType::MONO, 8, 1, &[0x00, 0xff])),
    );
    from_cache(&mut ch, 8);
    // No shape: hide.
    set(&mut ch, true, CursorFlags::NONE, None);
    mv(&mut ch, -1, 5);
    ch.send_raw(CursorMsg::HIDE.0, &[]);
    ch.send_raw(CursorMsg::TRAIL.0, &[3, 0, 40, 0]);
    // INVAL_ONE drops 8 only.
    ch.send_raw(CursorMsg::INVAL_ONE.0, &8u64.to_le_bytes());
    from_cache(&mut ch, 8);
    from_cache(&mut ch, 7);
    // INVAL_ALL drops everything.
    ch.send_raw(CursorMsg::INVAL_ALL.0, &[]);
    from_cache(&mut ch, 7);
    // RESET drops the cache too.
    set(
        &mut ch,
        true,
        CursorFlags::CACHE_ME,
        Some((9, CursorType::MONO, 8, 1, &[0x00, 0xff])),
    );
    ch.send_raw(CursorMsg::RESET.0, &[]);
    from_cache(&mut ch, 9);
    // Undecodable shape (truncated ALPHA): error, channel stays up.
    set(
        &mut ch,
        true,
        CursorFlags::EMPTY,
        Some((10, CursorType::ALPHA, 2, 1, &ALPHA[..5])),
    );
    // Truncated message and unknown type.
    ch.send_raw(CursorMsg::MOVE.0, &[1]);
    ch.send_raw(150, &[1, 2]);
    mv(&mut ch, 999, 999);

    rec.wait_for(|r| *r == Rec::CursorMove(999, 999));
    assert_eq!(
        cursor_recs(&rec),
        vec![
            Rec::CursorMove(10, 20),
            Rec::CursorSet(alpha_image()),
            Rec::CursorSet(alpha_image()),
            Rec::CursorHide,
            Rec::CursorSet(mono_image()),
            Rec::CursorHide,
            Rec::CursorMove(-1, 5),
            Rec::CursorHide,
            Rec::CursorSet(alpha_image()),
            Rec::CursorSet(mono_image()),
            Rec::CursorReset,
            Rec::CursorMove(999, 999),
        ]
    );
    let ev = rec.events();
    assert!(ev.contains(&Event::CursorTrail {
        length: 0,
        frequency: 0
    }));
    assert!(ev.contains(&Event::CursorTrail {
        length: 3,
        frequency: 40
    }));
    assert!(ev.contains(&Event::UnknownMessage {
        channel: ChannelType::CURSOR,
        id: 0,
        msg_type: 150,
        size: 2
    }));
    // Misses for 99, 8 (after INVAL_ONE), 7 (after INVAL_ALL), 9 (after
    // RESET); the truncated shape; the truncated MOVE.
    assert_eq!(message_errors(&rec), 6);
    assert!(client.channels().contains(&(ChannelType::CURSOR, 0)));
    client.close();
}

#[test]
fn init_hidden_or_from_cache_miss() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, _main, mut ch) = connect(&srv, &rec);

    // Invisible INIT with a shape: hidden.
    let mut w = Writer::new();
    w.i16(0).i16(0).u16(0).u16(0).u8(0);
    cursor(
        &mut w,
        CursorFlags::CACHE_ME,
        Some((1, CursorType::ALPHA, 2, 1, &ALPHA)),
    );
    ch.send_raw(CursorMsg::INIT.0, &w.into_vec());
    // A second INIT clears the cache first, so FROM_CACHE misses.
    let mut w = Writer::new();
    w.i16(1).i16(1).u16(0).u16(0).u8(1);
    cursor(
        &mut w,
        CursorFlags::FROM_CACHE,
        Some((1, CursorType::ALPHA, 2, 1, &[])),
    );
    ch.send_raw(CursorMsg::INIT.0, &w.into_vec());
    mv(&mut ch, 7, 7);

    rec.wait_for(|r| *r == Rec::CursorMove(7, 7));
    assert_eq!(
        cursor_recs(&rec),
        vec![
            Rec::CursorMove(0, 0),
            Rec::CursorHide,
            Rec::CursorMove(1, 1),
            Rec::CursorMove(7, 7),
        ]
    );
    assert_eq!(message_errors(&rec), 1);
    client.close();
}
