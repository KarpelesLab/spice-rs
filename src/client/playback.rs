//! Playback channel (Go `ch-playback.go`): audio from the guest, handed to
//! the [`AudioHandler`](crate::handler::AudioHandler).
//!
//! Nothing is played here. The handler gets interleaved `i16` PCM:
//!
//! - Raw PCM streams are converted from the wire bytes.
//! - Opus streams (with the `opus` cargo feature, on by default) are
//!   decoded here, in the channel's reader thread, at the stream's rate
//!   and channel count. A packet that fails to decode is replaced by
//!   concealment audio of the same length and reported as
//!   [`Event::MessageError`](crate::handler::Event::MessageError).
//! - If [`AudioHandler::opus_playback`](crate::handler::AudioHandler::opus_playback)
//!   returns `true`, Opus packets are passed through undecoded as
//!   [`AudioData::Opus`] instead.
//!
//! The Opus capability is offered if either applies; otherwise the server
//! sends raw PCM. Use [`JitterBuffer`](super::JitterBuffer) to schedule
//! fragments by multimedia time.

use std::sync::atomic::Ordering;

use super::conn::{ChannelCtx, ChannelHandler};
use super::session::Session;
use super::{ChannelSpec, Client, Created};
use crate::handler::{AudioData, AudioParams};
use crate::wire::consts::{AudioDataMode, AudioFmt, Caps, ChannelType, PlaybackCap};
use crate::wire::msg::playback::{PlaybackServerMsg, pcm_samples};
use crate::{Error, Result};

pub(crate) const SPEC: ChannelSpec = ChannelSpec {
    channel_type: ChannelType::PLAYBACK,
    caps,
    create,
};

#[cfg(feature = "opus")]
type Decoder = crate::codec::opus::OpusDecoder;
/// Stand-in so the channel state has the same shape without the feature.
#[cfg(not(feature = "opus"))]
type Decoder = ();

fn caps(session: &Session) -> Caps {
    let mut c = Caps::from_bits([PlaybackCap::VOLUME, PlaybackCap::LATENCY]);
    if cfg!(feature = "opus") || session.handlers.audio().opus_playback() {
        c.set(PlaybackCap::OPUS);
    }
    c
}

fn create(ctx: &ChannelCtx) -> Result<Created> {
    Ok(Created {
        handler: Box::new(Playback {
            opus: ctx.sender.has_cap(PlaybackCap::OPUS),
            passthrough: ctx.session.handlers.audio().opus_playback(),
            mode: AudioDataMode::RAW,
            started: None,
            decoder: None,
            pcm: Vec::new(),
        }),
        state: None,
    })
}

struct Playback {
    /// Opus was negotiated: either we decode it or the handler takes it.
    opus: bool,
    /// The handler takes Opus packets undecoded.
    passthrough: bool,
    /// Mode from the last `MODE` (RAW until told otherwise).
    mode: AudioDataMode,
    /// `(channels, frequency)` between a valid `START` and `STOP`.
    started: Option<(u32, u32)>,
    /// Opus decoder of the current stream, created on its first packet.
    decoder: Option<Decoder>,
    /// Reused PCM conversion buffer.
    pcm: Vec<i16>,
}

impl Playback {
    fn mode_supported(&self, mode: AudioDataMode) -> bool {
        mode == AudioDataMode::RAW || (mode == AudioDataMode::OPUS && self.opus)
    }

    /// Whether Opus packets are decoded here (rather than passed through).
    fn decodes(&self, mode: AudioDataMode) -> bool {
        mode == AudioDataMode::OPUS && !self.passthrough
    }

    /// Decodes one Opus packet into `self.pcm`. On a bad packet, `pcm`
    /// holds concealment audio and the error is returned as well.
    #[cfg(feature = "opus")]
    fn decode(&mut self, packet: &[u8]) -> Option<Error> {
        let decoder = match &mut self.decoder {
            Some(d) => d,
            None => {
                let (channels, frequency) = self.started?;
                match Decoder::new(frequency, channels) {
                    Ok(d) => self.decoder.insert(d),
                    Err(e) => return Some(e),
                }
            }
        };
        match decoder.decode(packet) {
            Ok(pcm) => {
                self.pcm = pcm;
                None
            }
            Err(e) => {
                self.pcm = decoder.conceal();
                Some(e)
            }
        }
    }

    #[cfg(not(feature = "opus"))]
    fn decode(&mut self, _packet: &[u8]) -> Option<Error> {
        // Unreachable: without the feature, OPUS is negotiated only for
        // a pass-through handler.
        self.pcm.clear();
        None
    }

