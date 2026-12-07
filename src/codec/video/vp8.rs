//! VP8 streams (`oxideav-vp8`, RFC 6386).

use oxideav_vp8::state::Vp8DecoderState;

use super::{MAX_PIXELS, Matrix, VideoDecoder, Yuv420, to_bgra};
use crate::{Error, Pixmap, Result};

pub(super) struct Vp8 {
    state: Vp8DecoderState,
}

impl Vp8 {
    pub(super) fn new() -> Self {
        Vp8 {
            state: Vp8DecoderState::new().with_max_pixels_per_frame(MAX_PIXELS),
        }
    }
}

impl VideoDecoder for Vp8 {
    fn decode(&mut self, frame: &[u8]) -> Result<Option<Pixmap>> {
        let f = self
            .state
            .decode_frame(frame)
            .map_err(|e| Error::codec(format!("vp8: {e}")))?;
        if self.state.last_frame_shown() == Some(false) {
            return Ok(None);
        }
        let img = Yuv420 {
            width: f.width,
            height: f.height,
            planes: [&f.y, &f.u, &f.v],
            strides: [f.width as usize, f.width.div_ceil(2) as usize],
        };
        // VP8's color_space bit is ignored by GStreamer: use its default.
        to_bgra(&img, Matrix::default_for(f.height), false).map(Some)
    }
}
