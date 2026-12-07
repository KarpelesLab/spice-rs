//! Typed message parsing and serialization.
//!
//! Each channel gets a module with one enum per direction. Parsers take the
//! message type id and body as delivered by
//! [`Frame::messages`](super::header::Frame::messages) and return
//! `Ok(None)` for ids they do not handle, so a dispatcher can try the
//! common messages first and then the channel-specific ones.
//!
//! Trailing bytes after the fields a parser knows about are ignored: newer
//! servers may append fields.

pub mod common;
pub mod cursor;
pub mod display;
pub mod inputs;
pub mod main;
pub mod playback;
pub mod port;
pub mod record;

/// An outgoing message: type id plus serialized body, ready for
/// [`Framing::encode`](super::header::Framing::encode).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutMessage {
    /// Message type id.
    pub msg_type: u16,
    /// Serialized body.
    pub data: Vec<u8>,
}

impl OutMessage {
    /// Builds a message from a type id and body.
    pub fn new(msg_type: impl Into<u16>, data: Vec<u8>) -> Self {
        OutMessage {
            msg_type: msg_type.into(),
            data,
        }
    }

    /// A message with an empty body.
    pub fn empty(msg_type: impl Into<u16>) -> Self {
        OutMessage::new(msg_type, Vec::new())
    }
}
