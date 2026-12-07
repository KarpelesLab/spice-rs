//! Display channel (Go `ch-display.go`): surfaces, draw commands, video
//! streams and monitor layout.
//!
//! Each display channel owns a [`Canvas`] (its surfaces) and an
//! [`ImageDecoder`] (pixmap cache, palette cache, GLZ dictionary). Draw
//! commands are rasterised into the canvas and every change is reported to
//! the [`DisplayHandler`] with
//! [`invalidate`](DisplayHandler::invalidate) and the dirty rectangle.
//!
//! # Behaviour notes
//!
//! - `DISPLAY_INIT` announces `pixmap_cache_id = glz_dictionary_id =`
//!   channel id, so every display channel gets its own server-side caches
//!   matching its own decoder.
//! - Images are always decoded, even when the command ends up fully clipped
//!   or fails later, so the image cache and GLZ window stay in sync with the
//!   server.
//! - A draw command that cannot be executed (vector-glyph `TEXT`, an
//!   unsupported `COMPOSITE` operator, a corrupt image, ...) is reported as
//!   [`Event::MessageError`] and skipped; the channel keeps going.
//! - `32_xRGB` surfaces keep the raw alpha byte the draw commands produce
//!   (spice-common semantics, needed by `ALPHA_BLEND`). For the **primary**
//!   surface the alpha bytes of each dirty rectangle are set to `0xff`
//!   before [`invalidate`](DisplayHandler::invalidate), so the pixmap the
//!   embedder shows is opaque. Off-screen `32_xRGB` surfaces are handed over
//!   as is: ignore their alpha byte.
//! - Video streams: MJPEG frames, and frames of the codecs built in with a
//!   cargo feature ([`codec::video`](crate::codec::video): VP8 with `vp8`),
//!   are decoded and drawn into the stream's destination (scaled, nearest,
//!   within the stream clip) at their presentation time: a frame whose
//!   `mm_time` is in the future is queued per stream (bounded) and drawn
//!   when due by a per-channel timer thread; a late frame is drawn on
//!   arrival. A frame older than the last queued one resets the stream's
//!   queue (as spice-gtk does); destroying a stream cancels its pending
//!   frames. Frames due more than 3 s ahead (clock mismatch) are drawn at
//!   once. MJPEG frames are decoded when drawn; frames of the built-in
//!   inter-frame codecs are decoded on arrival, in order, by a decoder
//!   created with the stream (`STREAM_CREATE`) and dropped with it, and
//!   queued decoded. A frame that fails to decode is reported as
//!   [`Event::MessageError`] and counted as dropped; the stream recovers
//!   at the next key frame.
//!   Frames of a codec the embedder announced with
//!   [`DisplayHandler::video_codec_supported`] are passed to
//!   [`DisplayHandler::stream_frame`] on arrival instead, even if the codec
//!   is built in: scheduling them is the embedder's job. Stream reports
//!   follow spice-gtk: one report per
//!   `max_window_size` frames or `timeout_ms`; late frames and frames
//!   discarded by a queue reset are counted as drops; `audio_delay` comes
//!   from the playback channel while audio plays
//!   ([`AudioHandler::playback_delay`](crate::handler::AudioHandler::playback_delay),
//!   else the server's playback latency).
//! - `WAIT_FOR_CHANNELS` carried by `INVAL_ALL_PIXMAPS` is honoured like
//!   the common message (the channel blocks until the other channels have
//!   caught up, or the wait times out).
//! - `QUALITY_INDICATOR` and the GL messages are reported as
//!   [`Event::UnknownMessage`] (GL_SCANOUT is never advertised).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, TryLockError};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use super::conn::{ChannelCtx, ChannelHandler};
use super::session::Session;
use super::{ChannelSpec, Client, Created};
use crate::canvas::{
    self, Bitmask, Brush, Canvas, Clip, Mask, OwnedClip, Rect, Ropd, ScaleMode, SurfaceFormat,
};
use crate::codec::jpeg;
use crate::codec::video::{self, VideoDecoder};
use crate::handler::{Event, StreamFrame, StreamInfo};
use crate::image::{Image, ImageDecoder, ImagePayload, SurfaceSource};
use crate::pixmap::Pixmap;
use crate::wire::consts::{
    BitmapFlags, BitmapFmt, Caps, ChannelType, DisplayCap, DisplayMsg, ImageFlags, StreamFlags,
    SurfaceFlags, SurfaceFmt, VideoCodecType,
};
use crate::wire::msg::display::{
    self as msg, DisplayInit, DisplayMessage, StreamActivateReport, StreamCreate, StreamReport,
};
use crate::wire::types::{self as wt, ImagePtr};
use crate::{Error, Result};

/// The display channel implementation.
pub(crate) const SPEC: ChannelSpec = ChannelSpec {
    channel_type: ChannelType::DISPLAY,
    caps: display_caps,
    create,
};

/// Codecs other than MJPEG, in order of preference, with their capability
/// bit. Each is offered if the embedder decodes it or it is built in
/// ([`video::is_supported`]).
const VIDEO_CODECS: [(VideoCodecType, DisplayCap); 4] = [
    (VideoCodecType::H264, DisplayCap::CODEC_H264),
    (VideoCodecType::VP9, DisplayCap::CODEC_VP9),
    (VideoCodecType::VP8, DisplayCap::CODEC_VP8),
    (VideoCodecType::H265, DisplayCap::CODEC_H265),
];

/// Most live streams a server may keep per channel (spice-server uses 50).
const MAX_STREAMS: usize = 1024;

/// Total pixels of all surfaces of one channel (4 GiB of BGRA).
const MAX_TOTAL_PIXELS: u64 = 1 << 30;

/// Most frames waiting for their presentation time, per stream.
const MAX_QUEUED_FRAMES: usize = 32;

/// Most bytes of frames (encoded MJPEG or decoded pixels) waiting for their
/// presentation time, per channel.
const MAX_QUEUED_BYTES: usize = 64 << 20;

/// Frames due further ahead than this (ms) are drawn at once: the clocks
/// disagree and waiting would freeze the stream.
const MAX_FRAME_DELAY_MS: i64 = 3_000;

