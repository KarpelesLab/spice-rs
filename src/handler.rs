//! Callback traits the embedding application implements.
//!
//! The client never draws, plays sound or touches a clipboard itself: it
//! decodes what the server sends and calls these handlers. They are split
//! per concern; every method has a no-op default so an embedder implements
//! only what it needs. All handlers are `Send + Sync` because they are
//! called from the per-channel reader threads (one thread per channel, so
//! calls for one channel are sequential, but different channels may call
//! concurrently).
//!
//! Handlers receive borrowed data and should return quickly: a slow handler
//! stalls its channel. They may call back into the
//! [`Client`](crate::client::Client) (for example to send input), but must
//! not call [`Client::close`](crate::client::Client::close) and then wait
//! for the calling thread to exit.
//!
//! Bundle the handlers into a [`Handlers`] value:
//!
//! ```
//! use std::sync::Arc;
//! use spice::handler::{Event, EventHandler, Handlers};
//!
//! struct Log;
//! impl EventHandler for Log {
//!     fn on_event(&self, ev: Event) {
//!         eprintln!("spice: {ev:?}");
//!     }
//! }
//! let handlers = Handlers::new().with_events(Arc::new(Log));
//! ```

use std::fmt;
use std::sync::Arc;

use crate::LinkError;
use crate::agent::{ClipboardFormat, ClipboardSelection, FileXferError, MonConfig};
use crate::pixmap::Pixmap;
use crate::wire::consts::{
    AudioDataMode, AudioFmt, ChannelType, KeyboardModifierFlags, MouseMode, NotifySeverity,
    NotifyVisibility, PortEvent, SurfaceFmt, VideoCodecType,
};
use crate::wire::types::{ChannelWait, Head, Rect};

// ---------------------------------------------------------------------------
// Display
// ---------------------------------------------------------------------------

/// A video stream announced by the server (`STREAM_CREATE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    /// Stream id (unique within a display channel).
    pub stream_id: u32,
    /// Surface the stream is drawn on.
    pub surface_id: u32,
    /// Codec of the frames.
    pub codec: VideoCodecType,
    /// Encoded frame width.
    pub src_width: u32,
    /// Encoded frame height.
    pub src_height: u32,
    /// Destination area on the surface.
    pub dest: Rect,
    /// Frames are stored top-down.
    pub top_down: bool,
}

/// One encoded video frame (`STREAM_DATA` / `STREAM_DATA_SIZED`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamFrame<'a> {
    /// Stream id.
    pub stream_id: u32,
    /// Presentation time in server multimedia time (ms); compare with
    /// [`Client::mm_time`](crate::client::Client::mm_time).
    pub mm_time: u32,
    /// Encoded frame width (may differ per frame with `STREAM_DATA_SIZED`).
    pub width: u32,
    /// Encoded frame height.
    pub height: u32,
    /// Destination area on the surface.
    pub dest: Rect,
    /// The encoded frame.
    pub data: &'a [u8],
}

/// Display output: surfaces and their updates.
///
/// `display` is the display channel id: each display channel has its own
/// surface id space (surface 0 is the primary surface of that channel).
pub trait DisplayHandler: Send + Sync {
    /// A surface was created. `primary` is set for the surface shown on
    /// screen (normally surface 0).
    fn surface_created(
        &self,
        display: u8,
        surface_id: u32,
        width: u32,
        height: u32,
        format: SurfaceFmt,
        primary: bool,
    ) {
        let _ = (display, surface_id, width, height, format, primary);
    }

    /// A surface was destroyed.
    fn surface_destroyed(&self, display: u8, surface_id: u32) {
        let _ = (display, surface_id);
    }

    /// The pixels in `area` of `surface_id` changed. `pixels` is the whole
    /// surface (BGRA, see [`Pixmap`]); `area` is already clipped to it.
    fn invalidate(&self, display: u8, surface_id: u32, pixels: &Pixmap, area: Rect) {
        let _ = (display, surface_id, pixels, area);
    }

    /// The server finished drawing the initial content of the primary
    /// surface (`MARK`): a good moment to show it.
    fn mark(&self, display: u8) {
        let _ = display;
    }

