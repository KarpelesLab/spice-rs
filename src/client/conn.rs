//! Per-channel connection: link handshake, a reader thread, a writer behind
//! a mutex, and the common messages (ack window, ping, notify, ...).
//!
//! Channel-specific logic plugs in through [`ChannelHandler`]: the reader
//! thread hands it every message that is not a common one, together with
//! a [`ChannelCtx`] giving access to the session (handlers, clock, mouse
//! mode) and to a [`ChannelSender`] for replies.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::session::Session;
use crate::handler::Event;
use crate::wire::consts::{BaseMsg, Caps, ChannelType};
use crate::wire::header::{Framing, SerialCounter};
use crate::wire::link::{LinkInfo, LinkParams, handshake};
use crate::wire::msg::OutMessage;
use crate::wire::msg::common::{BaseServerMsg, CommonAction, CommonState};
use crate::wire::types::ChannelWait;
use crate::{Error, Result};

/// Channel-specific message processing, run on the channel's reader thread.
pub(crate) trait ChannelHandler: Send {
    /// Handles one channel-specific (non-common) message.
    ///
    /// Return `Err(Error::Closed)` to close the channel; any other error is
    /// reported as [`Event::MessageError`] and the message is skipped.
    /// Unknown message types should be reported with
    /// [`ChannelCtx::unknown_message`].
    fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()>;

    /// The channel closed (reader thread exiting). Release resources and
    /// wake anything waiting on this channel.
    fn closed(&mut self, ctx: &ChannelCtx) {
        let _ = ctx;
    }
}

/// What a [`ChannelHandler`] can reach: the session and its own sender.
#[derive(Clone)]
pub(crate) struct ChannelCtx {
    /// The session (handlers, clock, mouse mode, config, threads).
    pub(crate) session: Arc<Session>,
    /// This channel's writer.
    pub(crate) sender: ChannelSender,
}

impl ChannelCtx {
    /// Channel type.
    pub(crate) fn channel_type(&self) -> ChannelType {
        self.sender.channel_type()
    }

    /// Channel id.
    pub(crate) fn id(&self) -> u8 {
        self.sender.id()
    }

    /// Sends an event to the embedder.
    pub(crate) fn event(&self, ev: Event) {
        self.session.handlers.event(ev);
    }

    /// Reports a message type the channel does not handle.
    pub(crate) fn unknown_message(&self, msg_type: u16, data: &[u8]) {
        self.event(Event::UnknownMessage {
            channel: self.channel_type(),
            id: self.id(),
            msg_type,
            size: data.len(),
        });
    }

    /// Blocks until the channels named in `waits` have processed the
    /// messages with the given serials (`WAIT_FOR_CHANNELS`), up to
    /// [`ClientConfig::channel_wait_timeout`](super::ClientConfig::channel_wait_timeout).
    /// Channels that are not connected are not waited for. A timeout is
    /// reported as [`Event::MessageError`] and processing goes on.
    pub(crate) fn wait_for_channels(&self, msg_type: u16, waits: &[ChannelWait]) {
        let timeout = self.session.config.channel_wait_timeout;
        let missed = self.session.wait_for_channels(&self.sender, waits, timeout);
        if !missed.is_empty() {
            let list: Vec<String> = missed
                .iter()
                .map(|w| {
                    format!(
                        "{}:{} serial {}",
                        ChannelType(w.channel_type),
                        w.channel_id,
                        w.message_serial
                    )
                })
                .collect();
            self.event(Event::MessageError {
                channel: self.channel_type(),
                id: self.id(),
                msg_type,
                error: format!("timed out waiting for {}", list.join(", ")),
            });
        }
    }
}

/// Aborts a transport (see [`ChannelStream`](super::ChannelStream)).
type Closer = Arc<dyn Fn() + Send + Sync>;

struct ConnShared {
    channel_type: ChannelType,
    id: u8,
    framing: Framing,
    link: LinkInfo,
    writer: Mutex<Box<dyn Write + Send>>,
    serial: SerialCounter,
    closed: AtomicBool,
    closer: Option<Closer>,
}

/// Thread-safe handle for writing messages on one channel. Cheap to clone.
#[derive(Clone)]
pub(crate) struct ChannelSender(Arc<ConnShared>);

impl std::fmt::Debug for ChannelSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ChannelSender({}:{})", self.0.channel_type, self.0.id)
    }
}

impl ChannelSender {
    /// Channel type.
    pub(crate) fn channel_type(&self) -> ChannelType {
        self.0.channel_type
    }

    /// Channel id.
    pub(crate) fn id(&self) -> u8 {
        self.0.id
    }

    /// The negotiated link parameters (caps, framing).
    #[allow(dead_code)] // for sub-channel modules
    pub(crate) fn link_info(&self) -> &LinkInfo {
        &self.0.link
    }

