//! Sans-I/O protocol core: constants, message framing, link handshake and
//! typed message parsing/serialization. No sockets, no threads.
//!
//! - [`reader`] / [`writer`]: bounds-checked little-endian cursor and builder.
//! - [`consts`]: channel types, message ids, capability bits and other wire
//!   enums, plus the [`Caps`] bitset.
//! - [`link`]: the `SpiceLinkMess` / `SpiceLinkReply` handshake, ticket
//!   encryption and capability negotiation.
//! - [`header`]: full and mini data headers, sub-message lists, size limits.
//! - [`types`]: shared structures (`Rect`, `Clip`, `Brush`, ...).
//! - [`msg`]: typed messages: the ones common to every channel, then one
//!   module per channel.

pub mod consts;
pub mod header;
pub mod link;
pub mod msg;
pub mod reader;
pub mod types;
pub mod writer;

pub use consts::{Caps, ChannelType};
pub use link::{LinkInfo, LinkParams, handshake};
pub use reader::Reader;
pub use writer::Writer;