    /// The display channel was reset (`RESET`): the primary surface was
    /// cleared to black (and reported through
    /// [`invalidate`](Self::invalidate)); wait for new content.
    fn reset(&self, display: u8) {
        let _ = display;
    }

    /// Monitor layout of this display channel (`MONITORS_CONFIG`).
    /// `max_allowed` is the largest number of monitors the guest supports.
    fn monitors_config(&self, display: u8, heads: &[Head], max_allowed: u16) {
        let _ = (display, heads, max_allowed);
    }

    /// A video stream was created. Streams the client decodes itself
    /// (MJPEG, and the codecs built in with a cargo feature: VP8 with
    /// `vp8`) are also drawn and reported through
    /// [`invalidate`](Self::invalidate); this callback is informational.
    fn stream_created(&self, display: u8, stream: &StreamInfo) {
        let _ = (display, stream);
    }

    /// Return `true` if the embedder decodes `codec` itself (VP8, VP9,
    /// H.264, H.265). The codec is then advertised to the server and the
    /// frames of its streams are passed to
    /// [`stream_frame`](Self::stream_frame) undecoded, even for a codec the
    /// client could decode itself (VP8 with the `vp8` cargo feature, which
    /// is otherwise advertised and decoded by default). MJPEG is always
    /// decoded by the client. Called once per display channel, when it
    /// connects.
    fn video_codec_supported(&self, codec: VideoCodecType) -> bool {
        let _ = codec;
        false
    }

    /// An encoded frame of a stream whose codec the embedder accepted with
    /// [`video_codec_supported`](Self::video_codec_supported).
    /// Return `true` if the embedder handled it (it then draws it itself);
    /// otherwise the frame is counted as dropped.
    fn stream_frame(&self, display: u8, frame: &StreamFrame<'_>) -> bool {
        let _ = (display, frame);
        false
    }

    /// A stream was destroyed.
    fn stream_destroyed(&self, display: u8, stream_id: u32) {
        let _ = (display, stream_id);
    }
}

// ---------------------------------------------------------------------------
// Cursor
// ---------------------------------------------------------------------------

/// A decoded cursor shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorImage {
    /// Hot spot X.
    pub hot_x: u16,
    /// Hot spot Y.
    pub hot_y: u16,
    /// Pixels (BGRA with straight alpha).
    pub pixels: Pixmap,
}

/// Mouse pointer shape and position (cursor channel).
pub trait CursorHandler: Send + Sync {
    /// Set the pointer shape (and make it visible).
    fn set_cursor(&self, cursor: &CursorImage) {
        let _ = cursor;
    }

    /// Hide the pointer.
    fn hide_cursor(&self) {}

    /// The guest moved the pointer (server mouse mode) to `x`, `y`.
    fn move_cursor(&self, x: i32, y: i32) {
        let _ = (x, y);
    }

    /// The cursor channel was reset (cache dropped, shape unknown).
    fn reset_cursor(&self) {}
}

// ---------------------------------------------------------------------------
// Audio
// ---------------------------------------------------------------------------

/// Parameters of an audio stream (`PLAYBACK_START` / `RECORD_START`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioParams {
    /// Number of interleaved channels.
    pub channels: u32,
    /// Sample format (always `S16` in practice).
    pub format: AudioFmt,
    /// Sample rate in Hz.
    pub frequency: u32,
    /// Form of the audio exchanged with the handler: [`AudioDataMode::RAW`]
    /// for PCM ([`AudioData::Pcm`] / [`RecordData::Pcm`]),
    /// [`AudioDataMode::OPUS`] for undecoded Opus packets. Opus that the
    /// client decodes or encodes itself (the `opus` feature) is `RAW` here.
    pub mode: AudioDataMode,
}

/// One fragment of playback audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioData<'a> {
    /// Interleaved signed 16-bit PCM, either raw from the server or
    /// decoded from Opus by the client.
    Pcm(&'a [i16]),
    /// One undecoded Opus packet (only if [`AudioHandler::opus_playback`]
    /// returned `true`).
    Opus(&'a [u8]),
}

/// One fragment of captured audio, returned by an [`AudioSource`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordData {
    /// Interleaved signed 16-bit PCM in the stream's format (any number
    /// of samples per fragment).
    Pcm(Vec<i16>),
    /// One Opus packet (only when [`AudioParams::mode`] is Opus).
    Opus(Vec<u8>),
}

