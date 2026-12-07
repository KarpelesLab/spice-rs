//! Main channel: session init, channel list, mouse mode, multimedia time,
//! and the vdagent (clipboard, monitors config, file transfer) on top of
//! the sans-I/O [`agent`](crate::agent) module.
//!
//! State lives in [`MainShared`], used both by the reader thread (through
//! [`MainChannel`]) and by the [`Client`](super::Client) control surface.
//! Embedder callbacks are never invoked with the state lock held: work for
//! them is collected as [`Deferred`] items and run after unlocking.

use std::collections::HashMap;
use std::io::Read;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::conn::{ChannelCtx, ChannelHandler, ChannelSender};
use super::session::Session;
use crate::agent::{
    AgentMessage, AgentReceiver, AgentSender, Capability, Caps as AgentCaps, ClipboardEvent,
    ClipboardFormat, ClipboardSelection, ClipboardState, FileXferEvent, FileXferManager, MonConfig,
    MonitorsConfig, MonitorsConfigFlags, RequestId, ServerTokens,
};
use crate::handler::Event;
use crate::wire::consts::{Caps, ChannelType, MainCap, MouseMode};
use crate::wire::msg::main::{self as msg, MainServerMsg};
use crate::{Error, Result};

/// Agent bytes queued ahead of the token window before file data stops
/// being read (keeps interactive messages responsive).
const FILE_HIGH_WATER: usize = 64 * 1024;

/// Main channel caps offered at link time.
pub(crate) fn main_caps() -> Caps {
    Caps::from_bits([MainCap::NAME_AND_UUID, MainCap::AGENT_CONNECTED_TOKENS])
}

type ClipboardReply = Result<Vec<u8>>;

struct Agent {
    connected: bool,
    /// Capabilities the agent announced.
    caps: Option<AgentCaps>,
    tx: AgentSender,
    rx: AgentReceiver,
    server_tokens: ServerTokens,
    clipboard: ClipboardState,
    xfer: FileXferManager,
    waiters: HashMap<RequestId, mpsc::Sender<ClipboardReply>>,
}

impl Agent {
    fn new() -> Self {
        Agent {
            connected: false,
            caps: None,
            tx: AgentSender::new(),
            rx: AgentReceiver::new(),
            server_tokens: ServerTokens::default(),
            clipboard: ClipboardState::new(),
            xfer: FileXferManager::new(),
            waiters: HashMap::new(),
        }
    }

    /// Caps both sides announced: they select the message layouts.
    fn negotiated(&self) -> AgentCaps {
        match &self.caps {
            Some(c) => AgentCaps::client_default().intersection(c),
            None => AgentCaps::new(),
        }
    }

    fn fail_waiters(&mut self, ids: impl IntoIterator<Item = RequestId>, err: impl Fn() -> Error) {
        for id in ids {
            if let Some(w) = self.waiters.remove(&id) {
                let _ = w.send(Err(err()));
            }
        }
    }

    fn fail_all_waiters(&mut self, err: impl Fn() -> Error) {
        for (_, w) in self.waiters.drain() {
            let _ = w.send(Err(err()));
        }
    }
}

/// Embedder callbacks to run after the state lock is released.
enum Deferred {
    Event(Event),
    Grabbed(ClipboardSelection, Vec<ClipboardFormat>),
    Released(ClipboardSelection),
    Request(ClipboardSelection, ClipboardFormat),
    Xfer(FileXferEvent),
    AgentConnected(bool),
    AgentCaps(AgentCaps),
    VolumeSync {
        is_playback: bool,
        mute: bool,
        volume: Vec<u16>,
    },
}

struct MainState {
    sender: ChannelSender,
    name: Option<String>,
    uuid: Option<[u8; 16]>,
    agent: Agent,
    deferred: Vec<Deferred>,
}

/// Main channel state shared between the reader thread and the client.
pub(crate) struct MainShared {
    session: Arc<Session>,
    state: Mutex<MainState>,
}

