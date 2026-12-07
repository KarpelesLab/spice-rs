//! Sans-I/O protocol core: constants, message framing, link handshake and
//! typed message parsing/serialization. No sockets, no threads.
//!
//! - [`reader`] / [`writer`]: bounds-checked little-endian cursor and builder.
//! - [`consts`]: channel types, message ids, capability bits and other wire
//!   enums, plus the [`Caps`] bitset.
//! - [`header`]: full and mini data headers, sub-message lists, size limits.
//! - [`types`]: shared structures (`Rect`, `Clip`, `Brush`, ...).
//! - [`msg`]: typed messages, starting with the ones common to every channel.

pub mod consts;
pub mod header;
pub mod msg;
pub mod reader;
pub mod types;
pub mod writer;

pub use consts::{Caps, ChannelType};
pub use reader::Reader;
pub use writer::Writer;