/// Pull-model audio capture source, returned by
/// [`AudioHandler::record_start`].
///
/// The record channel calls [`next`](Self::next) from a dedicated thread
/// and sends each fragment with the current multimedia time (PCM that the
/// client encodes to Opus goes out in 10 ms packets as they fill). Fragments
/// must match [`AudioParams::mode`]: [`RecordData::Pcm`] in raw mode,
/// [`RecordData::Opus`] in Opus mode (others are dropped and reported once
/// as [`Event::MessageError`]).
pub trait AudioSource: Send {
    /// Blocks until the next fragment is available. `None` ends the
    /// capture (the source is dropped).
    ///
    /// A stop (server `STOP`, channel or session close) is only noticed
    /// between two calls, so return regularly (each captured fragment,
    /// typically every 10–20 ms): a call that blocks longer delays
    /// [`Client::close`](crate::client::Client::close) by as much.
    fn next(&mut self) -> Option<RecordData>;
}

/// Audio playback and capture.
pub trait AudioHandler: Send + Sync {
    /// Return `true` to receive Opus playback undecoded, as
    /// [`AudioData::Opus`] packets, and decode it yourself.
    ///
    /// By default (`false`), playback always arrives as
    /// [`AudioData::Pcm`]: with the `opus` cargo feature (on by default)
    /// the client accepts Opus from the server and decodes it; without
    /// it, Opus is not offered and the server sends raw PCM. Read once,
    /// when the playback channel connects.
    fn opus_playback(&self) -> bool {
        false
    }

    /// Return `true` if the embedder's [`AudioSource`] produces Opus
    /// packets itself (10 ms frames at the stream's rate, as the server
    /// decodes at most 480 samples per channel per packet).
    ///
    /// By default (`false`), sources produce [`RecordData::Pcm`]: with the
    /// `opus` cargo feature (on by default) the client encodes it to Opus
    /// when the server supports it and the stream is 48 kHz mono or
    /// stereo, otherwise it is sent raw. Read when the record channel
    /// connects and on each capture start.
    fn opus_record(&self) -> bool {
        false
    }

    /// Playback starts with `params`. `mm_time` is the server multimedia
    /// time of the start.
    fn playback_start(&self, params: &AudioParams, mm_time: u32) {
        let _ = (params, mm_time);
    }

    /// A playback fragment, to be played at multimedia time `mm_time`
    /// (see [`JitterBuffer`](crate::client::JitterBuffer) to schedule it).
    /// PCM unless [`opus_playback`](Self::opus_playback) returned `true`
    /// and the stream is Opus.
    /// Not called while the client-side mute
    /// ([`Client::set_playback_mute`](crate::client::Client::set_playback_mute))
    /// is on.
    fn playback_data(&self, data: AudioData<'_>, mm_time: u32) {
        let _ = (data, mm_time);
    }

    /// Playback stopped.
    fn playback_stop(&self) {}

    /// Per-channel playback volume (0..=0xffff).
    fn playback_volume(&self, volume: &[u16]) {
        let _ = volume;
    }

    /// Playback mute state.
    fn playback_mute(&self, mute: bool) {
        let _ = mute;
    }

    /// Requested minimum playback latency in ms.
    fn playback_latency(&self, latency_ms: u32) {
        let _ = latency_ms;
    }

    /// The current audio output delay in ms (how long a fragment handed
    /// to [`playback_data`](Self::playback_data) now takes to be heard),
    /// if known. Sent to the server as the `audio_delay` of video stream
    /// reports so it can keep video in sync with audio. Called from the
    /// display channel threads while playback is started; when `None`, the
    /// server's last [`playback_latency`](Self::playback_latency) is used
    /// (or "unknown" if it sent none).
    fn playback_delay(&self) -> Option<u32> {
        None
    }

