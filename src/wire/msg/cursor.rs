//! `cursor` channel messages (`CursorChannel` in `spice.proto`).
//!
//! All messages are server → client; the client never sends anything
//! cursor-specific. Shape decoding and the cursor cache live in
//! [`crate::cursor`].

use crate::Result;
use crate::wire::consts::{CursorFlags, CursorMsg, CursorType};
use crate::wire::reader::Reader;
use crate::wire::types::Point16;

/// `CursorHeader`: identity, format, size and hotspot of a cursor shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CursorHeader {
    /// Cache key ([`CursorFlags::CACHE_ME`] / [`CursorFlags::FROM_CACHE`]).
    pub unique: u64,
    /// Pixel format of the data.
    pub cursor_type: CursorType,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Hotspot X.
    pub hot_spot_x: u16,
    /// Hotspot Y.
    pub hot_spot_y: u16,
}

impl CursorHeader {
    /// Wire size in bytes.
    pub const SIZE: usize = 17;

    /// Parses a `CursorHeader`.
    pub fn parse(r: &mut Reader<'_>) -> Result<Self> {
        Ok(CursorHeader {
            unique: r.u64()?,
            cursor_type: CursorType(r.u8()?),
            width: r.u16()?,
            height: r.u16()?,
            hot_spot_x: r.u16()?,
            hot_spot_y: r.u16()?,
        })
    }
}

/// `Cursor`: flags, an optional header and the shape data.
///
/// Always the last field of its message: the data runs to the end of the
/// message body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor<'a> {
    /// Flags (`NONE`, `CACHE_ME`, `FROM_CACHE`).
    pub flags: CursorFlags,
    /// Header; `None` iff [`CursorFlags::NONE`] is set (no cursor shape).
    pub header: Option<CursorHeader>,
    /// Shape data, in the format given by the header (empty for
    /// `FROM_CACHE` and `NONE`). Decode with
    /// [`CursorShape::decode`](crate::cursor::CursorShape::decode) or
    /// [`CursorCache::resolve`](crate::cursor::CursorCache::resolve).
    pub data: &'a [u8],
}

impl<'a> Cursor<'a> {
    /// Parses a `Cursor`, consuming the rest of the reader.
    pub fn parse(r: &mut Reader<'a>) -> Result<Self> {
        let flags = CursorFlags(r.u16()?);
        let header = if flags.contains(CursorFlags::NONE) {
            None
        } else {
            Some(CursorHeader::parse(r)?)
        };
        Ok(Cursor {
            flags,
            header,
            data: r.rest(),
        })
    }
}

/// `SPICE_MSG_CURSOR_INIT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorInit<'a> {
    /// Cursor position.
    pub position: Point16,
    /// Trail length.
    pub trail_length: u16,
    /// Trail frequency.
    pub trail_frequency: u16,
    /// Whether the cursor is visible.
    pub visible: bool,
    /// Initial cursor shape.
    pub cursor: Cursor<'a>,
}

/// `SPICE_MSG_CURSOR_SET`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorSet<'a> {
    /// Cursor position.
    pub position: Point16,
    /// Whether the cursor is visible.
    pub visible: bool,
    /// New cursor shape.
    pub cursor: Cursor<'a>,
}

