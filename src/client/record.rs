//! Record channel (Go `ch-record.go`): captured audio from the embedder's
//! [`AudioSource`] sent to the guest.
//!
//! On `START` the format is checked first, then
//! [`AudioHandler::record_start`](crate::handler::AudioHandler::record_start)
//! is asked for a source. Only if it returns one does the client send
//! `MODE` (raw PCM, or Opus when negotiated: the Opus capability is offered
//! only if [`AudioHandler::opus_record`](crate::handler::AudioHandler::opus_record)
//! says the source produces it) and `START_MARK`, then a pump thread pulls
//! fragments with [`AudioSource::next`] and sends each as `DATA` stamped
//! with the current multimedia time, until `STOP`, a new `START`, the end
//! of the source, or the channel closing.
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
use crate::wire::msg::OutMessage;
use crate::wire::msg::record::{self as msg, RecordServerMsg};
use crate::{Error, Result};

pub(crate) const SPEC: ChannelSpec = ChannelSpec {
    channel_type: ChannelType::RECORD,
    caps,
    create,
};

fn caps(session: &Session) -> Caps {
    let mut c = Caps::from_bits([RecordCap::VOLUME]);
    if session.handlers.audio().opus_record() {
        c.set(RecordCap::OPUS);
    }
    c
}

fn create(ctx: &ChannelCtx) -> Result<Created> {
    let mode = if ctx.sender.has_cap(RecordCap::OPUS) {
        AudioDataMode::OPUS
    } else {
        AudioDataMode::RAW
    };
    Ok(Created {
        handler: Box::new(Record {
            mode,
            generation: Arc::new(Mutex::new(0)),
            running: false,
        }),
        state: None,
    })
}

struct Record {
    /// Mode sent in `MODE` and expected from the source.
    mode: AudioDataMode,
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
        let params = AudioParams {
            channels: start.channels,
            format: start.format,
            frequency: start.frequency,
            mode: self.mode,
        };
        let Some(source) = ctx.session.handlers.audio().record_start(&params) else {
            return Ok(());
        };
        self.running = true;
        // `stop` above bumped the generation: older pumps can no longer
        // send, so MODE and START_MARK come first.
        let generation = *lock(&self.generation);
        let mm = ctx.session.clock.mm_time();
        ctx.sender.send(&msg::mode(mm, self.mode, &[]))?;
        ctx.sender.send(&msg::start_mark(mm))?;
        let pump = Pump {
            ctx: ctx.clone(),
            generation: self.generation.clone(),
            mine: generation,
            mode: self.mode,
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
    mode: AudioDataMode,
    source: Box<dyn AudioSource>,
}

impl Pump {
    fn live(&self) -> bool {
        !self.ctx.sender.is_closed()
            && !self.ctx.session.is_closed()
            && *lock(&self.generation) == self.mine
    }

    /// The bytes to send for `frag`, or `Err(empty)` if it cannot be sent
    /// in this mode.
    fn encode(&self, mm: u32, frag: &RecordData) -> std::result::Result<OutMessage, bool> {
        match (frag, self.mode) {
            (RecordData::Pcm(s), AudioDataMode::RAW) if !s.is_empty() => Ok(msg::data_pcm(mm, s)),
            (RecordData::Opus(p), AudioDataMode::OPUS) if !p.is_empty() => Ok(msg::data(mm, p)),
            (RecordData::Pcm(s), _) => Err(s.is_empty()),
            (RecordData::Opus(p), _) => Err(p.is_empty()),
        }
    }

    fn run(mut self) {
        let mut reported = false;
        while self.live() {
            let Some(frag) = self.source.next() else {
                return;
            };
            // Under the lock: a STOP processed meanwhile wins.
            let g = lock(&self.generation);
            if *g != self.mine {
                return;
            }
            match self.encode(self.ctx.session.clock.mm_time(), &frag) {
                Ok(out) => {
                    if self.ctx.sender.send(&out).is_err() {
                        return;
                    }
                }
                Err(empty) => {
                    drop(g);
                    if !empty && !std::mem::replace(&mut reported, true) {
                        self.ctx.event(Event::MessageError {
                            channel: self.ctx.channel_type(),
                            id: self.ctx.id(),
                            msg_type: RecordMsgc::DATA.0,
                            error: format!(
                                "audio source data does not match record mode {:?}; dropped",
                                self.mode
                            ),
                        });
                    }
                }
            }
        }
    }
}
