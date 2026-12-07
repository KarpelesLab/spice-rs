//! SPICE image descriptor dispatch, image cache and palette cache.
//!
//! Drawing commands reference their source, brush and mask images through
//! `Image *` pointers. [`ImageDecoder`] is the per-display-channel state that
//! turns such a pointer into pixels:
//!
//! 1. [`Image::parse`] reads the [`ImageDescriptor`] (`id`, `type`, `flags`,
//!    `width`, `height`) and the per-type payload, resolving pointer fields
//!    against the message body;
//! 2. the payload is decoded with the matching [`codec`](crate::codec),
//!    resolving palettes through the [`PaletteCache`], GLZ back-references
//!    through the [`GlzDictionary`], `FROM_CACHE*` through the
//!    [`ImageCache`] and `SURFACE` through a caller-supplied
//!    [`SurfaceSource`];
//! 3. `CACHE_ME` / `CACHE_REPLACE_ME` store the result in the image cache.
//!
//! Semantics follow spice-common's `canvas_get_image_internal`
//! (`canvas_base.c`) and the server's cache bookkeeping (`dcc.cpp`,
//! `dcc-send.cpp`):
//!
//! * images encoded as `JPEG` or `JPEG_ALPHA` are *lossy*; this flag is
//!   stored with cached images and reported by `FROM_CACHE`;
//! * `CACHE_REPLACE_ME` replaces a lossy cache entry with a lossless one and
//!   is an error on a lossy image;
//! * `FROM_CACHE` and `FROM_CACHE_LOSSLESS` are never re-cached;
//! * `HIGH_BITS_SET` needs no action: every decoder already produces
//!   `A = 0xff` for formats without alpha;
//! * palette `PAL_CACHE_ME` takes effect even if the image then fails to
//!   decode, since the server already counts the palette as cached.
//!
//! # Sharing between display channels
//!
//! The server keys its pixmap cache and GLZ dictionary by the
//! `pixmap_cache_id` / `glz_dictionary_id` sent in `DISPLAY_INIT`, shared by
//! every display channel of the session that uses the same id. An
//! [`ImageDecoder`] is owned by one channel, so each display channel must
//! announce ids distinct from the other channels' (for example its channel
//! id) unless the decoders are shared.

mod cache;
mod parse;

use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::sync::Arc;

pub use cache::{CachedImage, ImageCache, PaletteCache};
pub use parse::{BitmapImage, Image, ImagePayload, JpegAlphaImage, LzPltImage, PaletteSource};

use crate::codec::bitmap::{self, Palette};
use crate::codec::glz::GlzDictionary;
use crate::codec::{jpeg, lz, lz4, quic};
use crate::pixmap::Pixmap;
use crate::wire::consts::{BitmapFlags, ImageFlags, JpegAlphaFlags, ResourceType};
pub use crate::wire::types::ImageDescriptor;
use crate::wire::types::ResourceId;
use crate::{Error, Result};

/// Gives the image decoder read access to the display channel's surfaces,
/// for `SPICE_IMAGE_TYPE_SURFACE` images.
pub trait SurfaceSource {
    /// The pixels of surface `id`, or `None` if no such surface exists.
    fn surface(&self, id: u32) -> Option<&Pixmap>;
}

/// A [`SurfaceSource`] without any surface.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSurfaces;

impl SurfaceSource for NoSurfaces {
    fn surface(&self, _id: u32) -> Option<&Pixmap> {
        None
    }
}

impl SurfaceSource for HashMap<u32, Pixmap> {
    fn surface(&self, id: u32) -> Option<&Pixmap> {
        self.get(&id)
    }
}

impl SurfaceSource for BTreeMap<u32, Pixmap> {
    fn surface(&self, id: u32) -> Option<&Pixmap> {
        self.get(&id)
    }
}

/// The pixels of a decoded image: shared (freshly decoded or from the image
/// cache, never copied) or borrowed from a surface.
#[derive(Clone, Debug)]
pub enum ImagePixels<'s> {
    /// A decoded or cached image.
    Shared(Arc<Pixmap>),
    /// The current contents of surface `id` (a `SURFACE` image).
    Surface {
        /// Source surface id.
        id: u32,
        /// Its pixels, borrowed from the [`SurfaceSource`].
        pixmap: &'s Pixmap,
    },
}

impl ImagePixels<'_> {
    /// Converts into a shared pixmap, copying a borrowed surface. Use this
    /// when the source surface must be released (e.g. it is also the
    /// destination of the drawing operation).
    pub fn into_shared(self) -> Arc<Pixmap> {
        match self {
            ImagePixels::Shared(p) => p,
            ImagePixels::Surface { pixmap, .. } => Arc::new(pixmap.clone()),
        }
    }

    /// The source surface id, for `SURFACE` images.
    pub fn surface_id(&self) -> Option<u32> {
        match self {
            ImagePixels::Shared(_) => None,
            ImagePixels::Surface { id, .. } => Some(*id),
        }
    }
}