/// A parsed cursor-channel server → client message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CursorServerMsg<'a> {
    /// `INIT`.
    Init(CursorInit<'a>),
    /// `RESET`: forget the cursor and the whole cache.
    Reset,
    /// `SET`.
    Set(CursorSet<'a>),
    /// `MOVE`: new position (server mouse mode).
    Move(Point16),
    /// `HIDE`.
    Hide,
    /// `TRAIL`.
    Trail {
        /// Trail length.
        length: u16,
        /// Trail frequency.
        frequency: u16,
    },
    /// `INVAL_ONE`: drop one cache entry.
    InvalOne(u64),
    /// `INVAL_ALL`: drop the whole cache.
    InvalAll,
}

impl<'a> CursorServerMsg<'a> {
    /// Parses a cursor-channel message. Returns `Ok(None)` for ids that are
    /// not cursor-channel messages.
    pub fn parse(msg_type: u16, data: &'a [u8]) -> Result<Option<Self>> {
        let mut r = Reader::new(data);
        let m = match CursorMsg(msg_type) {
            CursorMsg::INIT => CursorServerMsg::Init(CursorInit {
                position: Point16::parse(&mut r)?,
                trail_length: r.u16()?,
                trail_frequency: r.u16()?,
                visible: r.u8()? != 0,
                cursor: Cursor::parse(&mut r)?,
            }),
            CursorMsg::RESET => CursorServerMsg::Reset,
            CursorMsg::SET => CursorServerMsg::Set(CursorSet {
                position: Point16::parse(&mut r)?,
                visible: r.u8()? != 0,
                cursor: Cursor::parse(&mut r)?,
            }),
            CursorMsg::MOVE => CursorServerMsg::Move(Point16::parse(&mut r)?),
            CursorMsg::HIDE => CursorServerMsg::Hide,
            CursorMsg::TRAIL => CursorServerMsg::Trail {
                length: r.u16()?,
                frequency: r.u16()?,
            },
            CursorMsg::INVAL_ONE => CursorServerMsg::InvalOne(r.u64()?),
            CursorMsg::INVAL_ALL => CursorServerMsg::InvalAll,
            _ => return Ok(None),
        };
        Ok(Some(m))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::writer::Writer;

    fn header_bytes(w: &mut Writer) {
        w.u64(0x1122_3344_5566_7788)
            .u8(1)
            .u16(8)
            .u16(2)
            .u16(3)
            .u16(1);
    }

    #[test]
    fn parse_set_with_shape() {
        let mut w = Writer::new();
        w.i16(-5).i16(7).u8(1).u16(CursorFlags::CACHE_ME.0);
        header_bytes(&mut w);
        w.bytes(&[0xaa, 0xbb, 0xcc, 0xdd]);
        let body = w.into_vec();
        let Some(CursorServerMsg::Set(s)) = CursorServerMsg::parse(103, &body).unwrap() else {
            panic!()
        };
        assert_eq!(s.position, Point16 { x: -5, y: 7 });
        assert!(s.visible);
        assert_eq!(s.cursor.flags, CursorFlags::CACHE_ME);
        assert_eq!(
            s.cursor.header,
            Some(CursorHeader {
                unique: 0x1122_3344_5566_7788,
                cursor_type: CursorType::MONO,
                width: 8,
                height: 2,
                hot_spot_x: 3,
                hot_spot_y: 1,
            })
        );
        assert_eq!(s.cursor.data, [0xaa, 0xbb, 0xcc, 0xdd]);
        // Truncated header.
        assert!(CursorServerMsg::parse(103, &body[..20]).is_err());
    }

    #[test]
    fn parse_init_without_cursor() {
        let body = [1, 0, 2, 0, 3, 0, 4, 0, 0, 1, 0];
        let Some(CursorServerMsg::Init(i)) = CursorServerMsg::parse(101, &body).unwrap() else {
            panic!()
        };
        assert_eq!(i.position, Point16 { x: 1, y: 2 });
        assert_eq!((i.trail_length, i.trail_frequency), (3, 4));
        assert!(!i.visible);
        assert_eq!(i.cursor.flags, CursorFlags::NONE);
        assert_eq!(i.cursor.header, None);
        assert!(i.cursor.data.is_empty());
        assert!(CursorServerMsg::parse(101, &body[..10]).is_err());
    }

    #[test]
    fn parse_simple_messages() {
        assert_eq!(
            CursorServerMsg::parse(102, &[]).unwrap(),
            Some(CursorServerMsg::Reset)
        );
        assert_eq!(
            CursorServerMsg::parse(104, &[0xff, 0xff, 9, 0]).unwrap(),
            Some(CursorServerMsg::Move(Point16 { x: -1, y: 9 }))
        );
        assert_eq!(
            CursorServerMsg::parse(105, &[]).unwrap(),
            Some(CursorServerMsg::Hide)
        );
        assert_eq!(
            CursorServerMsg::parse(106, &[4, 0, 10, 0]).unwrap(),
            Some(CursorServerMsg::Trail {
                length: 4,
                frequency: 10
            })
        );
        assert_eq!(
            CursorServerMsg::parse(107, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap(),
            Some(CursorServerMsg::InvalOne(0x0807_0605_0403_0201))
        );
        assert_eq!(
            CursorServerMsg::parse(108, &[]).unwrap(),
            Some(CursorServerMsg::InvalAll)
        );
        assert!(CursorServerMsg::parse(104, &[0; 3]).is_err());
        assert!(CursorServerMsg::parse(106, &[0; 3]).is_err());
        assert!(CursorServerMsg::parse(107, &[0; 7]).is_err());
        assert_eq!(CursorServerMsg::parse(109, &[]).unwrap(), None);
        assert_eq!(CursorServerMsg::parse(4, &[]).unwrap(), None);
    }
}
