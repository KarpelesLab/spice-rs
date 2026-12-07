//! Blocking client runtime: one connection and one reader thread per
//! channel, the main channel, and the [`Client`] handle.
//!
//! ```no_run
//! use spice::client::{Client, TcpConnector};
//! use spice::handler::Handlers;
//!
//! let client = Client::connect(TcpConnector::new("127.0.0.1:5900"), "password", Handlers::new())?;
//! println!("session {} mouse {:?}", client.session_id(), client.mouse_mode());
//! client.close();
//! # Ok::<(), spice::Error>(())
//! ```

pub mod clock;
pub(crate) mod conn;
pub mod connector;
pub(crate) mod cursor;
pub(crate) mod display;
pub(crate) mod inputs;
mod jitter;
pub(crate) mod main;
pub(crate) mod playback;
pub(crate) mod port;
pub(crate) mod record;
pub(crate) mod session;

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

pub use clock::MediaClock;
pub use connector::{ChannelStream, Connector, TcpConnector};
pub use inputs::Inputs;
pub use jitter::JitterBuffer;
pub use port::{Port, WebdavStream};

use self::conn::{ChannelCtx, ChannelHandler};
use self::main::{MainChannel, MainShared};
use self::session::{ChannelState, Session};
use crate::Result;
use crate::agent::{Caps as AgentCaps, ClipboardFormat, ClipboardSelection};
use crate::handler::{Event, Handlers, MonitorConfig};
use crate::wire::consts::{Caps, ChannelType, ImageCompression, MouseMode, VideoCodecType};
use crate::wire::header::DEFAULT_MAX_MESSAGE_SIZE;

// ---------------------------------------------------------------------------
// Channel registry
// ---------------------------------------------------------------------------

/// What [`ChannelSpec::create`] returns.
pub(crate) struct Created {
    /// The message handler driven by the channel's reader thread.
    pub(crate) handler: Box<dyn ChannelHandler>,
    /// Optional state for public accessors, retrievable with
    /// [`Client::channel_state`] while the channel is live.
    pub(crate) state: Option<ChannelState>,
}

/// A sub-channel implementation. Channels listed by the server are
/// connected only if a spec for their type is in [`CHANNELS`].
pub(crate) struct ChannelSpec {
    /// Channel type served.
    pub(crate) channel_type: ChannelType,
    /// Channel caps to offer in the link (may depend on the handlers, e.g.
    /// video codecs only if the display handler decodes them).
    pub(crate) caps: fn(&Session) -> Caps,
    /// Builds the handler once the link is up, before the reader starts.
    /// May send initial messages (e.g. `DISPLAY_INIT`) with `ctx.sender`.
    pub(crate) create: fn(&ChannelCtx) -> Result<Created>,
}

/// Registered sub-channel implementations. Channel modules add their spec
/// here.
pub(crate) static CHANNELS: &[ChannelSpec] = &[
    playback::SPEC,
    record::SPEC,
    inputs::SPEC,
    cursor::SPEC,
    port::SPEC,
    port::WEBDAV_SPEC,
    display::SPEC,
];

/// A channel type and the predicate deciding whether to connect it.
pub(crate) type ChannelFilter = (ChannelType, fn(&Session) -> bool);

/// Opt-in channel types: a listed channel of one of these types is
/// connected only if its predicate holds (e.g. the embedder registered the
/// matching handler); otherwise it is reported as
/// [`Event::ChannelSkipped`]. Types not listed here are always connected
/// when they have a [`ChannelSpec`].
pub(crate) static CHANNEL_FILTERS: &[ChannelFilter] = &[
    (ChannelType::PORT, port::port_wanted),
    (ChannelType::WEBDAV, port::webdav_wanted),
];

