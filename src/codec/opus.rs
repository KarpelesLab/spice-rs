//! Opus audio for the playback (decode) and record (encode) channels.
//!
//! A thin adapter over the pure-Rust [`oxideav_opus`] codec, shaped after
//! spice-server's use of libopus (`snd_codec.c`): interleaved S16 PCM, one
//! or two channels, and on the encode side 48 kHz input cut into 10 ms
//! frames (`SND_CODEC_OPUS_FRAME_SIZE`, 480 samples per channel), which is
//! also the most the server's record decoder accepts per packet.
//!
//! The decoder matches libopus' floating-point decode to within one LSB.
//! The one difference is on clipping: libopus' 16-bit API soft-clips
//! overshoots, this decoder saturates them.

use oxideav_opus::{Application, DecodedAudio, OpusEncoder as Encoder};

use crate::{Error, Result};

/// Samples per channel in one encoded frame: 10 ms at 48 kHz.
pub const FRAME_SAMPLES: usize = 480;

/// Sample rate of the encoder input.
pub const ENCODE_RATE: u32 = 48_000;

/// RFC 6716 §3.2.5 (R5): a packet holds at most 120 ms of audio.
const MAX_PACKET_TENTHS_MS: u32 = 1200;

/// Duration of `packet` in tenths of a millisecond, from its TOC byte and
/// frame count (RFC 6716 §3.1, §3.2), or `None` if it is too short to say.
fn packet_tenths_ms(packet: &[u8]) -> Option<u32> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    let frame = match config {
        0..=11 => [100, 200, 400, 600][usize::from(config & 3)],
        12..=15 => [100, 200][usize::from(config & 1)],
        _ => [25, 50, 100, 200][usize::from(config & 3)],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(*packet.get(1)? & 0x3f),
    };
    Some(frame * frames)
}

/// Opus decoder for one playback stream.
#[derive(Debug)]
pub struct OpusDecoder {
    inner: oxideav_opus::OpusDecoder,
    channels: u8,
}

impl OpusDecoder {
    /// A decoder producing interleaved PCM at `frequency` Hz (8, 12, 16,
    /// 24 or 48 kHz) with `channels` channels (1 or 2), whatever the
    /// packets themselves carry.
    pub fn new(frequency: u32, channels: u32) -> Result<Self> {
        let channels = match channels {
            1 => 1,
            2 => 2,
            n => return Err(Error::unsupported(format!("opus: {n} channels"))),
        };
        let inner = oxideav_opus::OpusDecoder::with_output_rate(frequency)
            .ok_or_else(|| Error::unsupported(format!("opus: {frequency} Hz output")))?;
        Ok(Self { inner, channels })
    }

    /// Decodes one packet into interleaved PCM.
    ///
    /// Packets longer than the 120 ms Opus allows are refused before
    /// decoding: they would otherwise expand a few bytes into seconds of
    /// audio.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>> {
        match packet_tenths_ms(packet) {
            Some(t) if t > MAX_PACKET_TENTHS_MS => {
                return Err(Error::codec(format!(
                    "opus: packet of {} ms exceeds 120 ms",
                    t / 10
                )));
            }
            _ => {}
        }
        let audio = self
            .inner
            .decode_packet(packet)
            .map_err(|e| Error::codec(e.to_string()))?;
        Ok(self.layout(audio))
    }

    /// Audio standing in for one lost packet (packet-loss concealment):
    /// an extrapolation of the previous output, as long as the last
    /// decoded packet.
    pub fn conceal(&mut self) -> Vec<i16> {
        let audio = self.inner.conceal_loss();
        self.layout(audio)
    }

    fn layout(&self, audio: DecodedAudio) -> Vec<i16> {
        audio.into_channels(self.channels).pcm
    }
}

/// Opus encoder for one record stream: 48 kHz interleaved PCM in, one
/// packet per 10 ms out.
#[derive(Debug)]
pub struct OpusEncoder {
    inner: Encoder,
    /// Samples (interleaved) of the next, incomplete frame.
    pending: Vec<i16>,
}

