//! Port channels (SpiceVMC named byte pipes) and the WebDAV channel.
//!
//! # Generic ports
//!
//! A port channel connects the client to a named guest character device
//! (QEMU `-chardev spiceport,name=…`). The server announces the name and
//! whether the guest side is open with `PORT_INIT`, reports guest open /
//! close with `PORT_EVENT`, and carries bytes in `SPICEVMC_DATA` (or
//! LZ4-compressed `COMPRESSED_DATA`, which we advertise and decode). Ports
//! are opt-in: they are connected only when a
//! [`PortHandler`](crate::handler::PortHandler) is registered, so the
//! client does not hold ports open (and steal them from other clients)
//! needlessly. [`Client::port`] returns a [`Port`] handle for writing and
//! for sending events (an embedder that "opens" a port sends
//! [`PortEvent::OPENED`], as spice-gtk's `spice_port_channel_event` does).
//!
//! # WebDAV
//!
//! The WebDAV channel (`SPICE_CHANNEL_WEBDAV`, port
//! `org.spice-space.webdav.0`) is a port whose byte stream is the
//! `spice-webdavd` multiplexing protocol (spice-gtk `channel-webdav.c`).
//! The guest daemon accepts local HTTP connections and forwards each one
//! over the port; the client is the WebDAV *server*. Both directions are a
//! sequence of frames:
//!
//! ```text
//! client id : u64 little-endian   (gint64 on both sides)
//! size      : u16 little-endian   (0 = this client is closed)
//! data      : size bytes
//! ```
//!
//! Assumptions (from spice-gtk `channel-webdav.c` and `spice-webdavd.c`;
//! neither is vendored in `spice-research`):
//!
//! - Frames are a pure byte stream: one `DATA` message may hold several
//!   frames or part of one. We parse incrementally and hand bytes to the
//!   connection as they arrive, so at most a 10-byte header is buffered.
//! - A frame with data for an unknown id opens a new connection. A
//!   zero-size frame closes it (a zero-size frame for an unknown id is
//!   ignored). The guest derives ids from pointers, so an id may be reused
//!   after a close; like spice-gtk we keep no tombstones.
//! - Outgoing data is split into frames of at most 65535 bytes, one frame
//!   per `DATA` message; closing sends a zero-size frame.
//! - The client sends `PORT_EVENT OPENED` once the channel is up (spice-gtk
//!   does so in `spice_webdav_channel_up` when its WebDAV server exists).
//!   A `PORT_EVENT CLOSED` from the server closes every connection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::Client;
use super::conn::{ChannelCtx, ChannelHandler, ChannelSender};
use super::session::Session;
use super::{ChannelSpec, Created};
use crate::handler::WebdavConnection;
use crate::wire::consts::{Caps, ChannelType, PortEvent, SpicevmcCap, SpicevmcMsgc};
use crate::wire::msg::port::{self as port_msg, PortServerMsg};
use crate::{Error, Result};

/// Largest `DATA` message body a [`Port::write`] sends (larger writes are
/// split).
pub(crate) const MAX_PORT_CHUNK: usize = 64 * 1024;

/// Largest data size of one WebDAV mux frame.
pub(crate) const MAX_MUX_SIZE: usize = u16::MAX as usize;

/// Mux frame header size (id u64 + size u16).
const MUX_HEADER: usize = 10;

/// Most simultaneous WebDAV connections; further ones are refused.
pub(crate) const MAX_WEBDAV_CLIENTS: usize = 1024;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn vmc_caps(_: &Session) -> Caps {
    Caps::from_bits([SpicevmcCap::DATA_COMPRESS_LZ4])
}

/// The payload of a `DATA` / `COMPRESSED_DATA` message, or `None` for
/// other messages.
fn payload<'a>(m: &PortServerMsg<'a>) -> Result<Option<std::borrow::Cow<'a, [u8]>>> {
    Ok(match m {
        PortServerMsg::Data(d) => Some(std::borrow::Cow::Borrowed(*d)),
        PortServerMsg::CompressedData(c) => Some(c.decompress()?),
        _ => None,
    })
}

// ---------------------------------------------------------------------------
// Generic port
// ---------------------------------------------------------------------------

pub(crate) fn port_wanted(s: &Session) -> bool {
    s.handlers.port().is_some()
}

pub(crate) fn webdav_wanted(s: &Session) -> bool {
    s.handlers.webdav().is_some()
}

/// The port channel spec.
pub(crate) const SPEC: ChannelSpec = ChannelSpec {
    channel_type: ChannelType::PORT,
    caps: vmc_caps,
    create: create_port,
};

struct PortInfo {
    name: Option<String>,
    opened: bool,
}

