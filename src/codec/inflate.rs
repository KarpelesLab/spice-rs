//! zlib (RFC 1950) inflate, used by `SPICE_IMAGE_TYPE_ZLIB_GLZ_RGB`.
//!
//! A thin wrapper over [`compcol`]'s zlib decoder with a hard output cap so a
//! small hostile stream cannot expand into a huge allocation.

use crate::{Error, Result};

/// Inflates the zlib stream `data`, which must decode to exactly
/// `expected_len` bytes.
///
/// Decoding stops with an error as soon as the output would exceed
/// `expected_len`, so memory use is bounded by the caller's expectation, not
/// by the stream. A stream that ends short of `expected_len`, is corrupt, or
/// fails its Adler-32 check is an [`Error::Codec`].
pub fn zlib_decompress(data: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let out = compcol::vec::decompress_to_vec_capped::<compcol::zlib::Zlib>(
        data,
        expected_len as u64,
    )
    .map_err(|e| Error::codec(format!("zlib: {e}")))?;
    if out.len() != expected_len {
        return Err(Error::codec(format!(
            "zlib: inflated {} bytes, expected {expected_len}",
            out.len()
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress(data: &[u8]) -> Vec<u8> {
        compcol::vec::compress_to_vec::<compcol::zlib::Zlib>(data).unwrap()
    }

    #[test]
    fn round_trip() {
        let raw: Vec<u8> = (0..10_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let z = compress(&raw);
        assert_eq!(zlib_decompress(&z, raw.len()).unwrap(), raw);
    }

    #[test]
    fn length_mismatch_and_cap() {
        let raw = vec![0u8; 4096];
        let z = compress(&raw);
        // Larger than the cap: refused while decoding.
        assert!(zlib_decompress(&z, 100).is_err());
        // Shorter than expected.
        assert!(zlib_decompress(&z, 5000).is_err());
    }

    #[test]
    fn garbage_and_truncation() {
        let raw: Vec<u8> = (0..1000u32).map(|i| (i % 13) as u8).collect();
        let z = compress(&raw);
        for cut in 0..z.len() {
            assert!(zlib_decompress(&z[..cut], raw.len()).is_err());
        }
        assert!(zlib_decompress(&[0xde, 0xad, 0xbe, 0xef], 10).is_err());
        assert!(zlib_decompress(&[], 0).is_err());
    }
}
