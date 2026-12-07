//! Session-wide shared state: handlers, clock, session id, mouse mode, the
//! live channels and the threads serving them.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::ChannelSpec;
use super::ClientConfig;
use super::clock::MediaClock;
use super::conn::{self, ChannelCtx, ChannelSender};
use super::connector::Connector;
use crate::handler::{Event, Handlers};
use crate::wire::consts::{ChannelType, MouseMode};
use crate::wire::types::{ChannelId, ChannelWait};
use crate::{Error, Result};

/// Per-channel state stored by a [`ChannelSpec`] for public accessors.
pub(crate) type ChannelState = Arc<dyn Any + Send + Sync>;

struct Entry {
    sender: ChannelSender,
    state: Option<ChannelState>,
}

#[derive(Default)]
struct Inner {
    channels: HashMap<(u8, u8), Entry>,
    attempted: HashSet<(u8, u8)>,
    channel_list: Option<Vec<ChannelId>>,
    threads: Vec<JoinHandle<()>>,
    running: usize,
    close_error: Option<String>,
    /// Serial of the last frame each live channel has fully processed
    /// (for `WAIT_FOR_CHANNELS`).
    serials: HashMap<(u8, u8), u64>,
    /// Threads blocked in [`Session::wait_for_channels`].
    serial_waiters: usize,
}

/// State shared by every channel of one client session.
pub(crate) struct Session {
    /// The embedder's handlers.
    pub(crate) handlers: Handlers,
    /// Server multimedia clock.
    pub(crate) clock: MediaClock,
    /// Configuration.
    pub(crate) config: ClientConfig,
    pub(crate) connector: Box<dyn Connector>,
    pub(crate) password: String,
    /// Sub-channel implementations ([`CHANNELS`](super::CHANNELS) outside
    /// tests).
    pub(crate) specs: &'static [ChannelSpec],
    session_id: AtomicU32,
    mouse_mode: AtomicU32,
    supported_mouse_modes: AtomicU32,
    closed: AtomicBool,
    inner: Mutex<Inner>,
    cond: Condvar,
    /// Signalled (with `inner`) when a channel processed a frame or closed,
    /// if someone waits for serials.
    serial_cond: Condvar,
    /// Client-side playback mute, session-wide (survives channel
    /// reconnects).
    pub(crate) playback_mute: AtomicBool,
    /// A playback stream is started (between `START` and `STOP`).
    pub(crate) playback_active: AtomicBool,
    /// Last playback `LATENCY` from the server, in ms (`u32::MAX`: none).
    pub(crate) playback_latency: AtomicU32,
}

/// Decrements the running-thread count when a session thread ends (even by
/// panic).
struct RunGuard(Arc<Session>);

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut g = self.0.lock();
        g.running = g.running.saturating_sub(1);
        drop(g);
        self.0.cond.notify_all();
    }
}

