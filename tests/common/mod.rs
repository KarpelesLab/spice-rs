//! Reusable mock SPICE server for integration tests.
//!
//! [`MockServer`] listens on `127.0.0.1:0` and performs the real link
//! handshake (RSA-1024 ticket via purecrypto) for any channel type.
//! Each accepted link is a [`ServerChannel`] the test drives with a
//! script: `send` server messages, `expect`/`recv_type` client messages.
//! Common client messages (`ACK`, `ACK_SYNC`, `PONG`) are not filtered:
//! use [`ServerChannel::recv_type`] to skip what a test does not care
//! about.
//!
//! [`serve_main`] plays the standard main-channel opening, [`FakeAgent`]
//! speaks vdagent over the main channel, and [`Recorder`] is a handler
//! implementing every handler trait that records what it sees.
//!
//! Typical shape:
//!
//! ```ignore
//! let srv = MockServer::new();
//! let script = srv.spawn(|srv| {
//!     let mut main = srv.accept();
//!     serve_main(&mut main, &init(1, false), &[]);
//!     main
//! });
//! let client = Client::connect(srv.connector(), PASSWORD, Handlers::new()).unwrap();
//! let mut main = script.join().unwrap();
//! ```

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use purecrypto::bignum::BoxedUint;
use purecrypto::hash::Sha1;
use purecrypto::rng::OsRng;
use purecrypto::rsa::BoxedRsaPrivateKey;
use spice::Pixmap;
use spice::agent::{
    AgentMessage, AgentReceiver, Caps as AgentCaps, ClipboardFormat, ClipboardSelection,
    FileXferError, MAX_DATA_SIZE,
};
use spice::client::TcpConnector;
use spice::handler::StreamInfo;
use spice::handler::{
    AgentHandler, AudioHandler, ClipboardHandler, CursorHandler, CursorImage, DisplayHandler,
    Event, EventHandler, FileTransferHandler, Handlers, PortHandler,
};
use spice::wire::consts::SurfaceFmt;
use spice::wire::consts::{
    BaseMsg, BaseMsgc, ChannelType, CommonCap, MainMsgc, MouseMode, PortEvent,
};
use spice::wire::header::Framing;
use spice::wire::msg::OutMessage;
use spice::wire::msg::main::{self as main_msg, Init};
use spice::wire::types::{ChannelId, Head, Rect};
use spice::wire::writer::Writer;

/// Password the mock server expects by default.
pub const PASSWORD: &str = "s3cret";

/// Default timeout for every blocking harness operation.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// The server's RSA-1024 ticket key (generated once per test binary).
pub fn key() -> &'static BoxedRsaPrivateKey {
    static KEY: OnceLock<BoxedRsaPrivateKey> = OnceLock::new();
    KEY.get_or_init(|| {
        BoxedRsaPrivateKey::generate(1024, BoxedUint::from_u64(65537), &mut OsRng, 12)
    })
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

/// A listening mock server. Cheap to clone (shares the listener).
#[derive(Clone)]
pub struct MockServer {
    listener: Arc<TcpListener>,
    addr: SocketAddr,
    /// Expected password.
    pub password: String,
    /// Common caps the server advertises (default: auth selection, spice
    /// auth, mini header).
    pub common_caps: Vec<u32>,
    /// Channel caps advertised per channel type (default: none, except
    /// main which gets `NAME_AND_UUID | AGENT_CONNECTED_TOKENS`).
    pub channel_caps: HashMap<u8, Vec<u32>>,
}

impl Default for MockServer {
    fn default() -> Self {
        Self::new()
    }
}

impl MockServer {
    /// Binds `127.0.0.1:0`.
    pub fn new() -> Self {
        key();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut channel_caps = HashMap::new();
        channel_caps.insert(ChannelType::MAIN.0, vec![0b0110]);
        MockServer {
            listener: Arc::new(listener),
            addr,
            password: PASSWORD.into(),
            common_caps: vec![
                (1 << CommonCap::PROTOCOL_AUTH_SELECTION.0)
                    | (1 << CommonCap::AUTH_SPICE.0)
                    | (1 << CommonCap::MINI_HEADER.0),
            ],
            channel_caps,
        }
    }

