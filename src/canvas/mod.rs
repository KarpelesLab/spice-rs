//! Software rasteriser: surfaces, clipping, raster ops and SPICE draw commands.
//!
//! A port of spice-common's `canvas_base.c` + `sw_canvas.c` (pixman-backed) to
//! pure Rust. The display channel converts wire messages into the parameter
//! types here and calls the draw methods on a [`Surface`] (usually obtained
//! from a [`Canvas`]). Images are decoded elsewhere; draw ops take already
//! decoded [`Pixmap`]s. When a command's source is another
//! surface, use [`Canvas::source`] / [`Canvas::alpha_source`] /
//! [`Canvas::snapshot`] to get a pixmap for it.
//!
//! All inputs are treated as hostile: rectangles are clamped to the surface,
//! sizes are capped, and malformed parameters yield an [`Error`]
//! instead of a panic.

use std::collections::HashMap;

mod composite;
mod convert;
mod raster;
mod region;
mod sample;
mod stroke;
mod surface;
mod text;
mod types;

pub use composite::Composite;
pub use convert::OwnedClip;
pub(crate) use convert::string_format;
pub use region::MAX_CLIP_RECTS;
pub use stroke::{LineFlags, MAX_DASHES, MAX_STROKE_POINTS, PathFlags, PathSegment, Stroke};
pub use surface::{AlphaBlend, Copy, Fill, Opaque, Rop3, Surface, Transparent};
pub use text::{Glyph, Text};
pub use types::{
    AlphaFlags, Bitmask, Brush, Clip, CompositeFlags, Mask, Point, Rect, Rop, RopInput, Ropd,
    ScaleMode, SurfaceFormat, Transform,
};

use crate::{Error, Pixmap, Result};

/// All surfaces of a display channel, keyed by surface id (0 is the primary).
#[derive(Debug, Default)]
pub struct Canvas {
    surfaces: HashMap<u32, Surface>,
}

impl Canvas {
    /// An empty canvas.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates (or replaces) surface `id`.
    pub fn create_surface(
        &mut self,
        id: u32,
        width: u32,
        height: u32,
        format: SurfaceFormat,
    ) -> Result<&mut Surface> {
        use std::collections::hash_map::Entry;
        let s = Surface::new(id, width, height, format)?;
        Ok(match self.surfaces.entry(id) {
            Entry::Occupied(mut e) => {
                e.insert(s);
                e.into_mut()
            }
            Entry::Vacant(e) => e.insert(s),
        })
    }

    /// Removes surface `id`, returning it if it existed.
    pub fn destroy_surface(&mut self, id: u32) -> Option<Surface> {
        self.surfaces.remove(&id)
    }

    /// Removes every surface.
    pub fn clear(&mut self) {
        self.surfaces.clear();
    }

    /// Surface `id`, if any.
    pub fn get(&self, id: u32) -> Option<&Surface> {
        self.surfaces.get(&id)
    }

    /// Mutable surface `id`, if any.
    pub fn get_mut(&mut self, id: u32) -> Option<&mut Surface> {
        self.surfaces.get_mut(&id)
    }

    /// STROKE on surface `id` (see [`Surface::stroke`]).
    pub fn stroke(
        &mut self,
        id: u32,
        bbox: &Rect,
        clip: &Clip<'_>,
        stroke: &Stroke<'_>,
    ) -> Result<Option<Rect>> {
        self.surface_mut(id)?.stroke(bbox, clip, stroke)
    }

    /// TEXT on surface `id` (see [`Surface::text`]).
    pub fn text(
        &mut self,
        id: u32,
        bbox: &Rect,
        clip: &Clip<'_>,
        text: &Text<'_>,
    ) -> Result<Option<Rect>> {
        self.surface_mut(id)?.text(bbox, clip, text)
    }

    fn surface_mut(&mut self, id: u32) -> Result<&mut Surface> {
        self.surfaces
            .get_mut(&id)
            .ok_or_else(|| Error::protocol(format!("canvas: no surface {id}")))
    }

    /// Ids of all surfaces, in no particular order.
    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.surfaces.keys().copied()
    }

    /// A full copy of surface `id`'s pixels (for pattern brushes, composite
    /// sources/masks or anything needing the whole image).
    pub fn snapshot(&self, id: u32) -> Option<Pixmap> {
        self.surfaces.get(&id).map(|s| s.pixmap().clone())
    }

    /// Extracts the part of surface `id` needed to use `area` of it as a draw
    /// source (plus a one-pixel border for interpolation), and returns it
    /// with `area` translated into the extracted pixmap's coordinates.
    /// Pixels are copied verbatim (including the `32_xRGB` alpha byte, as
    /// spice-common's blits do).
    pub fn source(&self, id: u32, area: Rect) -> Option<(Pixmap, Rect)> {
        let s = self.surfaces.get(&id)?;
        let grown = Rect::new(
            area.left.saturating_sub(1),
            area.top.saturating_sub(1),
            area.right.saturating_add(1),
            area.bottom.saturating_add(1),
        );
        let Some(crop) = grown.intersect(&s.bounds()) else {
            return Some((Pixmap::new(0, 0)?, area));
        };
        let (w, h) = (crop.width() as u32, crop.height() as u32);
        let mut out = Pixmap::new(w, h)?;
        let src = s.pixmap();
        for y in 0..h {
            let row = src.row(crop.top as u32 + y);
            let l = crop.left as usize * 4;
            out.row_mut(y).copy_from_slice(&row[l..l + w as usize * 4]);
        }
        let moved = Rect::new(
            area.left.saturating_sub(crop.left),
            area.top.saturating_sub(crop.top),
            area.right.saturating_sub(crop.left),
            area.bottom.saturating_sub(crop.top),
        );
        Some((out, moved))
    }

    /// Like [`Canvas::source`], for an ALPHA_BLEND source surface: unless the
    /// surface really has alpha (`32_ARGB`, `8_A`, `1_A`, or `32_xRGB` with
    /// [`AlphaFlags::SRC_SURFACE_HAS_ALPHA`]), the returned pixels are made
    /// opaque, as spice-common's `canvas_get_as_surface` does.
    pub fn alpha_source(&self, id: u32, area: Rect, flags: AlphaFlags) -> Option<(Pixmap, Rect)> {
        let format = self.surfaces.get(&id)?.format();
        let (mut p, r) = self.source(id, area)?;
        let has_alpha = format.has_alpha()
            || (format == SurfaceFormat::FMT_32_XRGB
                && flags.contains(AlphaFlags::SRC_SURFACE_HAS_ALPHA));
        if !has_alpha {
            for px in p.data.as_chunks_mut::<4>().0 {
                px[3] = 0xff;
            }
        }
        Some((p, r))
    }
}

#[cfg(test)]
mod tests;