impl Deref for ImagePixels<'_> {
    type Target = Pixmap;
    fn deref(&self) -> &Pixmap {
        match self {
            ImagePixels::Shared(p) => p,
            ImagePixels::Surface { pixmap, .. } => pixmap,
        }
    }
}

/// The result of [`ImageDecoder::decode`].
#[derive(Clone, Debug)]
pub struct DecodedImage<'s> {
    /// The descriptor the image was sent with.
    pub descriptor: ImageDescriptor,
    /// The pixels (top-down BGRA).
    pub pixels: ImagePixels<'s>,
    /// Whether the pixels are the result of lossy compression (directly, or
    /// through a cache entry that was stored lossy).
    pub lossy: bool,
}

/// Per-display-channel image decoding state: pixmap cache, palette cache and
/// GLZ dictionary.
pub struct ImageDecoder {
    images: ImageCache,
    palettes: PaletteCache,
    glz: GlzDictionary,
}

impl Default for ImageDecoder {
    fn default() -> Self {
        Self::new(
            Self::DEFAULT_PIXMAP_CACHE_PIXELS,
            Self::DEFAULT_GLZ_WINDOW_PIXELS,
        )
    }
}

impl core::fmt::Debug for ImageDecoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ImageDecoder")
            .field("images", &self.images)
            .field("palettes", &self.palettes)
            .field("glz_window_size", &self.glz.window_size())
            .field("glz_images", &self.glz.len())
            .finish()
    }
}

impl ImageDecoder {
    /// Pixmap cache size spice-gtk announces (80 MiB of 32-bit pixels).
    pub const DEFAULT_PIXMAP_CACHE_PIXELS: u64 = 20 * 1024 * 1024;
    /// GLZ window size spice-gtk announces by default (12 MiB of 32-bit
    /// pixels).
    pub const DEFAULT_GLZ_WINDOW_PIXELS: u32 = 3 * 1024 * 1024;

    /// Creates the state for a display channel that announced
    /// `pixmap_cache_size = pixmap_cache_pixels` and
    /// `glz_dictionary_window_size = glz_window_pixels` in `DISPLAY_INIT`.
    pub fn new(pixmap_cache_pixels: u64, glz_window_pixels: u32) -> Self {
        ImageDecoder {
            images: ImageCache::new(pixmap_cache_pixels),
            palettes: PaletteCache::new(),
            glz: GlzDictionary::new(glz_window_pixels),
        }
    }

    /// The pixmap cache.
    pub fn image_cache(&self) -> &ImageCache {
        &self.images
    }

    /// The pixmap cache, mutably.
    pub fn image_cache_mut(&mut self) -> &mut ImageCache {
        &mut self.images
    }

    /// The palette cache.
    pub fn palette_cache(&self) -> &PaletteCache {
        &self.palettes
    }

    /// The palette cache, mutably.
    pub fn palette_cache_mut(&mut self) -> &mut PaletteCache {
        &mut self.palettes
    }

    /// The GLZ dictionary.
    pub fn glz(&self) -> &GlzDictionary {
        &self.glz
    }

    /// The GLZ dictionary, mutably.
    pub fn glz_mut(&mut self) -> &mut GlzDictionary {
        &mut self.glz
    }

    /// `DISPLAY_INVAL_LIST`: drops the listed pixmaps. Resources of other
    /// types are ignored.
    pub fn invalidate(&mut self, resources: &[ResourceId]) {
        for r in resources {
            if ResourceType(r.resource_type) == ResourceType::PIXMAP {
                self.images.remove(r.id);
            }
        }
    }

    /// `DISPLAY_INVAL_ALL_PIXMAPS`.
    pub fn invalidate_all_pixmaps(&mut self) {
        self.images.clear();
    }

    /// `DISPLAY_INVAL_PALETTE`.
    pub fn invalidate_palette(&mut self, id: u64) {
        self.palettes.remove(id);
    }

    /// `DISPLAY_INVAL_ALL_PALETTES`.
    pub fn invalidate_all_palettes(&mut self) {
        self.palettes.clear();
    }

    /// Forgets everything (pixmaps, palettes and the GLZ window), e.g. on
    /// reconnection.
    pub fn reset(&mut self) {
        self.images.clear();
        self.palettes.clear();
        self.glz.clear();
    }