/// Longest sleep of the frame timer between checks for closing.
const TIMER_POLL: Duration = Duration::from_millis(100);

fn display_caps(session: &Session) -> Caps {
    let mut caps = Caps::from_bits([
        DisplayCap::SIZED_STREAM,
        DisplayCap::MONITORS_CONFIG,
        DisplayCap::COMPOSITE,
        DisplayCap::A8_SURFACE,
        DisplayCap::STREAM_REPORT,
        DisplayCap::LZ4_COMPRESSION,
        DisplayCap::PREF_COMPRESSION,
        DisplayCap::MULTI_CODEC,
        DisplayCap::CODEC_MJPEG,
        DisplayCap::PREF_VIDEO_CODEC_TYPE,
    ]);
    for codec in decodable_codecs(&external_codecs(session)) {
        if let Some((_, cap)) = VIDEO_CODECS.iter().find(|(c, _)| *c == codec) {
            caps.set(*cap);
        }
    }
    caps
}

/// The non-MJPEG codecs the embedder decodes, in preference order.
fn external_codecs(session: &Session) -> Vec<VideoCodecType> {
    let h = session.handlers.display();
    VIDEO_CODECS
        .iter()
        .map(|(c, _)| *c)
        .filter(|c| h.video_codec_supported(*c))
        .collect()
}

/// The non-MJPEG codecs this channel can show (decoded by the embedder or
/// built in), in preference order.
fn decodable_codecs(external: &[VideoCodecType]) -> Vec<VideoCodecType> {
    VIDEO_CODECS
        .iter()
        .map(|(c, _)| *c)
        .filter(|c| external.contains(c) || video::is_supported(*c))
        .collect()
}

fn create(ctx: &ChannelCtx) -> Result<Created> {
    let id = ctx.id();
    let s = &ctx.sender;
    s.send(&msg::init(&DisplayInit {
        pixmap_cache_id: id,
        pixmap_cache_size: ImageDecoder::DEFAULT_PIXMAP_CACHE_PIXELS as i64,
        glz_dictionary_id: id,
        glz_dictionary_window_size: ImageDecoder::DEFAULT_GLZ_WINDOW_PIXELS as i32,
    }))?;
    let config = &ctx.session.config;
    if let Some(c) = config.preferred_compression
        && s.has_cap(DisplayCap::PREF_COMPRESSION)
    {
        s.send(&msg::preferred_compression(c))?;
    }
    let external = external_codecs(&ctx.session);
    let prefs = preferred_codecs(
        config.preferred_video_codecs.as_deref(),
        &decodable_codecs(&external),
    );
    if !prefs.is_empty() && s.has_cap(DisplayCap::PREF_VIDEO_CODEC_TYPE) {
        s.send(&msg::preferred_video_codec_type(&prefs))?;
    }
    let shared = Arc::new(DisplayShared::default());
    Ok(Created {
        handler: Box::new(DisplayChannel {
            shared: shared.clone(),
            decoder: ImageDecoder::new(
                ImageDecoder::DEFAULT_PIXMAP_CACHE_PIXELS,
                ImageDecoder::DEFAULT_GLZ_WINDOW_PIXELS,
            ),
            streams: HashMap::new(),
            external,
        }),
        state: Some(shared),
    })
}

/// The codecs to announce in `PREFERRED_VIDEO_CODEC_TYPE`: the configured
/// list restricted to decodable codecs (MJPEG and `decodable`), without
/// duplicates, or by default `decodable` then MJPEG.
fn preferred_codecs(
    configured: Option<&[VideoCodecType]>,
    decodable: &[VideoCodecType],
) -> Vec<VideoCodecType> {
    let Some(list) = configured else {
        let mut v = decodable.to_vec();
        v.push(VideoCodecType::MJPEG);
        return v;
    };
    let mut v = Vec::new();
    for &c in list {
        if (c == VideoCodecType::MJPEG || decodable.contains(&c)) && !v.contains(&c) {
            v.push(c);
        }
    }
    v
}

// ---------------------------------------------------------------------------
// Shared state and public accessors
// ---------------------------------------------------------------------------

/// The surfaces of one display channel.
#[derive(Default)]
struct Surfaces {
    canvas: Canvas,
    primary: Option<u32>,
}

impl Surfaces {
    fn total_pixels(&self) -> u64 {
        self.canvas
            .ids()
            .filter_map(|id| self.canvas.get(id))
            .map(|s| u64::from(s.width()) * u64::from(s.height()))
            .sum()
    }
}

/// State shared between the channel thread and [`Client`] accessors.
#[derive(Default)]
pub(crate) struct DisplayShared {
    surfaces: Mutex<Surfaces>,
    /// The channel's reader thread (accessors called from it must not block
    /// on the lock it may already hold).
    thread: OnceLock<ThreadId>,
    /// The channel's frame timer thread (same reason).
    timer_thread: OnceLock<ThreadId>,
    /// Frames waiting for their presentation time.
    queue: Mutex<FrameQueue>,
    /// Signals the timer thread (with `queue`).
    queue_cond: Condvar,
}

impl DisplayShared {
    fn lock(&self) -> MutexGuard<'_, Surfaces> {
        self.surfaces.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Locks for an accessor; `None` if called from inside a callback of
    /// this channel that holds the lock.
    fn lock_external(&self) -> Option<MutexGuard<'_, Surfaces>> {
        let me = thread::current().id();
        if self.thread.get() == Some(&me) || self.timer_thread.get() == Some(&me) {
            match self.surfaces.try_lock() {
                Ok(g) => Some(g),
                Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            }
        } else {
            Some(self.lock())
        }
    }

    fn lock_queue(&self) -> MutexGuard<'_, FrameQueue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Client {
    /// A copy of surface `surface_id` of display channel `display` (BGRA;
    /// see [`Surface`](crate::canvas::Surface) for the per-format meaning of
    /// the bytes). `None` if the channel or surface does not exist.
    ///
    /// Do not call it from a [`DisplayHandler`](crate::handler::DisplayHandler)
    /// callback of another display channel: use the pixmap passed to
    /// `invalidate` instead. (From a callback of the same channel it returns
    /// `None` rather than deadlocking.)
    pub fn display_surface(&self, display: u8, surface_id: u32) -> Option<Pixmap> {
        let st = self.channel_state::<DisplayShared>(ChannelType::DISPLAY, display)?;
        let g = st.lock_external()?;
        g.canvas.snapshot(surface_id)
    }

    /// The id of the primary surface of display channel `display`, once the
    /// server created it.
    pub fn display_primary(&self, display: u8) -> Option<u32> {
        let st = self.channel_state::<DisplayShared>(ChannelType::DISPLAY, display)?;
        let g = st.lock_external()?;
        g.primary
    }
}