    /// Whether channel capability `bit` was negotiated (both sides offered
    /// it).
    #[allow(dead_code)] // for sub-channel modules
    pub(crate) fn has_cap(&self, bit: impl Into<u32>) -> bool {
        self.0.link.channel_caps.test(bit)
    }

    /// Sends one message. Fails with [`Error::Closed`] once the channel is
    /// closed; a write error closes the channel.
    pub(crate) fn send(&self, msg: &OutMessage) -> Result<()> {
        self.send_raw(msg.msg_type, &msg.data)
    }

    /// Sends one message from a type id and body.
    pub(crate) fn send_raw(&self, msg_type: u16, body: &[u8]) -> Result<()> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let mut w = self.0.writer.lock().unwrap_or_else(|e| e.into_inner());
        // Serial assigned under the lock so serials hit the wire in order.
        let serial = if self.0.framing.mini_header {
            0
        } else {
            self.0.serial.next()
        };
        let buf = self.0.framing.encode(serial, msg_type, body)?;
        let res = w.write_all(&buf).and_then(|()| w.flush());
        drop(w);
        if let Err(e) = res {
            self.close();
            return Err(Error::Io(e));
        }
        Ok(())
    }

    /// Whether the channel is closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.0.closed.load(Ordering::Acquire)
    }

    /// Closes the channel: further sends fail and the transport closer (if
    /// any) aborts the reader. Idempotent.
    pub(crate) fn close(&self) {
        if !self.0.closed.swap(true, Ordering::AcqRel)
            && let Some(c) = &self.0.closer
        {
            c();
        }
    }
}

/// Read + write view over the two transport halves, for the handshake.
struct Duplex<'a> {
    r: &'a mut (dyn Read + Send),
    w: &'a mut (dyn Write + Send),
}

impl Read for Duplex<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.r.read(buf)
    }
}

impl Write for Duplex<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.w.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// A linked channel whose reader thread is not started yet.
pub(crate) struct Linked {
    pub(crate) sender: ChannelSender,
    reader: Box<dyn Read + Send>,
}

/// Connects and links channel `channel_type`/`id`, offering `caps`.
pub(crate) fn open(
    session: &Arc<Session>,
    channel_type: ChannelType,
    id: u8,
    caps: Caps,
) -> Result<Linked> {
    if session.is_closed() {
        return Err(Error::Closed);
    }
    let stream = session.connector.connect(channel_type, id)?;
    let (mut reader, mut writer) = (stream.reader, stream.writer);
    let closer: Option<Closer> = stream.closer.map(Arc::from);
    let params = LinkParams::new(
        session.session_id(),
        channel_type,
        id,
        session.password.as_str(),
    )
    .with_channel_caps(caps);
    let info = {
        let mut d = Duplex {
            r: &mut *reader,
            w: &mut *writer,
        };
        let timeout = session.config.link_timeout;
        match with_timeout(timeout, closer.as_ref(), || handshake(&mut d, &params)) {
            Ok(i) => i,
            Err(e) => {
                if let Some(c) = &closer {
                    c();
                }
                return Err(e);
            }
        }
    };
    let framing = info
        .framing()
        .with_max_message_size(session.config.max_message_size);
    let sender = ChannelSender(Arc::new(ConnShared {
        channel_type,
        id,
        framing,
        link: info,
        writer: Mutex::new(writer),
        serial: SerialCounter::new(),
        closed: AtomicBool::new(false),
        closer,
    }));
    Ok(Linked { sender, reader })
}

/// Runs `f`, aborting the transport with `closer` if it takes longer than
/// `timeout` (the blocked I/O then fails and the result is
/// [`Error::Timeout`]). Without a closer `f` just runs.
fn with_timeout<T>(
    timeout: Duration,
    closer: Option<&Closer>,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let Some(closer) = closer else {
        return f();
    };
    let done = Mutex::new(false);
    let cond = Condvar::new();
    let fired = AtomicBool::new(false);
    let res = thread::scope(|s| {
        let timer = thread::Builder::new()
            .name("spice-link-timer".into())
            .spawn_scoped(s, || {
                let deadline = Instant::now() + timeout;
                let mut g = done.lock().unwrap_or_else(|e| e.into_inner());
                while !*g {
                    let now = Instant::now();
                    if now >= deadline {
                        fired.store(true, Ordering::Release);
                        drop(g);
                        closer();
                        return;
                    }
                    g = cond
                        .wait_timeout(g, deadline - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            });
        if let Err(e) = timer {
            return Err(Error::Io(e));
        }
        let res = f();
        *done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cond.notify_all();
        res
    });
    if fired.load(Ordering::Acquire) {
        // Even if `f` finished just in time, the transport is closed now.
        return Err(Error::Timeout);
    }
    res
}

/// Starts the reader thread of a linked channel, driving `handler`.
pub(crate) fn start(
    session: &Arc<Session>,
    linked: Linked,
    handler: Box<dyn ChannelHandler>,
) -> Result<()> {
    let Linked { sender, reader } = linked;
    let ctx = ChannelCtx {
        session: session.clone(),
        sender: sender.clone(),
    };
    let name = format!("spice-{}-{}", sender.channel_type(), sender.id());
    let res = session.spawn(name, move || {
        let mut guard = PanicGuard(Some(ctx.clone()));
        reader_loop(ctx, reader, handler);
        guard.0 = None;
    });
    if res.is_err() {
        sender.close();
    }
    res
}

/// Closes the channel if the reader thread unwinds (a panicking embedder
/// callback), so the session still learns the channel is gone.
struct PanicGuard(Option<ChannelCtx>);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if let Some(ctx) = self.0.take() {
            ctx.sender.close();
            ctx.session.channel_closed(
                ctx.channel_type(),
                ctx.id(),
                Some("channel thread panicked".into()),
            );
        }
    }
}