    /// The guest starts capturing. Return a source to send audio, or `None`
    /// to send nothing. `params.mode` is [`AudioDataMode::OPUS`] only if
    /// [`opus_record`](Self::opus_record) returned `true` and the server
    /// supports Opus; the source must then produce [`RecordData::Opus`].
    /// Otherwise it is [`AudioDataMode::RAW`] and the source produces
    /// [`RecordData::Pcm`] (which the client may encode to Opus itself).
    fn record_start(&self, params: &AudioParams) -> Option<Box<dyn AudioSource>> {
        let _ = params;
        None
    }

    /// The guest stopped capturing (or the channel closed). No more data
    /// is sent; the source is dropped once its current
    /// [`next`](AudioSource::next) call returns.
    fn record_stop(&self) {}

    /// Per-channel capture volume.
    fn record_volume(&self, volume: &[u16]) {
        let _ = volume;
    }

    /// Capture mute state.
    fn record_mute(&self, mute: bool) {
        let _ = mute;
    }
}

// ---------------------------------------------------------------------------
// Clipboard, agent, file transfer
// ---------------------------------------------------------------------------

/// Guest clipboard notifications (through the vdagent).
pub trait ClipboardHandler: Send + Sync {
    /// The guest owns `selection` and offers `formats`. Fetch the data with
    /// [`Client::request_clipboard`](crate::client::Client::request_clipboard)
    /// (from another thread: it blocks until the guest answers).
    fn grabbed(&self, selection: ClipboardSelection, formats: &[ClipboardFormat]) {
        let _ = (selection, formats);
    }

    /// The guest asks for our clipboard data (after we grabbed with
    /// [`Client::clipboard_grab`](crate::client::Client::clipboard_grab)).
    /// Return the data in `format`, or `None` if unavailable.
    fn request(&self, selection: ClipboardSelection, format: ClipboardFormat) -> Option<Vec<u8>> {
        let _ = (selection, format);
        None
    }

    /// The guest released `selection`.
    fn released(&self, selection: ClipboardSelection) {
        let _ = selection;
    }
}

/// Progress of transfers started with
/// [`Client::send_file`](crate::client::Client::send_file).
pub trait FileTransferHandler: Send + Sync {
    /// The guest accepted the transfer; data is flowing.
    fn accepted(&self, id: u32) {
        let _ = id;
    }

    /// `sent` of `total` bytes have been queued.
    fn progress(&self, id: u32, sent: u64, total: u64) {
        let _ = (id, sent, total);
    }

    /// The guest confirmed the complete file.
    fn completed(&self, id: u32) {
        let _ = id;
    }

    /// The transfer was cancelled, locally or by the guest.
    fn cancelled(&self, id: u32, by_agent: bool) {
        let _ = (id, by_agent);
    }

    /// The transfer failed.
    fn failed(&self, id: u32, error: &FileXferError) {
        let _ = (id, error);
    }
}

/// Guest agent state.
pub trait AgentHandler: Send + Sync {
    /// The agent connected (`true`) or went away (`false`).
    fn agent_connected(&self, connected: bool) {
        let _ = connected;
    }

    /// The agent announced its capabilities.
    fn agent_capabilities(&self, caps: &crate::agent::Caps) {
        let _ = caps;
    }

    /// Guest volume (`AUDIO_VOLUME_SYNC`).
    fn audio_volume_sync(&self, is_playback: bool, mute: bool, volume: &[u16]) {
        let _ = (is_playback, mute, volume);
    }
}

// ---------------------------------------------------------------------------
// Port and WebDAV channels
// ---------------------------------------------------------------------------

/// Generic port channels (SpiceVMC ports: a named byte pipe to a guest
/// character device, e.g. a QEMU `spiceport` chardev).
///
/// Port channels are only connected when a port handler is registered with
/// [`Handlers::with_port`]; otherwise they are reported as
/// [`Event::ChannelSkipped`] and left alone. `channel` is the port channel
/// id. Write to a port with [`Port`](crate::client::Port) (from
/// [`Client::port`](crate::client::Client::port)).
pub trait PortHandler: Send + Sync {
    /// `PORT_INIT`: the port's `name` and whether the guest side is open.
    fn port_init(&self, channel: u8, name: &str, opened: bool) {
        let _ = (channel, name, opened);
    }