/// Shared state of a live port channel.
pub(crate) struct PortState {
    sender: ChannelSender,
    info: Mutex<PortInfo>,
}

fn create_port(ctx: &ChannelCtx) -> Result<Created> {
    let state = Arc::new(PortState {
        sender: ctx.sender.clone(),
        info: Mutex::new(PortInfo {
            name: None,
            opened: false,
        }),
    });
    Ok(Created {
        handler: Box::new(PortChannel {
            state: state.clone(),
        }),
        state: Some(state),
    })
}

struct PortChannel {
    state: Arc<PortState>,
}

impl ChannelHandler for PortChannel {
    fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()> {
        let Some(m) = PortServerMsg::parse(msg_type, data)? else {
            ctx.unknown_message(msg_type, data);
            return Ok(());
        };
        let id = ctx.id();
        let h = ctx.session.handlers.port();
        if let Some(bytes) = payload(&m)? {
            if let Some(h) = h
                && !bytes.is_empty()
            {
                h.port_data(id, &bytes);
            }
            return Ok(());
        }
        match m {
            PortServerMsg::Init(init) => {
                let name = init.name_lossy();
                {
                    let mut i = lock(&self.state.info);
                    i.name = Some(name.clone());
                    i.opened = init.opened;
                }
                if let Some(h) = h {
                    h.port_init(id, &name, init.opened);
                }
            }
            PortServerMsg::Event(ev) => {
                if ev == PortEvent::OPENED || ev == PortEvent::CLOSED {
                    lock(&self.state.info).opened = ev == PortEvent::OPENED;
                }
                if let Some(h) = h {
                    h.port_event(id, ev);
                }
            }
            _ => ctx.unknown_message(msg_type, data),
        }
        Ok(())
    }

    fn closed(&mut self, ctx: &ChannelCtx) {
        if let Some(h) = ctx.session.handlers.port() {
            h.port_closed(ctx.id());
        }
    }
}

/// Handle to a live port channel, from [`Client::port`] or
/// [`Client::ports`]. Cheap to clone; usable from any thread.
#[derive(Clone)]
pub struct Port {
    state: Arc<PortState>,
}

impl std::fmt::Debug for Port {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Port")
            .field("channel", &self.channel_id())
            .field("name", &self.name())
            .field("opened", &self.is_opened())
            .finish()
    }
}

impl Port {
    /// The port channel id.
    pub fn channel_id(&self) -> u8 {
        self.state.sender.id()
    }

    /// The port name from `PORT_INIT` (`None` until it arrives).
    pub fn name(&self) -> Option<String> {
        lock(&self.state.info).name.clone()
    }

    /// Whether the guest side is open (from `PORT_INIT` and `PORT_EVENT`).
    pub fn is_opened(&self) -> bool {
        lock(&self.state.info).opened
    }

    /// Whether the channel is closed (writes then fail with
    /// [`Error::Closed`]).
    pub fn is_closed(&self) -> bool {
        self.state.sender.is_closed()
    }

    /// Sends `data` to the guest, split into `DATA` messages of at most
    /// 64 KiB. An empty write sends nothing.
    pub fn write(&self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(MAX_PORT_CHUNK) {
            self.state.sender.send_raw(SpicevmcMsgc::DATA.0, chunk)?;
        }
        Ok(())
    }

    /// Sends a `PORT_EVENT` ([`PortEvent::OPENED`] when the client starts
    /// using the port, [`PortEvent::CLOSED`] when it stops,
    /// [`PortEvent::BREAK`]).
    pub fn send_event(&self, event: PortEvent) -> Result<()> {
        self.state.sender.send(&port_msg::event(event))
    }
}

impl Client {
    /// The live port channel named `name` (as announced by `PORT_INIT`).
    /// Port channels are connected only with a
    /// [`PortHandler`](crate::handler::PortHandler) registered.
    pub fn port(&self, name: &str) -> Option<Port> {
        self.ports()
            .into_iter()
            .find(|p| p.name().as_deref() == Some(name))
    }

    /// Every live port channel (including those whose `PORT_INIT` has not
    /// arrived yet), by channel id.
    pub fn ports(&self) -> Vec<Port> {
        self.channels()
            .into_iter()
            .filter(|(t, _)| *t == ChannelType::PORT)
            .filter_map(|(t, id)| self.channel_state::<PortState>(t, id))
            .map(|state| Port { state })
            .collect()
    }

    /// Whether the WebDAV channel is connected and the guest's
    /// `spice-webdavd` has the port open.
    pub fn webdav_opened(&self) -> bool {
        self.channels()
            .into_iter()
            .filter(|(t, _)| *t == ChannelType::WEBDAV)
            .filter_map(|(t, id)| self.channel_state::<WebdavShared>(t, id))
            .any(|s| s.opened.load(Ordering::Acquire))
    }
}