// ---------------------------------------------------------------------------
// Channel handler
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamKind {
    Mjpeg,
    /// Decoded by [`Stream::decoder`].
    Builtin,
    External,
    Unsupported,
}

struct ReportState {
    unique_id: u32,
    max_window: u32,
    timeout: Duration,
    start: Instant,
    start_mm: u32,
    frames: u32,
    drops: u32,
}

struct Stream {
    info: StreamInfo,
    clip: OwnedClip,
    kind: StreamKind,
    /// The stream's decoder ([`StreamKind::Builtin`]).
    decoder: Option<Box<dyn VideoDecoder>>,
    report: Option<ReportState>,
}

/// The picture of a [`Job`].
enum Picture {
    /// An MJPEG frame, decoded when drawn.
    Jpeg(Vec<u8>),
    /// A frame decoded on arrival.
    Pixels(Pixmap),
}

impl Picture {
    /// Bytes held while queued.
    fn len(&self) -> usize {
        match self {
            Picture::Jpeg(d) => d.len(),
            Picture::Pixels(p) => p.data.len(),
        }
    }
}

/// A video frame and what drawing it needs (captured on arrival).
struct Job {
    stream_id: u32,
    mm_time: u32,
    surface_id: u32,
    top_down: bool,
    clip: OwnedClip,
    width: u32,
    height: u32,
    dest: wt::Rect,
    data: Picture,
}

/// Frames waiting for their presentation time. Whoever draws a frame
/// holds this lock while drawing, so frames of a stream are drawn in
/// order and a destroyed stream's frames never show up afterwards.
#[derive(Default)]
struct FrameQueue {
    streams: HashMap<u32, VecDeque<Job>>,
    bytes: usize,
    /// The timer thread is running.
    timer: bool,
    /// The channel closed: the timer exits.
    closed: bool,
}

impl FrameQueue {
    /// Removes stream `id`'s pending frames; returns how many.
    fn cancel(&mut self, id: u32) -> u32 {
        let Some(q) = self.streams.remove(&id) else {
            return 0;
        };
        self.bytes -= q.iter().map(|j| j.data.len()).sum::<usize>();
        u32::try_from(q.len()).unwrap_or(u32::MAX)
    }

    fn pop(&mut self, id: u32) -> Option<Job> {
        let q = self.streams.get_mut(&id)?;
        let job = q.pop_front()?;
        if q.is_empty() {
            self.streams.remove(&id);
        }
        self.bytes -= job.data.len();
        Some(job)
    }

    fn clear(&mut self) {
        self.streams.clear();
        self.bytes = 0;
    }
}

struct DisplayChannel {
    shared: Arc<DisplayShared>,
    decoder: ImageDecoder,
    streams: HashMap<u32, Stream>,
    external: Vec<VideoCodecType>,
}

impl ChannelHandler for DisplayChannel {
    fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()> {
        self.shared.thread.get_or_init(|| thread::current().id());
        let Some(m) = DisplayMessage::parse(msg_type, data)? else {
            ctx.unknown_message(msg_type, data);
            return Ok(());
        };
        let display = ctx.id();
        let h = ctx.session.handlers.display();
        match m {
            DisplayMessage::Mode(m) => {
                let format = match m.bits {
                    32 => SurfaceFmt::FMT_32_XRGB,
                    16 => SurfaceFmt::FMT_16_555,
                    b => return Err(Error::unsupported(format!("display mode depth {b}"))),
                };
                self.surface_create(
                    ctx,
                    &msg::SurfaceCreate {
                        surface_id: 0,
                        width: m.x_res,
                        height: m.y_res,
                        format,
                        flags: SurfaceFlags::PRIMARY,
                    },
                )?;
            }
            DisplayMessage::Mark => h.mark(display),
            DisplayMessage::Reset => self.reset(ctx),
            DisplayMessage::InvalList(v) => self.decoder.invalidate(&v),
            DisplayMessage::InvalAllPixmaps(waits) => {
                // Other display channels may still use pixmaps from the
                // shared cache: wait for them first (spice-gtk does too).
                ctx.wait_for_channels(msg_type, &waits);
                self.decoder.invalidate_all_pixmaps();
            }
            DisplayMessage::InvalPalette(id) => self.decoder.invalidate_palette(id),
            DisplayMessage::InvalAllPalettes => self.decoder.invalidate_all_palettes(),
            DisplayMessage::SurfaceCreate(s) => self.surface_create(ctx, &s)?,
            DisplayMessage::SurfaceDestroy(id) => {
                {
                    let mut g = self.shared.lock();
                    g.canvas.destroy_surface(id);
                    if g.primary == Some(id) {
                        g.primary = None;
                    }
                }
                h.surface_destroyed(display, id);
            }
            DisplayMessage::MonitorsConfig(m) => {
                h.monitors_config(display, &m.heads, m.max_allowed)
            }
            DisplayMessage::StreamCreate(c) => self.stream_create(ctx, &c)?,
            DisplayMessage::StreamData(d) => {
                self.stream_frame(ctx, d.id, d.multi_media_time, None, d.data)?
            }
            DisplayMessage::StreamDataSized(d) => self.stream_frame(
                ctx,
                d.id,
                d.multi_media_time,
                Some((d.width, d.height, d.dest)),
                d.data,
            )?,
            DisplayMessage::StreamClip(c) => {
                let s = self.stream_mut(c.id)?;
                s.clip = OwnedClip::from(&c.clip);
            }
            DisplayMessage::StreamDestroy(id) => {
                if self.streams.remove(&id).is_none() {
                    return Err(unknown_stream(id));
                }
                self.shared.lock_queue().cancel(id);
                h.stream_destroyed(display, id);
            }
            DisplayMessage::StreamDestroyAll => {
                self.shared.lock_queue().clear();
                let mut ids: Vec<u32> = self.streams.drain().map(|(id, _)| id).collect();
                ids.sort_unstable();
                for id in ids {
                    h.stream_destroyed(display, id);
                }
            }
            DisplayMessage::StreamActivateReport(a) => self.activate_report(ctx, &a)?,
            DisplayMessage::GlDraw(_) => {
                // Never expected (GL_SCANOUT is not advertised), but answer
                // so a confused server does not wait forever.
                ctx.sender.send(&msg::gl_draw_done())?;
                ctx.unknown_message(msg_type, data);
            }
            DisplayMessage::QualityIndicator(_)
            | DisplayMessage::GlScanoutUnix(_)
            | DisplayMessage::GlScanout2Unix(_) => ctx.unknown_message(msg_type, data),
            m => self.draw(ctx, data, &m)?,
        }
        Ok(())
    }

