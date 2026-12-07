//! Parsing of the `Image` structure (`spice.proto`): an
//! [`ImageDescriptor`] followed by a per-type payload.
//!
//! An `Image` is always reached through an `Image *` pointer field, i.e. a
//! `u32` offset from the start of the message body. Its own pointer fields
//! (the `Palette *` of `BITMAP` and `LZ_PLT`) are resolved against the same
//! body. Image data that the C structures keep in `SpiceChunks` is contiguous
//! on the wire, introduced by a byte count (`data_size`) or, for `BITMAP`,
//! sized `stride * height`; parsing borrows it from the message without
//! copying.

use crate::codec::bitmap::{BitmapFlags, BitmapFormat, Palette};
use crate::wire::Reader;
use crate::wire::consts::{ImageType, JpegAlphaFlags};
use crate::wire::types::ImageDescriptor;
use crate::{Error, Result};

/// Where a palettized image gets its palette from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteSource {
    /// No palette (NULL pointer; only valid for non-palette formats).
    None,
    /// A palette sent inline (through the `Palette *` pointer). With
    /// `PAL_CACHE_ME` it is also to be stored in the palette cache.
    Inline(Palette),
    /// `PAL_FROM_CACHE`: the id of a previously cached palette.
    Cached(u64),
}

impl PaletteSource {
    /// Parses the `pal` union shared by `BitmapData` and `LZPLTData`.
    fn read(r: &mut Reader<'_>, flags: BitmapFlags) -> Result<Self> {
        if flags.contains(BitmapFlags::PAL_FROM_CACHE) {
            return Ok(PaletteSource::Cached(r.u64()?));
        }
        match r.ptr()? {
            None => Ok(PaletteSource::None),
            Some(mut p) => Ok(PaletteSource::Inline(Palette::read(&mut p)?)),
        }
    }
}

/// `BitmapData`: an uncompressed bitmap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapImage<'a> {
    /// Pixel format.
    pub format: BitmapFormat,
    /// Palette and orientation flags.
    pub flags: BitmapFlags,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Source row pitch in bytes.
    pub stride: u32,
    /// Palette, for the palettized formats.
    pub palette: PaletteSource,
    /// The `stride * height` bytes of pixel rows.
    pub data: &'a [u8],
}

/// `LZPLTData`: an LZ-compressed palettized image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LzPltImage<'a> {
    /// Palette flags (`PAL_CACHE_ME`, `PAL_FROM_CACHE`).
    pub flags: BitmapFlags,
    /// The palette (never [`PaletteSource::None`] from a valid server).
    pub palette: PaletteSource,
    /// The LZ stream.
    pub data: &'a [u8],
}

/// `JPEGAlphaData`: a JPEG colour image plus an LZ `XXXA` alpha plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JpegAlphaImage<'a> {
    /// Flags (`TOP_DOWN` describes the alpha plane's row order).
    pub flags: JpegAlphaFlags,
    /// The JPEG stream (`jpeg_size` bytes).
    pub jpeg: &'a [u8],
    /// The LZ alpha stream (the remaining `data_size - jpeg_size` bytes).
    pub alpha: &'a [u8],
}

