//! Protocol constants: channel types, message ids, capability bits and the
//! other enumerations from `spice-protocol/spice/{protocol.h,enums.h}` and
//! `spice-common/spice.proto`.
//!
//! Every wire enum is a `#[repr(transparent)]` newtype over its wire integer
//! with associated constants, so values unknown to this crate (from a newer
//! server) round-trip instead of failing to parse.
//!
//! Message ids overlap between channels (101 is `MAIN_MIGRATE_BEGIN`,
//! `DISPLAY_MODE`, `INPUTS_INIT`, ...), so each channel and direction has its
//! own type. Server → client ids are `*Msg`, client → server ids are `*Msgc`.
//! The framing layer ([`header`](super::header)) deals in raw `u16`.

use core::fmt;

/// Defines a wire enum newtype with named associated constants.
macro_rules! wire_enum {
    (
        $(#[$m:meta])*
        $name:ident($ty:ty) {
            $( $(#[$cm:meta])* $c:ident = $v:expr ),* $(,)?
        }
    ) => {
        $(#[$m])*
        #[repr(transparent)]
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
        pub struct $name(pub $ty);

        impl $name {
            $( $(#[$cm])* pub const $c: $name = $name($v); )*

            /// Name of the constant, or `None` for a value this crate does
            /// not know. When several constants share a value the first one
            /// is returned.
            #[allow(unreachable_patterns)]
            pub fn name(self) -> Option<&'static str> {
                match self.0 {
                    $( x if x == $v => Some(stringify!($c)), )*
                    _ => None,
                }
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self.name() {
                    Some(n) => write!(f, concat!(stringify!($name), "::{}"), n),
                    None => write!(f, concat!(stringify!($name), "({})"), self.0),
                }
            }
        }

        impl From<$ty> for $name {
            fn from(v: $ty) -> Self {
                $name(v)
            }
        }

        impl From<$name> for $ty {
            fn from(v: $name) -> Self {
                v.0
            }
        }
    };
}

/// Defines a wire bit-flags newtype with named single-bit constants.
macro_rules! wire_flags {
    (
        $(#[$m:meta])*
        $name:ident($ty:ty) {
            $( $(#[$cm:meta])* $c:ident = $v:expr ),* $(,)?
        }
    ) => {
        $(#[$m])*
        #[repr(transparent)]
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
        pub struct $name(pub $ty);

        impl $name {
            /// No flag set.
            pub const EMPTY: $name = $name(0);
            $( $(#[$cm])* pub const $c: $name = $name($v); )*

            /// `true` if every bit of `other` is set in `self`.
            pub fn contains(self, other: $name) -> bool {
                self.0 & other.0 == other.0
            }

            /// `true` if any bit of `other` is set in `self`.
            pub fn intersects(self, other: $name) -> bool {
                self.0 & other.0 != 0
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

        impl core::ops::BitAnd for $name {
            type Output = $name;
            fn bitand(self, rhs: $name) -> $name {
                $name(self.0 & rhs.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "("))?;
                let mut rest = self.0;
                let mut first = true;
                $(
                    if $v != 0 && rest & $v == $v {
                        if !first {
                            f.write_str(" | ")?;
                        }
                        f.write_str(stringify!($c))?;
                        first = false;
                        rest &= !$v;
                    }
                )*
                if rest != 0 || first {
                    if !first {
                        f.write_str(" | ")?;
                    }
                    write!(f, "{:#x}", rest)?;
                }
                f.write_str(")")
            }
        }

        impl From<$ty> for $name {
            fn from(v: $ty) -> Self {
                $name(v)
            }
        }

        impl From<$name> for $ty {
            fn from(v: $name) -> Self {
                v.0
            }
        }
    };
}

// ---------------------------------------------------------------------------
// Link-level constants
// ---------------------------------------------------------------------------

/// Link magic, `"REDQ"`.
pub const MAGIC: [u8; 4] = *b"REDQ";
/// Protocol major version spoken by this crate.
pub const VERSION_MAJOR: u32 = 2;
/// Protocol minor version spoken by this crate.
pub const VERSION_MINOR: u32 = 2;
/// Maximum password length a SPICE server accepts when it is configured.
pub const MAX_PASSWORD_LENGTH: usize = 60;
/// Size of the server's ticketing RSA key in bits.
pub const TICKET_KEY_PAIR_LENGTH: usize = 1024;
/// Size of the DER `SubjectPublicKeyInfo` in `SpiceLinkReply` (162 bytes).
pub const TICKET_PUBKEY_BYTES: usize = TICKET_KEY_PAIR_LENGTH / 8 + 34;
/// Number of mouse motion messages after which the server sends
/// `INPUTS_MOUSE_MOTION_ACK`.
pub const INPUT_MOTION_ACK_BUNCH: u32 = 4;

wire_enum! {
    /// SPICE channel type (`SPICE_CHANNEL_*`).
    ChannelType(u8) {
        /// Main channel (session control, agent).
        MAIN = 1,
        /// Display channel.
        DISPLAY = 2,
        /// Keyboard and mouse.
        INPUTS = 3,
        /// Cursor channel.
        CURSOR = 4,
        /// Audio playback.
        PLAYBACK = 5,
        /// Audio capture.
        RECORD = 6,
        /// Obsolete tunnel channel.
        TUNNEL = 7,
        /// Smartcard redirection.
        SMARTCARD = 8,
        /// USB redirection.
        USBREDIR = 9,
        /// Generic named port.
        PORT = 10,
        /// WebDAV folder sharing (a port channel).
        WEBDAV = 11,
    }
}

impl fmt::Display for ChannelType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            1 => f.write_str("main"),
            2 => f.write_str("display"),
            3 => f.write_str("inputs"),
            4 => f.write_str("cursor"),
            5 => f.write_str("playback"),
            6 => f.write_str("record"),
            7 => f.write_str("tunnel"),
            8 => f.write_str("smartcard"),
            9 => f.write_str("usbredir"),
            10 => f.write_str("port"),
            11 => f.write_str("webdav"),
            n => write!(f, "channel#{n}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Message ids
// ---------------------------------------------------------------------------

wire_enum! {
    /// Server → client messages common to every channel (`SPICE_MSG_*`).
    BaseMsg(u16) {
        /// Migration start.
        MIGRATE = 1,
        /// Migration data.
        MIGRATE_DATA = 2,
        /// Set the ack window (`generation`, `window`).
        SET_ACK = 3,
        /// Ping (`id`, `timestamp`, padding).
        PING = 4,
        /// Wait for other channels to reach given serials.
        WAIT_FOR_CHANNELS = 5,
        /// The server is about to disconnect.
        DISCONNECTING = 6,
        /// Human-readable notification.
        NOTIFY = 7,
        /// A list of sub-messages (mini-header form).
        LIST = 8,
        /// Last id reserved for common messages.
        BASE_LAST = 100,
    }
}

wire_enum! {
    /// Client → server messages common to every channel (`SPICE_MSGC_*`).
    BaseMsgc(u16) {
        /// Reply to `SET_ACK` (`generation`).
        ACK_SYNC = 1,
        /// One ack-window worth of messages received.
        ACK = 2,
        /// Reply to `PING` (`id`, `timestamp`).
        PONG = 3,
        /// Migration flush mark.
        MIGRATE_FLUSH_MARK = 4,
        /// Migration data.
        MIGRATE_DATA = 5,
        /// The client is disconnecting.
        DISCONNECTING = 6,
    }
}

/// First message id available to channel-specific messages.
pub const MSG_FIRST_AVAIL: u16 = 101;

wire_enum! {
    /// Main channel, server → client (`SPICE_MSG_MAIN_*`).
    MainMsg(u16) {
        /// Semi-seamless migration begin.
        MIGRATE_BEGIN = 101,
        /// Migration cancelled.
        MIGRATE_CANCEL = 102,
        /// Session init.
        INIT = 103,
        /// List of available channels.
        CHANNELS_LIST = 104,
        /// Mouse mode changed.
        MOUSE_MODE = 105,
        /// Multimedia time update.
        MULTI_MEDIA_TIME = 106,
        /// Agent connected.
        AGENT_CONNECTED = 107,
        /// Agent disconnected.
        AGENT_DISCONNECTED = 108,
        /// Agent data.
        AGENT_DATA = 109,
        /// Agent tokens returned.
        AGENT_TOKEN = 110,
        /// Switch host (migration).
        MIGRATE_SWITCH_HOST = 111,
        /// Migration end.
        MIGRATE_END = 112,
        /// VM name.
        NAME = 113,
        /// VM UUID.
        UUID = 114,
        /// Agent connected, with tokens.
        AGENT_CONNECTED_TOKENS = 115,
        /// Seamless migration begin.
        MIGRATE_BEGIN_SEAMLESS = 116,
        /// Seamless migration accepted by destination.
        MIGRATE_DST_SEAMLESS_ACK = 117,
        /// Seamless migration refused by destination.
        MIGRATE_DST_SEAMLESS_NACK = 118,
    }
}

wire_enum! {
    /// Main channel, client → server (`SPICE_MSGC_MAIN_*`).
    MainMsgc(u16) {
        /// Client info (cache size).
        CLIENT_INFO = 101,
        /// Migration target connected.
        MIGRATE_CONNECTED = 102,
        /// Migration target connect error.
        MIGRATE_CONNECT_ERROR = 103,
        /// Ask the server to attach the other channels.
        ATTACH_CHANNELS = 104,
        /// Request a mouse mode.
        MOUSE_MODE_REQUEST = 105,
        /// Start talking to the agent (grant tokens).
        AGENT_START = 106,
        /// Agent data.
        AGENT_DATA = 107,
        /// Return agent tokens.
        AGENT_TOKEN = 108,
        /// Migration end.
        MIGRATE_END = 109,
        /// Seamless migration request to destination.
        MIGRATE_DST_DO_SEAMLESS = 110,
        /// Seamless migration connected.
        MIGRATE_CONNECTED_SEAMLESS = 111,
        /// Quality indicator.
        QUALITY_INDICATOR = 112,
    }
}

wire_enum! {
    /// Display channel, server → client (`SPICE_MSG_DISPLAY_*`).
    DisplayMsg(u16) {
        /// Legacy display mode.
        MODE = 101,
        /// Primary surface ready to be shown.
        MARK = 102,
        /// Reset the display.
        RESET = 103,
        /// Copy bits within a surface.
        COPY_BITS = 104,
        /// Invalidate cached images.
        INVAL_LIST = 105,
        /// Invalidate all cached images.
        INVAL_ALL_PIXMAPS = 106,
        /// Invalidate a cached palette.
        INVAL_PALETTE = 107,
        /// Invalidate all cached palettes.
        INVAL_ALL_PALETTES = 108,
        /// Video stream created.
        STREAM_CREATE = 122,
        /// Video stream frame.
        STREAM_DATA = 123,
        /// Video stream clip changed.
        STREAM_CLIP = 124,
        /// Video stream destroyed.
        STREAM_DESTROY = 125,
        /// All video streams destroyed.
        STREAM_DESTROY_ALL = 126,
        /// Fill.
        DRAW_FILL = 302,
        /// Opaque.
        DRAW_OPAQUE = 303,
        /// Copy.
        DRAW_COPY = 304,
        /// Blend.
        DRAW_BLEND = 305,
        /// Blackness.
        DRAW_BLACKNESS = 306,
        /// Whiteness.
        DRAW_WHITENESS = 307,
        /// Invert.
        DRAW_INVERS = 308,
        /// Ternary raster op.
        DRAW_ROP3 = 309,
        /// Stroke a path.
        DRAW_STROKE = 310,
        /// Draw text.
        DRAW_TEXT = 311,
        /// Transparent blit.
        DRAW_TRANSPARENT = 312,
        /// Alpha blend.
        DRAW_ALPHA_BLEND = 313,
        /// Surface created.
        SURFACE_CREATE = 314,
        /// Surface destroyed.
        SURFACE_DESTROY = 315,
        /// Video stream frame with size and destination.
        STREAM_DATA_SIZED = 316,
        /// Monitors configuration.
        MONITORS_CONFIG = 317,
        /// Render composite.
        DRAW_COMPOSITE = 318,
        /// Activate stream reports.
        STREAM_ACTIVATE_REPORT = 319,
        /// GL scanout (unix fd).
        GL_SCANOUT_UNIX = 320,
        /// GL draw.
        GL_DRAW = 321,
        /// Quality indicator.
        QUALITY_INDICATOR = 322,
        /// GL scanout v2 (unix fds).
        GL_SCANOUT2_UNIX = 323,
    }
}

wire_enum! {
    /// Display channel, client → server (`SPICE_MSGC_DISPLAY_*`).
    DisplayMsgc(u16) {
        /// Cache and GLZ dictionary setup.
        INIT = 101,
        /// Stream report.
        STREAM_REPORT = 102,
        /// Preferred image compression.
        PREFERRED_COMPRESSION = 103,
        /// GL draw done.
        GL_DRAW_DONE = 104,
        /// Preferred video codecs.
        PREFERRED_VIDEO_CODEC_TYPE = 105,
    }
}

wire_enum! {
    /// Inputs channel, server → client (`SPICE_MSG_INPUTS_*`).
    InputsMsg(u16) {
        /// Initial keyboard modifiers.
        INIT = 101,
        /// Keyboard modifiers (LEDs) changed.
        KEY_MODIFIERS = 102,
        /// Mouse motion acknowledged.
        MOUSE_MOTION_ACK = 111,
    }
}

wire_enum! {
    /// Inputs channel, client → server (`SPICE_MSGC_INPUTS_*`).
    InputsMsgc(u16) {
        /// Key press (PC XT scancode).
        KEY_DOWN = 101,
        /// Key release.
        KEY_UP = 102,
        /// Set keyboard modifiers.
        KEY_MODIFIERS = 103,
        /// Raw scancode bytes.
        KEY_SCANCODE = 104,
        /// Relative mouse motion (server mouse mode).
        MOUSE_MOTION = 111,
        /// Absolute mouse position (client mouse mode).
        MOUSE_POSITION = 112,
        /// Mouse button press.
        MOUSE_PRESS = 113,
        /// Mouse button release.
        MOUSE_RELEASE = 114,
    }
}

wire_enum! {
    /// Cursor channel, server → client (`SPICE_MSG_CURSOR_*`).
    CursorMsg(u16) {
        /// Initial cursor state.
        INIT = 101,
        /// Reset.
        RESET = 102,
        /// Set the cursor shape.
        SET = 103,
        /// Move the cursor.
        MOVE = 104,
        /// Hide the cursor.
        HIDE = 105,
        /// Cursor trail.
        TRAIL = 106,
        /// Invalidate one cached cursor.
        INVAL_ONE = 107,
        /// Invalidate all cached cursors.
        INVAL_ALL = 108,
    }
}

wire_enum! {
    /// Playback channel, server → client (`SPICE_MSG_PLAYBACK_*`).
    PlaybackMsg(u16) {
        /// Audio data.
        DATA = 101,
        /// Data mode (raw/opus).
        MODE = 102,
        /// Stream start.
        START = 103,
        /// Stream stop.
        STOP = 104,
        /// Volume.
        VOLUME = 105,
        /// Mute.
        MUTE = 106,
        /// Latency.
        LATENCY = 107,
    }
}

wire_enum! {
    /// Record channel, server → client (`SPICE_MSG_RECORD_*`).
    RecordMsg(u16) {
        /// Start recording.
        START = 101,
        /// Stop recording.
        STOP = 102,
        /// Volume.
        VOLUME = 103,
        /// Mute.
        MUTE = 104,
    }
}

wire_enum! {
    /// Record channel, client → server (`SPICE_MSGC_RECORD_*`).
    RecordMsgc(u16) {
        /// Audio data.
        DATA = 101,
        /// Data mode.
        MODE = 102,
        /// Start mark.
        START_MARK = 103,
    }
}

wire_enum! {
    /// Smartcard channel, server → client (`SPICE_MSG_SMARTCARD_*`).
    SmartcardMsg(u16) {
        /// VSC data.
        DATA = 101,
    }
}

wire_enum! {
    /// Smartcard channel, client → server (`SPICE_MSGC_SMARTCARD_*`).
    SmartcardMsgc(u16) {
        /// VSC data.
        DATA = 101,
    }
}

wire_enum! {
    /// SpiceVMC-based channels (usbredir, port, webdav), server → client
    /// (`SPICE_MSG_SPICEVMC_*`).
    SpicevmcMsg(u16) {
        /// Raw data.
        DATA = 101,
        /// Compressed data.
        COMPRESSED_DATA = 102,
    }
}

wire_enum! {
    /// SpiceVMC-based channels, client → server (`SPICE_MSGC_SPICEVMC_*`).
    SpicevmcMsgc(u16) {
        /// Raw data.
        DATA = 101,
        /// Compressed data.
        COMPRESSED_DATA = 102,
    }
}

wire_enum! {
    /// Port channel, server → client (`SPICE_MSG_PORT_*`). Port channels
    /// also carry the [`SpicevmcMsg`] messages.
    PortMsg(u16) {
        /// Port name and open state.
        INIT = 201,
        /// Port event.
        EVENT = 202,
    }
}

wire_enum! {
    /// Port channel, client → server (`SPICE_MSGC_PORT_*`).
    PortMsgc(u16) {
        /// Port event.
        EVENT = 201,
    }
}

// ---------------------------------------------------------------------------
// Capabilities (bit numbers)
// ---------------------------------------------------------------------------

wire_enum! {
    /// Common capability bits (`SPICE_COMMON_CAP_*`), shared by all channels.
    /// Also used as the auth mechanism value sent after the link reply.
    CommonCap(u32) {
        /// The client will send `SpiceLinkAuthMechanism` before auth.
        PROTOCOL_AUTH_SELECTION = 0,
        /// RSA ticket authentication.
        AUTH_SPICE = 1,
        /// SASL authentication.
        AUTH_SASL = 2,
        /// Mini data header (no serial, no sub-list).
        MINI_HEADER = 3,
    }
}

wire_enum! {
    /// Main channel capability bits (`SPICE_MAIN_CAP_*`).
    MainCap(u32) {
        /// Semi-seamless migration.
        SEMI_SEAMLESS_MIGRATE = 0,
        /// `MAIN_NAME` / `MAIN_UUID`.
        NAME_AND_UUID = 1,
        /// `MAIN_AGENT_CONNECTED_TOKENS`.
        AGENT_CONNECTED_TOKENS = 2,
        /// Seamless migration.
        SEAMLESS_MIGRATE = 3,
    }
}

wire_enum! {
    /// Display channel capability bits (`SPICE_DISPLAY_CAP_*`).
    DisplayCap(u32) {
        /// `STREAM_DATA_SIZED`.
        SIZED_STREAM = 0,
        /// `MONITORS_CONFIG`.
        MONITORS_CONFIG = 1,
        /// `DRAW_COMPOSITE`.
        COMPOSITE = 2,
        /// A8 surfaces.
        A8_SURFACE = 3,
        /// Stream reports.
        STREAM_REPORT = 4,
        /// LZ4 image compression.
        LZ4_COMPRESSION = 5,
        /// `PREFERRED_COMPRESSION`.
        PREF_COMPRESSION = 6,
        /// GL scanout.
        GL_SCANOUT = 7,
        /// Multiple video codecs.
        MULTI_CODEC = 8,
        /// MJPEG video.
        CODEC_MJPEG = 9,
        /// VP8 video.
        CODEC_VP8 = 10,
        /// H.264 video.
        CODEC_H264 = 11,
        /// `PREFERRED_VIDEO_CODEC_TYPE`.
        PREF_VIDEO_CODEC_TYPE = 12,
        /// VP9 video.
        CODEC_VP9 = 13,
        /// H.265 video.
        CODEC_H265 = 14,
        /// GL scanout v2.
        GL_SCANOUT2 = 15,
    }
}

wire_enum! {
    /// Inputs channel capability bits (`SPICE_INPUTS_CAP_*`).
    InputsCap(u32) {
        /// `KEY_SCANCODE` message.
        KEY_SCANCODE = 0,
    }
}

wire_enum! {
    /// Playback channel capability bits (`SPICE_PLAYBACK_CAP_*`).
    PlaybackCap(u32) {
        /// CELT 0.5.1 (deprecated).
        CELT_0_5_1 = 0,
        /// Volume messages.
        VOLUME = 1,
        /// Latency messages.
        LATENCY = 2,
        /// Opus.
        OPUS = 3,
    }
}

wire_enum! {
    /// Record channel capability bits (`SPICE_RECORD_CAP_*`).
    RecordCap(u32) {
        /// CELT 0.5.1 (deprecated).
        CELT_0_5_1 = 0,
        /// Volume messages.
        VOLUME = 1,
        /// Opus.
        OPUS = 2,
    }
}

wire_enum! {
    /// Cursor channel capability bits. The protocol currently defines none;
    /// the type exists so cursor caps can be named once some are added.
    CursorCap(u32) {}
}

wire_enum! {
    /// SpiceVMC channel capability bits (`SPICE_SPICEVMC_CAP_*`).
    SpicevmcCap(u32) {
        /// LZ4-compressed data messages.
        DATA_COMPRESS_LZ4 = 0,
    }
}

/// Upper bound on the number of 32-bit capability words accepted or built
/// (the reference server rejects more than 1024).
pub const MAX_CAPS_WORDS: usize = 1024;

/// A capability bitset as exchanged during the link (`u32` words, bit `n`
/// lives in word `n / 32`).
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Caps(Vec<u32>);

impl Caps {
    /// An empty set.
    pub fn new() -> Self {
        Caps(Vec::new())
    }

    /// Builds a set from raw words as received on the wire.
    pub fn from_words(words: Vec<u32>) -> Self {
        Caps(words)
    }

    /// Builds a set from a list of bit numbers.
    pub fn from_bits<I, B>(bits: I) -> Self
    where
        I: IntoIterator<Item = B>,
        B: Into<u32>,
    {
        let mut c = Caps::new();
        for b in bits {
            c.set(b);
        }
        c
    }

    /// Sets bit `bit`. Bits at or above `32 * MAX_CAPS_WORDS` are ignored.
    pub fn set(&mut self, bit: impl Into<u32>) -> &mut Self {
        let bit = bit.into() as usize;
        let word = bit / 32;
        if word < MAX_CAPS_WORDS {
            if self.0.len() <= word {
                self.0.resize(word + 1, 0);
            }
            self.0[word] |= 1 << (bit % 32);
        }
        self
    }

    /// Clears bit `bit`.
    pub fn clear(&mut self, bit: impl Into<u32>) -> &mut Self {
        let bit = bit.into() as usize;
        if let Some(w) = self.0.get_mut(bit / 32) {
            *w &= !(1 << (bit % 32));
        }
        self
    }

    /// `true` if bit `bit` is set.
    pub fn test(&self, bit: impl Into<u32>) -> bool {
        let bit = bit.into() as usize;
        self.0
            .get(bit / 32)
            .is_some_and(|w| w & (1 << (bit % 32)) != 0)
    }

    /// The set of bits present in both `self` and `other`, across **all**
    /// words. Trailing zero words are trimmed.
    pub fn intersect(&self, other: &Caps) -> Caps {
        let mut v: Vec<u32> = self.0.iter().zip(&other.0).map(|(a, b)| a & b).collect();
        while v.last() == Some(&0) {
            v.pop();
        }
        Caps(v)
    }

    /// The raw words.
    pub fn words(&self) -> &[u32] {
        &self.0
    }

    /// `true` if no bit is set.
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }

    /// Iterates over the set bit numbers in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().enumerate().flat_map(|(i, &w)| {
            (0..32u32)
                .filter(move |b| w & (1 << b) != 0)
                .map(move |b| i as u32 * 32 + b)
        })
    }
}

impl fmt::Debug for Caps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

// ---------------------------------------------------------------------------
// Other enums and flags
// ---------------------------------------------------------------------------

wire_enum! {
    /// `SpiceWarnCode`.
    WarnCode(u32) {
        /// General warning.
        GENERAL = 0,
    }
}

wire_enum! {
    /// `SpiceInfoCode`.
    InfoCode(u32) {
        /// General information.
        GENERAL = 0,
    }
}

wire_flags! {
    /// `SpiceMigrateFlags`.
    MigrateFlags(u32) {
        /// The client must flush before migrating.
        NEED_FLUSH = 1 << 0,
        /// Migration data will be transferred.
        NEED_DATA_TRANSFER = 1 << 1,
    }
}

wire_flags! {
    /// `SpiceCompositeFlags` (operator in the low 8 bits, then filters,
    /// repeat modes and option bits).
    CompositeFlags(u32) {
        /// Operator bit 0.
        OP0 = 1 << 0,
        /// Operator bit 1.
        OP1 = 1 << 1,
        /// Operator bit 2.
        OP2 = 1 << 2,
        /// Operator bit 3.
        OP3 = 1 << 3,
        /// Operator bit 4.
        OP4 = 1 << 4,
        /// Operator bit 5.
        OP5 = 1 << 5,
        /// Operator bit 6.
        OP6 = 1 << 6,
        /// Operator bit 7.
        OP7 = 1 << 7,
        /// Source filter bit 0.
        SRC_FILTER0 = 1 << 8,
        /// Source filter bit 1.
        SRC_FILTER1 = 1 << 9,
        /// Source filter bit 2.
        SRC_FILTER2 = 1 << 10,
        /// Mask filter bit 0.
        MASK_FILTER0 = 1 << 11,
        /// Mask filter bit 1 (misspelt `FITLER1` upstream).
        MASK_FILTER1 = 1 << 12,
        /// Mask filter bit 2.
        MASK_FILTER2 = 1 << 13,
        /// Source repeat bit 0.
        SRC_REPEAT0 = 1 << 14,
        /// Source repeat bit 1.
        SRC_REPEAT1 = 1 << 15,
        /// Mask repeat bit 0.
        MASK_REPEAT0 = 1 << 16,
        /// Mask repeat bit 1.
        MASK_REPEAT1 = 1 << 17,
        /// Component alpha.
        COMPONENT_ALPHA = 1 << 18,
        /// A mask image follows.
        HAS_MASK = 1 << 19,
        /// A source transform follows.
        HAS_SRC_TRANSFORM = 1 << 20,
        /// A mask transform follows.
        HAS_MASK_TRANSFORM = 1 << 21,
        /// Treat the source as opaque.
        SOURCE_OPAQUE = 1 << 22,
        /// Treat the mask as opaque.
        MASK_OPAQUE = 1 << 23,
        /// Treat the destination as opaque.
        DEST_OPAQUE = 1 << 24,
    }
}

wire_enum! {
    /// `SpiceNotifySeverity`.
    NotifySeverity(u32) {
        /// Information.
        INFO = 0,
        /// Warning.
        WARN = 1,
        /// Error.
        ERROR = 2,
    }
}

wire_enum! {
    /// `SpiceNotifyVisibility`.
    NotifyVisibility(u32) {
        /// Low.
        LOW = 0,
        /// Medium.
        MEDIUM = 1,
        /// High.
        HIGH = 2,
    }
}

wire_flags! {
    /// `SpiceMouseMode`. A flags16 on the wire in `MOUSE_MODE` /
    /// `MOUSE_MODE_REQUEST`, a `u32` in `MAIN_INIT`; held as `u32` here.
    MouseMode(u32) {
        /// Server mouse mode (relative motion).
        SERVER = 1 << 0,
        /// Client mouse mode (absolute position).
        CLIENT = 1 << 1,
    }
}

wire_enum! {
    /// `SpiceDataCompressionType`.
    DataCompressionType(u8) {
        /// Uncompressed.
        NONE = 0,
        /// LZ4.
        LZ4 = 1,
    }
}

wire_enum! {
    /// `SpiceClipType`.
    ClipType(u8) {
        /// No clipping.
        NONE = 0,
        /// A list of rectangles.
        RECTS = 1,
    }
}

wire_flags! {
    /// `SpicePathFlags`.
    PathFlags(u8) {
        /// Segment begins a sub-path.
        BEGIN = 1 << 0,
        /// Segment ends a sub-path.
        END = 1 << 1,
        /// Close the sub-path.
        CLOSE = 1 << 3,
        /// Points are Bézier control points.
        BEZIER = 1 << 4,
    }
}

wire_enum! {
    /// `SpiceVideoCodecType`.
    VideoCodecType(u8) {
        /// Motion JPEG.
        MJPEG = 1,
        /// VP8.
        VP8 = 2,
        /// H.264.
        H264 = 3,
        /// VP9.
        VP9 = 4,
        /// H.265.
        H265 = 5,
    }
}

wire_flags! {
    /// `SpiceStreamFlags`.
    StreamFlags(u8) {
        /// Frames are top-down.
        TOP_DOWN = 1 << 0,
    }
}

wire_enum! {
    /// `SpiceBrushType`.
    BrushType(u8) {
        /// No brush.
        NONE = 0,
        /// Solid colour.
        SOLID = 1,
        /// Image pattern.
        PATTERN = 2,
    }
}

wire_flags! {
    /// `SpiceMaskFlags`.
    MaskFlags(u8) {
        /// Invert the mask.
        INVERS = 1 << 0,
    }
}

wire_enum! {
    /// `SpiceImageType`.
    ImageType(u8) {
        /// Uncompressed bitmap.
        BITMAP = 0,
        /// QUIC.
        QUIC = 1,
        /// Reserved.
        RESERVED = 2,
        /// LZ, palette.
        LZ_PLT = 100,
        /// LZ, RGB.
        LZ_RGB = 101,
        /// GLZ, RGB.
        GLZ_RGB = 102,
        /// From the image cache.
        FROM_CACHE = 103,
        /// From another surface.
        SURFACE = 104,
        /// JPEG.
        JPEG = 105,
        /// From the image cache, lossless only.
        FROM_CACHE_LOSSLESS = 106,
        /// Zlib-wrapped GLZ.
        ZLIB_GLZ_RGB = 107,
        /// JPEG with LZ alpha plane.
        JPEG_ALPHA = 108,
        /// LZ4.
        LZ4 = 109,
    }
}

wire_enum! {
    /// `SpiceImageCompression` (for `PREFERRED_COMPRESSION`).
    ImageCompression(u8) {
        /// Invalid.
        INVALID = 0,
        /// No compression.
        OFF = 1,
        /// Automatic, GLZ.
        AUTO_GLZ = 2,
        /// Automatic, LZ.
        AUTO_LZ = 3,
        /// QUIC.
        QUIC = 4,
        /// GLZ.
        GLZ = 5,
        /// LZ.
        LZ = 6,
        /// LZ4.
        LZ4 = 7,
    }
}

wire_flags! {
    /// `SpiceImageFlags`.
    ImageFlags(u8) {
        /// Store in the image cache.
        CACHE_ME = 1 << 0,
        /// High bits set.
        HIGH_BITS_SET = 1 << 1,
        /// Replace an existing cache entry.
        CACHE_REPLACE_ME = 1 << 2,
    }
}

wire_enum! {
    /// `SpiceBitmapFmt`.
    BitmapFmt(u8) {
        /// Invalid.
        INVALID = 0,
        /// 1 bpp, LSB first.
        BIT1_LE = 1,
        /// 1 bpp, MSB first.
        BIT1_BE = 2,
        /// 4 bpp, low nibble first.
        BIT4_LE = 3,
        /// 4 bpp, high nibble first.
        BIT4_BE = 4,
        /// 8 bpp indexed.
        BIT8 = 5,
        /// 16 bpp (x555).
        BIT16 = 6,
        /// 24 bpp (BGR).
        BIT24 = 7,
        /// 32 bpp (BGRX).
        BIT32 = 8,
        /// 32 bpp with alpha (BGRA).
        RGBA = 9,
        /// 8-bit alpha only.
        BIT8_A = 10,
    }
}

wire_flags! {
    /// `SpiceBitmapFlags`.
    BitmapFlags(u8) {
        /// Store the palette in the cache.
        PAL_CACHE_ME = 1 << 0,
        /// Palette comes from the cache.
        PAL_FROM_CACHE = 1 << 1,
        /// Rows are top-down.
        TOP_DOWN = 1 << 2,
    }
}

wire_flags! {
    /// `SpiceJpegAlphaFlags`.
    JpegAlphaFlags(u8) {
        /// Rows are top-down.
        TOP_DOWN = 1 << 0,
    }
}

wire_enum! {
    /// `SpiceImageScaleMode`.
    ImageScaleMode(u8) {
        /// Bilinear interpolation.
        INTERPOLATE = 0,
        /// Nearest neighbour.
        NEAREST = 1,
    }
}

wire_flags! {
    /// `SpiceRopd` raster operation descriptor.
    Ropd(u16) {
        /// Invert the source.
        INVERS_SRC = 1 << 0,
        /// Invert the brush.
        INVERS_BRUSH = 1 << 1,
        /// Invert the destination.
        INVERS_DEST = 1 << 2,
        /// Put.
        OP_PUT = 1 << 3,
        /// Or.
        OP_OR = 1 << 4,
        /// And.
        OP_AND = 1 << 5,
        /// Xor.
        OP_XOR = 1 << 6,
        /// Blackness.
        OP_BLACKNESS = 1 << 7,
        /// Whiteness.
        OP_WHITENESS = 1 << 8,
        /// Invert.
        OP_INVERS = 1 << 9,
        /// Invert the result.
        INVERS_RES = 1 << 10,
    }
}

wire_flags! {
    /// `SpiceLineFlags`.
    LineFlags(u8) {
        /// Start with a gap.
        START_WITH_GAP = 1 << 2,
        /// Styled line.
        STYLED = 1 << 3,
    }
}

wire_flags! {
    /// `SpiceStringFlags`.
    StringFlags(u8) {
        /// 1-bit glyphs.
        RASTER_A1 = 1 << 0,
        /// 4-bit glyphs.
        RASTER_A4 = 1 << 1,
        /// 8-bit glyphs.
        RASTER_A8 = 1 << 2,
        /// Glyph rows are top-down.
        RASTER_TOP_DOWN = 1 << 3,
    }
}

wire_flags! {
    /// `SpiceSurfaceFlags`.
    SurfaceFlags(u32) {
        /// Primary surface.
        PRIMARY = 1 << 0,
        /// Surface will be fully streamed.
        STREAMING_MODE = 1 << 1,
    }
}

wire_enum! {
    /// `SpiceSurfaceFmt`.
    SurfaceFmt(u32) {
        /// Invalid.
        INVALID = 0,
        /// 1-bit alpha.
        FMT_1_A = 1,
        /// 8-bit alpha.
        FMT_8_A = 8,
        /// 16-bit x555.
        FMT_16_555 = 16,
        /// 32-bit xRGB.
        FMT_32_XRGB = 32,
        /// 16-bit 565.
        FMT_16_565 = 80,
        /// 32-bit ARGB.
        FMT_32_ARGB = 96,
    }
}

wire_flags! {
    /// `SpiceAlphaFlags`.
    AlphaFlags(u8) {
        /// Destination has alpha.
        DEST_HAS_ALPHA = 1 << 0,
        /// Source surface has alpha.
        SRC_SURFACE_HAS_ALPHA = 1 << 1,
    }
}

wire_enum! {
    /// `SpiceResourceType`.
    ResourceType(u8) {
        /// Invalid.
        INVALID = 0,
        /// Pixmap (image cache entry).
        PIXMAP = 1,
    }
}

wire_flags! {
    /// `SpiceGlScanoutFlags`.
    GlScanoutFlags(u32) {
        /// Y=0 is the top row.
        Y0TOP = 1 << 0,
    }
}

wire_flags! {
    /// `SpiceKeyboardModifierFlags`.
    KeyboardModifierFlags(u16) {
        /// Scroll lock.
        SCROLL_LOCK = 1 << 0,
        /// Num lock.
        NUM_LOCK = 1 << 1,
        /// Caps lock.
        CAPS_LOCK = 1 << 2,
    }
}

wire_enum! {
    /// `SpiceMouseButton`.
    MouseButton(u8) {
        /// Invalid.
        INVALID = 0,
        /// Left.
        LEFT = 1,
        /// Middle.
        MIDDLE = 2,
        /// Right.
        RIGHT = 3,
        /// Wheel up.
        UP = 4,
        /// Wheel down.
        DOWN = 5,
        /// Side.
        SIDE = 6,
        /// Extra.
        EXTRA = 7,
    }
}

wire_flags! {
    /// `SpiceMouseButtonMask`.
    MouseButtonMask(u16) {
        /// Left.
        LEFT = 1 << 0,
        /// Middle.
        MIDDLE = 1 << 1,
        /// Right.
        RIGHT = 1 << 2,
        /// Wheel up.
        UP = 1 << 3,
        /// Wheel down.
        DOWN = 1 << 4,
        /// Side.
        SIDE = 1 << 5,
        /// Extra.
        EXTRA = 1 << 6,
    }
}

wire_enum! {
    /// `SpiceCursorType`.
    CursorType(u8) {
        /// 32-bit ARGB.
        ALPHA = 0,
        /// Monochrome AND/XOR masks.
        MONO = 1,
        /// 4-bit palette.
        COLOR4 = 2,
        /// 8-bit palette.
        COLOR8 = 3,
        /// 16-bit.
        COLOR16 = 4,
        /// 24-bit.
        COLOR24 = 5,
        /// 32-bit.
        COLOR32 = 6,
    }
}

wire_flags! {
    /// `SpiceCursorFlags`.
    CursorFlags(u16) {
        /// No cursor (hidden); no header follows.
        NONE = 1 << 0,
        /// Store in the cursor cache.
        CACHE_ME = 1 << 1,
        /// Comes from the cursor cache.
        FROM_CACHE = 1 << 2,
    }
}

wire_enum! {
    /// `SpiceAudioDataMode`.
    AudioDataMode(u16) {
        /// Invalid.
        INVALID = 0,
        /// Raw PCM.
        RAW = 1,
        /// CELT 0.5.1 (deprecated).
        CELT_0_5_1 = 2,
        /// Opus.
        OPUS = 3,
    }
}

wire_enum! {
    /// `SpiceAudioFmt`.
    AudioFmt(u16) {
        /// Invalid.
        INVALID = 0,
        /// Signed 16-bit little-endian.
        S16 = 1,
    }
}

wire_enum! {
    /// Port channel events (`SPICE_PORT_EVENT_*`).
    PortEvent(u8) {
        /// Port opened.
        OPENED = 0,
        /// Port closed.
        CLOSED = 1,
        /// Break.
        BREAK = 2,
    }
}

wire_enum! {
    /// `SpiceVscMessageType` (smartcard).
    VscMessageType(u32) {
        /// Init.
        INIT = 1,
        /// Error.
        ERROR = 2,
        /// Reader added.
        READER_ADD = 3,
        /// Reader removed.
        READER_REMOVE = 4,
        /// ATR.
        ATR = 5,
        /// Card removed.
        CARD_REMOVE = 6,
        /// APDU.
        APDU = 7,
        /// Flush.
        FLUSH = 8,
        /// Flush complete.
        FLUSH_COMPLETE = 9,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_names_and_unknown_values() {
        assert_eq!(ChannelType::DISPLAY.0, 2);
        assert_eq!(format!("{:?}", ChannelType::WEBDAV), "ChannelType::WEBDAV");
        assert_eq!(format!("{:?}", ChannelType(42)), "ChannelType(42)");
        assert_eq!(ChannelType(42).to_string(), "channel#42");
        assert_eq!(DisplayMsg::DRAW_FILL.0, 302);
        assert_eq!(DisplayMsg::GL_SCANOUT2_UNIX.0, 323);
        assert_eq!(MainMsg::MIGRATE_DST_SEAMLESS_NACK.0, 118);
        assert_eq!(MainMsgc::QUALITY_INDICATOR.0, 112);
        assert_eq!(InputsMsgc::MOUSE_RELEASE.0, 114);
        assert_eq!(PortMsg::EVENT.0, 202);
        assert_eq!(SurfaceFmt::FMT_32_ARGB.name(), Some("FMT_32_ARGB"));
        assert_eq!(TICKET_PUBKEY_BYTES, 162);
    }

    #[test]
    fn flags_debug() {
        let r = Ropd::OP_PUT | Ropd::INVERS_SRC;
        assert!(r.contains(Ropd::OP_PUT));
        assert!(!r.contains(Ropd::OP_XOR));
        assert_eq!(format!("{r:?}"), "Ropd(INVERS_SRC | OP_PUT)");
        assert_eq!(format!("{:?}", Ropd(0x8000)), "Ropd(0x8000)");
        assert_eq!(format!("{:?}", Ropd::EMPTY), "Ropd(0x0)");
    }

    #[test]
    fn caps_bitset() {
        let mut c = Caps::from_bits([CommonCap::AUTH_SPICE, CommonCap::MINI_HEADER]);
        assert_eq!(c.words(), &[0b1010]);
        c.set(40u32);
        assert_eq!(c.words(), &[0b1010, 1 << 8]);
        assert!(c.test(40u32));
        assert!(!c.test(41u32));
        assert!(!c.test(10_000u32));
        assert_eq!(c.iter().collect::<Vec<_>>(), vec![1, 3, 40]);

        // Intersection covers every word, not just word 0.
        let other = Caps::from_words(vec![0b0010, 1 << 8, 0xffff]);
        let i = c.intersect(&other);
        assert_eq!(i.words(), &[0b0010, 1 << 8]);

        let none = Caps::from_words(vec![0, 0]);
        assert_eq!(c.intersect(&none).words(), &[] as &[u32]);
        assert!(none.is_empty());

        c.clear(40u32);
        assert!(!c.test(40u32));

        // Absurd bit numbers do not allocate.
        let mut big = Caps::new();
        big.set(u32::MAX);
        assert!(big.words().is_empty());
    }
}