    fn closed(&mut self, _ctx: &ChannelCtx) {
        let mut q = self.shared.lock_queue();
        q.closed = true;
        q.clear();
        drop(q);
        self.shared.queue_cond.notify_all();
    }
}

fn unknown_stream(id: u32) -> Error {
    Error::protocol(format!("unknown stream {id}"))
}

impl DisplayChannel {
    fn stream_mut(&mut self, id: u32) -> Result<&mut Stream> {
        self.streams.get_mut(&id).ok_or_else(|| unknown_stream(id))
    }

    fn surface_create(&mut self, ctx: &ChannelCtx, s: &msg::SurfaceCreate) -> Result<()> {
        let primary = s.flags.contains(SurfaceFlags::PRIMARY);
        {
            let mut g = self.shared.lock();
            let replaced = g
                .canvas
                .get(s.surface_id)
                .map_or(0, |o| u64::from(o.width()) * u64::from(o.height()));
            let want = u64::from(s.width) * u64::from(s.height);
            if g.total_pixels() - replaced + want > MAX_TOTAL_PIXELS {
                return Err(Error::protocol("display: surfaces too large in total"));
            }
            let surf = g.canvas.create_surface(
                s.surface_id,
                s.width,
                s.height,
                SurfaceFormat::from(s.format),
            )?;
            if primary {
                if surf.format() == SurfaceFormat::FMT_32_XRGB {
                    let r = surf.bounds();
                    force_opaque(surf, r);
                }
                g.primary = Some(s.surface_id);
            } else if g.primary == Some(s.surface_id) {
                g.primary = None;
            }
        }
        ctx.session.handlers.display().surface_created(
            ctx.id(),
            s.surface_id,
            s.width,
            s.height,
            s.format,
            primary,
        );
        Ok(())
    }

    /// `RESET` (spice-gtk `display_handle_reset`): drop the palette cache
    /// and clear the primary surface.
    fn reset(&mut self, ctx: &ChannelCtx) {
        self.decoder.invalidate_all_palettes();
        let h = ctx.session.handlers.display();
        let display = ctx.id();
        {
            let mut g = self.shared.lock();
            if let Some(id) = g.primary
                && let Some(surf) = g.canvas.get_mut(id)
            {
                let b = surf.bounds();
                if let Ok(Some(r)) = surf.blackness(&b, &Clip::None, None) {
                    notify(ctx, surf, true, r);
                }
            }
        }
        h.reset(display);
    }

    fn draw(&mut self, ctx: &ChannelCtx, body: &[u8], m: &DisplayMessage<'_>) -> Result<()> {
        let mut g = self.shared.lock();
        let st = &mut *g;
        let Some((id, dirty)) = draw_op(&mut self.decoder, &mut st.canvas, body, m)? else {
            return Ok(());
        };
        if let Some(surf) = st.canvas.get_mut(id) {
            notify(ctx, surf, st.primary == Some(id), dirty);
        }
        Ok(())
    }

    // -- streams ------------------------------------------------------------

    fn stream_create(&mut self, ctx: &ChannelCtx, c: &StreamCreate) -> Result<()> {
        if self.streams.len() >= MAX_STREAMS && !self.streams.contains_key(&c.id) {
            return Err(Error::protocol("display: too many streams"));
        }
        // The embedder's opt-in wins over a built-in decoder.
        let mut decoder = None;
        let kind = if c.codec_type == VideoCodecType::MJPEG {
            StreamKind::Mjpeg
        } else if self.external.contains(&c.codec_type) {
            StreamKind::External
        } else if let Some(d) = video::new_decoder(c.codec_type) {
            decoder = Some(d);
            StreamKind::Builtin
        } else {
            StreamKind::Unsupported
        };
        let info = StreamInfo {
            stream_id: c.id,
            surface_id: c.surface_id,
            codec: c.codec_type,
            src_width: c.src_width,
            src_height: c.src_height,
            dest: c.dest,
            top_down: c.flags.contains(StreamFlags::TOP_DOWN),
        };
        // A re-created stream does not inherit pending frames.
        self.shared.lock_queue().cancel(c.id);
        self.streams.insert(
            c.id,
            Stream {
                info,
                clip: OwnedClip::from(&c.clip),
                kind,
                decoder,
                report: None,
            },
        );
        ctx.session
            .handlers
            .display()
            .stream_created(ctx.id(), &info);
        Ok(())
    }

    fn activate_report(&mut self, ctx: &ChannelCtx, a: &StreamActivateReport) -> Result<()> {
        let s = self.stream_mut(a.stream_id)?;
        if s.kind == StreamKind::Unsupported {
            s.report = None;
            return ctx
                .sender
                .send(&msg::stream_report(&StreamReport::unsupported(
                    a.stream_id,
                    a.unique_id,
                )));
        }
        s.report = Some(ReportState {
            unique_id: a.unique_id,
            max_window: a.max_window_size,
            timeout: Duration::from_millis(u64::from(a.timeout_ms)),
            start: Instant::now(),
            start_mm: 0,
            frames: 0,
            drops: 0,
        });
        Ok(())
    }