    fn stop(&mut self, ctx: &ChannelCtx) {
        self.decoder = None;
        if self.started.take().is_some() {
            ctx.session.playback_active.store(false, Ordering::Relaxed);
            ctx.session.handlers.audio().playback_stop();
        }
    }
}

impl ChannelHandler for Playback {
    fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()> {
        let Some(msg) = PlaybackServerMsg::parse(msg_type, data)? else {
            ctx.unknown_message(msg_type, data);
            return Ok(());
        };
        let audio = ctx.session.handlers.audio();
        match msg {
            PlaybackServerMsg::Data { time, data } => {
                // Dropped: not started, or a mode we cannot deliver
                // (already reported when MODE/START came in).
                if self.started.is_none() || !self.mode_supported(self.mode) {
                    return Ok(());
                }
                let muted = ctx.session.playback_mute.load(Ordering::Relaxed);
                if self.decodes(self.mode) {
                    // Decoded even while muted, so the decoder state stays
                    // in step with the stream.
                    let err = self.decode(data);
                    if !muted && !self.pcm.is_empty() {
                        audio.playback_data(AudioData::Pcm(&self.pcm), time);
                    }
                    if let Some(e) = err {
                        return Err(e);
                    }
                } else if !muted {
                    if self.mode == AudioDataMode::OPUS {
                        audio.playback_data(AudioData::Opus(data), time);
                    } else {
                        self.pcm.clear();
                        self.pcm.extend(pcm_samples(data));
                        audio.playback_data(AudioData::Pcm(&self.pcm), time);
                    }
                }
            }
            PlaybackServerMsg::Mode { mode, .. } => {
                if mode != self.mode {
                    self.decoder = None;
                }
                self.mode = mode;
                if !self.mode_supported(mode) {
                    return Err(Error::unsupported(format!(
                        "playback mode {mode:?} not negotiated; audio data dropped"
                    )));
                }
            }
            PlaybackServerMsg::Start(s) => {
                // A new START without STOP restarts the stream.
                self.stop(ctx);
                if s.format != AudioFmt::S16 || s.channels == 0 || s.frequency == 0 {
                    return Err(Error::unsupported(format!(
                        "playback format {:?}, {} channels, {} Hz",
                        s.format, s.channels, s.frequency
                    )));
                }
                if !self.mode_supported(self.mode) {
                    return Err(Error::unsupported(format!(
                        "playback mode {:?} not negotiated",
                        self.mode
                    )));
                }
                #[cfg(feature = "opus")]
                if self.decodes(self.mode) {
                    // Checked now so an undecodable stream is not started.
                    self.decoder = Some(Decoder::new(s.frequency, s.channels)?);
                }
                let params = AudioParams {
                    channels: s.channels,
                    format: s.format,
                    frequency: s.frequency,
                    // What the handler receives.
                    mode: if self.decodes(self.mode) {
                        AudioDataMode::RAW
                    } else {
                        self.mode
                    },
                };
                self.started = Some((s.channels, s.frequency));
                ctx.session.playback_active.store(true, Ordering::Relaxed);
                audio.playback_start(&params, s.time);
            }
            PlaybackServerMsg::Stop => self.stop(ctx),
            PlaybackServerMsg::Volume(v) => audio.playback_volume(&v.volume),
            PlaybackServerMsg::Mute(m) => audio.playback_mute(m),
            PlaybackServerMsg::Latency(ms) => {
                ctx.session.playback_latency.store(ms, Ordering::Relaxed);
                audio.playback_latency(ms);
            }
        }
        Ok(())
    }

    fn closed(&mut self, ctx: &ChannelCtx) {
        self.stop(ctx);
    }
}

impl Client {
    /// Client-side playback mute (Go `SetMute`): while muted, playback
    /// `DATA` is dropped before reaching
    /// [`AudioHandler::playback_data`](crate::handler::AudioHandler::playback_data).
    /// Start/stop, volume and the server's own mute are still delivered.
    ///
    /// The setting is session-wide: it also applies to playback channels
    /// connected (or reconnected) later. Returns whether a playback channel
    /// is connected now.
    pub fn set_playback_mute(&self, mute: bool) -> bool {
        self.session().playback_mute.store(mute, Ordering::Relaxed);
        self.channels()
            .iter()
            .any(|&(t, _)| t == ChannelType::PLAYBACK)
    }

    /// Whether playback is muted client-side (Go `GetMute`).
    pub fn playback_muted(&self) -> bool {
        self.session().playback_mute.load(Ordering::Relaxed)
    }

    /// Toggles the client-side playback mute (Go `ToggleMute`); returns
    /// the new state.
    pub fn toggle_playback_mute(&self) -> bool {
        !self
            .session()
            .playback_mute
            .fetch_xor(true, Ordering::Relaxed)
    }
}