/// Whether channels of type `ty` should be connected (see
/// [`CHANNEL_FILTERS`]).
pub(crate) fn channel_wanted(session: &Session, ty: ChannelType) -> bool {
    CHANNEL_FILTERS
        .iter()
        .filter(|(t, _)| *t == ty)
        .all(|(_, wanted)| wanted(session))
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Client options for [`Client::connect_with_config`].
#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub(crate) channel_list_timeout: Duration,
    pub(crate) max_message_size: u32,
    pub(crate) client_mouse: bool,
    pub(crate) agent: bool,
    pub(crate) close_timeout: Duration,
    pub(crate) link_timeout: Duration,
    pub(crate) channel_wait_timeout: Duration,
    pub(crate) preferred_compression: Option<ImageCompression>,
    pub(crate) preferred_video_codecs: Option<Vec<VideoCodecType>>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            channel_list_timeout: Duration::from_secs(10),
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
            client_mouse: true,
            agent: true,
            close_timeout: Duration::from_secs(5),
            link_timeout: Duration::from_secs(10),
            channel_wait_timeout: Duration::from_secs(5),
            preferred_compression: None,
            preferred_video_codecs: None,
        }
    }
}

impl ClientConfig {
    /// Default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// How long [`Client::connect`] waits for `MAIN_INIT` and the channel
    /// list (default 10 s).
    pub fn channel_list_timeout(mut self, t: Duration) -> Self {
        self.channel_list_timeout = t;
        self
    }

    /// Largest accepted message body on any channel (default 10 MiB).
    pub fn max_message_size(mut self, n: u32) -> Self {
        self.max_message_size = n;
        self
    }

    /// Request client (absolute) mouse mode whenever the server allows it
    /// (default `true`).
    pub fn client_mouse(mut self, on: bool) -> Self {
        self.client_mouse = on;
        self
    }

    /// Talk to the guest agent (default `true`). When off, agent features
    /// (clipboard, monitors config, file transfer) are unavailable.
    pub fn agent(mut self, on: bool) -> Self {
        self.agent = on;
        self
    }

    /// How long [`Client::close`] waits for the channel threads to exit
    /// (default 5 s).
    pub fn close_timeout(mut self, t: Duration) -> Self {
        self.close_timeout = t;
        self
    }

    /// How long the link handshake of each channel may take, from the TCP
    /// connection to the link result (default 10 s). A server that accepts
    /// the connection but never answers fails the channel with
    /// [`Error::Timeout`](crate::Error::Timeout) instead of hanging
    /// [`Client::connect`].
    ///
    /// The handshake is aborted through the transport's closer
    /// ([`ChannelStream::with_closer`]; [`TcpConnector`] sets one). A
    /// transport without a closer cannot be interrupted and is not timed.
    pub fn link_timeout(mut self, t: Duration) -> Self {
        self.link_timeout = t;
        self
    }

    /// Longest time a channel blocks on a `WAIT_FOR_CHANNELS` request
    /// (also carried by the display `INVAL_ALL_PIXMAPS`) before going on
    /// anyway, as spice-gtk does (default 5 s). The timeout is reported as
    /// [`Event::MessageError`].
    pub fn channel_wait_timeout(mut self, t: Duration) -> Self {
        self.channel_wait_timeout = t;
        self
    }

    /// Image compression to ask the server for with `PREFERRED_COMPRESSION`
    /// on every display channel (default `None`: nothing is sent and the
    /// server keeps its configured compression).
    pub fn preferred_compression(mut self, c: Option<ImageCompression>) -> Self {
        self.preferred_compression = c;
        self
    }

