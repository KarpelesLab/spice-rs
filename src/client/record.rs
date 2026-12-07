//! Record channel (Go `ch-record.go`): captured audio from the embedder's
//! [`AudioSource`] sent to the guest.
//!
//! On `START` the format is checked first, then
//! [`AudioHandler::record_start`](crate::handler::AudioHandler::record_start)
//! is asked for a source. Only if it returns one does the client send
//! `MODE` and `START_MARK`, then a pump thread pulls fragments with
//! [`AudioSource::next`] and sends them as `DATA` stamped with the current
//! multimedia time, until `STOP`, a new `START`, the end of the source, or
//! the channel closing.
//!
//! The mode is picked per capture, if the server supports Opus:
//!
//! - If [`AudioHandler::opus_record`](crate::handler::AudioHandler::opus_record)
//!   says the source produces Opus, its packets are sent as they are.
//! - Otherwise, with the `opus` cargo feature (on by default) and a 48 kHz
//!   mono or stereo stream, the source's PCM is encoded here, in the pump
//!   thread, into one Opus packet per 10 ms (spice-server's frame size),
//!   at libopus' default bitrate.
//! - Otherwise the PCM is sent raw.
//!
//! The Opus capability is offered when one of the first two can apply.
//!
//! The pump is a blocking pull: [`AudioSource::next`] should return each
//! fragment as it is captured (typically every 10–20 ms). The pump only
//! notices a stop between two calls, so a source that blocks for a long
//! time delays [`Client::close`](super::Client::close) by as much (it waits
//! at most [`ClientConfig::close_timeout`](super::ClientConfig::close_timeout)).
//! No `DATA` is ever sent after the `STOP` has been processed.

use std::sync::{Arc, Mutex, MutexGuard};

use super::ChannelSpec;
use super::Created;
use super::conn::{ChannelCtx, ChannelHandler};
use super::session::Session;
use crate::handler::{AudioParams, AudioSource, Event, RecordData};
use crate::wire::consts::{AudioDataMode, AudioFmt, Caps, ChannelType, RecordCap, RecordMsgc};
use crate::wire::msg::record::{self as msg, RecordServerMsg};
use crate::{Error, Result};

pub(crate) const SPEC: ChannelSpec = ChannelSpec {
    channel_type: ChannelType::RECORD,
    caps,
    create,
};

#[cfg(feature = "opus")]
type Encoder = crate::codec::opus::OpusEncoder;
/// Stand-in (never built) so the pump has the same shape without the
/// feature.
#[cfg(not(feature = "opus"))]
type Encoder = std::convert::Infallible;

fn caps(session: &Session) -> Caps {
    let mut c = Caps::from_bits([RecordCap::VOLUME]);
    if cfg!(feature = "opus") || session.handlers.audio().opus_record() {
        c.set(RecordCap::OPUS);
    }
    c
}

fn create(ctx: &ChannelCtx) -> Result<Created> {
    Ok(Created {
        handler: Box::new(Record {
            server_opus: ctx.sender.has_cap(RecordCap::OPUS),
            generation: Arc::new(Mutex::new(0)),
            running: false,
        }),
        state: None,
    })
}

/// An encoder for a capture of `channels` at `frequency`, if the client
/// encodes such a stream itself.
#[cfg(feature = "opus")]
fn encoder(channels: u32, frequency: u32) -> Option<Encoder> {
    if frequency != crate::codec::opus::ENCODE_RATE {
        return None;
    }
    Encoder::new(channels).ok()
}

#[cfg(not(feature = "opus"))]
fn encoder(_channels: u32, _frequency: u32) -> Option<Encoder> {
    None
}

struct Record {
    /// Opus was negotiated.
    server_opus: bool,
    /// Current capture generation. A pump sends only while it still holds
    /// the generation it was started with, checked under this lock, so
    /// bumping it (STOP, START, close) stops every older pump before its
    /// next send.
    generation: Arc<Mutex<u64>>,
    /// A capture was started and not stopped yet.
    running: bool,
}

fn lock(g: &Mutex<u64>) -> MutexGuard<'_, u64> {
    g.lock().unwrap_or_else(|e| e.into_inner())
}

impl Record {
    /// Stops the current pump (if any) and tells the handler.
    fn stop(&mut self, ctx: &ChannelCtx) {
        {
            let mut g = lock(&self.generation);
            *g = g.wrapping_add(1);
        }
        if std::mem::take(&mut self.running) {
            ctx.session.handlers.audio().record_stop();
        }
    }