/// The type-specific part of an `Image`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImagePayload<'a> {
    /// `BITMAP`.
    Bitmap(BitmapImage<'a>),
    /// `QUIC`: the QUIC stream.
    Quic(&'a [u8]),
    /// `LZ_RGB`: the LZ stream.
    LzRgb(&'a [u8]),
    /// `LZ_PLT`.
    LzPlt(LzPltImage<'a>),
    /// `GLZ_RGB`: the GLZ stream.
    GlzRgb(&'a [u8]),
    /// `ZLIB_GLZ_RGB`: the whole `ZlibGlzRGBData` (`glz_data_size: u32`,
    /// `data_size: u32`, then the zlib stream), as taken by
    /// [`GlzDictionary::decode_zlib_glz`](crate::codec::glz::GlzDictionary::decode_zlib_glz).
    ZlibGlzRgb(&'a [u8]),
    /// `JPEG`: the JPEG stream.
    Jpeg(&'a [u8]),
    /// `JPEG_ALPHA`.
    JpegAlpha(JpegAlphaImage<'a>),
    /// `LZ4`: the LZ4 payload (`top_down`, `format`, blocks).
    Lz4(&'a [u8]),
    /// `FROM_CACHE`: the pixmap cached under the descriptor id.
    FromCache,
    /// `FROM_CACHE_LOSSLESS`: the (lossless) pixmap cached under the
    /// descriptor id.
    FromCacheLossless,
    /// `SURFACE`: the contents of another surface.
    Surface(u32),
}

/// A parsed `Image`: descriptor plus payload borrowed from the message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image<'a> {
    /// The image descriptor.
    pub descriptor: ImageDescriptor,
    /// The type-specific payload.
    pub payload: ImagePayload<'a>,
}

/// Reads a `u32` length followed by that many bytes.
fn sized<'a>(r: &mut Reader<'a>) -> Result<&'a [u8]> {
    let n = r.u32()?;
    r.bytes(n as usize)
}

impl<'a> Image<'a> {
    /// Parses the image at `offset` (an `Image *` pointer value) in the
    /// message `body`.
    pub fn parse(body: &'a [u8], offset: u32) -> Result<Image<'a>> {
        Self::read(&mut Reader::new(body).at(offset)?)
    }

    /// Parses an image at the reader's position; pointer fields are resolved
    /// against the reader's whole message.
    pub fn read(r: &mut Reader<'a>) -> Result<Image<'a>> {
        let descriptor = ImageDescriptor::parse(r)?;
        let payload = match descriptor.image_type {
            ImageType::BITMAP => {
                let format = BitmapFormat(r.u8()?);
                let flags = BitmapFlags(r.u8()?);
                let width = r.u32()?;
                let height = r.u32()?;
                let stride = r.u32()?;
                let palette = PaletteSource::read(r, flags)?;
                let len = u64::from(stride) * u64::from(height);
                let len = usize::try_from(len)
                    .ok()
                    .filter(|&n| n <= r.remaining())
                    .ok_or_else(|| Error::protocol("bitmap data truncated"))?;
                ImagePayload::Bitmap(BitmapImage {
                    format,
                    flags,
                    width,
                    height,
                    stride,
                    palette,
                    data: r.bytes(len)?,
                })
            }
            ImageType::QUIC => ImagePayload::Quic(sized(r)?),
            ImageType::LZ_RGB => ImagePayload::LzRgb(sized(r)?),
            ImageType::GLZ_RGB => ImagePayload::GlzRgb(sized(r)?),
            ImageType::JPEG => ImagePayload::Jpeg(sized(r)?),
            ImageType::LZ4 => ImagePayload::Lz4(sized(r)?),
            ImageType::LZ_PLT => {
                let flags = BitmapFlags(r.u8()?);
                let size = r.u32()?;
                let palette = PaletteSource::read(r, flags)?;
                ImagePayload::LzPlt(LzPltImage {
                    flags,
                    palette,
                    data: r.bytes(size as usize)?,
                })
            }
            ImageType::ZLIB_GLZ_RGB => {
                let start = r.position();
                r.skip(4)?;
                let size = r.u32()?;
                r.skip(size as usize)?;
                ImagePayload::ZlibGlzRgb(&r.message()[start..r.position()])
            }
            ImageType::JPEG_ALPHA => {
                let flags = JpegAlphaFlags(r.u8()?);
                let jpeg_size = r.u32()? as usize;
                let data = sized(r)?;
                if jpeg_size > data.len() {
                    return Err(Error::protocol("jpeg_alpha: jpeg_size > data_size"));
                }
                let (jpeg, alpha) = data.split_at(jpeg_size);
                ImagePayload::JpegAlpha(JpegAlphaImage { flags, jpeg, alpha })
            }
            ImageType::FROM_CACHE => ImagePayload::FromCache,
            ImageType::FROM_CACHE_LOSSLESS => ImagePayload::FromCacheLossless,
            ImageType::SURFACE => ImagePayload::Surface(r.u32()?),
            t => return Err(Error::unsupported(format!("image type {}", t.0))),
        };
        Ok(Image {
            descriptor,
            payload,
        })
    }

    /// Whether this encoding is lossy (`JPEG`, `JPEG_ALPHA`), as
    /// `spice_image_descriptor_is_lossy`.
    pub fn is_lossy(&self) -> bool {
        matches!(
            self.descriptor.image_type,
            ImageType::JPEG | ImageType::JPEG_ALPHA
        )
    }
}
