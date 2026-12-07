//! Port and WebDAV channels against the mock server.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use spice::Error;
use spice::client::{Client, WebdavStream};
use spice::handler::{Event, Handlers, WebdavConnection, WebdavHandler};
use spice::wire::consts::{
    ChannelType, DataCompressionType, PortEvent, PortMsg, PortMsgc, SpicevmcCap, SpicevmcMsg,
    SpicevmcMsgc,
};
use spice::wire::msg::port as port_msg;
use spice::wire::writer::Writer;

const WEBDAV_NAME: &str = "org.spice-space.webdav.0";

fn port_init(name: &str, opened: bool) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(name.len() as u32 + 1)
        .u32(9)
        .u8(opened as u8)
        .bytes(name.as_bytes())
        .u8(0);
    w.into_vec()
}

fn send_init(ch: &mut ServerChannel, name: &str, opened: bool) {
    ch.send_raw(PortMsg::INIT.0, &port_init(name, opened));
}

fn send_event(ch: &mut ServerChannel, ev: PortEvent) {
    ch.send_raw(PortMsg::EVENT.0, &[ev.0]);
}

fn send_data(ch: &mut ServerChannel, data: &[u8]) {
    ch.send_raw(SpicevmcMsg::DATA.0, data);
}

/// Connects with `handlers` to a server listing `channels`; returns the
/// main channel and the `n` sub-channel links sorted by (type, id).
fn connect(
    srv: &MockServer,
    handlers: Handlers,
    channels: Vec<spice::wire::types::ChannelId>,
    n: usize,
) -> (Client, ServerChannel, Vec<ServerChannel>) {
    let script = srv.spawn(move |srv| {
        let mut main = srv.accept();
        serve_main(&mut main, &init(42, false), &channels);
        let mut subs = srv.accept_n(n);
        subs.sort_by_key(|c| (c.channel_type.0, c.id));
        (main, subs)
    });
    let client = Client::connect(srv.connector(), PASSWORD, handlers).unwrap();
    let (main, subs) = script.join().unwrap();
    (client, main, subs)
}

fn lz4_srv() -> MockServer {
    MockServer::new()
        .with_channel_caps(
            ChannelType::PORT,
            vec![1 << SpicevmcCap::DATA_COMPRESS_LZ4.0],
        )
        .with_channel_caps(
            ChannelType::WEBDAV,
            vec![1 << SpicevmcCap::DATA_COMPRESS_LZ4.0],
        )
}

/// Concatenated `PortData` of `channel` so far.
fn port_bytes(rec: &Recorder, channel: u8) -> Vec<u8> {
    rec.all()
        .into_iter()
        .filter_map(|r| match r {
            Rec::PortData(c, d) if c == channel => Some(d),
            _ => None,
        })
        .flatten()
        .collect()
}