    /// `PORT_EVENT` from the guest side ([`PortEvent::OPENED`],
    /// [`PortEvent::CLOSED`], [`PortEvent::BREAK`] or unknown values).
    fn port_event(&self, channel: u8, event: PortEvent) {
        let _ = (channel, event);
    }

    /// Bytes from the guest (`DATA`, or `COMPRESSED_DATA` after
    /// decompression). Message boundaries carry no meaning: the port is a
    /// byte stream.
    fn port_data(&self, channel: u8, data: &[u8]) {
        let _ = (channel, data);
    }

    /// The port channel closed.
    fn port_closed(&self, channel: u8) {
        let _ = channel;
    }
}

/// One multiplexed client connection of the WebDAV channel, receiving the
/// bytes the guest sends on it. Returned by [`WebdavHandler::connect`].
///
/// Called on the WebDAV channel thread; return quickly (hand the bytes to
/// the WebDAV server thread rather than serving the request inline).
pub trait WebdavConnection: Send {
    /// Request bytes from the guest. Message and frame boundaries carry no
    /// meaning.
    fn data(&mut self, data: &[u8]);

    /// The guest closed this connection, the guest port closed, or the
    /// channel went down. Not called after a local
    /// [`WebdavStream::close`](crate::client::WebdavStream::close).
    fn closed(&mut self) {}
}

/// Folder sharing over the WebDAV channel.
///
/// The guest's `spice-webdavd` accepts local HTTP connections and forwards
/// each over the channel; the client side plays the WebDAV *server*. This
/// crate only demultiplexes the connections: for each one it calls
/// [`connect`](Self::connect) with a [`WebdavStream`](crate::client::WebdavStream)
/// to write responses with, and feeds the request bytes to the returned
/// [`WebdavConnection`]. Serving WebDAV is up to the embedder.
///
/// The WebDAV channel is only connected when this handler is registered
/// with [`Handlers::with_webdav`].
pub trait WebdavHandler: Send + Sync {
    /// The guest opened a new connection. Return the sink for its bytes,
    /// or `None` to refuse it (the guest is told it closed). `stream` may
    /// be cloned and kept to answer from another thread.
    fn connect(&self, stream: crate::client::WebdavStream) -> Option<Box<dyn WebdavConnection>>;