    /// Disables the mini header (full 18-byte headers with serials).
    pub fn full_header(mut self) -> Self {
        self.common_caps[0] &= !(1 << CommonCap::MINI_HEADER.0);
        self
    }

    /// Sets the channel caps advertised for `ty`.
    pub fn with_channel_caps(mut self, ty: ChannelType, caps: Vec<u32>) -> Self {
        self.channel_caps.insert(ty.0, caps);
        self
    }

    /// The listening address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// A connector pointing at this server.
    pub fn connector(&self) -> TcpConnector {
        TcpConnector::new(self.addr.to_string())
    }

    /// Runs a server script on a thread.
    pub fn spawn<T: Send + 'static>(
        &self,
        f: impl FnOnce(MockServer) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let s = self.clone();
        thread::spawn(move || f(s))
    }

    /// Accepts the next TCP connection (panics after [`TIMEOUT`]).
    pub fn accept_tcp(&self) -> TcpStream {
        self.try_accept_tcp(TIMEOUT)
            .expect("mock server: no connection")
    }

    /// Accepts the next TCP connection within `timeout`.
    pub fn try_accept_tcp(&self, timeout: Duration) -> Option<TcpStream> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.listener.accept() {
                Ok((s, _)) => {
                    s.set_nonblocking(false).unwrap();
                    s.set_read_timeout(Some(TIMEOUT)).unwrap();
                    return Some(s);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
    }

    /// Accepts a connection and performs the link handshake.
    pub fn accept(&self) -> ServerChannel {
        let s = self.accept_tcp();
        self.link(s).expect("mock server: link failed")
    }

    /// Accepts `n` links (in arrival order).
    pub fn accept_n(&self, n: usize) -> Vec<ServerChannel> {
        (0..n).map(|_| self.accept()).collect()
    }

    /// Performs the server side of the link on `s`. Returns `Err` with
    /// the link error sent to the client if authentication failed.
    pub fn link(&self, mut s: TcpStream) -> Result<ServerChannel, u32> {
        let mut hdr = [0u8; 16];
        s.read_exact(&mut hdr).unwrap();
        assert_eq!(&hdr[..4], b"REDQ");
        assert_eq!(u32_at(&hdr, 4), 2);
        let size = u32_at(&hdr, 12) as usize;
        assert!(size < 4096);
        let mut mess = vec![0u8; size];
        s.read_exact(&mut mess).unwrap();
        let connection_id = u32_at(&mess, 0);
        let channel_type = ChannelType(mess[4]);
        let id = mess[5];
        let n_common = u32_at(&mess, 6) as usize;
        let n_channel = u32_at(&mess, 10) as usize;
        let caps_offset = u32_at(&mess, 14) as usize;
        let words: Vec<u32> = (0..n_common + n_channel)
            .map(|i| u32_at(&mess, caps_offset + 4 * i))
            .collect();
        let (cc, ch) = words.split_at(n_common);
        let client_common_caps = cc.to_vec();
        let client_channel_caps = ch.to_vec();

        let channel_caps = self
            .channel_caps
            .get(&channel_type.0)
            .cloned()
            .unwrap_or_default();
        let spki = key().public_key().to_spki_der();
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&spki);
        body.extend_from_slice(&(self.common_caps.len() as u32).to_le_bytes());
        body.extend_from_slice(&(channel_caps.len() as u32).to_le_bytes());
        body.extend_from_slice(&(4 + 162 + 12u32).to_le_bytes());
        for c in self.common_caps.iter().chain(&channel_caps) {
            body.extend_from_slice(&c.to_le_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"REDQ");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        s.write_all(&out).unwrap();

        if client_common_caps.first().is_some_and(|w| w & 1 != 0) {
            let mut mech = [0u8; 4];
            s.read_exact(&mut mech).unwrap();
            assert_eq!(u32::from_le_bytes(mech), CommonCap::AUTH_SPICE.0);
        }
        let mut ticket = [0u8; 128];
        s.read_exact(&mut ticket).unwrap();
        let pw = key().decrypt_oaep::<Sha1>(&ticket, &[]).unwrap();
        let mut expected = self.password.as_bytes().to_vec();
        expected.push(0);
        if pw != expected {
            s.write_all(&7u32.to_le_bytes()).unwrap();
            return Err(7);
        }
        s.write_all(&0u32.to_le_bytes()).unwrap();

        let mini = client_common_caps.first().copied().unwrap_or(0)
            & self.common_caps.first().copied().unwrap_or(0)
            & (1 << CommonCap::MINI_HEADER.0)
            != 0;
        Ok(ServerChannel {
            channel_type,
            id,
            connection_id,
            client_common_caps,
            client_channel_caps,
            framing: Framing::new(mini),
            stream: s,
            serial: 0,
            skipped: Vec::new(),
        })
    }
}

