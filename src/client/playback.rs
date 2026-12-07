//! Playback channel (Go `ch-playback.go`): audio from the guest, handed to
//! the [`AudioHandler`](crate::handler::AudioHandler).
//!
//! Nothing is played here. Raw PCM is given as interleaved `i16`; Opus
//! packets are passed through undecoded, and only if the embedder opted in
//! with [`AudioHandler::opus_playback`](crate::handler::AudioHandler::opus_playback)
//! (otherwise the Opus capability is not offered and the server sends PCM).
//! Use [`JitterBuffer`](super::JitterBuffer) to schedule fragments by
//! multimedia time.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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

fn caps(session: &Session) -> Caps {
    let mut c = Caps::from_bits([PlaybackCap::VOLUME, PlaybackCap::LATENCY]);
    if session.handlers.audio().opus_playback() {
        c.set(PlaybackCap::OPUS);
    }
    c
}

/// State shared with [`Client`] accessors.
#[derive(Debug, Default)]
pub(crate) struct PlaybackShared {
    /// Client-side mute: `DATA` is dropped before the handler.
    muted: AtomicBool,
}

fn create(ctx: &ChannelCtx) -> Result<Created> {
    let shared = Arc::new(PlaybackShared::default());
    Ok(Created {
        handler: Box::new(Playback {
            shared: shared.clone(),
            opus: ctx.sender.has_cap(PlaybackCap::OPUS),
            mode: AudioDataMode::RAW,
            started: false,
            pcm: Vec::new(),
        }),
        state: Some(shared),
    })
}

struct Playback {
    shared: Arc<PlaybackShared>,
    /// Opus was negotiated (so the handler can take Opus packets).
    opus: bool,
    /// Mode from the last `MODE` (RAW until told otherwise).
    mode: AudioDataMode,
    /// Between a valid `START` and `STOP`.
    started: bool,
    /// Reused PCM conversion buffer.
    pcm: Vec<i16>,
}

impl Playback {
    fn mode_supported(&self, mode: AudioDataMode) -> bool {
        mode == AudioDataMode::RAW || (mode == AudioDataMode::OPUS && self.opus)
    }

    fn stop(&mut self, ctx: &ChannelCtx) {
        if std::mem::take(&mut self.started) {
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
                // Dropped: muted locally, not started, or a mode we cannot
                // deliver (already reported when MODE/START came in).
                if !self.started
                    || self.shared.muted.load(Ordering::Relaxed)
                    || !self.mode_supported(self.mode)
                {
                    return Ok(());
                }
                if self.mode == AudioDataMode::OPUS {
                    audio.playback_data(AudioData::Opus(data), time);
                } else {
                    self.pcm.clear();
                    self.pcm.extend(pcm_samples(data));
                    audio.playback_data(AudioData::Pcm(&self.pcm), time);
                }
            }
            PlaybackServerMsg::Mode { mode, .. } => {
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
                let params = AudioParams {
                    channels: s.channels,
                    format: s.format,
                    frequency: s.frequency,
                    mode: self.mode,
                };
                self.started = true;
                audio.playback_start(&params, s.time);
            }
            PlaybackServerMsg::Stop => self.stop(ctx),
            PlaybackServerMsg::Volume(v) => audio.playback_volume(&v.volume),
            PlaybackServerMsg::Mute(m) => audio.playback_mute(m),
            PlaybackServerMsg::Latency(ms) => audio.playback_latency(ms),
        }
        Ok(())
    }

    fn closed(&mut self, ctx: &ChannelCtx) {
        self.stop(ctx);
    }
}

impl Client {
    fn playback_channels(&self) -> Vec<Arc<PlaybackShared>> {
        self.channels()
            .into_iter()
            .filter(|&(t, _)| t == ChannelType::PLAYBACK)
            .filter_map(|(t, id)| self.channel_state::<PlaybackShared>(t, id))
            .collect()
    }

    /// Client-side playback mute (Go `SetMute`): while muted, playback
    /// `DATA` is dropped before reaching
    /// [`AudioHandler::playback_data`](crate::handler::AudioHandler::playback_data).
    /// Start/stop, volume and the server's own mute are still delivered.
    ///
    /// Applies to the playback channels connected now; returns `false` if
    /// there is none.
    pub fn set_playback_mute(&self, mute: bool) -> bool {
        let chans = self.playback_channels();
        for c in &chans {
            c.muted.store(mute, Ordering::Relaxed);
        }
        !chans.is_empty()
    }

    /// Whether playback is muted client-side (Go `GetMute`). `false` if no
    /// playback channel is connected.
    pub fn playback_muted(&self) -> bool {
        self.playback_channels()
            .first()
            .is_some_and(|c| c.muted.load(Ordering::Relaxed))
    }

    /// Toggles the client-side playback mute (Go `ToggleMute`); returns
    /// the new state.
    pub fn toggle_playback_mute(&self) -> bool {
        let mute = !self.playback_muted();
        self.set_playback_mute(mute) && mute
    }
}
