//! SpiceVMC and port channel messages (`SpicevmcChannel` / `PortChannel` in
//! `spice.proto`).
//!
//! The usbredir, port and webdav channels all speak the SpiceVMC messages
//! (`DATA` = 101, `COMPRESSED_DATA` = 102); port channels (including webdav)
//! add `PORT_INIT` and `PORT_EVENT`. [`PortServerMsg::parse`] handles all
//! four; on a plain SpiceVMC channel (usbredir) the port variants simply
//! never occur.
//!
//! # Compressed data
//!
//! With [`SpicevmcCap::DATA_COMPRESS_LZ4`] negotiated, the server may send
//! `COMPRESSED_DATA` whose payload is a **raw LZ4 block** (no frame header)
//! of `uncompressed_size` bytes. [`CompressedData`] exposes the header and the
//! compressed bytes; [`CompressedData::decompress`] decodes them (via
//! [`codec::lz4::decompress_block`](crate::codec::lz4::decompress_block),
//! capped at [`MAX_BLOCK_SIZE`](crate::codec::lz4::MAX_BLOCK_SIZE)). A
//! client that does not want to deal with it simply does not advertise the
//! cap, and the server then only sends `DATA`.
//!
//! [`SpicevmcCap::DATA_COMPRESS_LZ4`]: crate::wire::consts::SpicevmcCap::DATA_COMPRESS_LZ4

use std::borrow::Cow;

use super::OutMessage;
use crate::codec::lz4;
use crate::wire::consts::{
    DataCompressionType, PortEvent, PortMsg, PortMsgc, SpicevmcMsg, SpicevmcMsgc,
};
use crate::wire::reader::Reader;
use crate::wire::writer::Writer;
use crate::{Error, Result};

/// `CompressedData` (`SPICE_MSG_SPICEVMC_COMPRESSED_DATA` body).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompressedData<'a> {
    /// Compression algorithm.
    pub compression: DataCompressionType,
    /// Size after decompression; `None` for [`DataCompressionType::NONE`]
    /// (the field is absent on the wire).
    pub uncompressed_size: Option<u32>,
    /// The (compressed) payload.
    pub data: &'a [u8],
}

impl<'a> CompressedData<'a> {
    /// Parses a `CompressedData` body.
    pub fn parse(r: &mut Reader<'a>) -> Result<Self> {
        let compression = DataCompressionType(r.u8()?);
        let uncompressed_size = if compression == DataCompressionType::NONE {
            None
        } else {
            Some(r.u32()?)
        };
        Ok(CompressedData {
            compression,
            uncompressed_size,
            data: r.rest(),
        })
    }

    /// The decompressed payload: borrowed as is for
    /// [`DataCompressionType::NONE`], decoded for
    /// [`DataCompressionType::LZ4`] (a single raw LZ4 block that must expand
    /// to exactly `uncompressed_size` bytes, at most
    /// [`lz4::MAX_BLOCK_SIZE`]). Other compression types are
    /// [`Error::Unsupported`].
    pub fn decompress(&self) -> Result<Cow<'a, [u8]>> {
        match self.compression {
            DataCompressionType::NONE => Ok(Cow::Borrowed(self.data)),
            DataCompressionType::LZ4 => {
                let size = self
                    .uncompressed_size
                    .ok_or_else(|| Error::protocol("LZ4 compressed data without a size"))?;
                let size = usize::try_from(size)
                    .map_err(|_| Error::codec("lz4: uncompressed size too large"))?;
                lz4::decompress_block(self.data, size).map(Cow::Owned)
            }
            t => Err(Error::unsupported(format!(
                "SpiceVMC compression type {}",
                t.0
            ))),
        }
    }
}

/// `SPICE_MSG_PORT_INIT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortInit<'a> {
    /// Port name (e.g. `org.spice-space.webdav.0`), without the NUL
    /// terminator.
    pub name: &'a [u8],
    /// Whether the guest side of the port is open.
    pub opened: bool,
}

impl PortInit<'_> {
    /// The name as text, with invalid UTF-8 replaced.
    pub fn name_lossy(&self) -> String {
        String::from_utf8_lossy(self.name).into_owned()
    }
}

