//! `playback` channel messages (`PlaybackChannel` in `spice.proto`), plus
//! the `AudioVolume` / `AudioMute` payloads shared with the record channel.
//!
//! All playback messages are server → client. Audio is signed 16-bit
//! little-endian interleaved PCM in [`AudioDataMode::RAW`]; in
//! [`AudioDataMode::OPUS`] each `DATA` is one Opus packet. Only advertise
//! [`PlaybackCap::OPUS`](crate::wire::consts::PlaybackCap::OPUS) if the
//! embedder can decode it.

use crate::Result;
use crate::wire::consts::{AudioDataMode, AudioFmt, PlaybackMsg};
use crate::wire::reader::Reader;

/// `AudioVolume`: one volume per channel (`0..=0xffff`).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct AudioVolume {
    /// Per-channel volume, `volume.len()` is the wire `nchannels`.
    pub volume: Vec<u16>,
}

impl AudioVolume {
    /// Parses an `AudioVolume` body.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        let n = r.u8()?;
        let n = r.check_count(u64::from(n), 2)?;
        let mut volume = Vec::with_capacity(n);
        for _ in 0..n {
            volume.push(r.u16()?);
        }
        Ok(AudioVolume { volume })
    }
}

/// `SPICE_MSG_PLAYBACK_START`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackStart {
    /// Number of interleaved channels.
    pub channels: u32,
    /// Sample format (always [`AudioFmt::S16`] in practice).
    pub format: AudioFmt,
    /// Sample rate in Hz.
    pub frequency: u32,
    /// Multimedia time (ms) of the stream start.
    pub time: u32,
}

/// A parsed playback-channel server → client message.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaybackServerMsg<'a> {
    /// `DATA`: one audio packet in the current mode.
    Data {
        /// Multimedia time (ms) at which the packet should play.
        time: u32,
        /// Audio payload (PCM bytes or an encoded packet).
        data: &'a [u8],
    },
    /// `MODE`: data mode for the following `DATA`.
    Mode {
        /// Multimedia time (ms).
        time: u32,
        /// Data mode.
        mode: AudioDataMode,
        /// Mode-specific data (normally empty).
        data: &'a [u8],
    },
    /// `START`.
    Start(PlaybackStart),
    /// `STOP`.
    Stop,
    /// `VOLUME` (with `PlaybackCap::VOLUME`).
    Volume(AudioVolume),
    /// `MUTE` (with `PlaybackCap::VOLUME`).
    Mute(bool),
    /// `LATENCY` in ms (with `PlaybackCap::LATENCY`).
    Latency(u32),
}

impl<'a> PlaybackServerMsg<'a> {
    /// Parses a playback-channel message. Returns `Ok(None)` for ids that
    /// are not playback-channel messages.
    pub fn parse(msg_type: u16, data: &'a [u8]) -> Result<Option<Self>> {
        let mut r = Reader::new(data);
        let m = match PlaybackMsg(msg_type) {
            PlaybackMsg::DATA => PlaybackServerMsg::Data {
                time: r.u32()?,
                data: r.rest(),
            },
            PlaybackMsg::MODE => PlaybackServerMsg::Mode {
                time: r.u32()?,
                mode: AudioDataMode(r.u16()?),
                data: r.rest(),
            },
            PlaybackMsg::START => PlaybackServerMsg::Start(PlaybackStart {
                channels: r.u32()?,
                format: AudioFmt(r.u16()?),
                frequency: r.u32()?,
                time: r.u32()?,
            }),
            PlaybackMsg::STOP => PlaybackServerMsg::Stop,
            PlaybackMsg::VOLUME => PlaybackServerMsg::Volume(AudioVolume::parse(&mut r)?),
            PlaybackMsg::MUTE => PlaybackServerMsg::Mute(r.u8()? != 0),
            PlaybackMsg::LATENCY => PlaybackServerMsg::Latency(r.u32()?),
            _ => return Ok(None),
        };
        Ok(Some(m))
    }
}

/// Iterates over RAW-mode audio bytes as interleaved `i16` LE samples. A
/// trailing odd byte is ignored.
pub fn pcm_samples(data: &[u8]) -> impl ExactSizeIterator<Item = i16> + '_ {
    data.as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
}

/// Copies RAW-mode audio bytes into interleaved `i16` samples (see
/// [`pcm_samples`]).
pub fn pcm_to_i16(data: &[u8]) -> Vec<i16> {
    pcm_samples(data).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_all() {
        assert_eq!(
            PlaybackServerMsg::parse(101, &[1, 0, 0, 0, 0xaa, 0xbb]).unwrap(),
            Some(PlaybackServerMsg::Data {
                time: 1,
                data: &[0xaa, 0xbb]
            })
        );
        assert_eq!(
            PlaybackServerMsg::parse(102, &[2, 0, 0, 0, 3, 0]).unwrap(),
            Some(PlaybackServerMsg::Mode {
                time: 2,
                mode: AudioDataMode::OPUS,
                data: &[]
            })
        );
        assert_eq!(
            PlaybackServerMsg::parse(103, &[2, 0, 0, 0, 1, 0, 0x80, 0xbb, 0, 0, 9, 0, 0, 0])
                .unwrap(),
            Some(PlaybackServerMsg::Start(PlaybackStart {
                channels: 2,
                format: AudioFmt::S16,
                frequency: 48000,
                time: 9
            }))
        );
        assert_eq!(
            PlaybackServerMsg::parse(104, &[]).unwrap(),
            Some(PlaybackServerMsg::Stop)
        );
        assert_eq!(
            PlaybackServerMsg::parse(105, &[2, 0xff, 0xff, 0x00, 0x80]).unwrap(),
            Some(PlaybackServerMsg::Volume(AudioVolume {
                volume: vec![0xffff, 0x8000]
            }))
        );
        assert_eq!(
            PlaybackServerMsg::parse(106, &[1]).unwrap(),
            Some(PlaybackServerMsg::Mute(true))
        );
        assert_eq!(
            PlaybackServerMsg::parse(107, &[100, 0, 0, 0]).unwrap(),
            Some(PlaybackServerMsg::Latency(100))
        );
        assert_eq!(PlaybackServerMsg::parse(108, &[]).unwrap(), None);
    }

    #[test]
    fn hostile() {
        assert!(PlaybackServerMsg::parse(101, &[0; 3]).is_err());
        assert!(PlaybackServerMsg::parse(102, &[0; 5]).is_err());
        assert!(PlaybackServerMsg::parse(103, &[0; 13]).is_err());
        assert!(PlaybackServerMsg::parse(105, &[3, 0, 0, 0, 0]).is_err());
        assert!(PlaybackServerMsg::parse(105, &[255]).is_err());
        assert!(PlaybackServerMsg::parse(105, &[]).is_err());
        assert!(PlaybackServerMsg::parse(106, &[]).is_err());
        assert!(PlaybackServerMsg::parse(107, &[0; 3]).is_err());
    }

    #[test]
    fn pcm() {
        assert_eq!(
            pcm_to_i16(&[0x01, 0x00, 0xff, 0xff, 0x00, 0x80, 0x7f]),
            [1, -1, i16::MIN]
        );
        assert_eq!(pcm_samples(&[1, 2, 3]).len(), 1);
    }
}