    fn stream_frame(
        &mut self,
        ctx: &ChannelCtx,
        id: u32,
        mm_time: u32,
        sized: Option<(u32, u32, wt::Rect)>,
        data: &[u8],
    ) -> Result<()> {
        let s = self
            .streams
            .get_mut(&id)
            .ok_or_else(|| unknown_stream(id))?;
        let (width, height, dest) =
            sized.unwrap_or((s.info.src_width, s.info.src_height, s.info.dest));
        let latency = ctx.session.clock.delta_ms(mm_time);
        let display = ctx.id();
        let mut reset_drops = 0;
        let (shown, res) = match s.kind {
            StreamKind::Mjpeg | StreamKind::Builtin => {
                // Inter-frame codecs decode every frame, in order, now.
                let picture = match s.decoder.as_mut() {
                    None => Ok(Some(Picture::Jpeg(data.to_vec()))),
                    Some(d) => d.decode(data).map(|p| p.map(Picture::Pixels)),
                };
                match picture {
                    // A hidden frame: nothing to show, nothing dropped.
                    Ok(None) => (true, Ok(())),
                    Ok(Some(picture)) => {
                        let job = Job {
                            stream_id: id,
                            mm_time,
                            surface_id: s.info.surface_id,
                            top_down: s.info.top_down,
                            clip: s.clip.clone(),
                            width,
                            height,
                            dest,
                            data: picture,
                        };
                        match self.schedule(ctx, job, latency, &mut reset_drops) {
                            Ok(()) => (true, Ok(())),
                            Err(e) => (false, Err(e)),
                        }
                    }
                    Err(e) => (false, Err(e)),
                }
            }
            StreamKind::External => {
                let frame = StreamFrame {
                    stream_id: id,
                    mm_time,
                    width,
                    height,
                    dest,
                    data,
                };
                (
                    ctx.session.handlers.display().stream_frame(display, &frame),
                    Ok(()),
                )
            }
            StreamKind::Unsupported => (false, Ok(())),
        };
        let report = self.update_report(ctx, id, mm_time, latency, !shown, reset_drops);
        res.and(report)
    }

    /// Draws a frame now, or queues it for its presentation time
    /// (`latency` ms from now). Frames discarded by a queue reset are
    /// added to `drops`.
    fn schedule(&self, ctx: &ChannelCtx, job: Job, latency: i64, drops: &mut u32) -> Result<()> {
        let shared = &*self.shared;
        let mut q = shared.lock_queue();
        let id = job.stream_id;
        // Older than the last queued frame: reset the stream's queue, as
        // spice-gtk does.
        if q.streams
            .get(&id)
            .and_then(|d| d.back())
            .is_some_and(|last| (job.mm_time.wrapping_sub(last.mm_time) as i32) < 0)
        {
            *drops = drops.saturating_add(q.cancel(id));
        }
        let len = job.data.len();
        if latency <= 0
            || latency > MAX_FRAME_DELAY_MS
            || q.bytes.saturating_add(len) > MAX_QUEUED_BYTES
            || !self.ensure_timer(ctx, &mut q)
        {
            // Draw now, after anything queued before it.
            while let Some(old) = q.pop(id) {
                report_job_error(ctx, draw_job(ctx, shared, old));
            }
            return draw_job(ctx, shared, job);
        }
        while q
            .streams
            .get(&id)
            .is_some_and(|d| d.len() >= MAX_QUEUED_FRAMES)
        {
            if let Some(old) = q.pop(id) {
                report_job_error(ctx, draw_job(ctx, shared, old));
            }
        }
        q.bytes += len;
        q.streams.entry(id).or_default().push_back(job);
        drop(q);
        shared.queue_cond.notify_all();
        Ok(())
    }

    /// Starts the frame timer thread if needed; `false` if it cannot run.
    fn ensure_timer(&self, ctx: &ChannelCtx, q: &mut FrameQueue) -> bool {
        if q.timer {
            return true;
        }
        if q.closed {
            return false;
        }
        let (ctx2, shared) = (ctx.clone(), self.shared.clone());
        let name = format!("spice-display-{}-timer", ctx.id());
        q.timer = ctx
            .session
            .spawn(name, move || frame_timer(&ctx2, &shared))
            .is_ok();
        q.timer
    }

    /// spice-gtk `display_update_stream_report`.
    fn update_report(
        &mut self,
        ctx: &ChannelCtx,
        id: u32,
        mm_time: u32,
        latency: i64,
        dropped: bool,
        extra_drops: u32,
    ) -> Result<()> {
        let Some(r) = self.streams.get_mut(&id).and_then(|s| s.report.as_mut()) else {
            return Ok(());
        };
        let now = Instant::now();
        if r.frames == 0 {
            r.start = now;
            r.start_mm = mm_time;
        }
        r.frames = r.frames.saturating_add(1);
        r.drops = r.drops.saturating_add(extra_drops);
        if dropped || latency < 0 {
            r.drops = r.drops.saturating_add(1);
        }
        if r.frames >= r.max_window || now.duration_since(r.start) >= r.timeout {
            let report = StreamReport {
                stream_id: id,
                unique_id: r.unique_id,
                start_frame_mm_time: r.start_mm,
                end_frame_mm_time: mm_time,
                num_frames: r.frames,
                num_drops: r.drops,
                last_frame_delay: latency.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                audio_delay: audio_delay(&ctx.session),
            };
            r.frames = 0;
            r.drops = 0;
            ctx.sender.send(&msg::stream_report(&report))?;
        }
        Ok(())
    }
}

