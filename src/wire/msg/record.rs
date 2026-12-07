//! `record` channel messages (`RecordChannel` in `spice.proto`).
//!
//! Server → client: [`RecordServerMsg`]. Client → server: [`data`],
//! [`mode`], [`start_mark`]. After `START`, a client sends `MODE` (raw PCM
//! unless Opus was negotiated), then `START_MARK`, then a stream of `DATA`,
//! all stamped with the current multimedia time.

use super::OutMessage;
use super::playback::AudioVolume;
use crate::Result;
use crate::wire::consts::{AudioDataMode, AudioFmt, RecordMsg, RecordMsgc};
use crate::wire::reader::Reader;
use crate::wire::writer::Writer;

/// `SPICE_MSG_RECORD_START`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordStart {
    /// Number of interleaved channels wanted.
    pub channels: u32,
    /// Sample format (always [`AudioFmt::S16`] in practice).
    pub format: AudioFmt,
    /// Sample rate in Hz.
    pub frequency: u32,
}

/// A parsed record-channel server → client message.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordServerMsg {
    /// `START`: begin capturing.
    Start(RecordStart),
    /// `STOP`: stop capturing.
    Stop,
    /// `VOLUME` (with `RecordCap::VOLUME`).
    Volume(AudioVolume),
    /// `MUTE` (with `RecordCap::VOLUME`).
    Mute(bool),
}

impl RecordServerMsg {
    /// Parses a record-channel message. Returns `Ok(None)` for ids that are
    /// not record-channel messages.
    pub fn parse(msg_type: u16, data: &[u8]) -> Result<Option<Self>> {
        let mut r = Reader::new(data);
        let m = match RecordMsg(msg_type) {
            RecordMsg::START => RecordServerMsg::Start(RecordStart {
                channels: r.u32()?,
                format: AudioFmt(r.u16()?),
                frequency: r.u32()?,
            }),
            RecordMsg::STOP => RecordServerMsg::Stop,
            RecordMsg::VOLUME => RecordServerMsg::Volume(AudioVolume::parse(&mut r)?),
            RecordMsg::MUTE => RecordServerMsg::Mute(r.u8()? != 0),
            _ => return Ok(None),
        };
        Ok(Some(m))
    }
}

/// Builds `DATA`: one audio packet (raw S16LE interleaved PCM, or an
/// encoded packet in the negotiated mode) stamped with multimedia `time`.
pub fn data(time: u32, data: &[u8]) -> OutMessage {
    let mut w = Writer::with_capacity(4 + data.len());
    w.u32(time).bytes(data);
    OutMessage::new(RecordMsgc::DATA, w.into_vec())
}

/// Builds `DATA` from interleaved `i16` samples (serialized little-endian).
pub fn data_pcm(time: u32, samples: &[i16]) -> OutMessage {
    let mut w = Writer::with_capacity(4 + samples.len() * 2);
    w.u32(time);
    for &s in samples {
        w.i16(s);
    }
    OutMessage::new(RecordMsgc::DATA, w.into_vec())
}

/// Builds `MODE`: data mode for the following `DATA` (mode-specific `data`
/// is normally empty).
pub fn mode(time: u32, mode: AudioDataMode, data: &[u8]) -> OutMessage {
    let mut w = Writer::with_capacity(6 + data.len());
    w.u32(time).u16(mode.0).bytes(data);
    OutMessage::new(RecordMsgc::MODE, w.into_vec())
}

/// Builds `START_MARK`.
pub fn start_mark(time: u32) -> OutMessage {
    OutMessage::new(RecordMsgc::START_MARK, time.to_le_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_all() {
        assert_eq!(
            RecordServerMsg::parse(101, &[1, 0, 0, 0, 1, 0, 0x44, 0xac, 0, 0]).unwrap(),
            Some(RecordServerMsg::Start(RecordStart {
                channels: 1,
                format: AudioFmt::S16,
                frequency: 44100
            }))
        );
        assert_eq!(
            RecordServerMsg::parse(102, &[]).unwrap(),
            Some(RecordServerMsg::Stop)
        );
        assert_eq!(
            RecordServerMsg::parse(103, &[1, 0x34, 0x12]).unwrap(),
            Some(RecordServerMsg::Volume(AudioVolume {
                volume: vec![0x1234]
            }))
        );
        assert_eq!(
            RecordServerMsg::parse(104, &[0]).unwrap(),
            Some(RecordServerMsg::Mute(false))
        );
        assert_eq!(RecordServerMsg::parse(105, &[]).unwrap(), None);
        assert!(RecordServerMsg::parse(101, &[0; 9]).is_err());
        assert!(RecordServerMsg::parse(103, &[2, 0, 0]).is_err());
        assert!(RecordServerMsg::parse(104, &[]).is_err());
    }

    #[test]
    fn builders_golden() {
        assert_eq!(
            data(0x0102_0304, &[9, 8]),
            OutMessage {
                msg_type: 101,
                data: vec![4, 3, 2, 1, 9, 8]
            }
        );
        assert_eq!(data_pcm(1, &[-2, 0x0102]), data(1, &[0xfe, 0xff, 2, 1]));
        assert_eq!(
            mode(5, AudioDataMode::RAW, &[]),
            OutMessage {
                msg_type: 102,
                data: vec![5, 0, 0, 0, 1, 0]
            }
        );
        assert_eq!(
            start_mark(7),
            OutMessage {
                msg_type: 103,
                data: vec![7, 0, 0, 0]
            }
        );
    }
}
