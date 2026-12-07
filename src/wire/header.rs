//! Data framing after the link: full (`SpiceDataHeader`) and mini
//! (`SpiceMiniDataHeader`) headers, sub-message lists and size limits.
//!
//! Full header (18 bytes): `serial u64, type u16, size u32, sub_list u32`.
//! Mini header (6 bytes): `type u16, size u32`. Which one is used is decided
//! by the link (both sides advertising `SPICE_COMMON_CAP_MINI_HEADER`).
//!
//! A frame may carry sub-messages, either through a non-zero `sub_list`
//! offset (full header) or as a `SPICE_MSG_LIST` message (mini header, list
//! at offset 0). Sub-messages are delivered **before** the main message;
//! a `SPICE_MSG_LIST` frame has no main message of its own.

use std::io::{Read, Write};

use super::consts::BaseMsg;
use super::reader::Reader;
use super::writer::Writer;
use crate::{Error, Result};

/// Default cap on a single message body: 10 MiB, as in the Go client.
pub const DEFAULT_MAX_MESSAGE_SIZE: u32 = 10 * 1024 * 1024;

/// Size of the full `SpiceDataHeader`.
pub const FULL_HEADER_LEN: usize = 18;
/// Size of `SpiceMiniDataHeader`.
pub const MINI_HEADER_LEN: usize = 6;
/// Size of a `SpiceSubMessage` header (`type u16, size u32`).
pub const SUB_MESSAGE_HEADER_LEN: usize = 6;

/// A decoded data header (either form).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataHeader {
    /// Message serial (always 0 with the mini header).
    pub serial: u64,
    /// Message type id (channel-specific; see [`consts`](super::consts)).
    pub msg_type: u16,
    /// Body size in bytes.
    pub size: u32,
    /// Offset of the `SpiceSubMessageList` in the body, or 0 (always 0 with
    /// the mini header).
    pub sub_list: u32,
}

/// Header and size-limit configuration for one channel connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Framing {
    /// Use the 6-byte mini header instead of the 18-byte full header.
    pub mini_header: bool,
    /// Largest accepted body size; larger frames are a protocol error
    /// (checked before allocating).
    pub max_message_size: u32,
}

impl Default for Framing {
    fn default() -> Self {
        Framing::new(false)
    }
}

impl Framing {
    /// Framing with the default size limit.
    pub fn new(mini_header: bool) -> Self {
        Framing {
            mini_header,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        }
    }

    /// Returns a copy with a different size limit.
    pub fn with_max_message_size(mut self, max: u32) -> Self {
        self.max_message_size = max;
        self
    }

    /// Length of the header in this framing.
    pub fn header_len(&self) -> usize {
        if self.mini_header {
            MINI_HEADER_LEN
        } else {
            FULL_HEADER_LEN
        }
    }

    /// Parses a header from the first [`header_len`](Self::header_len)
    /// bytes of `buf` and checks the size limit.
    pub fn parse_header(&self, buf: &[u8]) -> Result<DataHeader> {
        let mut r = Reader::new(buf);
        let h = if self.mini_header {
            DataHeader {
                serial: 0,
                msg_type: r.u16()?,
                size: r.u32()?,
                sub_list: 0,
            }
        } else {
            DataHeader {
                serial: r.u64()?,
                msg_type: r.u16()?,
                size: r.u32()?,
                sub_list: r.u32()?,
            }
        };
        if h.size > self.max_message_size {
            return Err(Error::protocol(format!(
                "message of {} bytes exceeds the {} byte limit",
                h.size, self.max_message_size
            )));
        }
        if h.sub_list != 0 && h.sub_list >= h.size {
            return Err(Error::protocol(format!(
                "sub-message list offset {} outside {} byte message",
                h.sub_list, h.size
            )));
        }
        Ok(h)
    }

    /// Reads one complete frame (header and body) from `r`.
    pub fn read_frame<R: Read + ?Sized>(&self, r: &mut R) -> Result<Frame> {
        let mut hdr = [0u8; FULL_HEADER_LEN];
        let hdr = &mut hdr[..self.header_len()];
        r.read_exact(hdr)?;
        let header = self.parse_header(hdr)?;
        let mut data = vec![0u8; header.size as usize];
        r.read_exact(&mut data)?;
        Ok(Frame { header, data })
    }