    /// Video codecs to announce with `PREFERRED_VIDEO_CODEC_TYPE`, most
    /// preferred first. Codecs the client cannot decode (MJPEG is built in;
    /// others only if
    /// [`DisplayHandler::video_codec_supported`](crate::handler::DisplayHandler::video_codec_supported)
    /// accepts them) are left out; if none remains, nothing is sent.
    ///
    /// Default: the embedder's codecs (H.264, VP9, VP8, H.265 in that
    /// order), then MJPEG.
    pub fn preferred_video_codecs(
        mut self,
        codecs: impl IntoIterator<Item = VideoCodecType>,
    ) -> Self {
        self.preferred_video_codecs = Some(codecs.into_iter().collect());
        self
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

struct ClientInner {
    session: Arc<Session>,
    main: Arc<MainShared>,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        self.session.close(None);
    }
}

/// A connected SPICE session. Cheap to clone; the session closes when the
/// last clone is dropped or [`close`](Self::close) is called.
#[derive(Clone)]
pub struct Client {
    inner: Arc<ClientInner>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("session_id", &self.session_id())
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Connects with default options. See
    /// [`connect_with_config`](Self::connect_with_config).
    pub fn connect(
        connector: impl Connector + 'static,
        password: &str,
        handlers: Handlers,
    ) -> Result<Client> {
        Self::connect_with_config(connector, password, handlers, ClientConfig::default())
    }

    /// Links the main channel, waits for `MAIN_INIT` and the channel list,
    /// then connects every listed sub-channel this crate implements
    /// (channels without an implementation are reported as
    /// [`Event::ChannelSkipped`]; a sub-channel that fails to connect is
    /// reported as [`Event::ChannelConnectFailed`] and skipped).
    pub fn connect_with_config(
        connector: impl Connector + 'static,
        password: &str,
        handlers: Handlers,
        config: ClientConfig,
    ) -> Result<Client> {
        Self::connect_inner(Box::new(connector), password, handlers, config, CHANNELS)
    }

    pub(crate) fn connect_inner(
        connector: Box<dyn Connector>,
        password: &str,
        handlers: Handlers,
        config: ClientConfig,
        specs: &'static [ChannelSpec],
    ) -> Result<Client> {
        let timeout = config.channel_list_timeout;
        let session = Session::new(connector, password.to_owned(), handlers, config, specs);
        let linked = conn::open(&session, ChannelType::MAIN, 0, main::main_caps())?;
        let main = MainShared::new(session.clone(), linked.sender.clone());
        let client = Client {
            inner: Arc::new(ClientInner {
                session: session.clone(),
                main: main.clone(),
            }),
        };
        session.register_channel(&linked.sender, None)?;
        session.handlers.event(Event::ChannelConnected {
            channel: ChannelType::MAIN,
            id: 0,
        });
        conn::start(
            &session,
            linked,
            Box::new(MainChannel {
                shared: main.clone(),
            }),
        )?;
        let list = match session.wait_channel_list(timeout) {
            Ok(l) => l,
            Err(e) => {
                client.close();
                return Err(e);
            }
        };
        session.connect_channels(&list);
        Ok(client)
    }

    pub(crate) fn session(&self) -> &Arc<Session> {
        &self.inner.session
    }

    /// The state registered by sub-channel `ty`/`id` ([`Created::state`]),
    /// downcast to `T`. `None` if the channel is not live or holds another
    /// type. Channel modules build their public accessors on this.
    #[allow(dead_code)]
    pub(crate) fn channel_state<T: Send + Sync + 'static>(
        &self,
        ty: ChannelType,
        id: u8,
    ) -> Option<Arc<T>> {
        self.session()
            .channel_state(ty, id)
            .and_then(|s| s.downcast::<T>().ok())
    }

    /// The session id assigned by the server.
    pub fn session_id(&self) -> u32 {
        self.session().session_id()
    }

    /// The current server multimedia time in ms (Go `MediaTime`).
    pub fn mm_time(&self) -> u32 {
        self.session().clock.mm_time()
    }

    /// The server multimedia clock (for `until`, Go `MediaTill`).
    pub fn clock(&self) -> &MediaClock {
        &self.session().clock
    }

    /// The mouse mode in effect.
    pub fn mouse_mode(&self) -> MouseMode {
        self.session().mouse_mode()
    }

    /// The mouse modes the server allows.
    pub fn supported_mouse_modes(&self) -> MouseMode {
        self.session().supported_mouse_modes()
    }