/// The `audio_delay` of a stream report: the playback delay while audio
/// plays, else unknown (`u32::MAX`), like spice-gtk.
fn audio_delay(session: &Session) -> u32 {
    if !session.playback_active.load(Ordering::Relaxed) {
        return u32::MAX;
    }
    session
        .handlers
        .audio()
        .playback_delay()
        .unwrap_or_else(|| session.playback_latency.load(Ordering::Relaxed))
}

/// Draws a frame (decoding it if MJPEG) into its stream's destination.
fn draw_job(ctx: &ChannelCtx, shared: &DisplayShared, job: Job) -> Result<()> {
    let mut frame = match job.data {
        Picture::Jpeg(d) => jpeg::decode(&d)?,
        Picture::Pixels(p) => p,
    };
    if !job.top_down {
        flip_rows(&mut frame);
    }
    let src_area = Rect::new(
        0,
        0,
        i32::try_from(job.width).unwrap_or(i32::MAX),
        i32::try_from(job.height).unwrap_or(i32::MAX),
    );
    let mut g = shared.lock();
    let st = &mut *g;
    let sid = job.surface_id;
    let surf = st
        .canvas
        .get_mut(sid)
        .ok_or_else(|| Error::protocol(format!("stream on unknown surface {sid}")))?;
    let copy = canvas::Copy {
        src: &frame,
        src_area,
        rop: Ropd::OP_PUT,
        scale_mode: ScaleMode::NEAREST,
        mask: None,
    };
    if let Some(r) = surf.copy(&Rect::from(job.dest), &job.clip.as_clip(), &copy)? {
        notify(ctx, surf, st.primary == Some(sid), r);
    }
    Ok(())
}

/// Reports a failed deferred draw (the message that carried the frame was
/// already handled).
fn report_job_error(ctx: &ChannelCtx, res: Result<()>) {
    if let Err(e) = res {
        ctx.event(Event::MessageError {
            channel: ctx.channel_type(),
            id: ctx.id(),
            msg_type: DisplayMsg::STREAM_DATA.0,
            error: e.to_string(),
        });
    }
}

/// The frame timer thread: draws queued frames when due, until the channel
/// closes.
fn frame_timer(ctx: &ChannelCtx, shared: &DisplayShared) {
    shared.timer_thread.get_or_init(|| thread::current().id());
    let clock = &ctx.session.clock;
    let mut q = shared.lock_queue();
    loop {
        if q.closed || ctx.sender.is_closed() || ctx.session.is_closed() {
            q.clear();
            q.timer = false;
            return;
        }
        // The stream whose head frame is due first.
        let next = q
            .streams
            .iter()
            .filter_map(|(&id, d)| d.front().map(|j| (id, clock.delta_ms(j.mm_time))))
            .min_by_key(|&(_, delta)| delta);
        let wait = match next {
            Some((id, delta)) if delta <= 0 => {
                if let Some(job) = q.pop(id) {
                    report_job_error(ctx, draw_job(ctx, shared, job));
                }
                continue;
            }
            Some((_, delta)) => Duration::from_millis(delta as u64).min(TIMER_POLL),
            None => TIMER_POLL,
        };
        q = shared
            .queue_cond
            .wait_timeout(q, wait)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// Forces opaque alpha on the `32_xRGB` primary surface's dirty area, then
/// reports it.
fn notify(ctx: &ChannelCtx, surf: &mut canvas::Surface, primary: bool, dirty: Rect) {
    let Some(r) = dirty.intersect(&surf.bounds()) else {
        return;
    };
    if primary && surf.format() == SurfaceFormat::FMT_32_XRGB {
        force_opaque(surf, r);
    }
    let area = wt::Rect {
        top: r.top,
        left: r.left,
        bottom: r.bottom,
        right: r.right,
    };
    ctx.session
        .handlers
        .display()
        .invalidate(ctx.id(), surf.id(), surf.pixmap(), area);
}

/// Sets `A = 0xff` in `r` (already clipped to the surface).
fn force_opaque(surf: &mut canvas::Surface, r: Rect) {
    let p = surf.pixmap_mut_internal();
    for y in r.top..r.bottom {
        let row = p.row_mut(y as u32);
        for px in row[r.left as usize * 4..r.right as usize * 4]
            .as_chunks_mut::<4>()
            .0
        {
            px[3] = 0xff;
        }
    }
}

/// Turns a bottom-up frame top-down.
fn flip_rows(p: &mut Pixmap) {
    let h = p.height as usize;
    let stride = p.stride;
    for y in 0..h / 2 {
        let (a, b) = p.data.split_at_mut((h - 1 - y) * stride);
        a[y * stride..y * stride + stride].swap_with_slice(&mut b[..stride]);
    }
}

// ---------------------------------------------------------------------------
// Draw commands
// ---------------------------------------------------------------------------

/// Gives the image decoder the canvas surfaces (`SURFACE` images).
struct CanvasSurfaces<'a>(&'a Canvas);

impl SurfaceSource for CanvasSurfaces<'_> {
    fn surface(&self, id: u32) -> Option<&Pixmap> {
        self.0.get(id).map(|s| s.pixmap())
    }
}

/// A decoded image, detached from the canvas borrow.
enum Img {
    Pixels(Arc<Pixmap>),
    /// A `SURFACE` image: read from the canvas when the command runs.
    Surface(u32),
}

fn decode_img(
    dec: &mut ImageDecoder,
    canvas: &Canvas,
    body: &[u8],
    ptr: Option<ImagePtr>,
) -> Result<Img> {
    let ptr = ptr.ok_or_else(|| Error::protocol("draw: missing image"))?;
    let surfaces = CanvasSurfaces(canvas);
    let d = dec.decode(body, ptr.0, &surfaces)?;
    Ok(match d.pixels.surface_id() {
        Some(id) => Img::Surface(id),
        None => Img::Pixels(d.pixels.into_shared()),
    })
}

fn no_surface(id: u32) -> Error {
    Error::protocol(format!("draw: unknown surface {id}"))
}

