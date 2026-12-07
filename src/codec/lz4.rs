//! LZ4: the `SPICE_IMAGE_TYPE_LZ4` image decoder ([`decode`]) and the
//! single-block decoder for SpiceVMC `COMPRESSED_DATA` ([`decompress_block`]).
//!
//! # Images
//!
//! Payload layout (server `lz4-encoder.c`, client `canvas_get_lz4` in
//! spice-common `canvas_base.c`):
//!
//! ```text
//! u8  top_down        // non-zero: first row is the top row
//! u8  format          // SpiceBitmapFmt: 16BIT, 24BIT, 32BIT or RGBA
//! { u32_be enc_size; u8 block[enc_size]; }+
//! ```
//!
//! Each block is a raw LZ4 block produced by `LZ4_compress_fast_continue`
//! over a group of rows, so matches may reach back into the output of
//! earlier blocks (the LZ4 streaming "prefix dictionary", up to 64 KiB). The
//! concatenated output is the bitmap's rows, `width * bytes_per_pixel` each
//! (the server only picks LZ4 for bitmaps without stride padding).
//!
//! The LZ4 block decoding itself is done by [`compcol`]. compcol 0.8 does not
//! publicly expose a "decode with prefix dictionary" entry point (its
//! `decode_block_append` is crate-private), so `decode_linked_block` feeds
//! the history to [`compcol::lz4::block::decode_block`] by splicing it into
//! the block's first literal run; see there.

use crate::codec::bitmap::rgb555_bgra;
use crate::wire::consts::BitmapFmt;
use crate::{Error, Pixmap, Result};
use compcol::lz4::block;

/// Upper bound on the output of [`decompress_block`] (16 MiB).
///
/// The server compresses SpiceVMC chunks of at most `BUF_SIZE` (64 KiB +
/// 32) bytes (`spicevmc.cpp`), so anything near this is already hostile.
pub const MAX_BLOCK_SIZE: usize = 16 << 20;

/// Decompresses one independent raw LZ4 block (no frame header, no
/// dictionary) that must expand to exactly `uncompressed_size` bytes.
///
/// This is the SpiceVMC `COMPRESSED_DATA` payload with
/// `SPICE_DATA_COMPRESSION_TYPE_LZ4`: the server produces it with
/// `LZ4_compress_default` and the receiver uses `LZ4_decompress_safe`,
/// rejecting any size mismatch (`spicevmc.cpp`).
///
/// `uncompressed_size` above [`MAX_BLOCK_SIZE`] is rejected before any
/// work, and decoding stops as soon as the output would exceed
/// `uncompressed_size`, so a hostile block cannot cause a large allocation.
pub fn decompress_block(data: &[u8], uncompressed_size: usize) -> Result<Vec<u8>> {
    if uncompressed_size > MAX_BLOCK_SIZE {
        return Err(Error::codec(format!(
            "lz4: uncompressed size {uncompressed_size} exceeds {MAX_BLOCK_SIZE}"
        )));
    }
    if data.is_empty() && uncompressed_size != 0 {
        return Err(Error::codec("lz4: empty block"));
    }
    let mut out = Vec::new();
    block::decode_block(data, &mut out, uncompressed_size)
        .map_err(|e| Error::codec(format!("lz4: {e}")))?;
    if out.len() != uncompressed_size {
        return Err(Error::codec(format!(
            "lz4: decoded {} bytes, expected {uncompressed_size}",
            out.len()
        )));
    }
    Ok(out)
}

/// Largest back-reference distance an LZ4 block can express.
const LZ4_MAX_DISTANCE: usize = 65_535;

