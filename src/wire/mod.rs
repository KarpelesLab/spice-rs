//! Sans-I/O protocol core: constants, message framing, link handshake and
//! typed message parsing/serialization. No sockets, no threads.
//!
//! - [`reader`] / [`writer`]: bounds-checked little-endian cursor and builder.
//! - [`consts`]: channel types, message ids, capability bits and other wire
//!   enums, plus the [`Caps`] bitset.

pub mod consts;
pub mod reader;
pub mod writer;

pub use consts::{Caps, ChannelType};
pub use reader::Reader;
pub use writer::Writer;