/// The whole image. `opaque_xrgb` reads `32_xRGB` surfaces as opaque (pixman
/// `x8r8g8b8`).
fn whole(canvas: &Canvas, img: Img, opaque_xrgb: bool) -> Result<Arc<Pixmap>> {
    match img {
        Img::Pixels(p) => Ok(p),
        Img::Surface(id) => {
            let s = canvas.get(id).ok_or_else(|| no_surface(id))?;
            let mut p = s.pixmap().clone();
            if opaque_xrgb && s.format() == SurfaceFormat::FMT_32_XRGB {
                for px in p.data.as_chunks_mut::<4>().0 {
                    px[3] = 0xff;
                }
            }
            Ok(Arc::new(p))
        }
    }
}

/// The source of a command reading `area` of `img`; `area` is translated
/// when only part of a surface is extracted.
fn area_source(canvas: &Canvas, img: Img, area: Rect) -> Result<(Arc<Pixmap>, Rect)> {
    match img {
        Img::Pixels(p) => Ok((p, area)),
        Img::Surface(id) => canvas
            .source(id, area)
            .map(|(p, r)| (Arc::new(p), r))
            .ok_or_else(|| no_surface(id)),
    }
}

fn decode_brush(
    dec: &mut ImageDecoder,
    canvas: &Canvas,
    body: &[u8],
    brush: &wt::Brush,
) -> Result<Option<Arc<Pixmap>>> {
    match brush {
        wt::Brush::Pattern(p) => {
            let img = decode_img(dec, canvas, body, Some(p.image))?;
            whole(canvas, img, false).map(Some)
        }
        _ => Ok(None),
    }
}

/// spice-common `canvas_get_mask`: 1-bit bitmaps are used as is (and cached
/// as an alpha-only pixmap); cached masks come back through the image cache.
fn decode_mask(
    dec: &mut ImageDecoder,
    canvas: &Canvas,
    body: &[u8],
    q: &wt::QMask,
) -> Result<Option<Bitmask>> {
    let Some(ptr) = q.bitmap else {
        return Ok(None);
    };
    let img = Image::parse(body, ptr.0)?;
    let d = img.descriptor;
    if let ImagePayload::Bitmap(b) = &img.payload
        && matches!(b.format, BitmapFmt::BIT1_LE | BitmapFmt::BIT1_BE)
    {
        let mask = Bitmask::from_packed(
            b.width,
            b.height,
            b.stride as usize,
            b.data,
            b.format == BitmapFmt::BIT1_LE,
            b.flags.contains(BitmapFlags::TOP_DOWN),
        )?;
        if d.flags.contains(ImageFlags::CACHE_ME) {
            dec.image_cache_mut()
                .insert(d.id, Arc::new(mask_pixmap(&mask)?), false);
        }
        return Ok(Some(mask));
    }
    let p = whole(
        canvas,
        match img.payload {
            ImagePayload::Surface(id) => Img::Surface(id),
            _ => {
                let surfaces = CanvasSurfaces(canvas);
                Img::Pixels(dec.decode_image(img, &surfaces)?.pixels.into_shared())
            }
        },
        false,
    )?;
    Bitmask::from_pixmap_alpha(&p).map(Some)
}

/// A mask as a pixmap whose alpha is `0xff` where the mask is set.
fn mask_pixmap(m: &Bitmask) -> Result<Pixmap> {
    let mut p =
        Pixmap::new(m.width(), m.height()).ok_or_else(|| Error::protocol("mask too large"))?;
    for y in 0..m.height() {
        let row = p.row_mut(y);
        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if m.get(x as u32, y) {
                px[3] = 0xff;
            }
        }
    }
    Ok(p)
}

