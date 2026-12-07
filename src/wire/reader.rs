//! Bounds-checked little-endian cursor over a received message.
//!
//! Every accessor returns [`Error::Protocol`] instead of panicking when the
//! input is too short. SPICE "pointer" fields (`Image *src_bitmap`, the
//! `ClipRects` behind a `Clip`, ...) are `u32` offsets from the **start of the
//! message body**; [`Reader::ptr`] and [`Reader::at`] resolve them against the
//! full message the reader was created from, with bounds checks.

use crate::{Error, Result};

/// A bounds-checked little-endian cursor over one message body.
///
/// The reader remembers the whole message (`msg`) so that pointer fields can
/// be resolved relative to its start, wherever the cursor currently is.
#[derive(Clone, Copy, Debug)]
pub struct Reader<'a> {
    msg: &'a [u8],
    pos: usize,
}

fn truncated(what: &'static str) -> Error {
    Error::protocol(format!("message truncated while reading {what}"))
}

impl<'a> Reader<'a> {
    /// Creates a reader positioned at the start of `msg`.
    pub fn new(msg: &'a [u8]) -> Self {
        Reader { msg, pos: 0 }
    }

    /// The whole message this reader was created over.
    pub fn message(&self) -> &'a [u8] {
        self.msg
    }

    /// Current offset from the start of the message.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Number of unread bytes.
    pub fn remaining(&self) -> usize {
        self.msg.len() - self.pos
    }

    /// `true` when every byte has been consumed.
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// Moves the cursor to absolute offset `pos` (from the message start).
    pub fn seek(&mut self, pos: usize) -> Result<()> {
        if pos > self.msg.len() {
            return Err(Error::protocol(format!(
                "offset {pos} beyond message end ({})",
                self.msg.len()
            )));
        }
        self.pos = pos;
        Ok(())
    }

    /// Consumes `n` bytes and returns them.
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.remaining() {
            return Err(truncated("byte string"));
        }
        let s = &self.msg[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    /// Consumes `n` bytes without returning them.
    pub fn skip(&mut self, n: usize) -> Result<()> {
        self.bytes(n).map(|_| ())
    }

    /// Consumes and returns everything left (possibly empty).
    pub fn rest(&mut self) -> &'a [u8] {
        let s = &self.msg[self.pos..];
        self.pos = self.msg.len();
        s
    }

    /// Consumes exactly `N` bytes into an array.
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        if N > self.remaining() {
            return Err(truncated("fixed-size field"));
        }
        let mut out = [0u8; N];
        out.copy_from_slice(&self.msg[self.pos..self.pos + N]);
        self.pos += N;
        Ok(out)
    }

    /// Reads a `u8`.
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    /// Reads an `i8`.
    pub fn i8(&mut self) -> Result<i8> {
        Ok(self.u8()? as i8)
    }
    /// Reads a little-endian `u16`.
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    /// Reads a little-endian `i16`.
    pub fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_le_bytes(self.array()?))
    }
    /// Reads a little-endian `u32`.
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    /// Reads a little-endian `i32`.
    pub fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }
    /// Reads a little-endian `u64`.
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    /// Reads a little-endian `i64`.
    pub fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    /// Checks that `count` elements of at least `elem_size` bytes each can
    /// still be read, and returns `count` as `usize`.
    ///
    /// Use this before `Vec::with_capacity(count)` so that a lying count
    /// field cannot trigger a huge allocation. An `elem_size` of 0 is
    /// treated as 1, so the count is always bounded by the message size.
    pub fn check_count(&self, count: u64, elem_size: usize) -> Result<usize> {
        let needed = count
            .checked_mul(elem_size.max(1) as u64)
            .ok_or_else(|| Error::protocol("element count overflows"))?;
        if needed > self.remaining() as u64 {
            return Err(Error::protocol(format!(
                "{count} elements of {elem_size} bytes exceed the {} bytes left",
                self.remaining()
            )));
        }
        usize::try_from(count).map_err(|_| Error::protocol("element count overflows"))
    }

    /// Returns a new reader over the same message, positioned at absolute
    /// offset `offset` (bounds-checked).
    pub fn at(&self, offset: u32) -> Result<Reader<'a>> {
        let mut r = Reader::new(self.msg);
        r.seek(offset as usize)?;
        Ok(r)
    }

    /// Reads a SPICE pointer field (a `u32` offset from the message start).
    ///
    /// Returns `None` for a NULL (zero) pointer, otherwise a reader
    /// positioned at the target. Offsets past the end are an error.
    pub fn ptr(&mut self) -> Result<Option<Reader<'a>>> {
        match self.u32()? {
            0 => Ok(None),
            off => self.at(off).map(Some),
        }
    }

    /// Like [`ptr`](Self::ptr) but a NULL pointer is a protocol error.
    pub fn ptr_nonnull(&mut self, what: &'static str) -> Result<Reader<'a>> {
        self.ptr()?
            .ok_or_else(|| Error::protocol(format!("NULL pointer for {what}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primitives_le() {
        let data = [
            1, 0x34, 0x12, 0x78, 0x56, 0x34, 0x12, 8, 7, 6, 5, 4, 3, 2, 1, 0xff, 0xff, 0xff, 0xff,
        ];
        let mut r = Reader::new(&data);
        assert_eq!(r.u8().unwrap(), 1);
        assert_eq!(r.u16().unwrap(), 0x1234);
        assert_eq!(r.u32().unwrap(), 0x1234_5678);
        assert_eq!(r.u64().unwrap(), 0x0102_0304_0506_0708);
        assert_eq!(r.position(), 15);
        assert_eq!(r.i32().unwrap(), -1);
        assert!(r.is_empty());
        assert!(r.u8().is_err());
    }

    #[test]
    fn truncation_errors_do_not_advance() {
        let data = [1, 2, 3];
        let mut r = Reader::new(&data);
        assert!(r.u32().is_err());
        assert_eq!(r.position(), 0);
        assert!(r.bytes(4).is_err());
        assert_eq!(r.bytes(3).unwrap(), &[1, 2, 3]);
        assert_eq!(r.rest(), &[] as &[u8]);
    }

    #[test]
    fn pointers() {
        // [ptr=8][ptr=0][ptr=100] then payload at 8.
        let mut data = vec![];
        data.extend_from_slice(&12u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&100u32.to_le_bytes());
        data.extend_from_slice(&0xdead_beefu32.to_le_bytes());
        let mut r = Reader::new(&data);
        let mut p = r.ptr().unwrap().unwrap();
        assert_eq!(p.u32().unwrap(), 0xdead_beef);
        assert!(r.ptr().unwrap().is_none());
        assert!(r.ptr().is_err());
        // Offset exactly at the end is a valid (empty) target.
        assert!(r.at(16).unwrap().is_empty());
        assert!(r.at(17).is_err());
        assert!(r.at(u32::MAX).is_err());
    }

    #[test]
    fn check_count_caps_allocations() {
        let data = [0u8; 16];
        let r = Reader::new(&data);
        assert_eq!(r.check_count(4, 4).unwrap(), 4);
        assert!(r.check_count(5, 4).is_err());
        assert!(r.check_count(u64::MAX, 2).is_err());
        assert!(r.check_count(1_000_000, 0).is_err());
        assert_eq!(r.check_count(16, 0).unwrap(), 16);
    }
}
