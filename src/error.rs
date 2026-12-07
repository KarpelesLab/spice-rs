//! Crate-wide error type.

use core::fmt;
use std::io;

/// Result alias used throughout the crate.
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// A `SpiceLinkErr` code returned by the server during the link handshake
/// (or as the 4-byte authentication result).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkError(pub u32);

impl LinkError {
    /// Success.
    pub const OK: LinkError = LinkError(0);
    /// Generic error.
    pub const ERROR: LinkError = LinkError(1);
    /// Bad magic.
    pub const INVALID_MAGIC: LinkError = LinkError(2);
    /// Malformed data.
    pub const INVALID_DATA: LinkError = LinkError(3);
    /// Protocol version mismatch.
    pub const VERSION_MISMATCH: LinkError = LinkError(4);
    /// Channel requires TLS.
    pub const NEED_SECURED: LinkError = LinkError(5);
    /// Channel requires plain connection.
    pub const NEED_UNSECURED: LinkError = LinkError(6);
    /// Authentication failed.
    pub const PERMISSION_DENIED: LinkError = LinkError(7);
    /// Unknown connection (session) id.
    pub const BAD_CONNECTION_ID: LinkError = LinkError(8);
    /// Channel not available.
    pub const CHANNEL_NOT_AVAILABLE: LinkError = LinkError(9);

    fn name(self) -> Option<&'static str> {
        Some(match self.0 {
            0 => "ok",
            1 => "error",
            2 => "invalid magic",
            3 => "invalid data",
            4 => "version mismatch",
            5 => "need secured",
            6 => "need unsecured",
            7 => "permission denied",
            8 => "bad connection id",
            9 => "channel not available",
            _ => return None,
        })
    }
}

impl fmt::Debug for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(n) => write!(f, "LinkError({n})"),
            None => write!(f, "LinkError({})", self.0),
        }
    }
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(n) => f.write_str(n),
            None => write!(f, "link error {}", self.0),
        }
    }
}

/// Errors returned by this crate.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Transport I/O failure.
    Io(io::Error),
    /// The server rejected the link or authentication.
    Link(LinkError),
    /// Authentication could not be performed (bad server key, password too long, ...).
    Auth(String),
    /// The peer sent something that violates the protocol (truncated, out of bounds, ...).
    Protocol(String),
    /// An image/audio/video payload could not be decoded.
    Codec(String),
    /// The feature or encoding is valid SPICE but not supported by this crate.
    Unsupported(String),
    /// The connection or channel is closed.
    Closed,
    /// An operation timed out.
    Timeout,
}

impl Error {
    /// Shorthand for [`Error::Protocol`].
    pub fn protocol(msg: impl Into<String>) -> Self {
        Error::Protocol(msg.into())
    }
    /// Shorthand for [`Error::Codec`].
    pub fn codec(msg: impl Into<String>) -> Self {
        Error::Codec(msg.into())
    }
    /// Shorthand for [`Error::Unsupported`].
    pub fn unsupported(msg: impl Into<String>) -> Self {
        Error::Unsupported(msg.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "spice: i/o error: {e}"),
            Error::Link(e) => write!(f, "spice: link error: {e}"),
            Error::Auth(m) => write!(f, "spice: authentication: {m}"),
            Error::Protocol(m) => write!(f, "spice: protocol error: {m}"),
            Error::Codec(m) => write!(f, "spice: decode error: {m}"),
            Error::Unsupported(m) => write!(f, "spice: unsupported: {m}"),
            Error::Closed => f.write_str("spice: connection closed"),
            Error::Timeout => f.write_str("spice: timed out"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<LinkError> for Error {
    fn from(e: LinkError) -> Self {
        Error::Link(e)
    }
}
