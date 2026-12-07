//! `VDAgentMessage` header and typed agent message payloads.

use super::types::*;
use crate::{Error, Result};

/// The 20-byte `VDAgentMessage` header that precedes every agent message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentHeader {
    /// Must be [`PROTOCOL`].
    pub protocol: u32,
    /// Message type.
    pub msg_type: MessageType,
    /// Opaque value (0 in practice).
    pub opaque: u64,
    /// Size of the payload that follows.
    pub size: u32,
}

impl AgentHeader {
    /// Serialize (little-endian).
    pub fn to_bytes(&self) -> [u8; HEADER_SIZE] {
        let mut b = [0u8; HEADER_SIZE];
        b[0..4].copy_from_slice(&self.protocol.to_le_bytes());
        b[4..8].copy_from_slice(&self.msg_type.0.to_le_bytes());
        b[8..16].copy_from_slice(&self.opaque.to_le_bytes());
        b[16..20].copy_from_slice(&self.size.to_le_bytes());
        b
    }

    /// Parse from exactly [`HEADER_SIZE`] bytes.
    pub fn from_bytes(b: &[u8; HEADER_SIZE]) -> AgentHeader {
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let mut op = [0u8; 8];
        op.copy_from_slice(&b[8..16]);
        AgentHeader {
            protocol: u32_at(0),
            msg_type: MessageType(u32_at(4)),
            opaque: u64::from_le_bytes(op),
            size: u32_at(16),
        }
    }
}

/// One monitor of a [`MonitorsConfig`] (`VDAgentMonConfig`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonConfig {
    /// Width in pixels (0 with height 0 = disabled, needs `SPARSE_MONITORS_CONFIG`).
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Colour depth in bits per pixel (usually 32).
    pub depth: u32,
    /// X position (used with [`MonitorsConfigFlags::USE_POS`]).
    pub x: i32,
    /// Y position (used with [`MonitorsConfigFlags::USE_POS`]).
    pub y: i32,
}

/// Physical monitor size in millimetres (`VDAgentMonitorMM`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonitorMm {
    /// Height in mm.
    pub height: u16,
    /// Width in mm.
    pub width: u16,
}

/// `VDAgentMonitorsConfig`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MonitorsConfig {
    /// Flags. When encoding, `USE_POS` is dropped unless
    /// `MONITORS_CONFIG_POSITION` is negotiated and `PHYSICAL_SIZE` (with the
    /// sizes) unless `MONITORS_PHYSICAL_SIZE` is.
    pub flags: MonitorsConfigFlags,
    /// Monitors.
    pub monitors: Vec<MonConfig>,
    /// Per-monitor physical sizes (only with `PHYSICAL_SIZE`). When encoding,
    /// missing entries are sent as 0×0 and extra entries are ignored.
    pub physical_sizes: Vec<MonitorMm>,
}

/// One entry of [`AgentMessage::GraphicsDeviceInfo`] (`VDAgentDeviceDisplayInfo`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceDisplayInfo {
    /// SPICE display channel id.
    pub channel_id: u32,
    /// Monitor id within the channel.
    pub monitor_id: u32,
    /// Display id within the device.
    pub device_display_id: u32,
    /// Device address (e.g. `pci/0000/02.0`), without the NUL terminator.
    pub device_address: Vec<u8>,
}

/// Optional detail attached to a [`AgentMessage::FileXferStatus`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileXferDetail {
    /// No detail.
    None,
    /// `VDAgentFileXferStatusError` (with `ERROR`).
    Error {
        /// Error domain.
        error_type: FileXferErrorType,
        /// Domain-specific code (e.g. `G_IO_ERROR_*`).
        code: u32,
    },
    /// `VDAgentFileXferStatusNotEnoughSpace` (with `NOT_ENOUGH_SPACE`).
    NotEnoughSpace {
        /// Free disk space on the guest, in bytes.
        free_space: u64,
    },
    /// Detail bytes that do not match the status.
    Raw(Vec<u8>),
}