fn wait_until(mut f: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !f() {
        assert!(std::time::Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn port_channels_are_opt_in() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, _main, _) = connect(
        &srv,
        rec.handlers(),
        vec![chan(ChannelType::PORT, 0), chan(ChannelType::WEBDAV, 0)],
        0,
    );
    assert!(srv.try_accept_tcp(Duration::from_millis(300)).is_none());
    let ev = rec.events();
    for ty in [ChannelType::PORT, ChannelType::WEBDAV] {
        assert!(ev.contains(&Event::ChannelSkipped { channel: ty, id: 0 }));
    }
    assert!(client.ports().is_empty());
    assert!(!client.webdav_opened());
    client.close();
}

#[test]
fn port_init_events_and_data_both_ways() {
    let srv = lz4_srv();
    let rec = Recorder::new();
    let (client, _main, mut subs) = connect(
        &srv,
        rec.handlers().with_port(rec.clone()),
        vec![chan(ChannelType::PORT, 0), chan(ChannelType::PORT, 3)],
        2,
    );
    let mut p3 = subs.pop().unwrap();
    let mut p0 = subs.pop().unwrap();
    assert_eq!((p0.channel_type, p0.id), (ChannelType::PORT, 0));
    assert_eq!((p3.channel_type, p3.id), (ChannelType::PORT, 3));
    assert!(p0.client_has_cap(SpicevmcCap::DATA_COMPRESS_LZ4.0));
    // Nothing is sent unprompted on a generic port.
    p0.expect_silence(Duration::from_millis(100), &[]);

    send_init(&mut p0, "org.test.a", false);
    send_init(&mut p3, "org.test.b", true);
    rec.wait_for(|r| *r == Rec::PortInit(0, "org.test.a".into(), false));
    rec.wait_for(|r| *r == Rec::PortInit(3, "org.test.b".into(), true));
    let a = client.port("org.test.a").unwrap();
    let b = client.port("org.test.b").unwrap();
    assert!(client.port("org.test.c").is_none());
    assert_eq!(client.ports().len(), 2);
    assert_eq!((a.channel_id(), a.is_opened()), (0, false));
    assert_eq!((b.channel_id(), b.is_opened()), (3, true));

    // Guest events.
    send_event(&mut p0, PortEvent::OPENED);
    rec.wait_for(|r| *r == Rec::PortEvent(0, PortEvent::OPENED));
    assert!(a.is_opened());
    send_event(&mut p0, PortEvent::BREAK);
    rec.wait_for(|r| *r == Rec::PortEvent(0, PortEvent::BREAK));
    assert!(a.is_opened());

    // Plain, uncompressed-COMPRESSED_DATA and LZ4 data.
    send_data(&mut p0, b"hello ");
    p0.send(&port_msg::compressed_data(
        DataCompressionType::NONE,
        0,
        b"world",
    ));
    let blk = [0x3f, b'x', b'y', b'z', 3, 0, 1, 0x50, 1, 2, 3, 4, 5];
    p0.send(&port_msg::compressed_data(
        DataCompressionType::LZ4,
        28,
        &blk,
    ));
    send_data(&mut p3, b"other");
    let mut want = b"hello world".to_vec();
    want.extend_from_slice(b"xyzxyzxyz");
    wait_until(|| port_bytes(&rec, 0).len() >= want.len() + 19);
    let got = port_bytes(&rec, 0);
    assert_eq!(&got[..20], &want[..]);
    assert_eq!(&got[got.len() - 5..], &[1, 2, 3, 4, 5]);
    wait_until(|| port_bytes(&rec, 3) == b"other");

    // A bad LZ4 block is a message error; the port keeps working.
    p0.send(&port_msg::compressed_data(
        DataCompressionType::LZ4,
        27,
        &blk,
    ));
    rec.wait_event(|e| {
        matches!(
            e,
            Event::MessageError {
                channel: ChannelType::PORT,
                id: 0,
                msg_type: 102,
                ..
            }
        )
    });
    // Truncated PORT_INIT too.
    p0.send_raw(PortMsg::INIT.0, &[1, 0, 0]);
    send_data(&mut p0, b"!");
    wait_until(|| port_bytes(&rec, 0).ends_with(b"!"));

    // Client → server: chunked writes and events.
    let big: Vec<u8> = (0..150_000u32).map(|i| i as u8).collect();
    a.write(&big).unwrap();
    a.write(&[]).unwrap();
    let mut got = Vec::new();
    while got.len() < big.len() {
        let d = p0.expect(SpicevmcMsgc::DATA);
        assert!(!d.is_empty() && d.len() <= 64 * 1024);
        got.extend_from_slice(&d);
    }
    assert_eq!(got, big);
    a.send_event(PortEvent::OPENED).unwrap();
    assert_eq!(p0.expect(PortMsgc::EVENT), [0]);
    a.send_event(PortEvent::BREAK).unwrap();
    assert_eq!(p0.expect(PortMsgc::EVENT), [2]);
    b.write(b"to b").unwrap();
    assert_eq!(p3.expect(SpicevmcMsgc::DATA), b"to b");

    // Guest closes, then the channel goes away.
    send_event(&mut p0, PortEvent::CLOSED);
    rec.wait_for(|r| *r == Rec::PortEvent(0, PortEvent::CLOSED));
    assert!(!a.is_opened());
    p0.close();
    rec.wait_for(|r| *r == Rec::PortClosed(0));
    wait_until(|| client.port("org.test.a").is_none());
    assert!(a.is_closed());
    assert!(matches!(a.write(b"x"), Err(Error::Closed)));
    assert!(client.port("org.test.b").is_some());
    client.close();
}

// ---------------------------------------------------------------------------
// WebDAV
// ---------------------------------------------------------------------------

/// Records into a [`Recorder`] and keeps the streams for the test thread.
struct Dav {
    rec: Arc<Recorder>,
    streams: Mutex<Vec<WebdavStream>>,
    /// Ids to refuse.
    refuse: Vec<u64>,
}

struct DavConn {
    id: u64,
    rec: Arc<Recorder>,
}

impl WebdavConnection for DavConn {
    fn data(&mut self, data: &[u8]) {
        self.rec.push(Rec::WebdavData(self.id, data.to_vec()));
    }
    fn closed(&mut self) {
        self.rec.push(Rec::WebdavClosed(self.id));
    }
}

impl WebdavHandler for Dav {
    fn connect(&self, stream: WebdavStream) -> Option<Box<dyn WebdavConnection>> {
        let id = stream.id();
        self.rec.push(Rec::WebdavConnect(id));
        if self.refuse.contains(&id) {
            return None;
        }
        self.streams.lock().unwrap().push(stream);
        Some(Box::new(DavConn {
            id,
            rec: self.rec.clone(),
        }))
    }
    fn port_opened(&self, opened: bool) {
        self.rec.push(Rec::WebdavPort(opened));
    }
}

impl Dav {
    fn stream(&self, id: u64) -> WebdavStream {
        self.streams
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|s| s.id() == id)
            .cloned()
            .unwrap()
    }
}