// ---------------------------------------------------------------------------
// WebDAV
// ---------------------------------------------------------------------------

/// The WebDAV channel spec.
pub(crate) const WEBDAV_SPEC: ChannelSpec = ChannelSpec {
    channel_type: ChannelType::WEBDAV,
    caps: vmc_caps,
    create: create_webdav,
};

type ConnSlot = Arc<Mutex<Box<dyn WebdavConnection>>>;

struct Live {
    stream: Arc<StreamInner>,
    conn: ConnSlot,
}

/// Shared state of a live WebDAV channel.
pub(crate) struct WebdavShared {
    sender: ChannelSender,
    opened: AtomicBool,
    clients: Mutex<HashMap<u64, Live>>,
}

impl WebdavShared {
    /// Removes every connection (marking its stream closed) and tells each
    /// one it closed.
    fn close_all(&self) {
        let all: Vec<Live> = lock(&self.clients).drain().map(|(_, l)| l).collect();
        for l in all {
            l.stream.closed.store(true, Ordering::Release);
            lock(&l.conn).closed();
        }
    }

    /// Sends one mux frame (`data.len() <= MAX_MUX_SIZE`).
    fn send_frame(&self, id: u64, data: &[u8]) -> Result<()> {
        let size = u16::try_from(data.len()).map_err(|_| Error::protocol("mux frame too large"))?;
        let mut buf = Vec::with_capacity(MUX_HEADER + data.len());
        buf.extend_from_slice(&id.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(data);
        self.sender.send_raw(SpicevmcMsgc::DATA.0, &buf)
    }
}

struct StreamInner {
    id: u64,
    closed: AtomicBool,
    shared: Arc<WebdavShared>,
}

/// The client → guest half of one WebDAV mux connection, given to
/// [`WebdavHandler::connect`](crate::handler::WebdavHandler::connect).
/// Cheap to clone; usable from any thread.
#[derive(Clone)]
pub struct WebdavStream {
    inner: Arc<StreamInner>,
}

impl std::fmt::Debug for WebdavStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebdavStream")
            .field("id", &self.inner.id)
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl WebdavStream {
    /// The mux client id chosen by the guest.
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// Whether the connection is closed (by either side, or because the
    /// channel went down).
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire) || self.inner.shared.sender.is_closed()
    }

    /// Sends response bytes to the guest, split into mux frames of at most
    /// 65535 bytes. An empty write sends nothing. Fails with
    /// [`Error::Closed`] once the connection is closed.
    pub fn write(&self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(MAX_MUX_SIZE) {
            if self.inner.closed.load(Ordering::Acquire) {
                return Err(Error::Closed);
            }
            self.inner.shared.send_frame(self.inner.id, chunk)?;
        }
        Ok(())
    }

    /// Closes the connection: the guest gets a zero-size frame and the
    /// [`WebdavConnection`] is dropped without a `closed` call. Idempotent.
    pub fn close(&self) {
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let removed = {
            let mut g = lock(&self.inner.shared.clients);
            match g.get(&self.inner.id) {
                Some(l) if Arc::ptr_eq(&l.stream, &self.inner) => g.remove(&self.inner.id),
                _ => None,
            }
        };
        // Dropped outside the clients lock (and possibly while the reader
        // still holds its own reference to the slot).
        drop(removed);
        let _ = self.inner.shared.send_frame(self.inner.id, &[]);
    }
}

fn create_webdav(ctx: &ChannelCtx) -> Result<Created> {
    let shared = Arc::new(WebdavShared {
        sender: ctx.sender.clone(),
        opened: AtomicBool::new(false),
        clients: Mutex::new(HashMap::new()),
    });
    // We are ready to serve: tell the server (spice-gtk does the same when
    // the channel comes up).
    ctx.sender.send(&port_msg::event(PortEvent::OPENED))?;
    Ok(Created {
        handler: Box::new(WebdavChannel {
            shared: shared.clone(),
            demux: Demux::default(),
        }),
        state: Some(shared),
    })
}

/// Incremental mux frame parser state.
enum Demux {
    /// Reading a frame header (`len` bytes of `buf` filled).
    Header { buf: [u8; MUX_HEADER], len: usize },
    /// Inside a frame's data: `remaining` bytes left, delivered to `to`
    /// (`None` = discard, the connection was refused or closed).
    Body {
        remaining: usize,
        to: Option<ConnSlot>,
    },
}