/// A parsed SpiceVMC / port server → client message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PortServerMsg<'a> {
    /// `SPICEVMC_DATA`: raw payload bytes.
    Data(&'a [u8]),
    /// `SPICEVMC_COMPRESSED_DATA`.
    CompressedData(CompressedData<'a>),
    /// `PORT_INIT` (port/webdav channels only).
    Init(PortInit<'a>),
    /// `PORT_EVENT` (port/webdav channels only).
    Event(PortEvent),
}

impl<'a> PortServerMsg<'a> {
    /// Parses a SpiceVMC or port message. Returns `Ok(None)` for other ids.
    pub fn parse(msg_type: u16, data: &'a [u8]) -> Result<Option<Self>> {
        let mut r = Reader::new(data);
        let m = if msg_type == SpicevmcMsg::DATA.0 {
            PortServerMsg::Data(data)
        } else if msg_type == SpicevmcMsg::COMPRESSED_DATA.0 {
            PortServerMsg::CompressedData(CompressedData::parse(&mut r)?)
        } else if msg_type == PortMsg::INIT.0 {
            // name_size includes the NUL terminator; the name lives behind
            // a pointer (offset from the body start).
            let name_size = r.u32()?;
            let mut p = r.ptr_nonnull("PORT_INIT name")?;
            let opened = r.u8()? != 0;
            let n = p.check_count(u64::from(name_size), 1)?;
            let raw = p.bytes(n)?;
            let name = match raw.iter().position(|&b| b == 0) {
                Some(end) => &raw[..end],
                None => raw,
            };
            PortServerMsg::Init(PortInit { name, opened })
        } else if msg_type == PortMsg::EVENT.0 {
            PortServerMsg::Event(PortEvent(r.u8()?))
        } else {
            return Ok(None);
        };
        Ok(Some(m))
    }
}

/// Builds `SPICEVMC_DATA` (client → server payload bytes).
pub fn data(bytes: &[u8]) -> OutMessage {
    OutMessage::new(SpicevmcMsgc::DATA, bytes.to_vec())
}

/// Builds `SPICEVMC_COMPRESSED_DATA`. `uncompressed_size` is written only
/// when `compression` is not [`DataCompressionType::NONE`]. Only send this
/// if the server advertised the matching `SpicevmcCap`.
pub fn compressed_data(
    compression: DataCompressionType,
    uncompressed_size: u32,
    payload: &[u8],
) -> OutMessage {
    let mut w = Writer::with_capacity(5 + payload.len());
    w.u8(compression.0);
    if compression != DataCompressionType::NONE {
        w.u32(uncompressed_size);
    }
    w.bytes(payload);
    OutMessage::new(SpicevmcMsgc::COMPRESSED_DATA, w.into_vec())
}

/// Builds the client `PORT_EVENT` (e.g. [`PortEvent::OPENED`] when the
/// client side opens the port).
pub fn event(event: PortEvent) -> OutMessage {
    OutMessage::new(PortMsgc::EVENT, vec![event.0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_port_init() {
        // [name_size=5][ptr=9][opened=1]["abcd\0"]
        let mut w = Writer::new();
        w.u32(5).u32(9).u8(1).bytes(b"abcd\0");
        let body = w.into_vec();
        let Some(PortServerMsg::Init(i)) = PortServerMsg::parse(201, &body).unwrap() else {
            panic!()
        };
        assert_eq!(i.name, b"abcd");
        assert!(i.opened);
        assert_eq!(i.name_lossy(), "abcd");

        // Without terminator, embedded NUL, empty.
        let mut w = Writer::new();
        w.u32(3).u32(9).u8(0).bytes(b"xyz");
        let b = w.into_vec();
        let Some(PortServerMsg::Init(i)) = PortServerMsg::parse(201, &b).unwrap() else {
            panic!()
        };
        assert_eq!((i.name, i.opened), (&b"xyz"[..], false));
        let mut w = Writer::new();
        w.u32(0).u32(9).u8(0);
        let b = w.into_vec();
        let Some(PortServerMsg::Init(i)) = PortServerMsg::parse(201, &b).unwrap() else {
            panic!()
        };
        assert!(i.name.is_empty());

        // Hostile: NULL pointer, pointer past end, size past end, short.
        for (size, ptr) in [(1, 0), (1, 100), (u32::MAX, 9), (6, 9)] {
            let mut w = Writer::new();
            w.u32(size).u32(ptr).u8(0).bytes(b"abcd\0");
            assert!(
                PortServerMsg::parse(201, &w.into_vec()).is_err(),
                "{size} {ptr}"
            );
        }
        assert!(PortServerMsg::parse(201, &[0; 8]).is_err());
    }

    #[test]
    fn parse_vmc_and_event() {
        assert_eq!(
            PortServerMsg::parse(101, &[1, 2, 3]).unwrap(),
            Some(PortServerMsg::Data(&[1, 2, 3]))
        );
        assert_eq!(
            PortServerMsg::parse(102, &[0, 7, 7]).unwrap(),
            Some(PortServerMsg::CompressedData(CompressedData {
                compression: DataCompressionType::NONE,
                uncompressed_size: None,
                data: &[7, 7]
            }))
        );
        assert_eq!(
            PortServerMsg::parse(102, &[1, 0, 1, 0, 0, 0xf0]).unwrap(),
            Some(PortServerMsg::CompressedData(CompressedData {
                compression: DataCompressionType::LZ4,
                uncompressed_size: Some(256),
                data: &[0xf0]
            }))
        );
        assert!(PortServerMsg::parse(102, &[1, 0, 1]).is_err());
        assert!(PortServerMsg::parse(102, &[]).is_err());
        assert_eq!(
            PortServerMsg::parse(202, &[2]).unwrap(),
            Some(PortServerMsg::Event(PortEvent::BREAK))
        );
        assert!(PortServerMsg::parse(202, &[]).is_err());
        assert_eq!(PortServerMsg::parse(103, &[]).unwrap(), None);
        assert_eq!(PortServerMsg::parse(203, &[]).unwrap(), None);
    }

    #[test]
    fn compressed_data_decompress() {
        // NONE borrows.
        let none = CompressedData {
            compression: DataCompressionType::NONE,
            uncompressed_size: None,
            data: b"abc",
        };
        assert!(matches!(none.decompress().unwrap(), Cow::Borrowed(b"abc")));

        // LZ4: 3 literals, an offset-3 match of 15 + 4 + 1 = 20 bytes,
        // then the mandatory 5 trailing literals: 28 bytes.
        let blk = [0x3f, b'x', b'y', b'z', 3, 0, 1, 0x50, 1, 2, 3, 4, 5];
        let mut body = vec![1u8];
        body.extend_from_slice(&28u32.to_le_bytes());
        body.extend_from_slice(&blk);
        let Some(PortServerMsg::CompressedData(c)) = PortServerMsg::parse(102, &body).unwrap()
        else {
            panic!("not compressed data");
        };
        let out = c.decompress().unwrap();
        assert_eq!(out.len(), 28);
        assert_eq!(&out[..9], b"xyzxyzxyz");
        assert_eq!(&out[23..], &[1, 2, 3, 4, 5]);

        // Wrong declared size, hostile size, missing size, unknown type.
        let bad = |compression, uncompressed_size| CompressedData {
            compression,
            uncompressed_size,
            data: &blk,
        };
        assert!(
            bad(DataCompressionType::LZ4, Some(27))
                .decompress()
                .is_err()
        );
        assert!(
            bad(DataCompressionType::LZ4, Some(29))
                .decompress()
                .is_err()
        );
        assert!(
            bad(DataCompressionType::LZ4, Some(u32::MAX))
                .decompress()
                .is_err()
        );
        assert!(bad(DataCompressionType::LZ4, None).decompress().is_err());
        assert!(matches!(
            bad(DataCompressionType(9), Some(28)).decompress(),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn builders_golden() {
        assert_eq!(
            data(b"hi"),
            OutMessage {
                msg_type: 101,
                data: b"hi".to_vec()
            }
        );
        assert_eq!(
            compressed_data(DataCompressionType::LZ4, 0x100, &[0xaa]),
            OutMessage {
                msg_type: 102,
                data: vec![1, 0, 1, 0, 0, 0xaa]
            }
        );
        assert_eq!(
            compressed_data(DataCompressionType::NONE, 99, &[0xaa]).data,
            [0, 0xaa]
        );
        assert_eq!(
            event(PortEvent::OPENED),
            OutMessage {
                msg_type: 201,
                data: vec![0]
            }
        );
    }

    /// Deterministic mutation test over every parser owned by the inputs,
    /// cursor, playback, record and port modules: must never panic.
    #[test]
    fn randomized_mutation_all_parsers() {
        use crate::wire::msg::{
            cursor::CursorServerMsg, inputs::InputsServerMsg, playback::PlaybackServerMsg,
            record::RecordServerMsg,
        };
        let mut port_init = Writer::new();
        port_init.u32(5).u32(9).u8(1).bytes(b"abcd\0");
        let mut cursor_set = Writer::new();
        cursor_set.i16(1).i16(2).u8(1).u16(2);
        cursor_set
            .u64(7)
            .u8(1)
            .u16(8)
            .u16(2)
            .u16(0)
            .u16(0)
            .bytes(&[0; 4]);
        let seeds: Vec<(u16, Vec<u8>)> = vec![
            (201, port_init.into_vec()),
            (102, vec![1, 0, 1, 0, 0, 0xf0]),
            (202, vec![1]),
            (101, vec![1, 0, 0, 0, 0xaa]),
            (103, cursor_set.into_vec()),
            (105, vec![2, 0xff, 0xff, 0, 0x80]),
            (107, vec![1, 2, 3, 4, 5, 6, 7, 8]),
            (103, vec![2, 0, 0, 0, 1, 0, 0x80, 0xbb, 0, 0, 9, 0, 0, 0]),
        ];
        let mut st: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            st ^= st << 13;
            st ^= st >> 7;
            st ^= st << 17;
            st
        };
        for i in 0..20_000 {
            let (ty, seed) = &seeds[i % seeds.len()];
            let mut body = seed.clone();
            for _ in 0..(next() % 4) {
                match next() % 3 {
                    0 if !body.is_empty() => {
                        let at = (next() as usize) % body.len();
                        body[at] = next() as u8;
                    }
                    1 => body.truncate((next() as usize) % (body.len() + 1)),
                    _ => body.push(next() as u8),
                }
            }
            let ty = if next() % 8 == 0 {
                100 + (next() % 110) as u16
            } else {
                *ty
            };
            let _ = PortServerMsg::parse(ty, &body);
            let _ = InputsServerMsg::parse(ty, &body);
            let _ = PlaybackServerMsg::parse(ty, &body);
            let _ = RecordServerMsg::parse(ty, &body);
            if let Ok(Some(CursorServerMsg::Set(s))) = CursorServerMsg::parse(ty, &body) {
                let _ = crate::cursor::CursorCache::new().resolve(&s.cursor);
            }
        }
    }
}