/// One linked connection, server side.
pub struct ServerChannel {
    /// Channel type the client linked.
    pub channel_type: ChannelType,
    /// Channel id the client linked.
    pub id: u8,
    /// `connection_id` the client sent (0 for main, then the session id).
    pub connection_id: u32,
    /// Common caps the client offered.
    pub client_common_caps: Vec<u32>,
    /// Channel caps the client offered.
    pub client_channel_caps: Vec<u32>,
    /// Negotiated framing.
    pub framing: Framing,
    stream: TcpStream,
    serial: u64,
    /// Messages skipped by [`recv_type`](Self::recv_type).
    pub skipped: Vec<(u16, Vec<u8>)>,
}

impl ServerChannel {
    /// Whether the client offered channel cap `bit`.
    pub fn client_has_cap(&self, bit: u32) -> bool {
        self.client_channel_caps
            .get((bit / 32) as usize)
            .is_some_and(|w| w & (1 << (bit % 32)) != 0)
    }

    /// Sends a message.
    pub fn send(&mut self, m: &OutMessage) {
        self.send_raw(m.msg_type, &m.data);
    }

    /// Sends a message from a type id and body. Errors (client gone) are
    /// ignored.
    pub fn send_raw(&mut self, msg_type: u16, body: &[u8]) {
        self.serial += 1;
        let buf = self.framing.encode(self.serial, msg_type, body).unwrap();
        let _ = self.stream.write_all(&buf);
    }

    /// Sends several messages in one frame as a `SPICE_MSG_LIST` (or with a
    /// sub-message list on the full header). Only meaningful for testing
    /// framing.
    pub fn send_list(&mut self, msgs: &[OutMessage]) {
        let mut w = Writer::new();
        let mut offs = Vec::new();
        for m in msgs {
            offs.push(w.len() as u32);
            w.u16(m.msg_type).u32(m.data.len() as u32).bytes(&m.data);
        }
        let list_off = w.len();
        w.u16(msgs.len() as u16);
        for o in offs {
            w.u32(o);
        }
        let body = w.into_vec();
        if self.framing.mini_header {
            // Mini header has no sub-list: offsets are relative to the body
            // and the list starts at 0 in SPICE_MSG_LIST.
            let mut w = Writer::new();
            let mut offs = Vec::new();
            w.u16(msgs.len() as u16);
            let table = 2 + 4 * msgs.len();
            let mut pos = table;
            for m in msgs {
                offs.push(pos as u32);
                pos += 6 + m.data.len();
            }
            for o in offs {
                w.u32(o);
            }
            for m in msgs {
                w.u16(m.msg_type).u32(m.data.len() as u32).bytes(&m.data);
            }
            self.send_raw(BaseMsg::LIST.0, &w.into_vec());
        } else {
            self.serial += 1;
            let mut w = Writer::new();
            w.u64(self.serial)
                .u16(BaseMsg::LIST.0)
                .u32(body.len() as u32)
                .u32(list_off as u32);
            w.bytes(&body);
            let _ = self.stream.write_all(w.as_slice());
        }
    }

    /// Next client message, or `None` on EOF / timeout.
    pub fn recv_timeout(&mut self, timeout: Duration) -> Option<(u16, Vec<u8>)> {
        self.stream.set_read_timeout(Some(timeout)).unwrap();
        let r = self.framing.read_frame(&mut self.stream);
        self.stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        r.ok().map(|f| (f.header.msg_type, f.data))
    }

