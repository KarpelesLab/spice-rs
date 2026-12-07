//! Pure image decoders. Each takes server bytes and produces a
//! [`Pixmap`](crate::pixmap::Pixmap) (BGRA, top-down) or raw bytes; none keep
//! protocol state except where noted (GLZ dictionary). With the `opus`
//! feature, `opus` holds the audio codec used by the playback and record
//! channels.

pub mod bitmap;
pub mod glz;
pub mod inflate;
pub mod jpeg;
pub mod lz;
pub mod lz4;
#[cfg(feature = "opus")]
pub mod opus;
pub mod quic;
pub mod video;
