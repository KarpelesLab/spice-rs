//! Pure image decoders. Each takes server bytes and produces a
//! [`Pixmap`](crate::pixmap::Pixmap) (BGRA, top-down) or raw bytes; none keep
//! protocol state except where noted (GLZ dictionary).

pub mod bitmap;
pub mod glz;
pub mod inflate;
pub mod jpeg;
pub mod lz;
pub mod lz4;
pub mod quic;