    /// The guest side of the WebDAV port opened (`true`, `spice-webdavd`
    /// is running) or closed (`false`; all connections are closed).
    fn port_opened(&self, opened: bool) {
        let _ = opened;
    }
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

/// Diagnostics and state changes, replacing the Go library's log lines.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// A channel finished its link handshake.
    ChannelConnected {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
    },
    /// A channel listed by the server was not connected because this crate
    /// has no implementation for it, or because it is opt-in and the
    /// matching handler is not registered (port and WebDAV channels).
    ChannelSkipped {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
    },
    /// Connecting a sub-channel failed (the session continues without it).
    ChannelConnectFailed {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
        /// Error text.
        error: String,
    },
    /// A channel closed. `error` is `None` for a local close.
    ChannelClosed {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
        /// Why it closed, if not requested locally.
        error: Option<String>,
    },
    /// The session ended (main channel closed or `Client::close`).
    SessionClosed,
    /// `NOTIFY` from the server.
    Notify {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
        /// Severity.
        severity: NotifySeverity,
        /// Visibility.
        visibility: NotifyVisibility,
        /// Error / warning / info code.
        what: u32,
        /// Text.
        message: String,
    },
    /// `DISCONNECTING` from the server.
    Disconnecting {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
        /// Reason.
        reason: LinkError,
    },
    /// `WAIT_FOR_CHANNELS`, reported once the wait is over: the channel
    /// stops processing messages until the named channels have processed
    /// the given serials (or
    /// [`ClientConfig::channel_wait_timeout`](crate::client::ClientConfig::channel_wait_timeout)
    /// passes, reported as [`Event::MessageError`]).
    WaitForChannels {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
        /// What the server asked to wait for.
        waits: Vec<ChannelWait>,
    },
    /// A migration message (migration is not supported).
    Migration {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
        /// Message type id.
        msg_type: u16,
    },
    /// A message type this crate does not handle on this channel.
    UnknownMessage {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
        /// Message type id.
        msg_type: u16,
        /// Body size.
        size: usize,
    },
    /// A message could not be parsed or processed; it was skipped.
    MessageError {
        /// Channel type.
        channel: ChannelType,
        /// Channel id.
        id: u8,
        /// Message type id.
        msg_type: u16,
        /// Error text.
        error: String,
    },
    /// `MAIN_INIT` received.
    SessionInit {
        /// Session id.
        session_id: u32,
        /// Display channels hint.
        displays: u32,
        /// Whether an agent is connected.
        agent: bool,
    },
    /// The mouse mode changed.
    MouseMode {
        /// Current mode.
        current: MouseMode,
        /// Modes the server allows.
        supported: MouseMode,
    },
    /// The guest's keyboard lock-key (LED) state, from the inputs channel
    /// (`INIT` and `KEY_MODIFIERS`). Also available as
    /// [`Inputs::modifiers`](crate::client::Inputs::modifiers).
    KeyboardModifiers(KeyboardModifierFlags),
    /// Cursor trail settings (`CURSOR_INIT` / `CURSOR_TRAIL`; a length of 0
    /// means no trail).
    CursorTrail {
        /// Number of trail cursors.
        length: u16,
        /// Trail frequency.
        frequency: u16,
    },
    /// The VM name (`MAIN_NAME`).
    Name(String),
    /// The VM UUID (`MAIN_UUID`).
    Uuid([u8; 16]),
    /// An agent-level problem (malformed or unexpected agent message).
    AgentError(String),
    /// An agent message this crate does not act on (`REPLY`,
    /// `GRAPHICS_DEVICE_INFO`, ...), as its debug text.
    AgentMessage(String),
}

/// Receives [`Event`]s.
pub trait EventHandler: Send + Sync {
    /// Called for each event.
    fn on_event(&self, event: Event) {
        let _ = event;
    }
}

/// A handler that ignores everything; the default for every slot of
/// [`Handlers`].
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopHandler;

impl DisplayHandler for NoopHandler {}
impl CursorHandler for NoopHandler {}
impl AudioHandler for NoopHandler {}
impl ClipboardHandler for NoopHandler {}
impl FileTransferHandler for NoopHandler {}
impl AgentHandler for NoopHandler {}
impl EventHandler for NoopHandler {}

/// The set of handlers given to
/// [`Client::connect`](crate::client::Client::connect). Unset slots use
/// [`NoopHandler`]. Cheap to clone.
#[derive(Clone)]
pub struct Handlers {
    display: Arc<dyn DisplayHandler>,
    cursor: Arc<dyn CursorHandler>,
    audio: Arc<dyn AudioHandler>,
    clipboard: Arc<dyn ClipboardHandler>,
    file_transfer: Arc<dyn FileTransferHandler>,
    agent: Arc<dyn AgentHandler>,
    events: Arc<dyn EventHandler>,
    port: Option<Arc<dyn PortHandler>>,
    webdav: Option<Arc<dyn WebdavHandler>>,
}

impl Default for Handlers {
    fn default() -> Self {
        Handlers::new()
    }
}

impl fmt::Debug for Handlers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Handlers").finish_non_exhaustive()
    }
}

impl Handlers {
    /// All slots set to [`NoopHandler`].
    pub fn new() -> Self {
        let n = Arc::new(NoopHandler);
        Handlers {
            display: n.clone(),
            cursor: n.clone(),
            audio: n.clone(),
            clipboard: n.clone(),
            file_transfer: n.clone(),
            agent: n.clone(),
            events: n,
            port: None,
            webdav: None,
        }
    }

    /// Uses one object for every always-on slot (the opt-in port and
    /// WebDAV handlers stay unset).
    pub fn all<T>(h: Arc<T>) -> Self
    where
        T: DisplayHandler
            + CursorHandler
            + AudioHandler
            + ClipboardHandler
            + FileTransferHandler
            + AgentHandler
            + EventHandler
            + 'static,
    {
        Handlers {
            display: h.clone(),
            cursor: h.clone(),
            audio: h.clone(),
            clipboard: h.clone(),
            file_transfer: h.clone(),
            agent: h.clone(),
            events: h,
            port: None,
            webdav: None,
        }
    }