/// Runs one draw command. Images are decoded first (so the caches stay in
/// sync whatever happens next). Returns the target surface and the dirty
/// rectangle, if anything changed.
fn draw_op(
    dec: &mut ImageDecoder,
    canvas: &mut Canvas,
    body: &[u8],
    m: &DisplayMessage<'_>,
) -> Result<Option<(u32, Rect)>> {
    let Some(base) = m.base() else {
        return Ok(None);
    };
    let sid = base.surface_id;
    let bbox = Rect::from(base.bbox);
    let clip = OwnedClip::from(&base.clip);
    let clip = clip.as_clip();

    let dirty = match m {
        DisplayMessage::DrawFill(f) => {
            let pattern = decode_brush(dec, canvas, body, &f.brush)?;
            let mask = decode_mask(dec, canvas, body, &f.mask)?;
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            surf.fill(
                &bbox,
                &clip,
                &canvas::Fill {
                    brush: Brush::from_wire(&f.brush, pattern.as_deref())?,
                    rop: f.rop.into(),
                    mask: mask.as_ref().map(|b| Mask::from_wire(&f.mask, b)),
                },
            )?
        }
        DisplayMessage::DrawOpaque(o) => {
            let src = decode_img(dec, canvas, body, o.src_bitmap)?;
            let pattern = decode_brush(dec, canvas, body, &o.brush)?;
            let mask = decode_mask(dec, canvas, body, &o.mask)?;
            let (src, src_area) = area_source(canvas, src, o.src_area.into())?;
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            surf.opaque(
                &bbox,
                &clip,
                &canvas::Opaque {
                    src: &src,
                    src_area,
                    brush: Brush::from_wire(&o.brush, pattern.as_deref())?,
                    rop: o.rop.into(),
                    scale_mode: o.scale_mode.into(),
                    mask: mask.as_ref().map(|b| Mask::from_wire(&o.mask, b)),
                },
            )?
        }
        DisplayMessage::DrawCopy(c) | DisplayMessage::DrawBlend(c) => {
            let src = decode_img(dec, canvas, body, c.src_bitmap)?;
            let mask = decode_mask(dec, canvas, body, &c.mask)?;
            let (src, src_area) = area_source(canvas, src, c.src_area.into())?;
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            let copy = canvas::Copy {
                src: &src,
                src_area,
                rop: c.rop.into(),
                scale_mode: c.scale_mode.into(),
                mask: mask.as_ref().map(|b| Mask::from_wire(&c.mask, b)),
            };
            if matches!(m, DisplayMessage::DrawBlend(_)) {
                surf.blend(&bbox, &clip, &copy)?
            } else {
                surf.copy(&bbox, &clip, &copy)?
            }
        }
        DisplayMessage::DrawBlackness(d)
        | DisplayMessage::DrawWhiteness(d)
        | DisplayMessage::DrawInvers(d) => {
            let mask = decode_mask(dec, canvas, body, &d.mask)?;
            let mask = mask.as_ref().map(|b| Mask::from_wire(&d.mask, b));
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            match m {
                DisplayMessage::DrawBlackness(_) => surf.blackness(&bbox, &clip, mask.as_ref())?,
                DisplayMessage::DrawWhiteness(_) => surf.whiteness(&bbox, &clip, mask.as_ref())?,
                _ => surf.invers(&bbox, &clip, mask.as_ref())?,
            }
        }
        DisplayMessage::DrawRop3(r) => {
            let src = decode_img(dec, canvas, body, r.src_bitmap)?;
            let pattern = decode_brush(dec, canvas, body, &r.brush)?;
            let mask = decode_mask(dec, canvas, body, &r.mask)?;
            let (src, src_area) = area_source(canvas, src, r.src_area.into())?;
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            surf.rop3(
                &bbox,
                &clip,
                &canvas::Rop3 {
                    src: &src,
                    src_area,
                    brush: Brush::from_wire(&r.brush, pattern.as_deref())?,
                    rop3: r.rop3,
                    scale_mode: r.scale_mode.into(),
                    mask: mask.as_ref().map(|b| Mask::from_wire(&r.mask, b)),
                },
            )?
        }
        DisplayMessage::DrawTransparent(t) => {
            let src = decode_img(dec, canvas, body, t.src_bitmap)?;
            let (src, src_area) = area_source(canvas, src, t.src_area.into())?;
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            surf.transparent(
                &bbox,
                &clip,
                &canvas::Transparent {
                    src: &src,
                    src_area,
                    src_color: t.src_color,
                    true_color: t.true_color,
                },
            )?
        }
        DisplayMessage::DrawAlphaBlend(a) => {
            let flags = canvas::AlphaFlags::from(a.alpha_flags);
            let src = decode_img(dec, canvas, body, a.src_bitmap)?;
            let area = Rect::from(a.src_area);
            let (src, src_area) = match src {
                Img::Pixels(p) => (p, area),
                Img::Surface(id) => canvas
                    .alpha_source(id, area, flags)
                    .map(|(p, r)| (Arc::new(p), r))
                    .ok_or_else(|| no_surface(id))?,
            };
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            surf.alpha_blend(
                &bbox,
                &clip,
                &canvas::AlphaBlend {
                    flags,
                    alpha: a.alpha,
                    src: &src,
                    src_area,
                },
            )?
        }
        DisplayMessage::DrawComposite(c) => {
            let src = decode_img(dec, canvas, body, c.src_bitmap)?;
            let mask = match c.mask_bitmap {
                Some(p) => Some(decode_img(dec, canvas, body, Some(p))?),
                None => None,
            };
            let src = whole(canvas, src, true)?;
            let mask = mask.map(|m| whole(canvas, m, true)).transpose()?;
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            surf.composite(
                &bbox,
                &clip,
                &canvas::Composite {
                    flags: c.flags.into(),
                    src: &src,
                    mask: mask.as_deref(),
                    src_transform: c.src_transform.map(Into::into),
                    mask_transform: c.mask_transform.map(Into::into),
                    src_origin: c.src_origin.into(),
                    mask_origin: c.mask_origin.into(),
                },
            )?
        }
        DisplayMessage::CopyBits(c) => {
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            surf.copy_bits(&bbox, &clip, c.src_pos.into())?
        }
        DisplayMessage::DrawStroke(s) => {
            let pattern = decode_brush(dec, canvas, body, &s.brush)?;
            let path: Vec<canvas::PathSegment> = s.path.iter().map(Into::into).collect();
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            surf.stroke(
                &bbox,
                &clip,
                &canvas::Stroke {
                    path: &path,
                    line_flags: s.attr.flags.into(),
                    style: &s.attr.style,
                    brush: Brush::from_wire(&s.brush, pattern.as_deref())?,
                    fore_mode: s.fore_mode.into(),
                    back_mode: s.back_mode.into(),
                },
            )?
        }
        DisplayMessage::DrawText(t) => {
            let fore = decode_brush(dec, canvas, body, &t.fore_brush)?;
            let back = decode_brush(dec, canvas, body, &t.back_brush)?;
            let glyphs: Vec<canvas::Glyph<'_>> = t.string.glyphs.iter().map(Into::into).collect();
            let (bpp, top_down) = canvas::string_format(&t.string);
            let surf = canvas.get_mut(sid).ok_or_else(|| no_surface(sid))?;
            surf.text(
                &bbox,
                &clip,
                &canvas::Text {
                    glyphs: &glyphs,
                    bpp,
                    top_down,
                    back_area: t.back_area.into(),
                    fore_brush: Brush::from_wire(&t.fore_brush, fore.as_deref())?,
                    back_brush: Brush::from_wire(&t.back_brush, back.as_deref())?,
                    fore_mode: t.fore_mode.into(),
                    back_mode: t.back_mode.into(),
                },
            )?
        }
        _ => return Ok(None),
    };
    Ok(dirty.map(|r| (sid, r)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flip() {
        let mut p = Pixmap::new(1, 3).unwrap();
        p.data
            .copy_from_slice(&[1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3]);
        flip_rows(&mut p);
        assert_eq!(p.data, [3, 3, 3, 3, 2, 2, 2, 2, 1, 1, 1, 1]);
        let mut p = Pixmap::new(2, 2).unwrap();
        p.data[0] = 9;
        flip_rows(&mut p);
        assert_eq!(p.data[8], 9);
    }

    #[test]
    fn mask_roundtrip() {
        let m = Bitmask::from_packed(
            10,
            2,
            2,
            &[0b1010_0000, 0b0100_0000, 0xff, 0xc0],
            false,
            true,
        )
        .unwrap();
        let p = mask_pixmap(&m).unwrap();
        assert_eq!(Bitmask::from_pixmap_alpha(&p).unwrap(), m);
    }
}