/// Decodes an LZ4 image payload (the `data` of `SpiceLZ4Data`) of the given
/// descriptor dimensions into a top-down BGRA [`Pixmap`].
///
/// The decompressed size is capped at exactly `height` rows of
/// `width * bytes_per_pixel`; anything that decodes to more or less is an
/// error.
pub fn decode(data: &[u8], width: u32, height: u32) -> Result<Pixmap> {
    let Some(([top_down, format], mut rest)) = data.split_first_chunk::<2>() else {
        return Err(Error::codec("lz4: missing header"));
    };
    let format = BitmapFmt(*format);
    let bpp: usize = match format {
        BitmapFmt::BIT16 => 2,
        BitmapFmt::BIT24 => 3,
        BitmapFmt::BIT32 | BitmapFmt::RGBA => 4,
        f => return Err(Error::unsupported(format!("lz4: bitmap format {}", f.0))),
    };
    let mut pix = Pixmap::new(width, height).ok_or_else(|| Error::codec("lz4: image too large"))?;
    let row_bytes = (width as usize)
        .checked_mul(bpp)
        .ok_or_else(|| Error::codec("lz4: image too large"))?;
    // Pixmap::new bounded width * height, so this cannot overflow.
    let total = row_bytes * height as usize;

    let mut raw: Vec<u8> = Vec::with_capacity(total);
    let mut scratch: Vec<u8> = Vec::new();
    loop {
        let Some((size, tail)) = rest.split_first_chunk::<4>() else {
            return Err(Error::codec("lz4: truncated block header"));
        };
        let size = u32::from_be_bytes(*size) as usize;
        if size > tail.len() {
            return Err(Error::codec("lz4: truncated block"));
        }
        let (blk, tail) = tail.split_at(size);
        let cap = total - raw.len();
        decode_linked_block(blk, &mut raw, cap, &mut scratch)?;
        rest = tail;
        if rest.is_empty() {
            break;
        }
    }
    if raw.len() != total {
        return Err(Error::codec(format!(
            "lz4: decoded {} bytes, expected {total}",
            raw.len()
        )));
    }

    if row_bytes == 0 {
        return Ok(pix);
    }
    for (i, src) in raw.chunks_exact(row_bytes).enumerate() {
        let y = if *top_down != 0 {
            i as u32
        } else {
            height - 1 - i as u32
        };
        let dst = pix.row_mut(y);
        let dst = dst.as_chunks_mut::<4>().0;
        match format {
            BitmapFmt::BIT16 => {
                for (d, s) in dst.iter_mut().zip(src.as_chunks::<2>().0) {
                    let v = u16::from_le_bytes(*s);
                    *d = rgb555_bgra(v);
                }
            }
            BitmapFmt::BIT24 => {
                for (d, s) in dst.iter_mut().zip(src.as_chunks::<3>().0) {
                    *d = [s[0], s[1], s[2], 0xff];
                }
            }
            BitmapFmt::BIT32 => {
                for (d, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    *d = [s[0], s[1], s[2], 0xff];
                }
            }
            _ => {
                for (d, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                    *d = *s;
                }
            }
        }
    }
    Ok(pix)
}