    /// Next client message (panics on EOF or after [`TIMEOUT`]).
    pub fn recv(&mut self) -> (u16, Vec<u8>) {
        self.recv_timeout(TIMEOUT)
            .unwrap_or_else(|| panic!("{}: no message from client", self.channel_type))
    }

    /// The next message must be `msg_type`; returns its body.
    pub fn expect(&mut self, msg_type: impl Into<u16>) -> Vec<u8> {
        let want = msg_type.into();
        let (t, d) = self.recv();
        assert_eq!(t, want, "{}: unexpected client message", self.channel_type);
        d
    }

    /// Skips messages (recorded in [`skipped`](Self::skipped)) until one
    /// of type `msg_type` arrives.
    pub fn recv_type(&mut self, msg_type: impl Into<u16>) -> Vec<u8> {
        let want = msg_type.into();
        loop {
            let (t, d) = self.recv();
            if t == want {
                return d;
            }
            self.skipped.push((t, d));
        }
    }

    /// Asserts the client sends nothing but `allowed` types for `dur`.
    pub fn expect_silence(&mut self, dur: Duration, allowed: &[u16]) {
        let deadline = Instant::now() + dur;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            match self.recv_timeout(left) {
                Some((t, d)) if allowed.contains(&t) => self.skipped.push((t, d)),
                Some((t, _)) => panic!("{}: unexpected message {t}", self.channel_type),
                None => return,
            }
        }
    }

    /// Waits until the client closes the connection.
    pub fn expect_eof(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 4096];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "{}: client did not close",
                self.channel_type
            );
            self.stream.set_read_timeout(Some(left)).unwrap();
            match self.stream.read(&mut buf) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => return,
            }
        }
    }

    /// Closes the connection.
    pub fn close(self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// `SET_ACK` then expects `ACK_SYNC(generation)`.
    pub fn set_ack(&mut self, generation: u32, window: u32) {
        let mut w = Writer::new();
        w.u32(generation).u32(window);
        self.send_raw(BaseMsg::SET_ACK.0, &w.into_vec());
        let d = self.recv_type(BaseMsgc::ACK_SYNC);
        assert_eq!(d, generation.to_le_bytes());
    }
}

/// A `MAIN_INIT` with sensible defaults.
pub fn init(session_id: u32, agent: bool) -> Init {
    Init {
        session_id,
        display_channels_hint: 1,
        supported_mouse_modes: MouseMode::SERVER | MouseMode::CLIENT,
        current_mouse_mode: MouseMode::SERVER,
        agent_connected: agent,
        agent_tokens: 10,
        multi_media_time: 1000,
        ram_hint: 0,
    }
}

/// `ChannelId` shorthand.
pub fn chan(ty: ChannelType, id: u8) -> ChannelId {
    ChannelId {
        channel_type: ty.0,
        id,
    }
}

/// Standard main-channel opening: sends `init`, waits for
/// `ATTACH_CHANNELS` (other client messages, e.g. the mouse mode request
/// or `AGENT_START`, land in `skipped`), then sends the channel list.
pub fn serve_main(main: &mut ServerChannel, init: &Init, channels: &[ChannelId]) {
    assert_eq!(main.channel_type, ChannelType::MAIN);
    main.send(&init.encode());
    main.recv_type(MainMsgc::ATTACH_CHANNELS);
    main.send(&main_msg::channels_list(channels));
}

// ---------------------------------------------------------------------------
// Fake guest agent
// ---------------------------------------------------------------------------

/// A vdagent speaking over the server side of the main channel.
pub struct FakeAgent {
    /// Capabilities this agent announces.
    pub caps: AgentCaps,
    rx: AgentReceiver,
    /// `AGENT_TOKEN` values received from the client.
    pub tokens_returned: Vec<u32>,
    /// `AGENT_START` values received from the client.
    pub starts: Vec<u32>,
    /// Number of `AGENT_DATA` messages received.
    pub data_msgs: usize,
    /// Return one client → agent token per `AGENT_DATA` received, as the
    /// server does once it has written the chunk to the device (default
    /// `true`).
    pub auto_tokens: bool,
}