    /// Serializes one outgoing message (header + body). `serial` is ignored
    /// with the mini header. Outgoing messages never carry a sub-list.
    pub fn encode(&self, serial: u64, msg_type: u16, body: &[u8]) -> Result<Vec<u8>> {
        let size = u32::try_from(body.len())
            .map_err(|_| Error::protocol("outgoing message larger than 4 GiB"))?;
        let mut w = Writer::with_capacity(self.header_len() + body.len());
        if !self.mini_header {
            w.u64(serial);
        }
        w.u16(msg_type).u32(size);
        if !self.mini_header {
            w.u32(0);
        }
        w.bytes(body);
        Ok(w.into_vec())
    }

    /// Writes one outgoing message with a single `write_all`.
    pub fn write_message<W: Write + ?Sized>(
        &self,
        w: &mut W,
        serial: u64,
        msg_type: u16,
        body: &[u8],
    ) -> Result<()> {
        w.write_all(&self.encode(serial, msg_type, body)?)?;
        Ok(())
    }
}

/// One received frame: a header and its body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// The header.
    pub header: DataHeader,
    /// The body (`header.size` bytes).
    pub data: Vec<u8>,
}

/// One logical message extracted from a [`Frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message<'a> {
    /// Message type id.
    pub msg_type: u16,
    /// Message body. Pointer fields inside it are relative to its start.
    pub data: &'a [u8],
}

impl Frame {
    /// Splits the frame into logical messages in delivery order:
    /// sub-messages first, then the main message (omitted for
    /// `SPICE_MSG_LIST`).
    ///
    /// Every offset and size is bounds-checked against the body; any
    /// inconsistency is a protocol error.
    pub fn messages(&self) -> Result<Vec<Message<'_>>> {
        split_messages(self.header.msg_type, self.header.sub_list, &self.data)
    }
}

/// See [`Frame::messages`]. `sub_list` is the header's sub-list offset (0
/// for none / mini header).
pub fn split_messages(msg_type: u16, sub_list: u32, data: &[u8]) -> Result<Vec<Message<'_>>> {
    let is_list = msg_type == BaseMsg::LIST.0;
    if sub_list == 0 && !is_list {
        return Ok(vec![Message { msg_type, data }]);
    }
    let list_off = sub_list as usize;
    let mut r = Reader::new(data);
    r.seek(list_off)?;
    let count = r.u16()?;
    let count = r.check_count(u64::from(count), 4)?;
    let mut out = Vec::with_capacity(count + 1);
    for _ in 0..count {
        let off = r.u32()? as usize;
        let mut s = Reader::new(data);
        s.seek(off)?;
        let sub_type = s.u16()?;
        let size = s.u32()? as usize;
        let body = s.bytes(size)?;
        out.push(Message {
            msg_type: sub_type,
            data: body,
        });
    }
    if !is_list {
        out.push(Message {
            msg_type,
            data: &data[..list_off],
        });
    }
    Ok(out)
}

/// Outgoing message serial counter (full header only). The first serial
/// handed out is 1.
#[derive(Debug, Default)]
pub struct SerialCounter(std::sync::atomic::AtomicU64);

impl SerialCounter {
    /// A counter whose first [`next`](Self::next) returns 1.
    pub fn new() -> Self {
        SerialCounter(std::sync::atomic::AtomicU64::new(0))
    }