/// A decoded agent message (both directions).
///
/// Clipboard messages carry the selection on the wire only when
/// [`Capability::CLIPBOARD_SELECTION`] is negotiated and grabs carry a serial
/// only with [`Capability::CLIPBOARD_GRAB_SERIAL`]; [`AgentMessage::decode`]
/// and [`AgentMessage::encode`] take the negotiated caps (see
/// [`Caps::intersection`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentMessage {
    /// `VD_AGENT_MOUSE_STATE` (server → agent).
    MouseState {
        /// X.
        x: u32,
        /// Y.
        y: u32,
        /// `VD_AGENT_*BUTTON_MASK` bits.
        buttons: u32,
        /// Display id.
        display_id: u8,
    },
    /// `VD_AGENT_MONITORS_CONFIG`.
    MonitorsConfig(MonitorsConfig),
    /// `VD_AGENT_REPLY`.
    Reply {
        /// The message type being acknowledged.
        msg_type: MessageType,
        /// Result.
        error: ReplyError,
    },
    /// `VD_AGENT_CLIPBOARD`.
    Clipboard {
        /// Selection (always `CLIPBOARD` without the selection cap).
        selection: ClipboardSelection,
        /// Data format (`NONE` = the request could not be served).
        format: ClipboardFormat,
        /// Data.
        data: Vec<u8>,
    },
    /// `VD_AGENT_DISPLAY_CONFIG`.
    DisplayConfig {
        /// Flags.
        flags: DisplayConfigFlags,
        /// Colour depth (with `SET_COLOR_DEPTH`).
        depth: u32,
    },
    /// `VD_AGENT_ANNOUNCE_CAPABILITIES`.
    AnnounceCapabilities {
        /// The peer asks for our capabilities in return.
        request: bool,
        /// The capabilities.
        caps: Caps,
    },
    /// `VD_AGENT_CLIPBOARD_GRAB`.
    ClipboardGrab {
        /// Selection.
        selection: ClipboardSelection,
        /// Serial (present iff `CLIPBOARD_GRAB_SERIAL` is negotiated; `None`
        /// is encoded as 0 in that case).
        serial: Option<u32>,
        /// Offered formats.
        formats: Vec<ClipboardFormat>,
    },
    /// `VD_AGENT_CLIPBOARD_REQUEST`.
    ClipboardRequest {
        /// Selection.
        selection: ClipboardSelection,
        /// Requested format.
        format: ClipboardFormat,
    },
    /// `VD_AGENT_CLIPBOARD_RELEASE`.
    ClipboardRelease {
        /// Selection.
        selection: ClipboardSelection,
    },
    /// `VD_AGENT_FILE_XFER_START`. `keyfile` is the GLib key file text (see
    /// [`file_xfer_keyfile`](super::file_xfer_keyfile) and
    /// [`parse_file_xfer_keyfile`](super::parse_file_xfer_keyfile)),
    /// including its NUL terminator if the sender put one.
    FileXferStart {
        /// Transfer id.
        id: u32,
        /// Key file bytes.
        keyfile: Vec<u8>,
    },
    /// `VD_AGENT_FILE_XFER_STATUS`.
    FileXferStatus {
        /// Transfer id.
        id: u32,
        /// Status.
        status: FileXferStatus,
        /// Detail (with `FILE_XFER_DETAILED_ERRORS`).
        detail: FileXferDetail,
    },
    /// `VD_AGENT_FILE_XFER_DATA` (the wire size field is u64).
    FileXferData {
        /// Transfer id.
        id: u32,
        /// Data.
        data: Vec<u8>,
    },
    /// `VD_AGENT_CLIENT_DISCONNECTED`.
    ClientDisconnected,
    /// `VD_AGENT_MAX_CLIPBOARD`: largest clipboard payload the client
    /// accepts (-1 = unlimited).
    MaxClipboard {
        /// Maximum size in bytes.
        max: i32,
    },
    /// `VD_AGENT_AUDIO_VOLUME_SYNC`.
    AudioVolumeSync {
        /// Playback (true) or record (false).
        is_playback: bool,
        /// Muted.
        mute: bool,
        /// Per-channel volume (at most 255 channels).
        volume: Vec<u16>,
    },
    /// `VD_AGENT_GRAPHICS_DEVICE_INFO`.
    GraphicsDeviceInfo(Vec<DeviceDisplayInfo>),
    /// Any other message type, payload kept verbatim.
    Unknown {
        /// Type.
        msg_type: MessageType,
        /// Payload.
        data: Vec<u8>,
    },
}

/// Little-endian reader over an untrusted payload.
struct Rd<'a> {
    b: &'a [u8],
    what: MessageType,
}

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.b.len() < n {
            return Err(Error::protocol(format!(
                "agent {:?}: truncated payload",
                self.what
            )));
        }
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Ok(h)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(self.u32()? as i32)
    }
    fn u64(&mut self) -> Result<u64> {
        let s = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(u64::from_le_bytes(a))
    }
    fn rest(&mut self) -> &'a [u8] {
        core::mem::take(&mut self.b)
    }
    fn selection(&mut self, caps: &Caps) -> Result<ClipboardSelection> {
        if caps.has(Capability::CLIPBOARD_SELECTION) {
            let s = self.take(4)?;
            Ok(ClipboardSelection(s[0]))
        } else {
            Ok(ClipboardSelection::CLIPBOARD)
        }
    }
}