impl FakeAgent {
    /// An agent announcing `caps`.
    pub fn new(caps: AgentCaps) -> Self {
        FakeAgent {
            caps,
            rx: AgentReceiver::new(),
            tokens_returned: Vec::new(),
            starts: Vec::new(),
            data_msgs: 0,
            auto_tokens: true,
        }
    }

    /// Typical Linux vdagent capabilities.
    pub fn linux_caps() -> AgentCaps {
        use spice::agent::Capability as C;
        AgentCaps::from_caps(&[
            C::MOUSE_STATE,
            C::MONITORS_CONFIG,
            C::REPLY,
            C::CLIPBOARD_BY_DEMAND,
            C::CLIPBOARD_SELECTION,
            C::SPARSE_MONITORS_CONFIG,
            C::GUEST_LINEEND_LF,
            C::MAX_CLIPBOARD,
            C::MONITORS_CONFIG_POSITION,
            C::FILE_XFER_DETAILED_ERRORS,
            C::CLIPBOARD_NO_RELEASE_ON_REGRAB,
            C::CLIPBOARD_GRAB_SERIAL,
        ])
    }

    /// Layout caps (ours ∩ the client's defaults).
    pub fn negotiated(&self) -> AgentCaps {
        AgentCaps::client_default().intersection(&self.caps)
    }

    /// Sends `m` as `AGENT_DATA` chunks of at most 2048 bytes.
    pub fn send(&self, main: &mut ServerChannel, m: &AgentMessage) {
        let bytes = m.encode(&self.negotiated()).unwrap();
        for chunk in bytes.chunks(MAX_DATA_SIZE) {
            main.send(&main_msg::server_agent_data(chunk));
        }
    }

    /// Announces this agent's caps.
    pub fn announce(&self, main: &mut ServerChannel, request: bool) {
        self.send(
            main,
            &AgentMessage::AnnounceCapabilities {
                request,
                caps: self.caps.clone(),
            },
        );
    }