    /// Asks the server to switch mouse mode. The change is confirmed by a
    /// `MOUSE_MODE` message ([`Event::MouseMode`]).
    pub fn request_mouse_mode(&self, mode: MouseMode) -> Result<()> {
        self.inner.main.request_mouse_mode(mode)
    }

    /// Live channels (type, id), main included.
    pub fn channels(&self) -> Vec<(ChannelType, u8)> {
        self.session().channels()
    }

    /// The VM name, if the server sent it.
    pub fn name(&self) -> Option<String> {
        self.inner.main.name()
    }

    /// The VM UUID, if the server sent it.
    pub fn uuid(&self) -> Option<[u8; 16]> {
        self.inner.main.uuid()
    }

    /// Whether a guest agent is connected (and agent support is enabled).
    pub fn agent_connected(&self) -> bool {
        self.inner.main.agent_connected()
    }

    /// The capabilities the guest agent announced, once it has.
    pub fn agent_caps(&self) -> Option<AgentCaps> {
        self.inner.main.agent_caps()
    }

    /// Sends a monitor layout to the guest agent (Go `MonitorConfig`): the
    /// guest resizes its displays to match.
    pub fn set_monitors(&self, monitors: &[MonitorConfig]) -> Result<()> {
        self.inner.main.set_monitors(monitors)
    }

    /// Single-monitor shorthand for [`set_monitors`](Self::set_monitors)
    /// (Go `UpdateView`): one `width`×`height` 32-bit monitor at 0,0.
    pub fn update_view(&self, width: u32, height: u32) -> Result<()> {
        self.set_monitors(&[MonitorConfig {
            width,
            height,
            depth: 32,
            x: 0,
            y: 0,
        }])
    }

    /// Takes ownership of the guest clipboard `selection`, offering
    /// `formats`. The guest then asks for data through
    /// [`ClipboardHandler::request`](crate::handler::ClipboardHandler::request).
    pub fn clipboard_grab(
        &self,
        selection: ClipboardSelection,
        formats: &[ClipboardFormat],
    ) -> Result<()> {
        self.inner.main.clipboard_grab(selection, formats)
    }

    /// Gives up ownership of `selection`.
    pub fn clipboard_release(&self, selection: ClipboardSelection) -> Result<()> {
        self.inner.main.clipboard_release(selection)
    }

    /// Fetches the guest clipboard in `format`, blocking until the guest
    /// answers or `timeout` passes ([`Error::Timeout`](crate::Error::Timeout)). Fails with
    /// [`Error::Unsupported`](crate::Error::Unsupported) if no agent is connected or the guest cannot
    /// provide the format. Do not call it from a handler callback: the
    /// answer is processed by the main channel thread.
    pub fn request_clipboard(
        &self,
        selection: ClipboardSelection,
        format: ClipboardFormat,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        self.inner
            .main
            .request_clipboard(selection, format, timeout)
    }

    /// Starts sending a file of `size` bytes, read from `reader`, to the
    /// guest (it lands in the guest user's download directory as `name`).
    /// Returns the transfer id; progress goes to the
    /// [`FileTransferHandler`](crate::handler::FileTransferHandler).
    ///
    /// The reader is read on the main channel thread as the agent window
    /// allows, so it should not block for long.
    pub fn send_file(
        &self,
        name: &str,
        size: u64,
        reader: impl Read + Send + 'static,
    ) -> Result<u32> {
        self.inner.main.send_file(name, size, Box::new(reader))
    }

    /// Cancels transfer `id`. Returns `false` if it is not in progress.
    pub fn cancel_file(&self, id: u32) -> bool {
        self.inner.main.cancel_file(id)
    }

    /// Whether the session is closed.
    pub fn is_closed(&self) -> bool {
        self.session().is_closed()
    }

    /// Why the session ended, if the server or transport ended it (`None`
    /// while open or after a local [`close`](Self::close)).
    pub fn close_reason(&self) -> Option<String> {
        self.session().close_error()
    }