    fn start(&mut self, ctx: &ChannelCtx, start: msg::RecordStart) -> Result<()> {
        self.stop(ctx);
        if start.format != AudioFmt::S16 || start.channels == 0 || start.frequency == 0 {
            return Err(Error::unsupported(format!(
                "record format {:?}, {} channels, {} Hz",
                start.format, start.channels, start.frequency
            )));
        }
        let audio = ctx.session.handlers.audio();
        // Opus straight from the source, or PCM the pump may encode.
        let passthrough = self.server_opus && audio.opus_record();
        let encoder = if self.server_opus && !passthrough {
            encoder(start.channels, start.frequency)
        } else {
            None
        };
        let source_mode = if passthrough {
            AudioDataMode::OPUS
        } else {
            AudioDataMode::RAW
        };
        let wire_mode = if passthrough || encoder.is_some() {
            AudioDataMode::OPUS
        } else {
            AudioDataMode::RAW
        };
        let params = AudioParams {
            channels: start.channels,
            format: start.format,
            frequency: start.frequency,
            mode: source_mode,
        };
        let Some(source) = audio.record_start(&params) else {
            return Ok(());
        };
        self.running = true;
        // `stop` above bumped the generation: older pumps can no longer
        // send, so MODE and START_MARK come first.
        let generation = *lock(&self.generation);
        let mm = ctx.session.clock.mm_time();
        ctx.sender.send(&msg::mode(mm, wire_mode, &[]))?;
        ctx.sender.send(&msg::start_mark(mm))?;
        let pump = Pump {
            ctx: ctx.clone(),
            generation: self.generation.clone(),
            mine: generation,
            mode: source_mode,
            encoder,
            source,
        };
        let name = format!("spice-record-{}", ctx.id());
        if let Err(e) = ctx.session.spawn(name, move || pump.run()) {
            self.stop(ctx);
            return Err(e);
        }
        Ok(())
    }
}

impl ChannelHandler for Record {
    fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()> {
        let Some(m) = RecordServerMsg::parse(msg_type, data)? else {
            ctx.unknown_message(msg_type, data);
            return Ok(());
        };
        let audio = ctx.session.handlers.audio();
        match m {
            RecordServerMsg::Start(s) => self.start(ctx, s)?,
            RecordServerMsg::Stop => self.stop(ctx),
            RecordServerMsg::Volume(v) => audio.record_volume(&v.volume),
            RecordServerMsg::Mute(m) => audio.record_mute(m),
        }
        Ok(())
    }

    fn closed(&mut self, ctx: &ChannelCtx) {
        self.stop(ctx);
    }
}

/// The capture pump, run on a session thread.
struct Pump {
    ctx: ChannelCtx,
    generation: Arc<Mutex<u64>>,
    mine: u64,
    /// Mode expected from the source.
    mode: AudioDataMode,
    /// Encodes the source's PCM to Opus, if the stream is Opus but the
    /// source produces PCM.
    #[cfg_attr(not(feature = "opus"), allow(dead_code))]
    encoder: Option<Encoder>,
    source: Box<dyn AudioSource>,
}

/// What a fragment becomes on the wire.
enum Payload {
    Pcm(Vec<i16>),
    /// Zero or more Opus packets.
    Opus(Vec<Vec<u8>>),
}

impl Pump {
    fn live(&self) -> bool {
        !self.ctx.sender.is_closed()
            && !self.ctx.session.is_closed()
            && *lock(&self.generation) == self.mine
    }

    /// What to send for `frag`: `Err(None)` for an empty fragment,
    /// `Err(Some(error))` if it cannot be sent.
    fn convert(&mut self, frag: RecordData) -> std::result::Result<Payload, Option<String>> {
        match (frag, self.mode) {
            (RecordData::Pcm(s), _) if s.is_empty() => Err(None),
            (RecordData::Opus(p), _) if p.is_empty() => Err(None),
            (RecordData::Pcm(s), AudioDataMode::RAW) => self.encode(s),
            (RecordData::Opus(p), AudioDataMode::OPUS) => Ok(Payload::Opus(vec![p])),
            _ => Err(Some(format!(
                "audio source data does not match record mode {:?}; dropped",
                self.mode
            ))),
        }
    }

    #[cfg(feature = "opus")]
    fn encode(&mut self, pcm: Vec<i16>) -> std::result::Result<Payload, Option<String>> {
        match &mut self.encoder {
            None => Ok(Payload::Pcm(pcm)),
            Some(e) => e
                .push(&pcm)
                .map(Payload::Opus)
                .map_err(|e| Some(format!("record audio dropped: {e}"))),
        }
    }

    #[cfg(not(feature = "opus"))]
    fn encode(&mut self, pcm: Vec<i16>) -> std::result::Result<Payload, Option<String>> {
        Ok(Payload::Pcm(pcm))
    }

    fn run(mut self) {
        let mut reported = false;
        while self.live() {
            let Some(frag) = self.source.next() else {
                return;
            };
            let payload = match self.convert(frag) {
                Ok(p) => p,
                Err(None) => continue,
                Err(Some(error)) => {
                    if !std::mem::replace(&mut reported, true) {
                        self.ctx.event(Event::MessageError {
                            channel: self.ctx.channel_type(),
                            id: self.ctx.id(),
                            msg_type: RecordMsgc::DATA.0,
                            error,
                        });
                    }
                    continue;
                }
            };
            // Under the lock: a STOP processed meanwhile wins.
            let g = lock(&self.generation);
            if *g != self.mine {
                return;
            }
            let mm = self.ctx.session.clock.mm_time();
            let sent = match &payload {
                Payload::Pcm(s) => self.ctx.sender.send(&msg::data_pcm(mm, s)).is_ok(),
                Payload::Opus(packets) => packets
                    .iter()
                    .all(|p| self.ctx.sender.send(&msg::data(mm, p)).is_ok()),
            };
            drop(g);
            if !sent {
                return;
            }
        }
    }
}