    /// Next agent message from the client within `timeout`. Non-agent main
    /// messages are recorded (tokens, starts) or put in `main.skipped`.
    pub fn recv_timeout(
        &mut self,
        main: &mut ServerChannel,
        timeout: Duration,
    ) -> Option<AgentMessage> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(raw) = self.rx.pop() {
                return Some(raw.decode(&self.negotiated()).unwrap());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let (t, d) = main.recv_timeout(left)?;
            match MainMsgc(t) {
                MainMsgc::AGENT_DATA => {
                    assert!(d.len() <= MAX_DATA_SIZE, "AGENT_DATA chunk too large");
                    self.data_msgs += 1;
                    self.rx.feed(&d).unwrap();
                    if self.auto_tokens {
                        main.send(&main_msg::server_agent_token(1));
                    }
                }
                MainMsgc::AGENT_TOKEN => self.tokens_returned.push(u32_at(&d, 0)),
                MainMsgc::AGENT_START => self.starts.push(u32_at(&d, 0)),
                _ => main.skipped.push((t, d)),
            }
        }
    }

    /// Next agent message (panics after [`TIMEOUT`]).
    pub fn recv(&mut self, main: &mut ServerChannel) -> AgentMessage {
        self.recv_timeout(main, TIMEOUT)
            .expect("fake agent: no message from client")
    }

    /// Skips agent messages until one matches `pred`.
    pub fn recv_until(
        &mut self,
        main: &mut ServerChannel,
        pred: impl Fn(&AgentMessage) -> bool,
    ) -> AgentMessage {
        loop {
            let m = self.recv(main);
            if pred(&m) {
                return m;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Recording handler
// ---------------------------------------------------------------------------

/// Something a [`Recorder`] saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rec {
    /// An [`Event`].
    Event(Event),
    /// Clipboard grabbed by the guest.
    Grabbed(ClipboardSelection, Vec<ClipboardFormat>),
    /// Guest asked for our clipboard.
    ClipboardRequest(ClipboardSelection, ClipboardFormat),
    /// Guest released the clipboard.
    Released(ClipboardSelection),
    /// File transfer accepted.
    XferAccepted(u32),
    /// File transfer progress.
    XferProgress(u32, u64, u64),
    /// File transfer completed.
    XferCompleted(u32),
    /// File transfer cancelled.
    XferCancelled(u32, bool),
    /// File transfer failed (error text).
    XferFailed(u32, String),
    /// Agent connection state.
    AgentConnected(bool),
    /// Agent caps announced.
    AgentCaps,
    /// Cursor shape set.
    CursorSet(CursorImage),
    /// Cursor hidden.
    CursorHide,
    /// Cursor moved (server mouse mode).
    CursorMove(i32, i32),
    /// Cursor channel reset.
    CursorReset,
    /// `PortHandler::port_init` (channel, name, opened).
    PortInit(u8, String, bool),
    /// `PortHandler::port_event`.
    PortEvent(u8, PortEvent),
    /// `PortHandler::port_data`.
    PortData(u8, Vec<u8>),
    /// `PortHandler::port_closed`.
    PortClosed(u8),
    /// A WebDAV mux connection opened (client id).
    WebdavConnect(u64),
    /// WebDAV mux connection data (client id, bytes).
    WebdavData(u64, Vec<u8>),
    /// A WebDAV mux connection closed by the guest / channel.
    WebdavClosed(u64),
    /// `WebdavHandler::port_opened`.
    WebdavPort(bool),
    /// Anything else (free-form, for channel-specific tests).
    Other(String),
    /// Display surface created: display, surface, width, height, format,
    /// primary.
    SurfaceCreated(u8, u32, u32, u32, SurfaceFmt, bool),
    /// Display surface destroyed: display, surface.
    SurfaceDestroyed(u8, u32),
    /// Display invalidate: display, surface, area.
    Invalidate(u8, u32, Rect),
    /// Display `MARK`.
    Mark(u8),
    /// Display `RESET`.
    DisplayReset(u8),
    /// Display monitors config: display, heads, max allowed.
    Monitors(u8, Vec<Head>, u16),
    /// Video stream created.
    StreamCreated(u8, StreamInfo),
    /// Video stream destroyed: display, stream.
    StreamDestroyed(u8, u32),
}

/// A handler for every trait that records calls. Use [`handlers`](Self::handlers).
#[derive(Default)]
pub struct Recorder {
    recs: Mutex<Vec<Rec>>,
    cv: Condvar,
    /// What [`ClipboardHandler::request`] returns.
    pub clipboard_data: Mutex<Option<Vec<u8>>>,
    /// Copy of each display surface as last passed to `invalidate`, keyed
    /// by (display, surface).
    pub surfaces: Mutex<HashMap<(u8, u32), Pixmap>>,
}

impl Recorder {
    /// A new recorder.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// `Handlers` with every slot pointing at this recorder.
    pub fn handlers(self: &Arc<Self>) -> Handlers {
        Handlers::all(self.clone())
    }

    /// Records `r` (also usable by tests for custom handler types).
    pub fn push(&self, r: Rec) {
        self.recs.lock().unwrap().push(r);
        self.cv.notify_all();
    }

    /// Everything recorded so far.
    pub fn all(&self) -> Vec<Rec> {
        self.recs.lock().unwrap().clone()
    }

    /// Recorded events.
    pub fn events(&self) -> Vec<Event> {
        self.all()
            .into_iter()
            .filter_map(|r| match r {
                Rec::Event(e) => Some(e),
                _ => None,
            })
            .collect()
    }

    /// Waits until some record matches `pred`; returns it.
    pub fn wait_for(&self, pred: impl Fn(&Rec) -> bool) -> Rec {
        let deadline = Instant::now() + TIMEOUT;
        let mut g = self.recs.lock().unwrap();
        loop {
            if let Some(r) = g.iter().find(|r| pred(r)) {
                return r.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "recorder: timed out; have {:#?}", *g);
            g = self.cv.wait_timeout(g, left).unwrap().0;
        }
    }

    /// Waits until an event matches `pred`.
    pub fn wait_event(&self, pred: impl Fn(&Event) -> bool) -> Event {
        match self.wait_for(|r| matches!(r, Rec::Event(e) if pred(e))) {
            Rec::Event(e) => e,
            _ => unreachable!(),
        }
    }
}

impl EventHandler for Recorder {
    fn on_event(&self, event: Event) {
        self.push(Rec::Event(event));
    }
}

impl ClipboardHandler for Recorder {
    fn grabbed(&self, selection: ClipboardSelection, formats: &[ClipboardFormat]) {
        self.push(Rec::Grabbed(selection, formats.to_vec()));
    }
    fn request(&self, selection: ClipboardSelection, format: ClipboardFormat) -> Option<Vec<u8>> {
        self.push(Rec::ClipboardRequest(selection, format));
        self.clipboard_data.lock().unwrap().clone()
    }
    fn released(&self, selection: ClipboardSelection) {
        self.push(Rec::Released(selection));
    }
}

impl FileTransferHandler for Recorder {
    fn accepted(&self, id: u32) {
        self.push(Rec::XferAccepted(id));
    }
    fn progress(&self, id: u32, sent: u64, total: u64) {
        self.push(Rec::XferProgress(id, sent, total));
    }
    fn completed(&self, id: u32) {
        self.push(Rec::XferCompleted(id));
    }
    fn cancelled(&self, id: u32, by_agent: bool) {
        self.push(Rec::XferCancelled(id, by_agent));
    }
    fn failed(&self, id: u32, error: &FileXferError) {
        self.push(Rec::XferFailed(id, error.to_string()));
    }
}

impl AgentHandler for Recorder {
    fn agent_connected(&self, connected: bool) {
        self.push(Rec::AgentConnected(connected));
    }
    fn agent_capabilities(&self, _caps: &AgentCaps) {
        self.push(Rec::AgentCaps);
    }
}

impl PortHandler for Recorder {
    fn port_init(&self, channel: u8, name: &str, opened: bool) {
        self.push(Rec::PortInit(channel, name.into(), opened));
    }
    fn port_event(&self, channel: u8, event: PortEvent) {
        self.push(Rec::PortEvent(channel, event));
    }
    fn port_data(&self, channel: u8, data: &[u8]) {
        self.push(Rec::PortData(channel, data.to_vec()));
    }
    fn port_closed(&self, channel: u8) {
        self.push(Rec::PortClosed(channel));
    }
}

impl DisplayHandler for Recorder {
    fn surface_created(
        &self,
        display: u8,
        surface_id: u32,
        width: u32,
        height: u32,
        format: SurfaceFmt,
        primary: bool,
    ) {
        self.push(Rec::SurfaceCreated(
            display, surface_id, width, height, format, primary,
        ));
    }
    fn surface_destroyed(&self, display: u8, surface_id: u32) {
        self.push(Rec::SurfaceDestroyed(display, surface_id));
    }
    fn invalidate(&self, display: u8, surface_id: u32, pixels: &Pixmap, area: Rect) {
        self.surfaces
            .lock()
            .unwrap()
            .insert((display, surface_id), pixels.clone());
        self.push(Rec::Invalidate(display, surface_id, area));
    }
    fn mark(&self, display: u8) {
        self.push(Rec::Mark(display));
    }
    fn reset(&self, display: u8) {
        self.push(Rec::DisplayReset(display));
    }
    fn monitors_config(&self, display: u8, heads: &[Head], max_allowed: u16) {
        self.push(Rec::Monitors(display, heads.to_vec(), max_allowed));
    }
    fn stream_created(&self, display: u8, stream: &StreamInfo) {
        self.push(Rec::StreamCreated(display, *stream));
    }
    fn stream_destroyed(&self, display: u8, stream_id: u32) {
        self.push(Rec::StreamDestroyed(display, stream_id));
    }
}
impl CursorHandler for Recorder {
    fn set_cursor(&self, cursor: &CursorImage) {
        self.push(Rec::CursorSet(cursor.clone()));
    }
    fn hide_cursor(&self) {
        self.push(Rec::CursorHide);
    }
    fn move_cursor(&self, x: i32, y: i32) {
        self.push(Rec::CursorMove(x, y));
    }
    fn reset_cursor(&self) {
        self.push(Rec::CursorReset);
    }
}
impl AudioHandler for Recorder {}