/// Decodes one LZ4 block whose matches may reach back into `out` (the
/// output of the previous blocks), appending at most `cap` bytes to `out`.
///
/// Equivalent to `LZ4_decompress_safe_continue`. As with the reference, a
/// block that is empty or decodes to nothing is an error.
///
/// Workaround for compcol 0.8 lacking a public prefix-dictionary decode:
/// the last (up to 64 KiB) bytes of `out` are prepended to the block as
/// extra literals of its first sequence (rewriting that sequence's literal
/// length), the result is decoded as an independent block with the public
/// [`block::decode_block`], and the history prefix is dropped again. The
/// first sequence's offset is relative to the end of its literals, so it and
/// every later offset still land on the same bytes.
fn decode_linked_block(
    blk: &[u8],
    out: &mut Vec<u8>,
    cap: usize,
    scratch: &mut Vec<u8>,
) -> Result<()> {
    let err = |e: compcol::Error| Error::codec(format!("lz4: {e}"));
    let Some((&token, body)) = blk.split_first() else {
        return Err(Error::codec("lz4: empty block"));
    };
    let hist = &out[out.len().saturating_sub(LZ4_MAX_DISTANCE)..];
    let decoded = if hist.is_empty() {
        block::decode_block(blk, scratch, cap).map_err(err)?;
        &scratch[..]
    } else {
        // Parse the first sequence's literal length.
        let mut lit = usize::from(token >> 4);
        let mut p = 0;
        if lit == 15 {
            loop {
                let Some(&b) = body.get(p) else {
                    return Err(Error::codec("lz4: truncated literal length"));
                };
                p += 1;
                lit += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        let new_lit = lit + hist.len();
        let mut spliced = Vec::with_capacity(blk.len() + hist.len() + new_lit / 255 + 2);
        spliced.push(((new_lit.min(15) as u8) << 4) | (token & 0x0f));
        if new_lit >= 15 {
            let mut r = new_lit - 15;
            while r >= 255 {
                spliced.push(255);
                r -= 255;
            }
            spliced.push(r as u8);
        }
        spliced.extend_from_slice(hist);
        spliced.extend_from_slice(&body[p..]);
        block::decode_block(&spliced, scratch, cap + hist.len()).map_err(err)?;
        // The spliced literals always decode first; a block that ends before
        // them cannot have decoded at all.
        scratch
            .get(hist.len()..)
            .ok_or_else(|| Error::codec("lz4: corrupt block"))?
    };
    if decoded.is_empty() {
        return Err(Error::codec("lz4: block decoded to nothing"));
    }
    if decoded.len() > cap {
        return Err(Error::codec("lz4: block overflows image"));
    }
    out.extend_from_slice(decoded);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encodes `raw` the way the server does: rows grouped into blocks of
    /// `rows_per_block`, each block compressed with the previous output as a
    /// prefix dictionary.
    fn encode(
        raw: &[u8],
        row_bytes: usize,
        rows_per_block: usize,
        top_down: bool,
        fmt: u8,
    ) -> Vec<u8> {
        let mut out = vec![u8::from(top_down), fmt];
        let step = (row_bytes * rows_per_block).max(1);
        let mut pos = 0;
        while pos < raw.len() {
            let end = (pos + step).min(raw.len());
            let dict = &raw[pos.saturating_sub(LZ4_MAX_DISTANCE)..pos];
            let mut blk = Vec::new();
            block::encode_block_level_dict(dict, &raw[pos..end], &mut blk, 9);
            out.extend_from_slice(&(blk.len() as u32).to_be_bytes());
            out.extend_from_slice(&blk);
            pos = end;
        }
        out
    }

    #[test]
    fn decompress_block_round_trip() {
        let raw = pattern(70_000, 9);
        let mut blk = Vec::new();
        block::encode_block_level_dict(&[], &raw, &mut blk, 9);
        assert!(blk.len() < raw.len());
        assert_eq!(decompress_block(&blk, raw.len()).unwrap(), raw);
        // Size mismatch either way is an error.
        assert!(decompress_block(&blk, raw.len() - 1).is_err());
        assert!(decompress_block(&blk, raw.len() + 1).is_err());
        // Truncated block.
        assert!(decompress_block(&blk[..blk.len() / 2], raw.len()).is_err());
        // Empty.
        assert_eq!(decompress_block(&[], 0).unwrap(), Vec::<u8>::new());
        assert!(decompress_block(&[], 10).is_err());
    }

    #[test]
    fn decompress_block_hostile_sizes() {
        // Declared size over the cap: rejected up front.
        assert!(decompress_block(&[0x10, 0], MAX_BLOCK_SIZE + 1).is_err());
        assert!(decompress_block(&[0x10, 0], usize::MAX).is_err());
        // A tiny "bomb": one literal then a 1-byte-offset match repeated as
        // long as the length bytes allow (~255 bytes out per input byte).
        let mut bomb = vec![0x1f, 0xaa, 0x01, 0x00];
        bomb.extend(std::iter::repeat_n(255u8, 4000));
        bomb.push(0);
        bomb.extend_from_slice(&[0x50, 1, 2, 3, 4, 5]);
        // Its real size is ~1 MiB; claiming less must stop early, not
        // allocate the full expansion.
        assert!(decompress_block(&bomb, 1000).is_err());
        assert!(decompress_block(&bomb, MAX_BLOCK_SIZE).is_err());
        let full = 1 + 4 + 15 + 4000 * 255 + 5;
        assert_eq!(decompress_block(&bomb, full).unwrap().len(), full);
        // Offset pointing before the start of the output.
        assert!(decompress_block(&[0x10, 0xaa, 0x05, 0x00, 0x50, 1, 2, 3, 4, 5], 24).is_err());
    }

    #[test]
    fn decompress_block_mutation_never_panics() {
        let raw = pattern(4000, 3);
        let mut blk = Vec::new();
        block::encode_block_level_dict(&[], &raw, &mut blk, 9);
        let mut s = 0x9e37_79b9u32;
        for _ in 0..2000 {
            let mut m = blk.clone();
            for _ in 0..3 {
                s = s.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let i = (s >> 8) as usize % m.len();
                m[i] = (s >> 24) as u8;
            }
            let _ = decompress_block(&m, raw.len());
        }
    }

    fn pattern(len: usize, seed: u32) -> Vec<u8> {
        let mut s = seed;
        (0..len)
            .map(|i| {
                s = s.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                // Repetitive with some noise, so matches cross blocks.
                if (s >> 16).is_multiple_of(4) {
                    (s >> 24) as u8
                } else {
                    (i % 61) as u8
                }
            })
            .collect()
    }

    #[test]
    fn rgba_multi_block_with_cross_block_matches() {
        let (w, h) = (37u32, 40u32);
        let mut raw = pattern((w * h * 4) as usize, 1);
        // Make later rows copies of row 0 so blocks must reference history.
        let rb = (w * 4) as usize;
        let row0 = raw[..rb].to_vec();
        for y in (5..h as usize).step_by(3) {
            raw[y * rb..(y + 1) * rb].copy_from_slice(&row0);
        }
        let enc = encode(&raw, rb, 3, true, BitmapFmt::RGBA.0);
        let pix = decode(&enc, w, h).unwrap();
        assert_eq!(pix.data, raw);
        // The stream really does use the prefix dictionary: some block does
        // not decode on its own.
        let mut rest = &enc[2..];
        let mut independent_failures = 0;
        while let Some((n, tail)) = rest.split_first_chunk::<4>() {
            let n = u32::from_be_bytes(*n) as usize;
            let mut tmp = Vec::new();
            if block::decode_block(&tail[..n], &mut tmp, 1 << 20).is_err() {
                independent_failures += 1;
            }
            rest = &tail[n..];
        }
        assert!(independent_failures > 0);
    }

    #[test]
    fn hand_built_cross_block_reference() {
        // 2x1 RGBA image, two blocks. Block 1: 4 literal bytes. Block 2:
        // token 0x00 (0 literals, match length 4) with offset 4, reaching
        // entirely into block 1, then an empty closing literal sequence.
        let data = [
            1,
            BitmapFmt::RGBA.0, //
            0,
            0,
            0,
            5,
            0x40,
            10,
            20,
            30,
            40, //
            0,
            0,
            0,
            4,
            0x00,
            4,
            0,
            0x00,
        ];
        let pix = decode(&data, 2, 1).unwrap();
        assert_eq!(pix.data, [10, 20, 30, 40, 10, 20, 30, 40]);
    }

    #[test]
    fn long_history_beyond_64k() {
        // 300 x 100 x 4 = 120 KB, many blocks; history window must slide.
        let (w, h) = (300u32, 100u32);
        let raw = pattern((w * h * 4) as usize, 7);
        let enc = encode(&raw, (w * 4) as usize, 7, true, BitmapFmt::RGBA.0);
        assert_eq!(decode(&enc, w, h).unwrap().data, raw);
    }

    #[test]
    fn formats_and_bottom_up() {
        let (w, h) = (5u32, 3u32);
        // 24-bit, bottom-up.
        let raw: Vec<u8> = (0..(w * h * 3) as u8).collect();
        let enc = encode(&raw, 15, 1, false, BitmapFmt::BIT24.0);
        let pix = decode(&enc, w, h).unwrap();
        // Stream row 0 is the bottom row.
        assert_eq!(&pix.row(2)[..8], &[0, 1, 2, 255, 3, 4, 5, 255]);
        assert_eq!(&pix.row(0)[..4], &[30, 31, 32, 255]);

        // 32-bit: X forced to 0xff.
        let raw = [1u8, 2, 3, 4].repeat((w * h) as usize);
        let pix = decode(&encode(&raw, 20, 2, true, BitmapFmt::BIT32.0), w, h).unwrap();
        assert_eq!(pix.data, [1, 2, 3, 255].repeat((w * h) as usize));

        // 16-bit: 0x7fff is white, 0x001f is pure blue.
        let mut raw = Vec::new();
        for i in 0..w * h {
            let v: u16 = if i % 2 == 0 { 0x7fff } else { 0x001f };
            raw.extend_from_slice(&v.to_le_bytes());
        }
        let pix = decode(&encode(&raw, 10, 1, true, BitmapFmt::BIT16.0), w, h).unwrap();
        assert_eq!(&pix.data[..8], &[255, 255, 255, 255, 255, 0, 0, 255]);
    }

    #[test]
    fn rejects_bad_input() {
        let (w, h) = (8u32, 8u32);
        let raw = pattern((w * h * 4) as usize, 3);
        let enc = encode(&raw, 32, 2, true, BitmapFmt::RGBA.0);
        assert!(decode(&enc, w, h).is_ok());
        for cut in 0..enc.len() {
            assert!(decode(&enc[..cut], w, h).is_err(), "cut {cut}");
        }
        // Wrong dimensions: too much / too little output.
        assert!(decode(&enc, w, h - 1).is_err());
        assert!(decode(&enc, w, h + 1).is_err());
        // Unsupported format.
        let mut bad = enc.clone();
        bad[1] = 5;
        assert!(matches!(decode(&bad, w, h), Err(Error::Unsupported(_))));
        // Empty block.
        assert!(decode(&[1, BitmapFmt::RGBA.0, 0, 0, 0, 0], w, h).is_err());
        // Huge dimensions don't allocate.
        assert!(decode(&enc, u32::MAX, u32::MAX).is_err());
    }

    #[test]
    fn mutation_fuzz_never_panics() {
        let (w, h) = (16u32, 12u32);
        let raw = pattern((w * h * 4) as usize, 11);
        let enc = encode(&raw, 64, 3, true, BitmapFmt::RGBA.0);
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..5000 {
            let mut m = enc.clone();
            for _ in 0..1 + next() % 4 {
                let i = (next() % m.len() as u64) as usize;
                m[i] = next() as u8;
            }
            let _ = decode(&m, w, h);
        }
    }
}
