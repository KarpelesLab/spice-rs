//! Main channel messages (`MainChannel` in `spice.proto`).
//!
//! [`MainServerMsg::parse`] decodes server → client messages; the free
//! functions build client → server messages. For mock servers and tests the
//! reverse direction is also provided: [`MainClientMsg::parse`] and the
//! `encode` methods on the server message structs.

use super::OutMessage;
use crate::wire::consts::{MainMsg, MainMsgc, MouseMode};
use crate::wire::reader::Reader;
use crate::wire::types::ChannelId;
use crate::wire::writer::Writer;
use crate::{LinkError, Result};

/// `SPICE_MSG_MAIN_INIT`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Init {
    /// Session (connection) id: used as `connection_id` for every other link.
    pub session_id: u32,
    /// Number of display channels the server expects.
    pub display_channels_hint: u32,
    /// Mouse modes the server allows.
    pub supported_mouse_modes: MouseMode,
    /// Mouse mode in effect.
    pub current_mouse_mode: MouseMode,
    /// Whether a guest agent is connected.
    pub agent_connected: bool,
    /// Client → agent tokens granted (`AGENT_DATA` messages we may send).
    pub agent_tokens: u32,
    /// Server multimedia time (ms).
    pub multi_media_time: u32,
    /// Guest RAM hint (bytes), used to size the GLZ dictionary.
    pub ram_hint: u32,
}

impl Init {
    /// Wire size.
    pub const SIZE: usize = 32;

    /// Parses the body.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        Ok(Init {
            session_id: r.u32()?,
            display_channels_hint: r.u32()?,
            supported_mouse_modes: MouseMode(r.u32()?),
            current_mouse_mode: MouseMode(r.u32()?),
            agent_connected: r.u32()? != 0,
            agent_tokens: r.u32()?,
            multi_media_time: r.u32()?,
            ram_hint: r.u32()?,
        })
    }

    /// Serializes (server side; used by mock servers).
    pub fn encode(&self) -> OutMessage {
        let mut w = Writer::with_capacity(Self::SIZE);
        w.u32(self.session_id)
            .u32(self.display_channels_hint)
            .u32(self.supported_mouse_modes.0)
            .u32(self.current_mouse_mode.0)
            .u32(u32::from(self.agent_connected))
            .u32(self.agent_tokens)
            .u32(self.multi_media_time)
            .u32(self.ram_hint);
        OutMessage::new(MainMsg::INIT, w.into_vec())
    }
}

/// `SPICE_MSG_MAIN_MOUSE_MODE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseModeMsg {
    /// Modes the server allows.
    pub supported: MouseMode,
    /// Mode in effect.
    pub current: MouseMode,
}

impl MouseModeMsg {
    /// Serializes (server side).
    pub fn encode(&self) -> OutMessage {
        let mut w = Writer::with_capacity(4);
        w.u16(self.supported.0 as u16).u16(self.current.0 as u16);
        OutMessage::new(MainMsg::MOUSE_MODE, w.into_vec())
    }
}

/// `SpiceMigrationDstInfo` (in `MIGRATE_BEGIN*` and `MIGRATE_SWITCH_HOST`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DstInfo<'a> {
    /// Plain port (0 = none).
    pub port: u16,
    /// TLS port (0 = none).
    pub sport: u16,
    /// Host name (NUL terminator stripped).
    pub host: &'a [u8],
    /// TLS certificate subject (NUL terminator stripped; empty if absent).
    pub cert_subject: &'a [u8],
}

impl<'a> DstInfo<'a> {
    /// Parses a `DstInfo` (pointer fields resolved against the message).
    pub fn parse(r: &mut Reader<'a>) -> Result<Self> {
        let port = r.u16()?;
        let sport = r.u16()?;
        let host_size = r.u32()?;
        let host = read_ptr_bytes(r, host_size)?;
        let cert_size = r.u32()?;
        let cert_subject = read_ptr_bytes(r, cert_size)?;
        Ok(DstInfo {
            port,
            sport,
            host: strip_nul(host),
            cert_subject: strip_nul(cert_subject),
        })
    }
}

