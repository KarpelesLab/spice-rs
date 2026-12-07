//! vdagent constants, wire enums and the capability bitset
//! (`spice-protocol/spice/vd_agent.h`).

use core::fmt;

/// Value of [`AgentHeader::protocol`](super::AgentHeader::protocol)
/// (`VD_AGENT_PROTOCOL`).
pub const PROTOCOL: u32 = 1;

/// Maximum size of one main-channel `AGENT_DATA` payload
/// (`VD_AGENT_MAX_DATA_SIZE`). Outgoing agent messages are split into chunks
/// of at most this many bytes; each chunk is one `AGENT_DATA` message and
/// costs one client→agent token.
pub const MAX_DATA_SIZE: usize = 2048;

/// Size of the serialized [`AgentHeader`](super::AgentHeader) (`VDAgentMessage`
/// without `data`).
pub const HEADER_SIZE: usize = 20;

/// Default number of server→client agent tokens granted in `AGENT_START` and
/// replenished with `AGENT_TOKEN` (the Go client's
/// `VD_AGENT_SERVER_TOKEN_AMOUNT`; the server's own window,
/// `REDS_AGENT_WINDOW_SIZE`, is also 10).
///
/// One token allows the server to send one main-channel `AGENT_DATA` message
/// (not one agent message: an agent message may span several `AGENT_DATA`
/// messages, and one `AGENT_DATA` may hold several agent messages). See
/// [`ServerTokens`](super::ServerTokens).
pub const SERVER_TOKEN_AMOUNT: u32 = 10;

/// Default cap on the size of one incoming agent message (64 MiB, enough for
/// large clipboard images). See
/// [`AgentReceiver::with_max_message_size`](super::AgentReceiver::with_max_message_size).
pub const DEFAULT_MAX_MESSAGE_SIZE: u32 = 64 * 1024 * 1024;