fn put_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put_selection(v: &mut Vec<u8>, caps: &Caps, sel: ClipboardSelection) -> Result<()> {
    if caps.has(Capability::CLIPBOARD_SELECTION) {
        v.extend_from_slice(&[sel.0, 0, 0, 0]);
        Ok(())
    } else if sel == ClipboardSelection::CLIPBOARD {
        Ok(())
    } else {
        Err(Error::unsupported(
            "agent did not negotiate CLIPBOARD_SELECTION; only CLIPBOARD is available",
        ))
    }
}

impl AgentMessage {
    /// The wire message type.
    pub fn msg_type(&self) -> MessageType {
        match self {
            AgentMessage::MouseState { .. } => MessageType::MOUSE_STATE,
            AgentMessage::MonitorsConfig(_) => MessageType::MONITORS_CONFIG,
            AgentMessage::Reply { .. } => MessageType::REPLY,
            AgentMessage::Clipboard { .. } => MessageType::CLIPBOARD,
            AgentMessage::DisplayConfig { .. } => MessageType::DISPLAY_CONFIG,
            AgentMessage::AnnounceCapabilities { .. } => MessageType::ANNOUNCE_CAPABILITIES,
            AgentMessage::ClipboardGrab { .. } => MessageType::CLIPBOARD_GRAB,
            AgentMessage::ClipboardRequest { .. } => MessageType::CLIPBOARD_REQUEST,
            AgentMessage::ClipboardRelease { .. } => MessageType::CLIPBOARD_RELEASE,
            AgentMessage::FileXferStart { .. } => MessageType::FILE_XFER_START,
            AgentMessage::FileXferStatus { .. } => MessageType::FILE_XFER_STATUS,
            AgentMessage::FileXferData { .. } => MessageType::FILE_XFER_DATA,
            AgentMessage::ClientDisconnected => MessageType::CLIENT_DISCONNECTED,
            AgentMessage::MaxClipboard { .. } => MessageType::MAX_CLIPBOARD,
            AgentMessage::AudioVolumeSync { .. } => MessageType::AUDIO_VOLUME_SYNC,
            AgentMessage::GraphicsDeviceInfo(_) => MessageType::GRAPHICS_DEVICE_INFO,
            AgentMessage::Unknown { msg_type, .. } => *msg_type,
        }
    }