fn read_ptr_bytes<'a>(r: &mut Reader<'a>, size: u32) -> Result<&'a [u8]> {
    match r.ptr()? {
        None => Ok(&[]),
        Some(mut t) => {
            let n = t.check_count(u64::from(size), 1)?;
            t.bytes(n)
        }
    }
}

fn strip_nul(b: &[u8]) -> &[u8] {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    &b[..end]
}

/// A parsed main-channel server → client message.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MainServerMsg<'a> {
    /// `MIGRATE_BEGIN`.
    MigrateBegin(DstInfo<'a>),
    /// `MIGRATE_CANCEL`.
    MigrateCancel,
    /// `INIT`.
    Init(Init),
    /// `CHANNELS_LIST`.
    ChannelsList(Vec<ChannelId>),
    /// `MOUSE_MODE`.
    MouseMode(MouseModeMsg),
    /// `MULTI_MEDIA_TIME` (ms).
    MultiMediaTime(u32),
    /// `AGENT_CONNECTED`.
    AgentConnected,
    /// `AGENT_DISCONNECTED`.
    AgentDisconnected(LinkError),
    /// `AGENT_DATA`: one chunk of the agent byte stream.
    AgentData(&'a [u8]),
    /// `AGENT_TOKEN`: client → agent tokens returned.
    AgentToken(u32),
    /// `MIGRATE_SWITCH_HOST`.
    MigrateSwitchHost(DstInfo<'a>),
    /// `MIGRATE_END`.
    MigrateEnd,
    /// `NAME` (VM name; NUL terminator stripped).
    Name(&'a [u8]),
    /// `UUID`.
    Uuid([u8; 16]),
    /// `AGENT_CONNECTED_TOKENS`: agent connected, with client → agent tokens.
    AgentConnectedTokens(u32),
    /// `MIGRATE_BEGIN_SEAMLESS`.
    MigrateBeginSeamless {
        /// Destination.
        dst: DstInfo<'a>,
        /// Source migration protocol version.
        src_mig_version: u32,
    },
    /// `MIGRATE_DST_SEAMLESS_ACK`.
    MigrateDstSeamlessAck,
    /// `MIGRATE_DST_SEAMLESS_NACK`.
    MigrateDstSeamlessNack,
}

impl<'a> MainServerMsg<'a> {
    /// Parses a main-channel message. `Ok(None)` for ids that are not main
    /// channel messages (e.g. the common ones).
    pub fn parse(msg_type: u16, data: &'a [u8]) -> Result<Option<Self>> {
        let mut r = Reader::new(data);
        let m = match MainMsg(msg_type) {
            MainMsg::MIGRATE_BEGIN => MainServerMsg::MigrateBegin(DstInfo::parse(&mut r)?),
            MainMsg::MIGRATE_CANCEL => MainServerMsg::MigrateCancel,
            MainMsg::INIT => MainServerMsg::Init(Init::parse(data)?),
            MainMsg::CHANNELS_LIST => {
                let n = r.u32()?;
                let n = r.check_count(u64::from(n), ChannelId::SIZE)?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(ChannelId::parse(&mut r)?);
                }
                MainServerMsg::ChannelsList(v)
            }
            MainMsg::MOUSE_MODE => MainServerMsg::MouseMode(MouseModeMsg {
                supported: MouseMode(u32::from(r.u16()?)),
                current: MouseMode(u32::from(r.u16()?)),
            }),
            MainMsg::MULTI_MEDIA_TIME => MainServerMsg::MultiMediaTime(r.u32()?),
            MainMsg::AGENT_CONNECTED => MainServerMsg::AgentConnected,
            MainMsg::AGENT_DISCONNECTED => {
                // Some servers send it empty; treat a missing code as OK.
                let code = if r.remaining() >= 4 { r.u32()? } else { 0 };
                MainServerMsg::AgentDisconnected(LinkError(code))
            }
            MainMsg::AGENT_DATA => MainServerMsg::AgentData(data),
            MainMsg::AGENT_TOKEN => MainServerMsg::AgentToken(r.u32()?),
            MainMsg::MIGRATE_SWITCH_HOST => {
                MainServerMsg::MigrateSwitchHost(DstInfo::parse(&mut r)?)
            }
            MainMsg::MIGRATE_END => MainServerMsg::MigrateEnd,
            MainMsg::NAME => {
                let n = r.u32()?;
                let n = r.check_count(u64::from(n), 1)?;
                MainServerMsg::Name(strip_nul(r.bytes(n)?))
            }
            MainMsg::UUID => MainServerMsg::Uuid(r.array()?),
            MainMsg::AGENT_CONNECTED_TOKENS => MainServerMsg::AgentConnectedTokens(r.u32()?),
            MainMsg::MIGRATE_BEGIN_SEAMLESS => MainServerMsg::MigrateBeginSeamless {
                dst: DstInfo::parse(&mut r)?,
                src_mig_version: r.u32()?,
            },
            MainMsg::MIGRATE_DST_SEAMLESS_ACK => MainServerMsg::MigrateDstSeamlessAck,
            MainMsg::MIGRATE_DST_SEAMLESS_NACK => MainServerMsg::MigrateDstSeamlessNack,
            _ => return Ok(None),
        };
        Ok(Some(m))
    }
}

// ---------------------------------------------------------------------------
// Server-side builders (mock servers, tests)
// ---------------------------------------------------------------------------

/// Builds `CHANNELS_LIST` (server side).
pub fn channels_list(channels: &[ChannelId]) -> OutMessage {
    let mut w = Writer::with_capacity(4 + channels.len() * ChannelId::SIZE);
    w.u32(channels.len() as u32);
    for c in channels {
        w.u8(c.channel_type).u8(c.id);
    }
    OutMessage::new(MainMsg::CHANNELS_LIST, w.into_vec())
}

/// Builds `MULTI_MEDIA_TIME` (server side).
pub fn multi_media_time(time: u32) -> OutMessage {
    OutMessage::new(MainMsg::MULTI_MEDIA_TIME, time.to_le_bytes().to_vec())
}

/// Builds server `AGENT_DATA`.
pub fn server_agent_data(chunk: &[u8]) -> OutMessage {
    OutMessage::new(MainMsg::AGENT_DATA, chunk.to_vec())
}

/// Builds server `AGENT_TOKEN`.
pub fn server_agent_token(n: u32) -> OutMessage {
    OutMessage::new(MainMsg::AGENT_TOKEN, n.to_le_bytes().to_vec())
}

/// Builds `AGENT_CONNECTED_TOKENS`.
pub fn agent_connected_tokens(n: u32) -> OutMessage {
    OutMessage::new(MainMsg::AGENT_CONNECTED_TOKENS, n.to_le_bytes().to_vec())
}

/// Builds `AGENT_DISCONNECTED`.
pub fn agent_disconnected(code: LinkError) -> OutMessage {
    OutMessage::new(MainMsg::AGENT_DISCONNECTED, code.0.to_le_bytes().to_vec())
}

/// Builds `NAME` (adds the NUL terminator, as the server does).
pub fn name(name: &[u8]) -> OutMessage {
    let mut w = Writer::with_capacity(5 + name.len());
    w.u32(name.len() as u32 + 1).bytes(name).u8(0);
    OutMessage::new(MainMsg::NAME, w.into_vec())
}

/// Builds `UUID`.
pub fn uuid(uuid: [u8; 16]) -> OutMessage {
    OutMessage::new(MainMsg::UUID, uuid.to_vec())
}

// ---------------------------------------------------------------------------
// Client → server
// ---------------------------------------------------------------------------

/// Builds `CLIENT_INFO` (`cache_size`).
pub fn client_info(cache_size: u64) -> OutMessage {
    OutMessage::new(MainMsgc::CLIENT_INFO, cache_size.to_le_bytes().to_vec())
}

/// Builds `ATTACH_CHANNELS`.
pub fn attach_channels() -> OutMessage {
    OutMessage::empty(MainMsgc::ATTACH_CHANNELS)
}

/// Builds `MOUSE_MODE_REQUEST`. `mouse_mode` is a `flags16` on the wire.
pub fn mouse_mode_request(mode: MouseMode) -> OutMessage {
    OutMessage::new(
        MainMsgc::MOUSE_MODE_REQUEST,
        (mode.0 as u16).to_le_bytes().to_vec(),
    )
}

/// Builds `AGENT_START` (`num_tokens`: server → client agent tokens granted).
pub fn agent_start(num_tokens: u32) -> OutMessage {
    OutMessage::new(MainMsgc::AGENT_START, num_tokens.to_le_bytes().to_vec())
}

/// Builds client `AGENT_DATA` (one chunk of at most
/// [`MAX_DATA_SIZE`](crate::agent::MAX_DATA_SIZE) bytes).
pub fn agent_data(chunk: &[u8]) -> OutMessage {
    OutMessage::new(MainMsgc::AGENT_DATA, chunk.to_vec())
}

/// Builds client `AGENT_TOKEN` (server → client agent tokens returned).
pub fn agent_token(num_tokens: u32) -> OutMessage {
    OutMessage::new(MainMsgc::AGENT_TOKEN, num_tokens.to_le_bytes().to_vec())
}

/// A parsed main-channel client → server message (for mock servers).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MainClientMsg<'a> {
    /// `CLIENT_INFO`.
    ClientInfo {
        /// Cache size.
        cache_size: u64,
    },
    /// `MIGRATE_CONNECTED`.
    MigrateConnected,
    /// `MIGRATE_CONNECT_ERROR`.
    MigrateConnectError,
    /// `ATTACH_CHANNELS`.
    AttachChannels,
    /// `MOUSE_MODE_REQUEST`.
    MouseModeRequest(MouseMode),
    /// `AGENT_START`.
    AgentStart(u32),
    /// `AGENT_DATA`.
    AgentData(&'a [u8]),
    /// `AGENT_TOKEN`.
    AgentToken(u32),
    /// `MIGRATE_END`.
    MigrateEnd,
}

impl<'a> MainClientMsg<'a> {
    /// Parses a client main-channel message; `Ok(None)` for other ids.
    pub fn parse(msg_type: u16, data: &'a [u8]) -> Result<Option<Self>> {
        let mut r = Reader::new(data);
        let m = match MainMsgc(msg_type) {
            MainMsgc::CLIENT_INFO => MainClientMsg::ClientInfo {
                cache_size: r.u64()?,
            },
            MainMsgc::MIGRATE_CONNECTED => MainClientMsg::MigrateConnected,
            MainMsgc::MIGRATE_CONNECT_ERROR => MainClientMsg::MigrateConnectError,
            MainMsgc::ATTACH_CHANNELS => MainClientMsg::AttachChannels,
            MainMsgc::MOUSE_MODE_REQUEST => {
                MainClientMsg::MouseModeRequest(MouseMode(u32::from(r.u16()?)))
            }
            MainMsgc::AGENT_START => MainClientMsg::AgentStart(r.u32()?),
            MainMsgc::AGENT_DATA => MainClientMsg::AgentData(data),
            MainMsgc::AGENT_TOKEN => MainClientMsg::AgentToken(r.u32()?),
            MainMsgc::MIGRATE_END => MainClientMsg::MigrateEnd,
            _ => return Ok(None),
        };
        Ok(Some(m))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_roundtrip_and_golden() {
        let init = Init {
            session_id: 0x0102_0304,
            display_channels_hint: 1,
            supported_mouse_modes: MouseMode::SERVER | MouseMode::CLIENT,
            current_mouse_mode: MouseMode::SERVER,
            agent_connected: true,
            agent_tokens: 10,
            multi_media_time: 1000,
            ram_hint: 0,
        };
        let m = init.encode();
        assert_eq!(m.msg_type, 103);
        assert_eq!(&m.data[..8], &[4, 3, 2, 1, 1, 0, 0, 0]);
        assert_eq!(
            MainServerMsg::parse(103, &m.data).unwrap(),
            Some(MainServerMsg::Init(init))
        );
        assert!(MainServerMsg::parse(103, &m.data[..31]).is_err());
    }

    #[test]
    fn channels_list() {
        let list = [
            ChannelId {
                channel_type: 2,
                id: 0,
            },
            ChannelId {
                channel_type: 2,
                id: 1,
            },
            ChannelId {
                channel_type: 3,
                id: 0,
            },
        ];
        let m = super::channels_list(&list);
        assert_eq!(m.data, [3, 0, 0, 0, 2, 0, 2, 1, 3, 0]);
        assert_eq!(
            MainServerMsg::parse(104, &m.data).unwrap(),
            Some(MainServerMsg::ChannelsList(list.to_vec()))
        );
        // Lying count.
        assert!(MainServerMsg::parse(104, &[0xff, 0xff, 0xff, 0xff, 2, 0]).is_err());
    }

    #[test]
    fn small_messages() {
        let mm = MouseModeMsg {
            supported: MouseMode::SERVER | MouseMode::CLIENT,
            current: MouseMode::CLIENT,
        };
        assert_eq!(mm.encode().data, [3, 0, 2, 0]);
        assert_eq!(
            MainServerMsg::parse(105, &[3, 0, 2, 0]).unwrap(),
            Some(MainServerMsg::MouseMode(mm))
        );
        assert_eq!(
            MainServerMsg::parse(106, &[1, 0, 0, 0]).unwrap(),
            Some(MainServerMsg::MultiMediaTime(1))
        );
        assert_eq!(
            MainServerMsg::parse(108, &[]).unwrap(),
            Some(MainServerMsg::AgentDisconnected(LinkError::OK))
        );
        assert_eq!(
            MainServerMsg::parse(113, &super::name(b"vm").data).unwrap(),
            Some(MainServerMsg::Name(b"vm"))
        );
        assert!(MainServerMsg::parse(113, &[9, 0, 0, 0, b'x']).is_err());
        assert!(MainServerMsg::parse(114, &[0; 15]).is_err());
        assert_eq!(
            MainServerMsg::parse(115, &[5, 0, 0, 0]).unwrap(),
            Some(MainServerMsg::AgentConnectedTokens(5))
        );
        assert_eq!(MainServerMsg::parse(4, &[]).unwrap(), None);
    }

    #[test]
    fn dst_info() {
        // port, sport, host_size, host_ptr, cert_size, cert_ptr, then data.
        let mut w = Writer::new();
        w.u16(5900).u16(5901).u32(5).u32(20).u32(0).u32(0);
        w.bytes(b"host\0");
        let body = w.into_vec();
        let Some(MainServerMsg::MigrateBegin(d)) = MainServerMsg::parse(101, &body).unwrap() else {
            panic!()
        };
        assert_eq!(d.port, 5900);
        assert_eq!(d.host, b"host");
        assert!(d.cert_subject.is_empty());
        // Pointer out of bounds.
        let mut bad = body.clone();
        bad[8] = 200;
        assert!(MainServerMsg::parse(101, &bad).is_err());
    }

    #[test]
    fn client_builders() {
        assert_eq!(mouse_mode_request(MouseMode::CLIENT).data, [2, 0]);
        assert_eq!(agent_start(10).data, [10, 0, 0, 0]);
        assert_eq!(attach_channels().msg_type, 104);
        assert_eq!(
            MainClientMsg::parse(105, &[2, 0]).unwrap(),
            Some(MainClientMsg::MouseModeRequest(MouseMode::CLIENT))
        );
        assert_eq!(
            MainClientMsg::parse(108, &agent_token(3).data).unwrap(),
            Some(MainClientMsg::AgentToken(3))
        );
        assert_eq!(
            MainClientMsg::parse(107, b"abc").unwrap(),
            Some(MainClientMsg::AgentData(b"abc"))
        );
        assert_eq!(client_info(1).data.len(), 8);
    }
}