    /// Decodes the image at `offset` (an `Image *` pointer value) in the
    /// message `body`, updating the caches as the descriptor flags request.
    pub fn decode<'s>(
        &mut self,
        body: &[u8],
        offset: u32,
        surfaces: &'s dyn SurfaceSource,
    ) -> Result<DecodedImage<'s>> {
        self.decode_image(Image::parse(body, offset)?, surfaces)
    }

    /// Decodes an already parsed image (see [`decode`](Self::decode)).
    pub fn decode_image<'s>(
        &mut self,
        image: Image<'_>,
        surfaces: &'s dyn SurfaceSource,
    ) -> Result<DecodedImage<'s>> {
        let d = image.descriptor;
        let lossy = image.is_lossy();
        let pixmap = match image.payload {
            ImagePayload::FromCache | ImagePayload::FromCacheLossless => {
                let hit = self
                    .images
                    .get(d.id)
                    .ok_or_else(|| Error::protocol(format!("image {:#x} not in cache", d.id)))?;
                return Ok(DecodedImage {
                    descriptor: d,
                    pixels: ImagePixels::Shared(hit.pixmap),
                    lossy: hit.lossy,
                });
            }
            ImagePayload::Surface(id) => {
                let pixmap = surfaces
                    .surface(id)
                    .ok_or_else(|| Error::protocol(format!("image from unknown surface {id}")))?;
                return Ok(DecodedImage {
                    descriptor: d,
                    pixels: ImagePixels::Surface { id, pixmap },
                    lossy: false,
                });
            }
            ImagePayload::Bitmap(b) => {
                let pal = self.resolve_palette(b.palette, b.flags)?;
                bitmap::decode(
                    b.format,
                    b.width,
                    b.height,
                    b.stride,
                    b.flags.contains(BitmapFlags::TOP_DOWN),
                    b.data,
                    pal.as_deref().map(|p| p.entries.as_slice()),
                )?
            }
            ImagePayload::Quic(data) => check_dims(&d, quic::decode(data)?)?,
            ImagePayload::LzRgb(data) => check_dims(&d, lz::decode(data, None)?)?,
            ImagePayload::LzPlt(p) => {
                let pal = self
                    .resolve_palette(p.palette, p.flags)?
                    .ok_or_else(|| Error::protocol("LZ_PLT image without a palette"))?;
                check_dims(&d, lz::decode(p.data, Some(&pal.entries))?)?
            }
            ImagePayload::GlzRgb(data) => self.glz.decode(data)?,
            ImagePayload::ZlibGlzRgb(data) => self.glz.decode_zlib_glz(data)?,
            ImagePayload::Jpeg(data) => decode_jpeg(&d, data)?,
            ImagePayload::JpegAlpha(j) => {
                let mut p = decode_jpeg(&d, j.jpeg)?;
                let hdr = lz::header(j.alpha)?;
                if hdr.top_down != j.flags.contains(JpegAlphaFlags::TOP_DOWN) {
                    return Err(Error::codec("jpeg_alpha: alpha plane orientation mismatch"));
                }
                lz::apply_alpha(j.alpha, &mut p)?;
                p
            }
            ImagePayload::Lz4(data) => lz4::decode(data, d.width, d.height)?,
        };
        let pixmap = Arc::new(pixmap);
        if d.flags.contains(ImageFlags::CACHE_ME) {
            self.images.insert(d.id, pixmap.clone(), lossy);
        } else if d.flags.contains(ImageFlags::CACHE_REPLACE_ME) {
            if lossy {
                return Err(Error::protocol("CACHE_REPLACE_ME on a lossy image"));
            }
            self.images.replace_lossy(d.id, pixmap.clone());
        }
        Ok(DecodedImage {
            descriptor: d,
            pixels: ImagePixels::Shared(pixmap),
            lossy,
        })
    }

    /// Resolves a palette as `canvas_get_palette` does: from the cache with
    /// `PAL_FROM_CACHE`, otherwise the inline one, cached if `PAL_CACHE_ME`.
    fn resolve_palette(
        &mut self,
        src: PaletteSource,
        flags: BitmapFlags,
    ) -> Result<Option<Arc<Palette>>> {
        match src {
            PaletteSource::None => Ok(None),
            PaletteSource::Cached(id) => self
                .palettes
                .get(id)
                .map(Some)
                .ok_or_else(|| Error::protocol(format!("palette {id:#x} not in cache"))),
            PaletteSource::Inline(p) => {
                let p = Arc::new(p);
                if flags.contains(BitmapFlags::PAL_CACHE_ME) {
                    self.palettes.insert(p.clone());
                }
                Ok(Some(p))
            }
        }
    }
}

/// Rejects a decoded image whose size differs from its descriptor, as
/// `canvas_base.c` does for QUIC, LZ and JPEG.
/// Decodes a JPEG payload, checking its frame size against the descriptor
/// from the headers first: JPEG decode time is linear in the declared frame
/// size (up to [`Pixmap::MAX_PIXELS`]) whatever the stream length, so a
/// mismatching frame must be rejected before any of that work is done.
fn decode_jpeg(d: &ImageDescriptor, data: &[u8]) -> Result<Pixmap> {
    let (w, h) = jpeg::decode_header(data)?;
    if (w, h) != (d.width, d.height) {
        return Err(Error::codec(format!(
            "jpeg is {w}x{h}, descriptor says {}x{}",
            d.width, d.height
        )));
    }
    check_dims(d, jpeg::decode(data)?)
}

fn check_dims(d: &ImageDescriptor, p: Pixmap) -> Result<Pixmap> {
    if (p.width, p.height) != (d.width, d.height) {
        return Err(Error::codec(format!(
            "image is {}x{}, descriptor says {}x{}",
            p.width, p.height, d.width, d.height
        )));
    }
    Ok(p)
}

#[cfg(test)]
mod tests;
