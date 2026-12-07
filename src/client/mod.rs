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
pub(crate) mod main;
pub(crate) mod session;

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

pub use clock::MediaClock;
pub use connector::{ChannelStream, Connector, TcpConnector};

use self::conn::{ChannelCtx, ChannelHandler};
use self::main::{MainChannel, MainShared};
use self::session::{ChannelState, Session};
use crate::Result;
use crate::agent::{Caps as AgentCaps, ClipboardFormat, ClipboardSelection};
use crate::handler::{Event, Handlers, MonitorConfig};
use crate::wire::consts::{Caps, ChannelType, MouseMode};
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
    /// Opus only if the audio handler decodes it).
    pub(crate) caps: fn(&Session) -> Caps,
    /// Builds the handler once the link is up, before the reader starts.
    /// May send initial messages (e.g. `DISPLAY_INIT`) with `ctx.sender`.
    pub(crate) create: fn(&ChannelCtx) -> Result<Created>,
}

/// Registered sub-channel implementations. Channel modules add their spec
/// here.
pub(crate) static CHANNELS: &[ChannelSpec] = &[];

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
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            channel_list_timeout: Duration::from_secs(10),
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
            client_mouse: true,
            agent: true,
            close_timeout: Duration::from_secs(5),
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
        let timeout = config.channel_list_timeout;
        let session = Session::new(Box::new(connector), password.to_owned(), handlers, config);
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