impl OpusEncoder {
    /// An encoder for `channels` channels (1 or 2) of 48 kHz PCM, at the
    /// bitrate libopus picks by default for 10 ms frames
    /// (`60 * 48000 / 480 + 48000 * channels` bit/s).
    pub fn new(channels: u32) -> Result<Self> {
        let channels = match channels {
            1 => 1,
            2 => 2,
            n => return Err(Error::unsupported(format!("opus: {n} channels"))),
        };
        let bitrate = 6_000 + ENCODE_RATE * channels as u32;
        let mut inner = Encoder::new(channels, Application::Audio, bitrate)
            .map_err(|e| Error::codec(e.to_string()))?;
        inner
            .set_frame_tenths_ms(100)
            .map_err(|e| Error::codec(e.to_string()))?;
        Ok(Self {
            inner,
            pending: Vec::with_capacity(FRAME_SAMPLES * channels),
        })
    }

    /// Number of interleaved channels.
    pub fn channels(&self) -> usize {
        self.inner.channels()
    }

    /// Adds interleaved PCM and returns the packets of every frame it
    /// completes (none if less than 10 ms is buffered). The remainder is
    /// kept for the next call.
    pub fn push(&mut self, mut pcm: &[i16]) -> Result<Vec<Vec<u8>>> {
        let frame = FRAME_SAMPLES * self.channels();
        let mut out = Vec::new();
        while !pcm.is_empty() {
            let take = (frame - self.pending.len()).min(pcm.len());
            let (now, rest) = pcm.split_at(take);
            pcm = rest;
            let packet = if self.pending.is_empty() && take == frame {
                self.inner.encode_frame(now)
            } else {
                self.pending.extend_from_slice(now);
                if self.pending.len() < frame {
                    break;
                }
                let r = self.inner.encode_frame(&self.pending);
                self.pending.clear();
                r
            };
            out.push(packet.map_err(|e| Error::codec(e.to_string()))?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_duration() {
        assert_eq!(packet_tenths_ms(&[]), None);
        // CELT FB 10 ms, one frame.
        assert_eq!(packet_tenths_ms(&[26 << 3]), Some(100));
        // SILK 60 ms, code 1 (two frames).
        assert_eq!(packet_tenths_ms(&[(3 << 3) | 1]), Some(1200));
        // Code 3 needs the frame count byte.
        assert_eq!(packet_tenths_ms(&[(3 << 3) | 3]), None);
        assert_eq!(packet_tenths_ms(&[(3 << 3) | 3, 48]), Some(28_800));
        // Hybrid 20 ms, CELT 2.5 ms.
        assert_eq!(packet_tenths_ms(&[13 << 3]), Some(200));
        assert_eq!(packet_tenths_ms(&[(16 << 3) | 3, 0x80 | 48]), Some(1200));
    }

    #[test]
    fn rejects_overlong_packets() {
        // 48 zero-length frames of 60 ms: 2.88 s from two bytes.
        let mut d = OpusDecoder::new(48_000, 2).unwrap();
        assert!(matches!(d.decode(&[0x1b, 0x30]), Err(Error::Codec(_))));
        assert!(d.decode(&[]).is_err());
        // 120 ms is fine (two zero-length 60 ms frames).
        assert_eq!(d.decode(&[0x1b, 0x02]).unwrap().len(), 5760 * 2);
    }

    #[test]
    fn bad_parameters() {
        assert!(OpusDecoder::new(44_100, 2).is_err());
        assert!(OpusDecoder::new(48_000, 3).is_err());
        assert!(OpusDecoder::new(16_000, 1).is_ok());
        assert!(OpusEncoder::new(0).is_err());
    }

    #[test]
    fn encoder_buffers_partial_frames() {
        let mut e = OpusEncoder::new(2).unwrap();
        assert!(e.push(&[0; 100]).unwrap().is_empty());
        assert_eq!(e.push(&[0; 860]).unwrap().len(), 1);
        assert_eq!(e.push(&[0; 960 * 3 + 10]).unwrap().len(), 3);
        assert_eq!(e.pending.len(), 10);
    }

    /// Packets from `testdata/opus/NAME.pkts` (see `gen.py` there).
    fn packets(name: &str) -> Vec<Vec<u8>> {
        let path = format!("{}/testdata/opus/{name}.pkts", env!("CARGO_MANIFEST_DIR"));
        let data = std::fs::read(path).unwrap();
        let mut rest = &data[..];
        let mut out = Vec::new();
        while let [a, b, tail @ ..] = rest {
            let (p, tail) = tail.split_at(usize::from(u16::from_le_bytes([*a, *b])));
            out.push(p.to_vec());
            rest = tail;
        }
        out
    }

    /// Decodes a libopus-encoded vector and compares it with libopus'
    /// own decode: the two agree to within a couple of LSBs.
    fn check_vector(name: &str, configs: std::ops::RangeInclusive<u8>) {
        let path = format!("{}/testdata/opus/{name}.pcm", env!("CARGO_MANIFEST_DIR"));
        let want: Vec<i16> = std::fs::read(path)
            .unwrap()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        let mut d = OpusDecoder::new(48_000, 2).unwrap();
        let mut got = Vec::new();
        let packets = packets(name);
        // Mostly in the expected mode (the encoder may switch at the end).
        let in_mode = packets.iter().filter(|p| configs.contains(&(p[0] >> 3)));
        assert!(in_mode.count() >= packets.len() - 1, "{name}");
        for p in &packets {
            got.extend(d.decode(p).unwrap());
        }
        assert_eq!(got.len(), want.len(), "{name}");
        let max = got
            .iter()
            .zip(&want)
            .map(|(&a, &b)| (i32::from(a) - i32::from(b)).abs())
            .max()
            .unwrap();
        assert!(max <= 2, "{name}: max error {max}");
        assert!(
            want.iter().any(|&s| s.abs() > 1000),
            "{name}: silent reference"
        );
    }

    #[test]
    fn matches_libopus_celt() {
        check_vector("music_celt", 16..=31);
    }

    #[test]
    fn matches_libopus_hybrid() {
        check_vector("speech_hybrid", 12..=15);
    }

    #[test]
    fn matches_libopus_silk() {
        check_vector("speech_silk", 0..=11);
    }

    #[test]
    fn silence_and_concealment() {
        let mut d = OpusDecoder::new(48_000, 2).unwrap();
        // Concealment before any packet: silence.
        assert!(d.conceal().iter().all(|&s| s == 0));
        let p = packets("music_celt");
        let a = d.decode(&p[0]).unwrap();
        assert_eq!(a.len(), FRAME_SAMPLES * 2);
        // A lost 10 ms packet is concealed by 10 ms of audio.
        assert_eq!(d.conceal().len(), FRAME_SAMPLES * 2);
        assert_eq!(d.decode(&p[1]).unwrap().len(), FRAME_SAMPLES * 2);
        // Mono output from a stereo stream, and a reduced rate.
        let mut d = OpusDecoder::new(16_000, 1).unwrap();
        assert_eq!(d.decode(&p[0]).unwrap().len(), 160);
    }

    #[test]
    fn round_trip() {
        // A 1 kHz tone through encoder and decoder keeps most of its energy.
        let pcm: Vec<i16> = (0..48_000)
            .flat_map(|i| {
                let s = (f64::from(i) * 2.0 * std::f64::consts::PI * 1000.0 / 48_000.0).sin();
                let s = (s * 8000.0) as i16;
                [s, s]
            })
            .collect();
        let mut e = OpusEncoder::new(2).unwrap();
        let mut d = OpusDecoder::new(48_000, 2).unwrap();
        let mut out = Vec::new();
        for p in e.push(&pcm).unwrap() {
            assert!(p.len() <= 480);
            out.extend(d.decode(&p).unwrap());
        }
        assert_eq!(out.len(), pcm.len());
        let energy = |s: &[i16]| s.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
        let ratio = energy(&out[9600..]) / energy(&pcm[9600..]);
        assert!((0.8..1.2).contains(&ratio), "{ratio}");
    }
}