    /// Returns the next serial.
    pub fn next(&self) -> u64 {
        self.0
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1)
    }

    /// The last serial handed out (0 if none).
    pub fn last(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_header_golden() {
        let f = Framing::new(false);
        let out = f.encode(0x0102_0304_0506_0708, 3, &[0xaa, 0xbb]).unwrap();
        assert_eq!(
            out,
            [
                0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // serial
                0x03, 0x00, // type
                0x02, 0x00, 0x00, 0x00, // size
                0x00, 0x00, 0x00, 0x00, // sub_list
                0xaa, 0xbb,
            ]
        );
        let frame = f.read_frame(&mut &out[..]).unwrap();
        assert_eq!(frame.header.serial, 0x0102_0304_0506_0708);
        assert_eq!(frame.header.msg_type, 3);
        assert_eq!(frame.data, [0xaa, 0xbb]);
        assert_eq!(
            frame.messages().unwrap(),
            vec![Message {
                msg_type: 3,
                data: &[0xaa, 0xbb]
            }]
        );
    }

    #[test]
    fn mini_header_golden() {
        let f = Framing::new(true);
        let out = f.encode(99, 0x0165, &[1, 2, 3]).unwrap();
        assert_eq!(out, [0x65, 0x01, 0x03, 0x00, 0x00, 0x00, 1, 2, 3]);
        let frame = f.read_frame(&mut &out[..]).unwrap();
        assert_eq!(frame.header.serial, 0);
        assert_eq!(frame.header.msg_type, 0x165);
        assert_eq!(frame.data, [1, 2, 3]);
    }

    #[test]
    fn size_limit_checked_before_alloc() {
        let f = Framing::new(true).with_max_message_size(4);
        let hdr = [1, 0, 5, 0, 0, 0];
        assert!(matches!(f.parse_header(&hdr), Err(Error::Protocol(_))));
        let hdr = [1, 0, 0xff, 0xff, 0xff, 0xff];
        assert!(Framing::new(true).parse_header(&hdr).is_err());
        // Truncated body is an I/O error, not a panic.
        let short = [1, 0, 4, 0, 0, 0, 9];
        assert!(matches!(f.read_frame(&mut &short[..]), Err(Error::Io(_))));
    }

    /// Builds a full-header body: main message, two sub-messages, list.
    fn body_with_sublist() -> (Vec<u8>, u32) {
        let mut w = Writer::new();
        w.bytes(&[1, 2, 3, 4]); // main message (4 bytes)
        let sub1 = w.len() as u32;
        w.u16(7).u32(2).bytes(&[0x11, 0x22]);
        let sub2 = w.len() as u32;
        w.u16(5).u32(0);
        let list = w.len() as u32;
        w.u16(2).u32(sub1).u32(sub2);
        (w.into_vec(), list)
    }

    #[test]
    fn sub_list_order() {
        let (body, list) = body_with_sublist();
        let msgs = split_messages(304, list, &body).unwrap();
        assert_eq!(
            msgs,
            vec![
                Message {
                    msg_type: 7,
                    data: &[0x11, 0x22]
                },
                Message {
                    msg_type: 5,
                    data: &[]
                },
                Message {
                    msg_type: 304,
                    data: &body[..list as usize]
                },
            ]
        );
    }

    #[test]
    fn msg_list_has_no_main_message() {
        // SPICE_MSG_LIST: list at offset 0, sub-messages after it.
        let mut w = Writer::new();
        w.u16(1).u32(6);
        w.u16(3).u32(8).u32(1).u32(10);
        let body = w.into_vec();
        let msgs = split_messages(BaseMsg::LIST.0, 0, &body).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].msg_type, 3);
        assert_eq!(msgs[0].data, &body[12..20]);
    }

    #[test]
    fn sub_list_out_of_bounds() {
        let (body, list) = body_with_sublist();
        // List offset past the end.
        assert!(split_messages(1, body.len() as u32, &body).is_err());
        assert!(split_messages(1, u32::MAX, &body).is_err());
        // Count larger than the offset table.
        let mut b = body.clone();
        b[list as usize] = 50;
        assert!(split_messages(1, list, &b).is_err());
        // Sub-message offset past the end.
        let mut b = body.clone();
        let p = list as usize + 2;
        b[p..p + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(split_messages(1, list, &b).is_err());
        // Sub-message header straddling the end.
        let mut b = body.clone();
        b[p..p + 4].copy_from_slice(&((body.len() - 3) as u32).to_le_bytes());
        assert!(split_messages(1, list, &b).is_err());
        // Sub-message size past the end.
        let mut b = body.clone();
        b[6..10].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(split_messages(1, list, &b).is_err());
        // Empty MSG_LIST body.
        assert!(split_messages(BaseMsg::LIST.0, 0, &[]).is_err());
        // Header-level check: sub_list must be inside the body.
        let f = Framing::new(false);
        let mut hdr = f.encode(1, 1, &[0; 4]).unwrap();
        hdr[14..18].copy_from_slice(&4u32.to_le_bytes());
        assert!(f.parse_header(&hdr).is_err());
    }

    #[test]
    fn serials() {
        let s = SerialCounter::new();
        assert_eq!(s.last(), 0);
        assert_eq!(s.next(), 1);
        assert_eq!(s.next(), 2);
        assert_eq!(s.last(), 2);
    }
}