fn frame(id: u64, data: &[u8]) -> Vec<u8> {
    let mut v = id.to_le_bytes().to_vec();
    v.extend_from_slice(&(data.len() as u16).to_le_bytes());
    v.extend_from_slice(data);
    v
}

fn dav_bytes(rec: &Recorder, id: u64) -> Vec<u8> {
    rec.all()
        .into_iter()
        .filter_map(|r| match r {
            Rec::WebdavData(i, d) if i == id => Some(d),
            _ => None,
        })
        .flatten()
        .collect()
}

fn count(rec: &Recorder, want: &Rec) -> usize {
    rec.all().iter().filter(|r| *r == want).count()
}

/// Reads one client mux frame. Asserts each `DATA` message holds exactly
/// one whole frame.
fn recv_frame(ch: &mut ServerChannel) -> (u64, Vec<u8>) {
    let d = ch.recv_type(SpicevmcMsgc::DATA);
    assert!(d.len() >= 10, "short mux frame");
    let id = u64::from_le_bytes(d[..8].try_into().unwrap());
    let size = u16::from_le_bytes(d[8..10].try_into().unwrap()) as usize;
    assert_eq!(d.len(), 10 + size, "one frame per DATA");
    (id, d[10..].to_vec())
}

/// Client, main channel (keep it alive), WebDAV channel, recorder, handler.
type DavSetup = (
    Client,
    ServerChannel,
    ServerChannel,
    Arc<Recorder>,
    Arc<Dav>,
);

fn dav_setup(refuse: Vec<u64>) -> DavSetup {
    let srv = lz4_srv();
    let rec = Recorder::new();
    let dav = Arc::new(Dav {
        rec: rec.clone(),
        streams: Mutex::new(Vec::new()),
        refuse,
    });
    let (client, main, mut subs) = connect(
        &srv,
        rec.handlers().with_webdav(dav.clone()),
        vec![chan(ChannelType::WEBDAV, 0), chan(ChannelType::PORT, 0)],
        1,
    );
    assert!(
        rec.events().contains(&Event::ChannelSkipped {
            channel: ChannelType::PORT,
            id: 0
        }),
        "generic ports need a PortHandler"
    );
    let mut ch = subs.pop().unwrap();
    assert_eq!(ch.channel_type, ChannelType::WEBDAV);
    assert!(ch.client_has_cap(SpicevmcCap::DATA_COMPRESS_LZ4.0));
    // The client opens the port as soon as the channel is up.
    assert_eq!(ch.expect(PortMsgc::EVENT), [PortEvent::OPENED.0]);
    send_init(&mut ch, WEBDAV_NAME, true);
    rec.wait_for(|r| *r == Rec::WebdavPort(true));
    assert!(client.webdav_opened());
    (client, main, ch, rec, dav)
}