    /// Closes every channel and waits (up to the configured close timeout)
    /// for the channel threads to exit. Idempotent.
    pub fn close(&self) {
        let s = self.session();
        s.close(None);
        s.wait_finished(Some(s.config.close_timeout));
        s.join_finished();
    }

    /// Blocks until the session is closed (by the server, the transport or
    /// another thread) and its threads have exited, or until `timeout`.
    /// Returns `true` if the session is fully closed.
    pub fn wait_closed(&self, timeout: Option<Duration>) -> bool {
        let s = self.session();
        let done = s.wait_finished(timeout);
        if done {
            s.join_finished();
        }
        done
    }
}

#[cfg(test)]
mod tests {
    //! The sub-channel plug-in path, with a test [`ChannelSpec`] against a
    //! minimal in-process server. (The full mock server lives in
    //! `tests/common`.)

    use super::*;
    use crate::wire::consts::{CommonCap, MainMsgc};
    use crate::wire::header::Framing;
    use crate::wire::msg::OutMessage;
    use crate::wire::msg::main::{self as main_msg, Init};
    use crate::wire::types::ChannelId;
    use purecrypto::bignum::BoxedUint;
    use purecrypto::hash::Sha1;
    use purecrypto::rng::OsRng;
    use purecrypto::rsa::BoxedRsaPrivateKey;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Linked {
        s: TcpStream,
        framing: Framing,
        connection_id: u32,
        ty: u8,
        channel_caps: u32,
    }

    impl Linked {
        fn send(&mut self, t: u16, body: &[u8]) {
            let b = self.framing.encode(1, t, body).unwrap();
            self.s.write_all(&b).unwrap();
        }
        fn recv(&mut self) -> (u16, Vec<u8>) {
            let f = self.framing.read_frame(&mut self.s).unwrap();
            (f.header.msg_type, f.data)
        }
    }

    fn u32_at(b: &[u8], o: usize) -> u32 {
        u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
    }