    /// Sets the display handler.
    pub fn with_display(mut self, h: Arc<dyn DisplayHandler>) -> Self {
        self.display = h;
        self
    }

    /// Sets the cursor handler.
    pub fn with_cursor(mut self, h: Arc<dyn CursorHandler>) -> Self {
        self.cursor = h;
        self
    }

    /// Sets the audio handler.
    pub fn with_audio(mut self, h: Arc<dyn AudioHandler>) -> Self {
        self.audio = h;
        self
    }

    /// Sets the clipboard handler.
    pub fn with_clipboard(mut self, h: Arc<dyn ClipboardHandler>) -> Self {
        self.clipboard = h;
        self
    }

    /// Sets the file transfer handler.
    pub fn with_file_transfer(mut self, h: Arc<dyn FileTransferHandler>) -> Self {
        self.file_transfer = h;
        self
    }

    /// Sets the agent handler.
    pub fn with_agent(mut self, h: Arc<dyn AgentHandler>) -> Self {
        self.agent = h;
        self
    }

    /// Sets the event handler.
    pub fn with_events(mut self, h: Arc<dyn EventHandler>) -> Self {
        self.events = h;
        self
    }

    /// Sets the port handler (opt-in: port channels are connected only
    /// when one is set).
    pub fn with_port(mut self, h: Arc<dyn PortHandler>) -> Self {
        self.port = Some(h);
        self
    }

    /// Sets the WebDAV handler (opt-in: the WebDAV channel is connected
    /// only when one is set).
    pub fn with_webdav(mut self, h: Arc<dyn WebdavHandler>) -> Self {
        self.webdav = Some(h);
        self
    }

    /// The display handler.
    pub fn display(&self) -> &dyn DisplayHandler {
        &*self.display
    }

    /// The cursor handler.
    pub fn cursor(&self) -> &dyn CursorHandler {
        &*self.cursor
    }

    /// The audio handler.
    pub fn audio(&self) -> &dyn AudioHandler {
        &*self.audio
    }

    /// The clipboard handler.
    pub fn clipboard(&self) -> &dyn ClipboardHandler {
        &*self.clipboard
    }

    /// The file transfer handler.
    pub fn file_transfer(&self) -> &dyn FileTransferHandler {
        &*self.file_transfer
    }

    /// The agent handler.
    pub fn agent(&self) -> &dyn AgentHandler {
        &*self.agent
    }

    /// The port handler, if set.
    pub fn port(&self) -> Option<&dyn PortHandler> {
        self.port.as_deref()
    }

    /// The WebDAV handler, if set.
    pub fn webdav(&self) -> Option<&dyn WebdavHandler> {
        self.webdav.as_deref()
    }

    /// Sends `event` to the event handler.
    pub fn event(&self, event: Event) {
        self.events.on_event(event);
    }
}

/// A monitor for [`Client::set_monitors`](crate::client::Client::set_monitors)
/// (the agent's `VDAgentMonConfig`).
pub type MonitorConfig = MonConfig;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Rec(Mutex<Vec<Event>>);
    impl EventHandler for Rec {
        fn on_event(&self, e: Event) {
            self.0.lock().unwrap().push(e);
        }
    }

    #[test]
    fn defaults_and_builder() {
        let rec = Arc::new(Rec::default());
        let h = Handlers::new().with_events(rec.clone());
        h.event(Event::SessionClosed);
        assert_eq!(*rec.0.lock().unwrap(), vec![Event::SessionClosed]);
        assert!(!h.audio().opus_playback());
        assert_eq!(
            h.clipboard()
                .request(ClipboardSelection::CLIPBOARD, ClipboardFormat::UTF8_TEXT),
            None
        );
        let _ = Handlers::all(Arc::new(NoopHandler));
        assert!(format!("{h:?}").contains("Handlers"));
    }
}
