//! vdagent protocol (carried in main-channel `AGENT_DATA`): message framing,
//! chunking/reassembly, capabilities, clipboard, monitor config, file transfer.
//!
//! Everything here is sans-I/O: the main channel feeds received `AGENT_DATA`
//! payloads to an [`AgentReceiver`], decodes the reassembled messages into
//! [`AgentMessage`]s, and sends whatever [`AgentSender::next_chunk`] yields
//! (one `AGENT_DATA` per chunk, gated by agent tokens). [`ServerTokens`]
//! tells it when to send `AGENT_TOKEN`. [`ClipboardState`] and
//! [`FileXferManager`] are optional helpers on top.
//!
//! Capability-dependent layouts (clipboard selection byte, grab serial,
//! monitor position) are chosen from the *negotiated* caps:
//! `Caps::client_default().intersection(&agent_caps)`.

mod clipboard;
mod file_xfer;
mod message;
mod stream;
mod types;

pub use clipboard::{ClipboardEvent, ClipboardState, RequestId};
pub use file_xfer::{
    FILE_XFER_CHUNK_SIZE, FileXferError, FileXferEvent, FileXferManager, file_xfer_keyfile,
    parse_file_xfer_keyfile,
};
pub use message::{
    AgentHeader, AgentMessage, DeviceDisplayInfo, FileXferDetail, MonConfig, MonitorMm,
    MonitorsConfig,
};
pub use stream::{AgentReceiver, AgentSender, RawAgentMessage, ServerTokens};
pub use types::{
    CAPS_WORDS, Capability, Caps, ClipboardFormat, ClipboardSelection, DEFAULT_MAX_MESSAGE_SIZE,
    DisplayConfigFlags, FileXferErrorType, FileXferStatus, HEADER_SIZE, MAX_DATA_SIZE, MessageType,
    MonitorsConfigFlags, PROTOCOL, ReplyError, SERVER_TOKEN_AMOUNT,
};