impl Session {
    pub(crate) fn new(
        connector: Box<dyn Connector>,
        password: String,
        handlers: Handlers,
        config: ClientConfig,
        specs: &'static [ChannelSpec],
    ) -> Arc<Self> {
        Arc::new(Session {
            handlers,
            clock: MediaClock::new(),
            config,
            connector,
            password,
            specs,
            session_id: AtomicU32::new(0),
            mouse_mode: AtomicU32::new(MouseMode::SERVER.0),
            supported_mouse_modes: AtomicU32::new(MouseMode::SERVER.0),
            closed: AtomicBool::new(false),
            inner: Mutex::new(Inner::default()),
            cond: Condvar::new(),
            serial_cond: Condvar::new(),
            playback_mute: AtomicBool::new(false),
            playback_active: AtomicBool::new(false),
            playback_latency: AtomicU32::new(u32::MAX),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The session id from `MAIN_INIT` (0 before it).
    pub(crate) fn session_id(&self) -> u32 {
        self.session_id.load(Ordering::Acquire)
    }

    pub(crate) fn set_session_id(&self, id: u32) {
        self.session_id.store(id, Ordering::Release);
    }

    /// The mouse mode in effect.
    pub(crate) fn mouse_mode(&self) -> MouseMode {
        MouseMode(self.mouse_mode.load(Ordering::Acquire))
    }

    /// The mouse modes the server allows.
    pub(crate) fn supported_mouse_modes(&self) -> MouseMode {
        MouseMode(self.supported_mouse_modes.load(Ordering::Acquire))
    }

    pub(crate) fn set_mouse_mode(&self, current: MouseMode, supported: MouseMode) {
        self.supported_mouse_modes
            .store(supported.0, Ordering::Release);
        self.mouse_mode.store(current.0, Ordering::Release);
    }

    /// Whether the session is closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Spawns a session thread. [`Client::close`](super::Client::close)
    /// joins it, so it must exit promptly once the session is closed
    /// (poll [`is_closed`](Self::is_closed) or a channel's
    /// [`ChannelSender::is_closed`]).
    pub(crate) fn spawn<F>(self: &Arc<Self>, name: String, f: F) -> Result<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.lock().running += 1;
        let guard = RunGuard(self.clone());
        // Not holding the lock: on failure the closure (and guard) is
        // dropped inside `spawn`, and the guard locks to decrement.
        let h = thread::Builder::new()
            .name(name)
            .spawn(move || {
                let _guard = guard;
                f();
            })
            .map_err(Error::Io)?;
        self.lock().threads.push(h);
        Ok(())
    }

    /// Records a live channel and its optional public state.
    pub(crate) fn register_channel(
        &self,
        sender: &ChannelSender,
        state: Option<ChannelState>,
    ) -> Result<()> {
        let mut g = self.lock();
        if self.is_closed() {
            drop(g);
            sender.close();
            return Err(Error::Closed);
        }
        g.channels.insert(
            (sender.channel_type().0, sender.id()),
            Entry {
                sender: sender.clone(),
                state,
            },
        );
        Ok(())
    }

    /// The state a channel registered, if it is live.
    pub(crate) fn channel_state(&self, ty: ChannelType, id: u8) -> Option<ChannelState> {
        self.lock()
            .channels
            .get(&(ty.0, id))
            .and_then(|e| e.state.clone())
    }

    /// The sender of a live channel.
    #[allow(dead_code)]
    pub(crate) fn channel_sender(&self, ty: ChannelType, id: u8) -> Option<ChannelSender> {
        self.lock()
            .channels
            .get(&(ty.0, id))
            .map(|e| e.sender.clone())
    }

    /// Live channels.
    pub(crate) fn channels(&self) -> Vec<(ChannelType, u8)> {
        let mut v: Vec<_> = self
            .lock()
            .channels
            .keys()
            .map(|&(t, i)| (ChannelType(t), i))
            .collect();
        v.sort();
        v
    }

    /// Called by a reader thread when its channel ends.
    pub(crate) fn channel_closed(&self, ty: ChannelType, id: u8, error: Option<String>) {
        {
            let mut g = self.lock();
            g.channels.remove(&(ty.0, id));
            g.serials.remove(&(ty.0, id));
        }
        self.serial_cond.notify_all();
        self.handlers.event(Event::ChannelClosed {
            channel: ty,
            id,
            error: error.clone(),
        });
        if ty == ChannelType::MAIN {
            self.close(error);
        }
    }

    /// Closes the whole session: every channel is closed and waiters are
    /// woken. Idempotent. Does not join threads.
    pub(crate) fn close(&self, error: Option<String>) {
        let mut g = self.lock();
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        g.close_error = error;
        let senders: Vec<_> = g.channels.values().map(|e| e.sender.clone()).collect();
        drop(g);
        for s in senders {
            s.close();
        }
        self.cond.notify_all();
        self.serial_cond.notify_all();
        self.handlers.event(Event::SessionClosed);
    }

    /// Records that channel `ty`/`id` has processed the frame with `serial`.
    pub(crate) fn frame_processed(&self, ty: ChannelType, id: u8, serial: u64) {
        let mut g = self.lock();
        g.serials.insert((ty.0, id), serial);
        let wake = g.serial_waiters > 0;
        drop(g);
        if wake {
            self.serial_cond.notify_all();
        }
    }

    /// Blocks until every channel named in `waits` has processed the frame
    /// with the given serial, the session or channel `me` closes, or
    /// `timeout` passes. Channels that are not live (never connected,
    /// skipped, closed) and `me` itself are not waited for. Returns the
    /// waits still unmet on timeout (empty otherwise).
    pub(crate) fn wait_for_channels(
        &self,
        me: &ChannelSender,
        waits: &[ChannelWait],
        timeout: Duration,
    ) -> Vec<ChannelWait> {
        let own = (me.channel_type().0, me.id());
        let deadline = Instant::now() + timeout;
        let mut g = self.lock();
        g.serial_waiters += 1;
        let missed = loop {
            let pending: Vec<ChannelWait> = waits
                .iter()
                .filter(|w| {
                    let key = (w.channel_type, w.channel_id);
                    key != own
                        && g.channels.contains_key(&key)
                        && g.serials.get(&key).copied().unwrap_or(0) < w.message_serial
                })
                .copied()
                .collect();
            if pending.is_empty() || self.is_closed() || me.is_closed() {
                break Vec::new();
            }
            let now = Instant::now();
            if now >= deadline {
                break pending;
            }
            // Bounded slices: closing one channel does not signal.
            let slice = (deadline - now).min(Duration::from_millis(50));
            g = self
                .serial_cond
                .wait_timeout(g, slice)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        };
        g.serial_waiters -= 1;
        missed
    }

    /// Why the session closed, if it was not a local close.
    pub(crate) fn close_error(&self) -> Option<String> {
        self.lock().close_error.clone()
    }

    /// Stores a `CHANNELS_LIST`. Returns `true` for the first list (the one
    /// `Client::connect` waits for); later lists announce new channels.
    pub(crate) fn set_channel_list(&self, list: Vec<ChannelId>) -> bool {
        let mut g = self.lock();
        let first = g.channel_list.is_none();
        if first {
            g.channel_list = Some(list);
        } else if let Some(l) = &mut g.channel_list {
            for c in list {
                if !l.contains(&c) {
                    l.push(c);
                }
            }
        }
        drop(g);
        self.cond.notify_all();
        first
    }

    /// Waits for the first `CHANNELS_LIST`.
    pub(crate) fn wait_channel_list(&self, timeout: Duration) -> Result<Vec<ChannelId>> {
        let deadline = Instant::now() + timeout;
        let mut g = self.lock();
        loop {
            if let Some(l) = &g.channel_list {
                return Ok(l.clone());
            }
            if self.is_closed() {
                return Err(match &g.close_error {
                    Some(e) => Error::protocol(format!("main channel closed: {e}")),
                    None => Error::Closed,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout);
            }
            g = self
                .cond
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Waits until the session is closed and every session thread has
    /// ended. Returns `false` on timeout.
    pub(crate) fn wait_finished(&self, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|t| Instant::now() + t);
        let current = thread::current().id();
        let mut g = self.lock();
        loop {
            // A session thread waiting for itself would never finish.
            let me = usize::from(
                g.threads
                    .iter()
                    .any(|h| h.thread().id() == current && !h.is_finished()),
            );
            if self.is_closed() && g.running <= me {
                return true;
            }
            g = match deadline {
                None => self.cond.wait(g).unwrap_or_else(|e| e.into_inner()),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return false;
                    }
                    self.cond
                        .wait_timeout(g, d - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
            };
        }
    }

    /// Joins every finished session thread (other than the caller).
    pub(crate) fn join_finished(&self) {
        let current = thread::current().id();
        let handles: Vec<_> = {
            let mut g = self.lock();
            let (done, keep): (Vec<_>, Vec<_>) = g
                .threads
                .drain(..)
                .partition(|h| h.is_finished() && h.thread().id() != current);
            g.threads = keep;
            done
        };
        for h in handles {
            let _ = h.join();
        }
    }

    /// Connects every listed channel that has an implementation and was not
    /// attempted yet, in parallel. Failures are reported as events.
    pub(crate) fn connect_channels(self: &Arc<Self>, list: &[ChannelId]) {
        let mut todo = Vec::new();
        let mut skipped = Vec::new();
        {
            let mut g = self.lock();
            for c in list {
                if c.channel_type == ChannelType::MAIN.0 {
                    continue;
                }
                if !g.attempted.insert((c.channel_type, c.id)) {
                    continue;
                }
                let ty = ChannelType(c.channel_type);
                match self.specs.iter().find(|s| s.channel_type == ty) {
                    Some(spec) if super::channel_wanted(self, ty) => todo.push((spec, c.id)),
                    _ => skipped.push(Event::ChannelSkipped {
                        channel: ty,
                        id: c.id,
                    }),
                }
            }
        }
        // Outside the lock: handlers may call back into the client.
        for e in skipped {
            self.handlers.event(e);
        }
        thread::scope(|s| {
            for (spec, id) in todo {
                s.spawn(move || {
                    if let Err(e) = self.connect_channel(spec, id) {
                        self.handlers.event(Event::ChannelConnectFailed {
                            channel: spec.channel_type,
                            id,
                            error: e.to_string(),
                        });
                    }
                });
            }
        });
    }

    fn connect_channel(self: &Arc<Self>, spec: &ChannelSpec, id: u8) -> Result<()> {
        let caps = (spec.caps)(self);
        let linked = conn::open(self, spec.channel_type, id, caps)?;
        let ctx = ChannelCtx {
            session: self.clone(),
            sender: linked.sender.clone(),
        };
        let created = match (spec.create)(&ctx) {
            Ok(c) => c,
            Err(e) => {
                linked.sender.close();
                return Err(e);
            }
        };
        self.register_channel(&linked.sender, created.state)?;
        self.handlers.event(Event::ChannelConnected {
            channel: spec.channel_type,
            id,
        });
        let sender = linked.sender.clone();
        conn::start(self, linked, created.handler).inspect_err(|_| {
            self.lock()
                .channels
                .remove(&(sender.channel_type().0, sender.id()));
        })
    }
}