macro_rules! wire_enum {
    (
        $(#[$m:meta])*
        $name:ident($repr:ty) {
            $( $(#[$cm:meta])* $c:ident = $v:expr => $s:literal, )*
        }
    ) => {
        $(#[$m])*
        #[repr(transparent)]
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
        pub struct $name(pub $repr);

        impl $name {
            $( $(#[$cm])* pub const $c: $name = $name($v); )*

            /// Symbolic name of a known value, `None` for unknown values.
            pub fn name(self) -> Option<&'static str> {
                match self.0 {
                    $( $v => Some($s), )*
                    _ => None,
                }
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self.name() {
                    Some(n) => write!(f, concat!(stringify!($name), "({})"), n),
                    None => write!(f, concat!(stringify!($name), "({})"), self.0),
                }
            }
        }
    };
}

wire_enum! {
    /// Agent message type (`VD_AGENT_*`).
    MessageType(u32) {
        /// Server → agent mouse state.
        MOUSE_STATE = 1 => "MOUSE_STATE",
        /// Client → agent monitor layout.
        MONITORS_CONFIG = 2 => "MONITORS_CONFIG",
        /// Agent → client acknowledgement.
        REPLY = 3 => "REPLY",
        /// Clipboard data (both directions).
        CLIPBOARD = 4 => "CLIPBOARD",
        /// Client → agent display settings.
        DISPLAY_CONFIG = 5 => "DISPLAY_CONFIG",
        /// Capability announcement (both directions).
        ANNOUNCE_CAPABILITIES = 6 => "ANNOUNCE_CAPABILITIES",
        /// Clipboard ownership grab (both directions).
        CLIPBOARD_GRAB = 7 => "CLIPBOARD_GRAB",
        /// Clipboard data request (both directions).
        CLIPBOARD_REQUEST = 8 => "CLIPBOARD_REQUEST",
        /// Clipboard ownership release (both directions).
        CLIPBOARD_RELEASE = 9 => "CLIPBOARD_RELEASE",
        /// File transfer start.
        FILE_XFER_START = 10 => "FILE_XFER_START",
        /// File transfer status.
        FILE_XFER_STATUS = 11 => "FILE_XFER_STATUS",
        /// File transfer data.
        FILE_XFER_DATA = 12 => "FILE_XFER_DATA",
        /// Server → agent: the client went away (empty).
        CLIENT_DISCONNECTED = 13 => "CLIENT_DISCONNECTED",
        /// Client → agent: maximum clipboard size the client accepts.
        MAX_CLIPBOARD = 14 => "MAX_CLIPBOARD",
        /// Audio volume synchronisation.
        AUDIO_VOLUME_SYNC = 15 => "AUDIO_VOLUME_SYNC",
        /// Server → agent graphics device mapping.
        GRAPHICS_DEVICE_INFO = 16 => "GRAPHICS_DEVICE_INFO",
    }
}

wire_enum! {
    /// Agent capability bit index (`VD_AGENT_CAP_*`).
    Capability(u32) {
        /// `VD_AGENT_CAP_MOUSE_STATE`.
        MOUSE_STATE = 0 => "MOUSE_STATE",
        /// `VD_AGENT_CAP_MONITORS_CONFIG`.
        MONITORS_CONFIG = 1 => "MONITORS_CONFIG",
        /// `VD_AGENT_CAP_REPLY`.
        REPLY = 2 => "REPLY",
        /// `VD_AGENT_CAP_CLIPBOARD` (obsolete push clipboard).
        CLIPBOARD = 3 => "CLIPBOARD",
        /// `VD_AGENT_CAP_DISPLAY_CONFIG`.
        DISPLAY_CONFIG = 4 => "DISPLAY_CONFIG",
        /// `VD_AGENT_CAP_CLIPBOARD_BY_DEMAND`: GRAB/REQUEST/CLIPBOARD/RELEASE.
        CLIPBOARD_BY_DEMAND = 5 => "CLIPBOARD_BY_DEMAND",
        /// `VD_AGENT_CAP_CLIPBOARD_SELECTION`: clipboard messages carry a
        /// selection byte + 3 reserved bytes.
        CLIPBOARD_SELECTION = 6 => "CLIPBOARD_SELECTION",
        /// `VD_AGENT_CAP_SPARSE_MONITORS_CONFIG`: 0×0 monitors mean disabled.
        SPARSE_MONITORS_CONFIG = 7 => "SPARSE_MONITORS_CONFIG",
        /// `VD_AGENT_CAP_GUEST_LINEEND_LF`.
        GUEST_LINEEND_LF = 8 => "GUEST_LINEEND_LF",
        /// `VD_AGENT_CAP_GUEST_LINEEND_CRLF`.
        GUEST_LINEEND_CRLF = 9 => "GUEST_LINEEND_CRLF",
        /// `VD_AGENT_CAP_MAX_CLIPBOARD`.
        MAX_CLIPBOARD = 10 => "MAX_CLIPBOARD",
        /// `VD_AGENT_CAP_AUDIO_VOLUME_SYNC`.
        AUDIO_VOLUME_SYNC = 11 => "AUDIO_VOLUME_SYNC",
        /// `VD_AGENT_CAP_MONITORS_CONFIG_POSITION`: honours monitor x/y.
        MONITORS_CONFIG_POSITION = 12 => "MONITORS_CONFIG_POSITION",
        /// `VD_AGENT_CAP_FILE_XFER_DISABLED`: file transfer is disabled.
        FILE_XFER_DISABLED = 13 => "FILE_XFER_DISABLED",
        /// `VD_AGENT_CAP_FILE_XFER_DETAILED_ERRORS`.
        FILE_XFER_DETAILED_ERRORS = 14 => "FILE_XFER_DETAILED_ERRORS",
        /// `VD_AGENT_CAP_GRAPHICS_DEVICE_INFO`.
        GRAPHICS_DEVICE_INFO = 15 => "GRAPHICS_DEVICE_INFO",
        /// `VD_AGENT_CAP_CLIPBOARD_NO_RELEASE_ON_REGRAB`.
        CLIPBOARD_NO_RELEASE_ON_REGRAB = 16 => "CLIPBOARD_NO_RELEASE_ON_REGRAB",
        /// `VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL`: GRAB carries a u32 serial.
        CLIPBOARD_GRAB_SERIAL = 17 => "CLIPBOARD_GRAB_SERIAL",
        /// `VD_AGENT_CAP_MONITORS_PHYSICAL_SIZE`.
        MONITORS_PHYSICAL_SIZE = 18 => "MONITORS_PHYSICAL_SIZE",
    }
}

wire_enum! {
    /// Clipboard selection (`VD_AGENT_CLIPBOARD_SELECTION_*`); a single byte
    /// on the wire.
    ClipboardSelection(u8) {
        /// The regular clipboard (the only one without `CLIPBOARD_SELECTION`).
        CLIPBOARD = 0 => "CLIPBOARD",
        /// X11 PRIMARY selection.
        PRIMARY = 1 => "PRIMARY",
        /// X11 SECONDARY selection.
        SECONDARY = 2 => "SECONDARY",
    }
}

wire_enum! {
    /// Clipboard data format (`VD_AGENT_CLIPBOARD_*`).
    ClipboardFormat(u32) {
        /// No data (used in replies to signal failure).
        NONE = 0 => "NONE",
        /// UTF-8 text.
        UTF8_TEXT = 1 => "UTF8_TEXT",
        /// PNG image.
        IMAGE_PNG = 2 => "IMAGE_PNG",
        /// BMP image.
        IMAGE_BMP = 3 => "IMAGE_BMP",
        /// TIFF image.
        IMAGE_TIFF = 4 => "IMAGE_TIFF",
        /// JPEG image.
        IMAGE_JPG = 5 => "IMAGE_JPG",
        /// NUL-separated phodav path list, first item "copy" or "cut".
        FILE_LIST = 6 => "FILE_LIST",
    }
}

wire_enum! {
    /// File transfer status (`VD_AGENT_FILE_XFER_STATUS_*`).
    FileXferStatus(u32) {
        /// The agent is ready for data.
        CAN_SEND_DATA = 0 => "CAN_SEND_DATA",
        /// The transfer was cancelled.
        CANCELLED = 1 => "CANCELLED",
        /// Generic error (optionally with [`FileXferErrorType`] detail).
        ERROR = 2 => "ERROR",
        /// The file was written completely.
        SUCCESS = 3 => "SUCCESS",
        /// Not enough disk space (optionally with the free space in bytes).
        NOT_ENOUGH_SPACE = 4 => "NOT_ENOUGH_SPACE",
        /// The guest session is locked.
        SESSION_LOCKED = 5 => "SESSION_LOCKED",
        /// No session agent is running.
        VDAGENT_NOT_CONNECTED = 6 => "VDAGENT_NOT_CONNECTED",
        /// File transfer is disabled in the guest.
        DISABLED = 7 => "DISABLED",
    }
}

wire_enum! {
    /// Detailed error domain for [`FileXferStatus::ERROR`]
    /// (`VD_AGENT_FILE_XFER_STATUS_ERROR_*`).
    FileXferErrorType(u8) {
        /// `error_code` is a `G_IO_ERROR_*` value.
        GLIB_IO = 0 => "GLIB_IO",
    }
}

wire_enum! {
    /// `VDAgentReply::error`.
    ReplyError(u32) {
        /// The request succeeded.
        SUCCESS = 1 => "SUCCESS",
        /// The request failed.
        ERROR = 2 => "ERROR",
    }
}

macro_rules! wire_flags {
    (
        $(#[$m:meta])*
        $name:ident {
            $( $(#[$cm:meta])* $c:ident = $v:expr, )*
        }
    ) => {
        $(#[$m])*
        #[repr(transparent)]
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
        pub struct $name(pub u32);

        impl $name {
            $( $(#[$cm])* pub const $c: $name = $name($v); )*

            /// No flag set.
            pub const NONE: $name = $name(0);

            /// Whether all bits of `other` are set.
            pub fn contains(self, other: $name) -> bool {
                self.0 & other.0 == other.0
            }
        }

        impl core::ops::BitOr for $name {
            type Output = $name;
            fn bitor(self, rhs: $name) -> $name {
                $name(self.0 | rhs.0)
            }
        }

        impl core::ops::BitOrAssign for $name {
            fn bitor_assign(&mut self, rhs: $name) {
                self.0 |= rhs.0;
            }
        }
    };
}

wire_flags! {
    /// `VDAgentMonitorsConfig::flags` (`VD_AGENT_CONFIG_MONITORS_FLAG_*`).
    MonitorsConfigFlags {
        /// Monitor x/y positions are meaningful.
        USE_POS = 1 << 0,
        /// Physical sizes follow the monitor array.
        PHYSICAL_SIZE = 1 << 1,
    }
}

wire_flags! {
    /// `VDAgentDisplayConfig::flags` (`VD_AGENT_DISPLAY_CONFIG_FLAG_*`).
    DisplayConfigFlags {
        /// Disable the desktop wallpaper.
        DISABLE_WALLPAPER = 1 << 0,
        /// Disable font smoothing.
        DISABLE_FONT_SMOOTH = 1 << 1,
        /// Disable UI animations.
        DISABLE_ANIMATION = 1 << 2,
        /// Apply `depth`.
        SET_COLOR_DEPTH = 1 << 3,
    }
}

/// Multi-word capability bitset (`uint32_t caps[]` in
/// `VDAgentAnnounceCapabilities`). Bits beyond the stored words read as unset.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Caps {
    words: Vec<u32>,
}

/// Number of capability words sent by this crate (`VD_AGENT_CAPS_SIZE`).
pub const CAPS_WORDS: usize = 1;

/// Words beyond this are ignored when parsing a peer's capabilities: they
/// cannot hold any capability this crate knows about and limiting them keeps
/// the set small.
const MAX_CAPS_WORDS: usize = 64;

impl Caps {
    /// Empty set.
    pub fn new() -> Caps {
        Caps::default()
    }

    /// Build from raw words (as received on the wire). Excess words beyond
    /// an internal limit (64 words = 2048 bits) are dropped.
    pub fn from_words(words: &[u32]) -> Caps {
        let n = words.len().min(MAX_CAPS_WORDS);
        Caps {
            words: words[..n].to_vec(),
        }
    }

    /// Build from a list of capabilities.
    pub fn from_caps(caps: &[Capability]) -> Caps {
        let mut c = Caps::new();
        for &cap in caps {
            c.set(cap);
        }
        c
    }

    /// The capabilities a client built on this crate announces to the agent
    /// (the same set spice-gtk announces).
    pub fn client_default() -> Caps {
        Caps::from_caps(&[
            Capability::MOUSE_STATE,
            Capability::MONITORS_CONFIG,
            Capability::REPLY,
            Capability::DISPLAY_CONFIG,
            Capability::CLIPBOARD_BY_DEMAND,
            Capability::CLIPBOARD_SELECTION,
            Capability::MONITORS_CONFIG_POSITION,
            Capability::FILE_XFER_DETAILED_ERRORS,
            Capability::CLIPBOARD_NO_RELEASE_ON_REGRAB,
            Capability::CLIPBOARD_GRAB_SERIAL,
        ])
    }

    /// Raw words (at least [`CAPS_WORDS`] when serialized).
    pub fn words(&self) -> &[u32] {
        &self.words
    }

    /// Whether `cap` is set.
    pub fn has(&self, cap: Capability) -> bool {
        let w = (cap.0 / 32) as usize;
        self.words
            .get(w)
            .is_some_and(|&v| v & (1u32 << (cap.0 % 32)) != 0)
    }

    /// Set `cap`. Indices that would need more than 64 words are ignored.
    pub fn set(&mut self, cap: Capability) {
        let w = (cap.0 / 32) as usize;
        if w >= MAX_CAPS_WORDS {
            return;
        }
        if self.words.len() <= w {
            self.words.resize(w + 1, 0);
        }
        self.words[w] |= 1u32 << (cap.0 % 32);
    }

    /// Clear `cap`.
    pub fn clear(&mut self, cap: Capability) {
        let w = (cap.0 / 32) as usize;
        if let Some(v) = self.words.get_mut(w) {
            *v &= !(1u32 << (cap.0 % 32));
        }
    }

    /// Capabilities present in both sets. Message formats that depend on a
    /// capability (clipboard selection, grab serial, ...) are used only when
    /// both the client and the agent announced it, so encode/decode take the
    /// intersection.
    pub fn intersection(&self, other: &Caps) -> Caps {
        Caps {
            words: self
                .words
                .iter()
                .zip(other.words.iter())
                .map(|(a, b)| a & b)
                .collect(),
        }
    }
}

impl fmt::Debug for Caps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut l = f.debug_set();
        for (wi, &w) in self.words.iter().enumerate() {
            for b in 0..32u32 {
                if w & (1 << b) != 0 {
                    l.entry(&Capability(wi as u32 * 32 + b));
                }
            }
        }
        l.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_bits() {
        let mut c = Caps::new();
        assert!(!c.has(Capability(40)));
        c.set(Capability(40));
        c.set(Capability::REPLY);
        assert_eq!(c.words(), &[4, 1 << 8]);
        assert!(c.has(Capability(40)));
        c.clear(Capability(40));
        assert!(!c.has(Capability(40)));
        c.set(Capability(u32::MAX));
        assert_eq!(c.words().len(), 2);
        assert!(!c.has(Capability(u32::MAX)));
    }

    #[test]
    fn caps_intersection_and_default() {
        let d = Caps::client_default();
        assert_eq!(d.words(), &[0x3_5077]);
        let agent = Caps::from_words(&[1 << 6 | 1 << 3, 0xffff]);
        let n = d.intersection(&agent);
        assert!(n.has(Capability::CLIPBOARD_SELECTION));
        assert!(!n.has(Capability::CLIPBOARD));
        assert!(!n.has(Capability(33)));
        assert_eq!(Caps::from_words(&[0; 1000]).words().len(), 64);
    }

    #[test]
    fn debug_names() {
        assert_eq!(
            format!("{:?}", MessageType::CLIPBOARD),
            "MessageType(CLIPBOARD)"
        );
        assert_eq!(format!("{:?}", MessageType(99)), "MessageType(99)");
        assert_eq!(
            format!("{:?}", Caps::from_caps(&[Capability::REPLY])),
            "{Capability(REPLY)}"
        );
    }
}