fn reader_loop(
    ctx: ChannelCtx,
    mut reader: Box<dyn Read + Send>,
    mut handler: Box<dyn ChannelHandler>,
) {
    let sender = &ctx.sender;
    let framing = sender.0.framing;
    let (channel, id) = (sender.channel_type(), sender.id());
    let mut common = CommonState::new();
    let mut out = Vec::new();
    // Frames received: the serial of the last one with the mini header
    // (the server numbers every frame; the mini header just omits it).
    let mut frames: u64 = 0;
    let error: Option<String> = 'outer: loop {
        if sender.is_closed() {
            break None;
        }
        let frame = match framing.read_frame(&mut *reader) {
            Ok(f) => f,
            Err(e) => {
                break if sender.is_closed() {
                    None
                } else {
                    Some(e.to_string())
                };
            }
        };
        frames = frames.wrapping_add(1);
        let serial = if framing.mini_header {
            frames
        } else {
            frame.header.serial
        };
        // The ack window counts frames: spice-server counts each message
        // it sends, a sub-list or a `SPICE_MSG_LIST` being one message.
        out.clear();
        common.frame_received(&mut out);
        if let Err(e) = send_all(sender, &out) {
            break e;
        }
        let msgs = match frame.messages() {
            Ok(m) => m,
            Err(e) => {
                ctx.event(Event::MessageError {
                    channel,
                    id,
                    msg_type: frame.header.msg_type,
                    error: e.to_string(),
                });
                ctx.session.frame_processed(channel, id, serial);
                continue;
            }
        };
        for m in msgs {
            out.clear();
            let res = common.handle_message(m.msg_type, m.data, &mut out);
            if let Err(e) = send_all(sender, &out) {
                break 'outer e;
            }
            let res = match res {
                Ok(CommonAction::NotCommon) => handler.handle(&ctx, m.msg_type, m.data),
                Ok(CommonAction::Event(BaseServerMsg::WaitForChannels(waits))) => {
                    ctx.wait_for_channels(BaseMsg::WAIT_FOR_CHANNELS.0, &waits);
                    common_event(&ctx, m.msg_type, BaseServerMsg::WaitForChannels(waits));
                    Ok(())
                }
                Ok(CommonAction::Event(b)) => {
                    common_event(&ctx, m.msg_type, b);
                    Ok(())
                }
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            };
            match res {
                Ok(()) => {}
                Err(Error::Closed) => break 'outer None,
                Err(e) => ctx.event(Event::MessageError {
                    channel,
                    id,
                    msg_type: m.msg_type,
                    error: e.to_string(),
                }),
            }
        }
        ctx.session.frame_processed(channel, id, serial);
    };
    sender.close();
    handler.closed(&ctx);
    ctx.session.channel_closed(channel, id, error);
}

/// Sends the common replies. On failure, returns the reader's exit reason.
fn send_all(sender: &ChannelSender, out: &[OutMessage]) -> std::result::Result<(), Option<String>> {
    for o in out {
        if let Err(e) = sender.send(o) {
            return Err(if sender.is_closed() && matches!(e, Error::Closed) {
                None
            } else {
                Some(e.to_string())
            });
        }
    }
    Ok(())
}

fn common_event(ctx: &ChannelCtx, msg_type: u16, m: BaseServerMsg<'_>) {
    let (channel, id) = (ctx.channel_type(), ctx.id());
    let ev = match m {
        BaseServerMsg::Notify(n) => Event::Notify {
            channel,
            id,
            severity: n.severity,
            visibility: n.visibility,
            what: n.what,
            message: n.message_lossy(),
        },
        BaseServerMsg::Disconnecting(d) => Event::Disconnecting {
            channel,
            id,
            reason: d.reason,
        },
        BaseServerMsg::WaitForChannels(waits) => Event::WaitForChannels { channel, id, waits },
        _ => Event::Migration {
            channel,
            id,
            msg_type,
        },
    };
    ctx.event(ev);
}