    /// Decode a payload of type `msg_type`. `caps` are the negotiated
    /// capabilities. Trailing bytes after fixed-size structures are ignored
    /// (newer agents may extend messages); truncated payloads are errors.
    pub fn decode(msg_type: MessageType, payload: &[u8], caps: &Caps) -> Result<AgentMessage> {
        let mut r = Rd {
            b: payload,
            what: msg_type,
        };
        Ok(match msg_type {
            MessageType::MOUSE_STATE => AgentMessage::MouseState {
                x: r.u32()?,
                y: r.u32()?,
                buttons: r.u32()?,
                display_id: r.u8()?,
            },
            MessageType::MONITORS_CONFIG => {
                let n = r.u32()?;
                let flags = MonitorsConfigFlags(r.u32()?);
                let n = usize::try_from(n).unwrap_or(usize::MAX);
                if n > r.b.len() / 20 {
                    return Err(Error::protocol("agent MONITORS_CONFIG: too many monitors"));
                }
                let mut monitors = Vec::with_capacity(n);
                for _ in 0..n {
                    let height = r.u32()?;
                    let width = r.u32()?;
                    monitors.push(MonConfig {
                        width,
                        height,
                        depth: r.u32()?,
                        x: r.i32()?,
                        y: r.i32()?,
                    });
                }
                let mut physical_sizes = Vec::new();
                if flags.contains(MonitorsConfigFlags::PHYSICAL_SIZE) && r.b.len() / 4 >= n {
                    for _ in 0..n {
                        physical_sizes.push(MonitorMm {
                            height: r.u16()?,
                            width: r.u16()?,
                        });
                    }
                }
                AgentMessage::MonitorsConfig(MonitorsConfig {
                    flags,
                    monitors,
                    physical_sizes,
                })
            }
            MessageType::REPLY => AgentMessage::Reply {
                msg_type: MessageType(r.u32()?),
                error: ReplyError(r.u32()?),
            },
            MessageType::CLIPBOARD => AgentMessage::Clipboard {
                selection: r.selection(caps)?,
                format: ClipboardFormat(r.u32()?),
                data: r.rest().to_vec(),
            },
            MessageType::DISPLAY_CONFIG => AgentMessage::DisplayConfig {
                flags: DisplayConfigFlags(r.u32()?),
                depth: r.u32()?,
            },
            MessageType::ANNOUNCE_CAPABILITIES => {
                let request = r.u32()? != 0;
                let words: Vec<u32> = r
                    .rest()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take(64)
                    .map(|c| u32::from_le_bytes(*c))
                    .collect();
                AgentMessage::AnnounceCapabilities {
                    request,
                    caps: Caps::from_words(&words),
                }
            }
            MessageType::CLIPBOARD_GRAB => {
                let selection = r.selection(caps)?;
                let serial = if caps.has(Capability::CLIPBOARD_GRAB_SERIAL) {
                    Some(r.u32()?)
                } else {
                    None
                };
                let formats = r
                    .rest()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| ClipboardFormat(u32::from_le_bytes(*c)))
                    .collect();
                AgentMessage::ClipboardGrab {
                    selection,
                    serial,
                    formats,
                }
            }
            MessageType::CLIPBOARD_REQUEST => AgentMessage::ClipboardRequest {
                selection: r.selection(caps)?,
                format: ClipboardFormat(r.u32()?),
            },
            MessageType::CLIPBOARD_RELEASE => AgentMessage::ClipboardRelease {
                selection: r.selection(caps)?,
            },
            MessageType::FILE_XFER_START => AgentMessage::FileXferStart {
                id: r.u32()?,
                keyfile: r.rest().to_vec(),
            },
            MessageType::FILE_XFER_STATUS => {
                let id = r.u32()?;
                let status = FileXferStatus(r.u32()?);
                let rest = r.rest();
                let detail = if rest.is_empty() {
                    FileXferDetail::None
                } else if status == FileXferStatus::ERROR && rest.len() >= 5 {
                    FileXferDetail::Error {
                        error_type: FileXferErrorType(rest[0]),
                        code: u32::from_le_bytes([rest[1], rest[2], rest[3], rest[4]]),
                    }
                } else if status == FileXferStatus::NOT_ENOUGH_SPACE && rest.len() >= 8 {
                    let mut a = [0u8; 8];
                    a.copy_from_slice(&rest[..8]);
                    FileXferDetail::NotEnoughSpace {
                        free_space: u64::from_le_bytes(a),
                    }
                } else {
                    FileXferDetail::Raw(rest.to_vec())
                };
                AgentMessage::FileXferStatus { id, status, detail }
            }
            MessageType::FILE_XFER_DATA => {
                let id = r.u32()?;
                let size = r.u64()?;
                let size = usize::try_from(size).unwrap_or(usize::MAX);
                AgentMessage::FileXferData {
                    id,
                    data: r.take(size)?.to_vec(),
                }
            }
            MessageType::CLIENT_DISCONNECTED => AgentMessage::ClientDisconnected,
            MessageType::MAX_CLIPBOARD => AgentMessage::MaxClipboard { max: r.i32()? },
            MessageType::AUDIO_VOLUME_SYNC => {
                let is_playback = r.u8()? != 0;
                let mute = r.u8()? != 0;
                let n = r.u8()?;
                let mut volume = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    volume.push(r.u16()?);
                }
                AgentMessage::AudioVolumeSync {
                    is_playback,
                    mute,
                    volume,
                }
            }
            MessageType::GRAPHICS_DEVICE_INFO => {
                let count = r.u32()?;
                let mut out = Vec::new();
                for _ in 0..count {
                    let channel_id = r.u32()?;
                    let monitor_id = r.u32()?;
                    let device_display_id = r.u32()?;
                    let len = r.u32()?;
                    let addr = r.take(usize::try_from(len).unwrap_or(usize::MAX))?;
                    let end = addr.iter().position(|&b| b == 0).unwrap_or(addr.len());
                    out.push(DeviceDisplayInfo {
                        channel_id,
                        monitor_id,
                        device_display_id,
                        device_address: addr[..end].to_vec(),
                    });
                }
                AgentMessage::GraphicsDeviceInfo(out)
            }
            _ => AgentMessage::Unknown {
                msg_type,
                data: payload.to_vec(),
            },
        })
    }

    /// Serialize the payload (without header). `caps` are the negotiated
    /// capabilities.
    ///
    /// Fails with [`Error::Unsupported`] when the message cannot be expressed
    /// with these caps (a non-`CLIPBOARD` selection without
    /// `CLIPBOARD_SELECTION`) and [`Error::Protocol`] when a field does not
    /// fit its wire type (more than 255 volume channels, oversized payload).
    pub fn encode_payload(&self, caps: &Caps) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        match self {
            AgentMessage::MouseState {
                x,
                y,
                buttons,
                display_id,
            } => {
                put_u32(&mut v, *x);
                put_u32(&mut v, *y);
                put_u32(&mut v, *buttons);
                v.push(*display_id);
            }
            AgentMessage::MonitorsConfig(mc) => {
                let mut flags = mc.flags;
                if !caps.has(Capability::MONITORS_CONFIG_POSITION) {
                    flags.0 &= !MonitorsConfigFlags::USE_POS.0;
                }
                if !caps.has(Capability::MONITORS_PHYSICAL_SIZE) {
                    flags.0 &= !MonitorsConfigFlags::PHYSICAL_SIZE.0;
                }
                let n = u32::try_from(mc.monitors.len())
                    .map_err(|_| Error::protocol("too many monitors"))?;
                put_u32(&mut v, n);
                put_u32(&mut v, flags.0);
                for m in &mc.monitors {
                    put_u32(&mut v, m.height);
                    put_u32(&mut v, m.width);
                    put_u32(&mut v, m.depth);
                    put_u32(&mut v, m.x as u32);
                    put_u32(&mut v, m.y as u32);
                }
                if flags.contains(MonitorsConfigFlags::PHYSICAL_SIZE) {
                    for i in 0..mc.monitors.len() {
                        let mm = mc.physical_sizes.get(i).copied().unwrap_or_default();
                        v.extend_from_slice(&mm.height.to_le_bytes());
                        v.extend_from_slice(&mm.width.to_le_bytes());
                    }
                }
            }
            AgentMessage::Reply { msg_type, error } => {
                put_u32(&mut v, msg_type.0);
                put_u32(&mut v, error.0);
            }
            AgentMessage::Clipboard {
                selection,
                format,
                data,
            } => {
                v.reserve(8 + data.len());
                put_selection(&mut v, caps, *selection)?;
                put_u32(&mut v, format.0);
                v.extend_from_slice(data);
            }
            AgentMessage::DisplayConfig { flags, depth } => {
                put_u32(&mut v, flags.0);
                put_u32(&mut v, *depth);
            }
            AgentMessage::AnnounceCapabilities { request, caps: c } => {
                put_u32(&mut v, u32::from(*request));
                let w = c.words();
                for i in 0..w.len().max(CAPS_WORDS) {
                    put_u32(&mut v, w.get(i).copied().unwrap_or(0));
                }
            }
            AgentMessage::ClipboardGrab {
                selection,
                serial,
                formats,
            } => {
                put_selection(&mut v, caps, *selection)?;
                if caps.has(Capability::CLIPBOARD_GRAB_SERIAL) {
                    put_u32(&mut v, serial.unwrap_or(0));
                }
                for f in formats {
                    put_u32(&mut v, f.0);
                }
            }
            AgentMessage::ClipboardRequest { selection, format } => {
                put_selection(&mut v, caps, *selection)?;
                put_u32(&mut v, format.0);
            }
            AgentMessage::ClipboardRelease { selection } => {
                put_selection(&mut v, caps, *selection)?;
            }
            AgentMessage::FileXferStart { id, keyfile } => {
                put_u32(&mut v, *id);
                v.extend_from_slice(keyfile);
            }
            AgentMessage::FileXferStatus { id, status, detail } => {
                put_u32(&mut v, *id);
                put_u32(&mut v, status.0);
                match detail {
                    FileXferDetail::None => {}
                    FileXferDetail::Error { error_type, code } => {
                        v.push(error_type.0);
                        put_u32(&mut v, *code);
                    }
                    FileXferDetail::NotEnoughSpace { free_space } => {
                        v.extend_from_slice(&free_space.to_le_bytes());
                    }
                    FileXferDetail::Raw(b) => v.extend_from_slice(b),
                }
            }
            AgentMessage::FileXferData { id, data } => {
                v.reserve(12 + data.len());
                put_u32(&mut v, *id);
                v.extend_from_slice(&(data.len() as u64).to_le_bytes());
                v.extend_from_slice(data);
            }
            AgentMessage::ClientDisconnected => {}
            AgentMessage::MaxClipboard { max } => put_u32(&mut v, *max as u32),
            AgentMessage::AudioVolumeSync {
                is_playback,
                mute,
                volume,
            } => {
                let n = u8::try_from(volume.len())
                    .map_err(|_| Error::protocol("AUDIO_VOLUME_SYNC: more than 255 channels"))?;
                v.extend_from_slice(&[u8::from(*is_playback), u8::from(*mute), n]);
                for x in volume {
                    v.extend_from_slice(&x.to_le_bytes());
                }
            }
            AgentMessage::GraphicsDeviceInfo(list) => {
                let n = u32::try_from(list.len())
                    .map_err(|_| Error::protocol("GRAPHICS_DEVICE_INFO: too many entries"))?;
                put_u32(&mut v, n);
                for d in list {
                    put_u32(&mut v, d.channel_id);
                    put_u32(&mut v, d.monitor_id);
                    put_u32(&mut v, d.device_display_id);
                    let len = u32::try_from(d.device_address.len() + 1)
                        .map_err(|_| Error::protocol("GRAPHICS_DEVICE_INFO: address too long"))?;
                    put_u32(&mut v, len);
                    v.extend_from_slice(&d.device_address);
                    v.push(0);
                }
            }
            AgentMessage::Unknown { data, .. } => v.extend_from_slice(data),
        }
        Ok(v)
    }

    /// Serialize header + payload (`opaque` = 0), ready for
    /// [`AgentSender::push`](super::AgentSender::push).
    pub fn encode(&self, caps: &Caps) -> Result<Vec<u8>> {
        let payload = self.encode_payload(caps)?;
        let size = u32::try_from(payload.len())
            .map_err(|_| Error::protocol("agent message larger than 4 GiB"))?;
        let hdr = AgentHeader {
            protocol: PROTOCOL,
            msg_type: self.msg_type(),
            opaque: 0,
            size,
        };
        let mut out = Vec::with_capacity(HEADER_SIZE + payload.len());
        out.extend_from_slice(&hdr.to_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps_sel_serial() -> Caps {
        Caps::from_caps(&[
            Capability::CLIPBOARD_SELECTION,
            Capability::CLIPBOARD_GRAB_SERIAL,
            Capability::MONITORS_CONFIG_POSITION,
        ])
    }

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Encode, compare with golden bytes, then decode back.
    fn golden(m: &AgentMessage, caps: &Caps, expected: &str) {
        let enc = m.encode(caps).unwrap();
        assert_eq!(enc, hex(expected), "{m:?}");
        let mut h = [0u8; HEADER_SIZE];
        h.copy_from_slice(&enc[..HEADER_SIZE]);
        let hdr = AgentHeader::from_bytes(&h);
        assert_eq!(hdr.protocol, 1);
        assert_eq!(hdr.size as usize, enc.len() - HEADER_SIZE);
        let dec = AgentMessage::decode(hdr.msg_type, &enc[HEADER_SIZE..], caps).unwrap();
        assert_eq!(&dec, m);
    }

    #[test]
    fn golden_announce() {
        golden(
            &AgentMessage::AnnounceCapabilities {
                request: true,
                caps: Caps::client_default(),
            },
            &Caps::new(),
            "01000000 06000000 0000000000000000 08000000  01000000 77500300",
        );
    }

    #[test]
    fn golden_monitors_config() {
        let mc = MonitorsConfig {
            flags: MonitorsConfigFlags::USE_POS,
            monitors: vec![
                MonConfig {
                    width: 1024,
                    height: 768,
                    depth: 32,
                    x: 0,
                    y: 0,
                },
                MonConfig {
                    width: 800,
                    height: 600,
                    depth: 32,
                    x: 1024,
                    y: -1,
                },
            ],
            physical_sizes: vec![],
        };
        golden(
            &AgentMessage::MonitorsConfig(mc.clone()),
            &caps_sel_serial(),
            "01000000 02000000 0000000000000000 30000000
             02000000 01000000
             00030000 00040000 20000000 00000000 00000000
             58020000 20030000 20000000 00040000 ffffffff",
        );
        // Without the position cap USE_POS is dropped.
        let enc = AgentMessage::MonitorsConfig(mc)
            .encode(&Caps::new())
            .unwrap();
        assert_eq!(&enc[24..28], &[0, 0, 0, 0]);
    }

    #[test]
    fn golden_monitors_physical() {
        let caps = Caps::from_caps(&[Capability::MONITORS_PHYSICAL_SIZE]);
        let m = AgentMessage::MonitorsConfig(MonitorsConfig {
            flags: MonitorsConfigFlags::PHYSICAL_SIZE,
            monitors: vec![MonConfig {
                width: 1,
                height: 2,
                depth: 32,
                x: 0,
                y: 0,
            }],
            physical_sizes: vec![MonitorMm {
                height: 300,
                width: 500,
            }],
        });
        golden(
            &m,
            &caps,
            "01000000 02000000 0000000000000000 20000000
             01000000 02000000
             02000000 01000000 20000000 00000000 00000000
             2c01 f401",
        );
    }

    #[test]
    fn golden_display_config() {
        golden(
            &AgentMessage::DisplayConfig {
                flags: DisplayConfigFlags::DISABLE_WALLPAPER | DisplayConfigFlags::SET_COLOR_DEPTH,
                depth: 16,
            },
            &Caps::new(),
            "01000000 05000000 0000000000000000 08000000 09000000 10000000",
        );
    }

    #[test]
    fn golden_clipboard_grab() {
        let m = AgentMessage::ClipboardGrab {
            selection: ClipboardSelection::PRIMARY,
            serial: Some(7),
            formats: vec![ClipboardFormat::UTF8_TEXT, ClipboardFormat::IMAGE_PNG],
        };
        golden(
            &m,
            &caps_sel_serial(),
            "01000000 07000000 0000000000000000 10000000 01000000 07000000 01000000 02000000",
        );
        let only_sel = Caps::from_caps(&[Capability::CLIPBOARD_SELECTION]);
        let m2 = AgentMessage::ClipboardGrab {
            selection: ClipboardSelection::PRIMARY,
            serial: None,
            formats: vec![ClipboardFormat::UTF8_TEXT],
        };
        golden(
            &m2,
            &only_sel,
            "01000000 07000000 0000000000000000 08000000 01000000 01000000",
        );
        let m3 = AgentMessage::ClipboardGrab {
            selection: ClipboardSelection::CLIPBOARD,
            serial: None,
            formats: vec![ClipboardFormat::UTF8_TEXT],
        };
        golden(
            &m3,
            &Caps::new(),
            "01000000 07000000 0000000000000000 04000000 01000000",
        );
        // PRIMARY without the selection cap cannot be expressed.
        assert!(matches!(
            m2.encode(&Caps::new()),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn golden_clipboard_request_data_release() {
        let caps = caps_sel_serial();
        golden(
            &AgentMessage::ClipboardRequest {
                selection: ClipboardSelection::CLIPBOARD,
                format: ClipboardFormat::UTF8_TEXT,
            },
            &caps,
            "01000000 08000000 0000000000000000 08000000 00000000 01000000",
        );
        // Selection byte first, then the format (Go wrote the format here).
        golden(
            &AgentMessage::Clipboard {
                selection: ClipboardSelection::PRIMARY,
                format: ClipboardFormat::UTF8_TEXT,
                data: b"hi".to_vec(),
            },
            &caps,
            "01000000 04000000 0000000000000000 0a000000 01000000 01000000 6869",
        );
        golden(
            &AgentMessage::Clipboard {
                selection: ClipboardSelection::CLIPBOARD,
                format: ClipboardFormat::UTF8_TEXT,
                data: b"hi".to_vec(),
            },
            &Caps::new(),
            "01000000 04000000 0000000000000000 06000000 01000000 6869",
        );
        golden(
            &AgentMessage::ClipboardRelease {
                selection: ClipboardSelection::SECONDARY,
            },
            &caps,
            "01000000 09000000 0000000000000000 04000000 02000000",
        );
        golden(
            &AgentMessage::ClipboardRelease {
                selection: ClipboardSelection::CLIPBOARD,
            },
            &Caps::new(),
            "01000000 09000000 0000000000000000 00000000",
        );
        golden(
            &AgentMessage::MaxClipboard { max: -1 },
            &caps,
            "01000000 0e000000 0000000000000000 04000000 ffffffff",
        );
    }

    #[test]
    fn golden_file_xfer() {
        let caps = Caps::new();
        golden(
            &AgentMessage::FileXferStart {
                id: 1,
                keyfile: b"[x]\n\0".to_vec(),
            },
            &caps,
            "01000000 0a000000 0000000000000000 09000000 01000000 5b785d0a00",
        );
        golden(
            &AgentMessage::FileXferStatus {
                id: 2,
                status: FileXferStatus::CANCELLED,
                detail: FileXferDetail::None,
            },
            &caps,
            "01000000 0b000000 0000000000000000 08000000 02000000 01000000",
        );
        golden(
            &AgentMessage::FileXferStatus {
                id: 2,
                status: FileXferStatus::NOT_ENOUGH_SPACE,
                detail: FileXferDetail::NotEnoughSpace {
                    free_space: 0x1_0000_0000,
                },
            },
            &caps,
            "01000000 0b000000 0000000000000000 10000000 02000000 04000000 0000000001000000",
        );
        golden(
            &AgentMessage::FileXferStatus {
                id: 2,
                status: FileXferStatus::ERROR,
                detail: FileXferDetail::Error {
                    error_type: FileXferErrorType::GLIB_IO,
                    code: 14,
                },
            },
            &caps,
            "01000000 0b000000 0000000000000000 0d000000 02000000 02000000 00 0e000000",
        );
        // DATA size is a u64.
        golden(
            &AgentMessage::FileXferData {
                id: 3,
                data: vec![0xaa, 0xbb],
            },
            &caps,
            "01000000 0c000000 0000000000000000 0e000000 03000000 0200000000000000 aabb",
        );
    }

    #[test]
    fn golden_misc() {
        let caps = Caps::new();
        golden(
            &AgentMessage::AudioVolumeSync {
                is_playback: true,
                mute: false,
                volume: vec![0x1234, 0xffff],
            },
            &caps,
            "01000000 0f000000 0000000000000000 07000000 01 00 02 3412 ffff",
        );
        golden(
            &AgentMessage::Reply {
                msg_type: MessageType::MONITORS_CONFIG,
                error: ReplyError::SUCCESS,
            },
            &caps,
            "01000000 03000000 0000000000000000 08000000 02000000 01000000",
        );
        golden(
            &AgentMessage::ClientDisconnected,
            &caps,
            "01000000 0d000000 0000000000000000 00000000",
        );
        golden(
            &AgentMessage::MouseState {
                x: 1,
                y: 2,
                buttons: 2,
                display_id: 0,
            },
            &caps,
            "01000000 01000000 0000000000000000 0d000000 01000000 02000000 02000000 00",
        );
        golden(
            &AgentMessage::GraphicsDeviceInfo(vec![DeviceDisplayInfo {
                channel_id: 0,
                monitor_id: 1,
                device_display_id: 2,
                device_address: b"pci/0".to_vec(),
            }]),
            &caps,
            "01000000 10000000 0000000000000000 1a000000 01000000
             00000000 01000000 02000000 06000000 7063692f3000",
        );
        golden(
            &AgentMessage::Unknown {
                msg_type: MessageType(99),
                data: vec![1, 2, 3],
            },
            &caps,
            "01000000 63000000 0000000000000000 03000000 010203",
        );
    }

    #[test]
    fn decode_truncated_and_hostile() {
        let caps = caps_sel_serial();
        // Huge monitor count with tiny payload.
        let p = hex("ffffffff 00000000 00");
        assert!(AgentMessage::decode(MessageType::MONITORS_CONFIG, &p, &caps).is_err());
        // DATA claiming u64::MAX bytes.
        let p = hex("01000000 ffffffffffffffff aabb");
        assert!(AgentMessage::decode(MessageType::FILE_XFER_DATA, &p, &caps).is_err());
        // Device info with huge count / address length.
        let p = hex("ffffffff 00000000 00000000 00000000 ffffffff");
        assert!(AgentMessage::decode(MessageType::GRAPHICS_DEVICE_INFO, &p, &caps).is_err());
        // Volume sync with 255 channels but no data.
        let p = hex("0100ff");
        assert!(AgentMessage::decode(MessageType::AUDIO_VOLUME_SYNC, &p, &caps).is_err());
        // Every known type with every short prefix must not panic.
        let long = [0xffu8; 64];
        for t in 0..20 {
            for n in 0..long.len() {
                let _ = AgentMessage::decode(MessageType(t), &long[..n], &caps);
                let _ = AgentMessage::decode(MessageType(t), &long[..n], &Caps::new());
            }
        }
    }

    #[test]
    fn decode_announce_and_trailing() {
        let p = hex("00000000 77500300 01000000 ff");
        let m = AgentMessage::decode(MessageType::ANNOUNCE_CAPABILITIES, &p, &Caps::new()).unwrap();
        match m {
            AgentMessage::AnnounceCapabilities { request, caps } => {
                assert!(!request);
                assert!(caps.has(Capability::CLIPBOARD_GRAB_SERIAL));
                assert!(caps.has(Capability(32)));
            }
            _ => panic!(),
        }
        // Status with an odd detail is preserved raw.
        let p = hex("01000000 04000000 0102");
        assert_eq!(
            AgentMessage::decode(MessageType::FILE_XFER_STATUS, &p, &Caps::new()).unwrap(),
            AgentMessage::FileXferStatus {
                id: 1,
                status: FileXferStatus::NOT_ENOUGH_SPACE,
                detail: FileXferDetail::Raw(vec![1, 2]),
            }
        );
    }
}