    fn serve_link(key: &BoxedRsaPrivateKey, mut s: TcpStream) -> Linked {
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut hdr = [0u8; 16];
        s.read_exact(&mut hdr).unwrap();
        let mut mess = vec![0u8; u32_at(&hdr, 12) as usize];
        s.read_exact(&mut mess).unwrap();
        let n_common = u32_at(&mess, 6) as usize;
        let n_channel = u32_at(&mess, 10) as usize;
        let off = u32_at(&mess, 14) as usize;
        let channel_caps = if n_channel > 0 {
            u32_at(&mess, off + 4 * n_common)
        } else {
            0
        };
        let mut body = 0u32.to_le_bytes().to_vec();
        body.extend_from_slice(&key.public_key().to_spki_der());
        let common = (1u32 << CommonCap::PROTOCOL_AUTH_SELECTION.0)
            | (1 << CommonCap::AUTH_SPICE.0)
            | (1 << CommonCap::MINI_HEADER.0);
        for v in [1u32, 1, 178, common, u32::MAX] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = b"REDQ".to_vec();
        for v in [2u32, 2, body.len() as u32] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&body);
        s.write_all(&out).unwrap();
        let mut mech = [0u8; 4];
        s.read_exact(&mut mech).unwrap();
        let mut ticket = [0u8; 128];
        s.read_exact(&mut ticket).unwrap();
        assert_eq!(key.decrypt_oaep::<Sha1>(&ticket, &[]).unwrap(), b"pw\0");
        s.write_all(&[0; 4]).unwrap();
        Linked {
            s,
            framing: Framing::new(true),
            connection_id: u32_at(&mess, 0),
            ty: mess[4],
            channel_caps,
        }
    }

    static CLOSED: Mutex<bool> = Mutex::new(false);

    struct Echo(Arc<AtomicU32>);

    impl ChannelHandler for Echo {
        fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()> {
            if msg_type != 150 {
                ctx.unknown_message(msg_type, data);
                return Ok(());
            }
            self.0.fetch_add(1, Ordering::SeqCst);
            assert!(ctx.sender.has_cap(0u32));
            ctx.sender.send(&OutMessage::new(151u16, data.to_vec()))
        }
        fn closed(&mut self, _ctx: &ChannelCtx) {
            *CLOSED.lock().unwrap() = true;
        }
    }

    static TEST_SPECS: &[ChannelSpec] = &[ChannelSpec {
        channel_type: ChannelType::INPUTS,
        caps: |_| Caps::from_bits([0u32]),
        create: |ctx| {
            ctx.sender.send(&OutMessage::new(101u16, b"hi".to_vec()))?;
            let n = Arc::new(AtomicU32::new(0));
            Ok(Created {
                handler: Box::new(Echo(n.clone())),
                state: Some(n),
            })
        },
    }];

    #[derive(Default)]
    struct Events(Mutex<Vec<Event>>);
    impl crate::handler::EventHandler for Events {
        fn on_event(&self, e: Event) {
            self.0.lock().unwrap().push(e);
        }
    }

    fn wait(mut f: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(std::time::Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn sub_channel_plugin() {
        let key = BoxedRsaPrivateKey::generate(1024, BoxedUint::from_u64(65537), &mut OsRng, 12);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let mut main = serve_link(&key, listener.accept().unwrap().0);
            assert_eq!((main.ty, main.connection_id), (1, 0));
            let init = Init {
                session_id: 77,
                agent_tokens: 10,
                ..Init::default()
            };
            let m = init.encode();
            main.send(m.msg_type, &m.data);
            while main.recv().0 != MainMsgc::ATTACH_CHANNELS.0 {}
            let m = main_msg::channels_list(&[
                ChannelId {
                    channel_type: ChannelType::INPUTS.0,
                    id: 0,
                },
                ChannelId {
                    channel_type: ChannelType::CURSOR.0,
                    id: 0,
                },
            ]);
            main.send(m.msg_type, &m.data);
            let inputs = serve_link(&key, listener.accept().unwrap().0);
            (main, inputs)
        });
        let events = Arc::new(Events::default());
        let client = Client::connect_inner(
            Box::new(TcpConnector::new(addr)),
            "pw",
            Handlers::new().with_events(events.clone()),
            ClientConfig::new(),
            TEST_SPECS,
        )
        .unwrap();
        let (mut main, mut inputs) = server.join().unwrap();

        // The sub-link carries the session id and our channel caps.
        assert_eq!(inputs.ty, ChannelType::INPUTS.0);
        assert_eq!(inputs.connection_id, 77);
        assert_eq!(inputs.channel_caps, 1);
        assert_eq!(
            client.channels(),
            vec![(ChannelType::MAIN, 0), (ChannelType::INPUTS, 0)]
        );
        assert!(events.0.lock().unwrap().contains(&Event::ChannelSkipped {
            channel: ChannelType::CURSOR,
            id: 0
        }));

        // `create` may send; the handler gets messages and replies.
        assert_eq!(inputs.recv(), (101, b"hi".to_vec()));
        inputs.send(150, b"ping");
        assert_eq!(inputs.recv(), (151, b"ping".to_vec()));
        let state = client
            .channel_state::<AtomicU32>(ChannelType::INPUTS, 0)
            .unwrap();
        assert_eq!(state.load(Ordering::SeqCst), 1);
        assert!(client.channel_state::<u8>(ChannelType::INPUTS, 0).is_none());

        // Losing a sub-channel keeps the session.
        drop(inputs);
        wait(|| *CLOSED.lock().unwrap());
        wait(|| client.channels() == vec![(ChannelType::MAIN, 0)]);
        assert!(!client.is_closed());
        assert!(
            client
                .channel_state::<AtomicU32>(ChannelType::INPUTS, 0)
                .is_none()
        );

        client.close();
        let mut b = [0u8; 1];
        assert_eq!(main.s.read(&mut b).unwrap(), 0);
        assert!(client.wait_closed(Some(Duration::from_secs(1))));
    }
}