impl Default for Demux {
    fn default() -> Self {
        Demux::Header {
            buf: [0; MUX_HEADER],
            len: 0,
        }
    }
}

struct WebdavChannel {
    shared: Arc<WebdavShared>,
    demux: Demux,
}

impl WebdavChannel {
    /// The connection for frame data of `id`, opening it if new. `None`
    /// if refused.
    fn open(&mut self, ctx: &ChannelCtx, id: u64) -> Option<ConnSlot> {
        {
            let g = lock(&self.shared.clients);
            if let Some(l) = g.get(&id) {
                return Some(l.conn.clone());
            }
            if g.len() >= MAX_WEBDAV_CLIENTS {
                drop(g);
                let _ = self.shared.send_frame(id, &[]);
                return None;
            }
        }
        let inner = Arc::new(StreamInner {
            id,
            closed: AtomicBool::new(false),
            shared: self.shared.clone(),
        });
        let stream = WebdavStream {
            inner: inner.clone(),
        };
        let conn = ctx
            .session
            .handlers
            .webdav()
            .and_then(|h| h.connect(stream.clone()));
        let Some(conn) = conn else {
            stream.close();
            return None;
        };
        let slot: ConnSlot = Arc::new(Mutex::new(conn));
        lock(&self.shared.clients).insert(
            id,
            Live {
                stream: inner.clone(),
                conn: slot.clone(),
            },
        );
        // `close` sets the flag before looking the id up, so either it
        // removed our entry or we see the flag here.
        if inner.closed.load(Ordering::Acquire) {
            let mut g = lock(&self.shared.clients);
            if g.get(&id).is_some_and(|l| Arc::ptr_eq(&l.stream, &inner)) {
                g.remove(&id);
            }
            return None;
        }
        Some(slot)
    }

    /// The guest closed `id`.
    fn remote_close(&mut self, id: u64) {
        let removed = lock(&self.shared.clients).remove(&id);
        if let Some(l) = removed {
            l.stream.closed.store(true, Ordering::Release);
            lock(&l.conn).closed();
        }
    }

    /// Feeds port bytes through the demultiplexer.
    fn feed(&mut self, ctx: &ChannelCtx, mut data: &[u8]) {
        while !data.is_empty() {
            match &mut self.demux {
                Demux::Header { buf, len } => {
                    let n = (MUX_HEADER - *len).min(data.len());
                    buf[*len..*len + n].copy_from_slice(&data[..n]);
                    *len += n;
                    data = &data[n..];
                    if *len < MUX_HEADER {
                        break;
                    }
                    let (id_bytes, size_bytes) = buf.split_at(8);
                    let id = u64::from_le_bytes(id_bytes.try_into().unwrap_or([0; 8]));
                    let size =
                        usize::from(u16::from_le_bytes(size_bytes.try_into().unwrap_or([0; 2])));
                    self.demux = Demux::default();
                    if size == 0 {
                        self.remote_close(id);
                    } else {
                        let to = self.open(ctx, id);
                        self.demux = Demux::Body {
                            remaining: size,
                            to,
                        };
                    }
                }
                Demux::Body { remaining, to } => {
                    let n = (*remaining).min(data.len());
                    if let Some(c) = to {
                        lock(c).data(&data[..n]);
                    }
                    *remaining -= n;
                    data = &data[n..];
                    if *remaining == 0 {
                        self.demux = Demux::default();
                    }
                }
            }
        }
    }
}

impl ChannelHandler for WebdavChannel {
    fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()> {
        let Some(m) = PortServerMsg::parse(msg_type, data)? else {
            ctx.unknown_message(msg_type, data);
            return Ok(());
        };
        if let Some(bytes) = payload(&m)? {
            self.feed(ctx, &bytes);
            return Ok(());
        }
        let opened = match m {
            PortServerMsg::Init(i) => i.opened,
            PortServerMsg::Event(PortEvent::OPENED) => true,
            PortServerMsg::Event(PortEvent::CLOSED) => false,
            PortServerMsg::Event(_) => return Ok(()),
            _ => {
                ctx.unknown_message(msg_type, data);
                return Ok(());
            }
        };
        self.shared.opened.store(opened, Ordering::Release);
        if !opened {
            // The guest daemon went away: every connection is gone, and a
            // partial frame will not be completed.
            self.demux = Demux::default();
            self.shared.close_all();
        }
        if let Some(h) = ctx.session.handlers.webdav() {
            h.port_opened(opened);
        }
        Ok(())
    }

    fn closed(&mut self, _ctx: &ChannelCtx) {
        self.shared.opened.store(false, Ordering::Release);
        self.demux = Demux::default();
        self.shared.close_all();
    }
}