#[test]
fn webdav_two_clients_interleaved() {
    let (client, _main, mut ch, rec, dav) = dav_setup(vec![]);

    // Two clients, frames interleaved and split across DATA messages at
    // awkward places (mid-header, mid-body).
    let mut stream = Vec::new();
    stream.extend(frame(1, b"GET /a HTTP/1.1\r\n"));
    stream.extend(frame(2, b"PROPFIND / HTTP/1.1\r\n"));
    stream.extend(frame(1, b"Host: x\r\n\r\n"));
    stream.extend(frame(2, b"Depth: 1\r\n\r\n"));
    for piece in [&stream[..4], &stream[4..15], &stream[15..40], &stream[40..]] {
        send_data(&mut ch, piece);
    }
    send_data(&mut ch, &[]);
    wait_until(|| dav_bytes(&rec, 1) == b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n");
    wait_until(|| dav_bytes(&rec, 2) == b"PROPFIND / HTTP/1.1\r\nDepth: 1\r\n\r\n");
    assert_eq!(count(&rec, &Rec::WebdavConnect(1)), 1);
    assert_eq!(count(&rec, &Rec::WebdavConnect(2)), 1);

    // Compressed data goes through the demux too.
    let blk = frame(2, b"x");
    ch.send(&port_msg::compressed_data(
        DataCompressionType::NONE,
        0,
        &blk,
    ));
    wait_until(|| dav_bytes(&rec, 2).ends_with(b"\r\n\r\nx"));

    // Responses: a large one is split into 65535-byte frames.
    let s1 = dav.stream(1);
    let s2 = dav.stream(2);
    let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
    s1.write(&big).unwrap();
    s2.write(b"HTTP/1.1 207\r\n").unwrap();
    s1.write(&[]).unwrap();
    let (id, a) = recv_frame(&mut ch);
    assert_eq!((id, a.len()), (1, 65535));
    let (id, b) = recv_frame(&mut ch);
    assert_eq!((id, b.len()), (1, 70_000 - 65535));
    assert_eq!([a, b].concat(), big);
    assert_eq!(recv_frame(&mut ch), (2, b"HTTP/1.1 207\r\n".to_vec()));

    // Guest closes 2; local close of 1.
    send_data(&mut ch, &frame(2, &[]));
    rec.wait_for(|r| *r == Rec::WebdavClosed(2));
    assert!(s2.is_closed());
    assert!(matches!(s2.write(b"late"), Err(Error::Closed)));
    s1.close();
    s1.close();
    assert_eq!(recv_frame(&mut ch), (1, vec![]));
    assert!(matches!(s1.write(b"late"), Err(Error::Closed)));
    ch.expect_silence(Duration::from_millis(100), &[]);
    assert_eq!(count(&rec, &Rec::WebdavClosed(1)), 0);

    // Close for an unknown id is ignored; the id (reused, as the guest
    // derives ids from pointers) opens a new connection on new data.
    send_data(&mut ch, &frame(77, &[]));
    send_data(&mut ch, &frame(1, b"again"));
    wait_until(|| dav_bytes(&rec, 1).ends_with(b"again"));
    assert_eq!(count(&rec, &Rec::WebdavConnect(1)), 2);
    assert_eq!(count(&rec, &Rec::WebdavConnect(77)), 0);

    // Guest port closes: every connection is closed.
    send_event(&mut ch, PortEvent::CLOSED);
    rec.wait_for(|r| *r == Rec::WebdavPort(false));
    rec.wait_for(|r| *r == Rec::WebdavClosed(1));
    assert!(!client.webdav_opened());
    assert!(dav.stream(1).is_closed());
    client.close();
}

#[test]
fn webdav_refused_and_bogus_frames() {
    let (client, _main, mut ch, rec, dav) = dav_setup(vec![9]);

    // Refused: the guest is told the connection closed; its data is
    // dropped.
    send_data(&mut ch, &frame(9, b"nope"));
    assert_eq!(recv_frame(&mut ch), (9, vec![]));
    assert!(dav_bytes(&rec, 9).is_empty());

    // A frame announcing 65535 bytes, cut short by the guest port closing:
    // the partial frame is dropped and parsing restarts cleanly.
    let mut partial = 5u64.to_le_bytes().to_vec();
    partial.extend_from_slice(&u16::MAX.to_le_bytes());
    partial.extend_from_slice(&[0xaa; 1000]);
    send_data(&mut ch, &partial);
    rec.wait_for(|r| *r == Rec::WebdavConnect(5));
    send_event(&mut ch, PortEvent::CLOSED);
    rec.wait_for(|r| *r == Rec::WebdavClosed(5));
    send_event(&mut ch, PortEvent::OPENED);
    send_data(&mut ch, &frame(6, b"fresh"));
    wait_until(|| dav_bytes(&rec, 6) == b"fresh");
    assert_eq!(dav_bytes(&rec, 5).len(), 1000);

    // Garbage: random bytes, lone partial headers, u64::MAX ids. Must not
    // panic or stall the channel.
    let mut st = 0x1234_5678_9abc_def0u64;
    let mut next = || {
        st ^= st << 13;
        st ^= st >> 7;
        st ^= st << 17;
        st
    };
    for _ in 0..50 {
        let n = (next() % 300) as usize;
        let junk: Vec<u8> = (0..n).map(|_| next() as u8).collect();
        send_data(&mut ch, &junk);
    }
    send_data(&mut ch, &frame(u64::MAX, b"max"));
    send_data(&mut ch, &[1, 2, 3]);
    // Resynchronise by closing the guest port, then check the channel works.
    send_event(&mut ch, PortEvent::CLOSED);
    send_event(&mut ch, PortEvent::OPENED);
    send_data(&mut ch, &frame(7, b"alive"));
    wait_until(|| dav_bytes(&rec, 7) == b"alive");
    dav.stream(7).write(b"ok").unwrap();
    // Refusal frames for junk ids may precede; skip to ours.
    loop {
        let (id, d) = recv_frame(&mut ch);
        if id == 7 {
            assert_eq!(d, b"ok");
            break;
        }
    }
    assert!(client.channels().contains(&(ChannelType::WEBDAV, 0)));

    // Channel loss closes the remaining connections.
    ch.close();
    rec.wait_for(|r| *r == Rec::WebdavClosed(7));
    assert!(dav.stream(7).is_closed());
    assert!(!client.webdav_opened());
    client.close();
}
