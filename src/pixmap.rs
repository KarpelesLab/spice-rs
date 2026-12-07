//! Owned pixel buffers shared by the codecs, the canvas and the handlers.

/// A top-down 32-bit image in SPICE's native byte order: `B, G, R, A` per pixel
/// (alpha is `0xff` for opaque formats), rows packed with `stride` bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct Pixmap {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bytes per row (`>= width * 4`).
    pub stride: usize,
    /// Pixel data, `stride * height` bytes.
    pub data: Vec<u8>,
}

impl Pixmap {
    /// Largest pixel count any decoder or surface may allocate (256 Mpx), and
    /// largest width or height. Guards against server-supplied dimensions
    /// forcing huge allocations, or (for zero-area images such as `0 x 2^31`)
    /// huge row loops without any allocation to bound them.
    pub const MAX_PIXELS: u64 = 1 << 28;

    /// Allocates a zeroed (transparent black) pixmap, or `None` when the pixel
    /// count, the width or the height exceeds [`Self::MAX_PIXELS`].
    pub fn new(width: u32, height: u32) -> Option<Self> {
        let px = u64::from(width) * u64::from(height);
        if px.max(width.into()).max(height.into()) > Self::MAX_PIXELS {
            return None;
        }
        let stride = (width as usize).checked_mul(4)?;
        let len = stride.checked_mul(height as usize)?;
        Some(Pixmap {
            width,
            height,
            stride,
            data: vec![0; len],
        })
    }

    /// Allocates an opaque black pixmap (`A = 0xff`).
    pub fn new_opaque(width: u32, height: u32) -> Option<Self> {
        let mut p = Self::new(width, height)?;
        for px in p.data.as_chunks_mut::<4>().0 {
            px[3] = 0xff;
        }
        Some(p)
    }

    /// The bytes of row `y` (exactly `width * 4` long).
    pub fn row(&self, y: u32) -> &[u8] {
        let start = y as usize * self.stride;
        &self.data[start..start + self.width as usize * 4]
    }

    /// Mutable bytes of row `y` (exactly `width * 4` long).
    pub fn row_mut(&mut self, y: u32) -> &mut [u8] {
        let start = y as usize * self.stride;
        let w = self.width as usize * 4;
        &mut self.data[start..start + w]
    }

    /// Converts to a tightly packed `R, G, B, A` buffer (e.g. for PNG encoders).
    pub fn to_rgba(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.width as usize * self.height as usize * 4);
        for y in 0..self.height {
            for px in self.row(y).as_chunks::<4>().0 {
                out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        out
    }
}

impl core::fmt::Debug for Pixmap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Pixmap")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_limits() {
        assert!(Pixmap::new(u32::MAX, u32::MAX).is_none());
        // Zero-area but absurdly tall/wide: rejected too, so decoders cannot
        // be made to loop over billions of empty rows (fuzz regression).
        assert!(Pixmap::new(0, 0x2700_0000).is_none());
        assert!(Pixmap::new(0x2700_0000, 0).is_none());
        assert!(Pixmap::new(0, 1 << 28).is_some());
        let p = Pixmap::new_opaque(2, 2).unwrap();
        assert_eq!(p.data, [0, 0, 0, 255].repeat(4));
        assert_eq!(p.to_rgba(), [0, 0, 0, 255].repeat(4));
    }
}