impl MainShared {
    pub(crate) fn new(session: Arc<Session>, sender: ChannelSender) -> Arc<Self> {
        Arc::new(MainShared {
            session,
            state: Mutex::new(MainState {
                sender,
                name: None,
                uuid: None,
                agent: Agent::new(),
                deferred: Vec::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, MainState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Releases the lock and runs the deferred callbacks.
    fn finish(&self, mut st: MutexGuard<'_, MainState>) {
        let items = std::mem::take(&mut st.deferred);
        drop(st);
        for d in items {
            self.run(d);
        }
    }

    fn run(&self, d: Deferred) {
        let h = &self.session.handlers;
        match d {
            Deferred::Event(e) => h.event(e),
            Deferred::Grabbed(sel, formats) => h.clipboard().grabbed(sel, &formats),
            Deferred::Released(sel) => h.clipboard().released(sel),
            Deferred::Request(sel, format) => {
                let data = h.clipboard().request(sel, format);
                let mut st = self.lock();
                if st.agent.connected {
                    let caps = st.agent.negotiated();
                    let msg = match data {
                        Some(d) => st.agent.clipboard.data(sel, format, d, &caps),
                        None => {
                            st.agent
                                .clipboard
                                .data(sel, ClipboardFormat::NONE, Vec::new(), &caps)
                        }
                    };
                    let res = msg.and_then(|m| st.push(&m)).and_then(|()| st.pump());
                    if let Err(e) = res {
                        st.deferred.push(Deferred::Event(Event::AgentError(format!(
                            "clipboard reply: {e}"
                        ))));
                    }
                }
                self.finish(st);
            }
            Deferred::Xfer(ev) => {
                let f = h.file_transfer();
                match ev {
                    FileXferEvent::Accepted { id } => f.accepted(id),
                    FileXferEvent::Progress { id, sent, total } => f.progress(id, sent, total),
                    FileXferEvent::Completed { id } => f.completed(id),
                    FileXferEvent::Cancelled { id, by_agent } => f.cancelled(id, by_agent),
                    FileXferEvent::Failed { id, error } => f.failed(id, &error),
                }
            }
            Deferred::AgentConnected(c) => h.agent().agent_connected(c),
            Deferred::AgentCaps(c) => h.agent().agent_capabilities(&c),
            Deferred::VolumeSync {
                is_playback,
                mute,
                volume,
            } => h.agent().audio_volume_sync(is_playback, mute, &volume),
        }
    }

    // -- control surface (called from Client) -----------------------------

    fn agent_op<T>(&self, f: impl FnOnce(&mut MainState) -> Result<T>) -> Result<T> {
        if self.session.is_closed() {
            return Err(Error::Closed);
        }
        let mut st = self.lock();
        if !st.agent.connected {
            return Err(Error::unsupported("guest agent not connected"));
        }
        let res = f(&mut st).and_then(|v| st.pump().map(|()| v));
        self.finish(st);
        res
    }

    pub(crate) fn set_monitors(&self, monitors: &[MonConfig]) -> Result<()> {
        self.agent_op(|st| {
            let m = AgentMessage::MonitorsConfig(MonitorsConfig {
                flags: MonitorsConfigFlags::USE_POS,
                monitors: monitors.to_vec(),
                physical_sizes: Vec::new(),
            });
            st.push(&m)
        })
    }

    pub(crate) fn clipboard_grab(
        &self,
        selection: ClipboardSelection,
        formats: &[ClipboardFormat],
    ) -> Result<()> {
        self.agent_op(|st| {
            let caps = st.agent.negotiated();
            let m = st
                .agent
                .clipboard
                .grab(selection, formats.to_vec(), &caps)?;
            st.push(&m)
        })
    }

    pub(crate) fn clipboard_release(&self, selection: ClipboardSelection) -> Result<()> {
        self.agent_op(|st| {
            let caps = st.agent.negotiated();
            let m = st.agent.clipboard.release(selection, &caps)?;
            st.push(&m)
        })
    }

    pub(crate) fn request_clipboard(
        &self,
        selection: ClipboardSelection,
        format: ClipboardFormat,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let (tx, rx) = mpsc::channel();
        let id = self.agent_op(|st| {
            if let Some(c) = &st.agent.caps
                && !c.has(Capability::CLIPBOARD_BY_DEMAND)
            {
                return Err(Error::unsupported("guest agent has no clipboard support"));
            }
            let caps = st.agent.negotiated();
            let (id, m) = st.agent.clipboard.request(selection, format, &caps)?;
            st.agent.waiters.insert(id, tx);
            if let Err(e) = st.push(&m) {
                st.agent.clipboard.cancel(id);
                st.agent.waiters.remove(&id);
                return Err(e);
            }
            Ok(id)
        })?;
        match rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(_) => {
                let mut st = self.lock();
                st.agent.clipboard.cancel(id);
                st.agent.waiters.remove(&id);
                drop(st);
                // The answer may have raced the timeout.
                match rx.try_recv() {
                    Ok(r) => r,
                    Err(_) if self.session.is_closed() => Err(Error::Closed),
                    Err(_) => Err(Error::Timeout),
                }
            }
        }
    }

    pub(crate) fn send_file(
        &self,
        name: &str,
        size: u64,
        reader: Box<dyn Read + Send>,
    ) -> Result<u32> {
        self.agent_op(|st| {
            let caps = st.agent.caps.clone().unwrap_or_default();
            let neg = st.agent.negotiated();
            let (id, m) = st.agent.xfer.start(name, size, reader, &caps)?;
            st.agent.tx.push_message(&m, &neg)?;
            Ok(id)
        })
    }

    pub(crate) fn cancel_file(&self, id: u32) -> bool {
        let mut st = self.lock();
        let Some(m) = st.agent.xfer.cancel(id) else {
            return false;
        };
        if st.agent.connected {
            let _ = st.push(&m).and_then(|()| st.pump());
        }
        st.drain_xfer_events();
        self.finish(st);
        true
    }

    pub(crate) fn agent_connected(&self) -> bool {
        self.lock().agent.connected
    }

    pub(crate) fn agent_caps(&self) -> Option<AgentCaps> {
        self.lock().agent.caps.clone()
    }

    pub(crate) fn name(&self) -> Option<String> {
        self.lock().name.clone()
    }

    pub(crate) fn uuid(&self) -> Option<[u8; 16]> {
        self.lock().uuid
    }

    pub(crate) fn request_mouse_mode(&self, mode: MouseMode) -> Result<()> {
        let st = self.lock();
        st.sender.send(&msg::mouse_mode_request(mode))
    }
}

impl MainState {
    /// Queues an agent message.
    fn push(&mut self, m: &AgentMessage) -> Result<()> {
        let caps = self.agent.negotiated();
        self.agent.tx.push_message(m, &caps)
    }

    /// Sends queued agent data as tokens allow, refilling from file
    /// transfers.
    fn pump(&mut self) -> Result<()> {
        if !self.agent.connected {
            return Ok(());
        }
        let caps = self.agent.negotiated();
        loop {
            if let Err(e) = self
                .agent
                .xfer
                .pump(&mut self.agent.tx, &caps, FILE_HIGH_WATER)
            {
                self.deferred
                    .push(Deferred::Event(Event::AgentError(format!(
                        "file transfer: {e}"
                    ))));
            }
            let Some(chunk) = self.agent.tx.next_chunk() else {
                break;
            };
            self.sender.send(&msg::agent_data(&chunk))?;
        }
        self.drain_xfer_events();
        Ok(())
    }

    fn drain_xfer_events(&mut self) {
        while let Some(ev) = self.agent.xfer.poll_event() {
            self.deferred.push(Deferred::Xfer(ev));
        }
    }

    /// (Re)starts the agent session: grant tokens, announce our caps.
    fn agent_start(&mut self, enabled: bool) -> Result<()> {
        if !enabled {
            return Ok(());
        }
        self.agent.connected = true;
        self.deferred.push(Deferred::AgentConnected(true));
        self.agent.server_tokens.reset();
        self.agent.rx.reset();
        self.agent.caps = None;
        let pending = self.agent.clipboard.reset();
        self.agent
            .fail_waiters(pending, || Error::protocol("guest agent restarted"));
        let start = msg::agent_start(self.agent.server_tokens.initial());
        self.sender.send(&start)?;
        self.push(&AgentMessage::AnnounceCapabilities {
            request: true,
            caps: AgentCaps::client_default(),
        })?;
        self.pump()
    }

    fn agent_stopped(&mut self) {
        let was = self.agent.connected;
        self.agent.connected = false;
        self.agent.caps = None;
        self.agent.tx.clear();
        self.agent.rx.reset();
        self.agent.xfer.agent_disconnected();
        self.drain_xfer_events();
        let pending = self.agent.clipboard.reset();
        self.agent
            .fail_waiters(pending, || Error::unsupported("guest agent disconnected"));
        self.agent
            .fail_all_waiters(|| Error::unsupported("guest agent disconnected"));
        if was {
            self.deferred.push(Deferred::AgentConnected(false));
        }
    }

    fn agent_data(&mut self, data: &[u8]) -> Result<()> {
        if let Some(n) = self.agent.server_tokens.on_agent_data() {
            self.sender.send(&msg::agent_token(n))?;
        }
        if let Err(e) = self.agent.rx.feed(data) {
            self.deferred
                .push(Deferred::Event(Event::AgentError(e.to_string())));
        }
        while let Some(raw) = self.agent.rx.pop() {
            let caps = self.agent.negotiated();
            match raw.decode(&caps) {
                Ok(m) => self.agent_message(m)?,
                Err(e) => self
                    .deferred
                    .push(Deferred::Event(Event::AgentError(format!(
                        "agent message {:?}: {e}",
                        raw.msg_type
                    )))),
            }
        }
        self.pump()
    }

    fn agent_message(&mut self, m: AgentMessage) -> Result<()> {
        match m {
            AgentMessage::AnnounceCapabilities { request, caps } => {
                self.agent.caps = Some(caps.clone());
                self.deferred.push(Deferred::AgentCaps(caps));
                if request {
                    self.push(&AgentMessage::AnnounceCapabilities {
                        request: false,
                        caps: AgentCaps::client_default(),
                    })?;
                }
            }
            AgentMessage::MaxClipboard { max } => {
                self.agent
                    .clipboard
                    .set_max_outgoing(usize::try_from(max).ok());
            }
            m @ (AgentMessage::ClipboardGrab { .. }
            | AgentMessage::ClipboardRelease { .. }
            | AgentMessage::ClipboardRequest { .. }
            | AgentMessage::Clipboard { .. }) => {
                if let Ok(ev) = self.agent.clipboard.on_message(m) {
                    self.clipboard_event(ev);
                }
            }
            m @ AgentMessage::FileXferStatus { .. } => {
                let _ = self.agent.xfer.on_message(m);
                self.drain_xfer_events();
            }
            AgentMessage::AudioVolumeSync {
                is_playback,
                mute,
                volume,
            } => self.deferred.push(Deferred::VolumeSync {
                is_playback,
                mute,
                volume,
            }),
            m @ AgentMessage::Reply { .. } => {
                self.deferred
                    .push(Deferred::Event(Event::AgentMessage(format!("{m:?}"))));
            }
            other => {
                self.deferred
                    .push(Deferred::Event(Event::AgentMessage(format!(
                        "{:?}",
                        other.msg_type()
                    ))));
            }
        }
        Ok(())
    }

    fn clipboard_event(&mut self, ev: ClipboardEvent) {
        match ev {
            ClipboardEvent::Grabbed { selection, formats } => {
                self.deferred.push(Deferred::Grabbed(selection, formats));
            }
            ClipboardEvent::Released { selection, failed } => {
                self.agent.fail_waiters(failed, || {
                    Error::unsupported("guest released the clipboard")
                });
                self.deferred.push(Deferred::Released(selection));
            }
            ClipboardEvent::Requested { selection, format } => {
                self.deferred.push(Deferred::Request(selection, format));
            }
            ClipboardEvent::Data {
                request,
                format,
                data,
                ..
            } => {
                let waiter = request.and_then(|id| self.agent.waiters.remove(&id));
                match waiter {
                    Some(w) => {
                        let r = if format == ClipboardFormat::NONE {
                            Err(Error::unsupported("guest could not provide clipboard data"))
                        } else {
                            Ok(data)
                        };
                        let _ = w.send(r);
                    }
                    None => self.deferred.push(Deferred::Event(Event::AgentError(
                        "unsolicited clipboard data".into(),
                    ))),
                }
            }
            ClipboardEvent::GrabDiscarded { selection, serial } => {
                self.deferred.push(Deferred::Event(Event::AgentMessage(format!(
                    "guest clipboard grab of {selection:?} (serial {serial}) lost a race; ignored"
                ))));
            }
        }
    }
}

/// The main channel's [`ChannelHandler`].
pub(crate) struct MainChannel {
    pub(crate) shared: Arc<MainShared>,
}

impl ChannelHandler for MainChannel {
    fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()> {
        let Some(m) = MainServerMsg::parse(msg_type, data)? else {
            ctx.unknown_message(msg_type, data);
            return Ok(());
        };
        let session = &ctx.session;
        let agent_enabled = session.config.agent;
        let mut st = self.shared.lock();
        let res = (|| -> Result<()> {
            match m {
                MainServerMsg::Init(init) => {
                    session.set_session_id(init.session_id);
                    session.clock.set(init.multi_media_time);
                    session.set_mouse_mode(init.current_mouse_mode, init.supported_mouse_modes);
                    st.deferred.push(Deferred::Event(Event::SessionInit {
                        session_id: init.session_id,
                        displays: init.display_channels_hint,
                        agent: init.agent_connected,
                    }));
                    st.deferred.push(Deferred::Event(Event::MouseMode {
                        current: init.current_mouse_mode,
                        supported: init.supported_mouse_modes,
                    }));
                    maybe_request_client_mouse(
                        session,
                        &st.sender,
                        init.current_mouse_mode,
                        init.supported_mouse_modes,
                    )?;
                    st.sender.send(&msg::attach_channels())?;
                    st.agent.tx.set_tokens(init.agent_tokens);
                    if init.agent_connected {
                        st.agent_start(agent_enabled)?;
                    }
                }
                MainServerMsg::ChannelsList(list) => {
                    if !session.set_channel_list(list.clone()) {
                        // A channel registered after the initial list.
                        let s = session.clone();
                        session.spawn("spice-connect".into(), move || {
                            s.connect_channels(&list);
                        })?;
                    }
                }
                MainServerMsg::MouseMode(mm) => {
                    session.set_mouse_mode(mm.current, mm.supported);
                    st.deferred.push(Deferred::Event(Event::MouseMode {
                        current: mm.current,
                        supported: mm.supported,
                    }));
                    maybe_request_client_mouse(session, &st.sender, mm.current, mm.supported)?;
                }
                MainServerMsg::MultiMediaTime(t) => session.clock.set(t),
                MainServerMsg::AgentConnected => st.agent_start(agent_enabled)?,
                MainServerMsg::AgentConnectedTokens(n) => {
                    st.agent.tx.set_tokens(n);
                    st.agent_start(agent_enabled)?;
                }
                MainServerMsg::AgentDisconnected(_) => st.agent_stopped(),
                MainServerMsg::AgentToken(n) => {
                    st.agent.tx.add_tokens(n);
                    st.pump()?;
                }
                MainServerMsg::AgentData(d) => {
                    if st.agent.connected && agent_enabled {
                        st.agent_data(d)?;
                    }
                }
                MainServerMsg::Name(n) => {
                    let n = String::from_utf8_lossy(n).into_owned();
                    st.name = Some(n.clone());
                    st.deferred.push(Deferred::Event(Event::Name(n)));
                }
                MainServerMsg::Uuid(u) => {
                    st.uuid = Some(u);
                    st.deferred.push(Deferred::Event(Event::Uuid(u)));
                }
                _ => st.deferred.push(Deferred::Event(Event::Migration {
                    channel: ChannelType::MAIN,
                    id: 0,
                    msg_type,
                })),
            }
            Ok(())
        })();
        self.shared.finish(st);
        res
    }

    fn closed(&mut self, _ctx: &ChannelCtx) {
        let mut st = self.shared.lock();
        st.agent.fail_all_waiters(|| Error::Closed);
        st.agent_stopped();
        self.shared.finish(st);
    }
}

fn maybe_request_client_mouse(
    session: &Session,
    sender: &ChannelSender,
    current: MouseMode,
    supported: MouseMode,
) -> Result<()> {
    if session.config.client_mouse
        && supported.contains(MouseMode::CLIENT)
        && !current.contains(MouseMode::CLIENT)
    {
        sender.send(&msg::mouse_mode_request(MouseMode::CLIENT))?;
    }
    Ok(())
}
