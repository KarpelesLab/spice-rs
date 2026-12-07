//! Messages shared by every channel (`BaseChannel` in `spice.proto`), plus a
//! sans-I/O helper ([`CommonState`]) implementing the standard reactions:
//! `SET_ACK` → `ACK_SYNC` and the ack window, `PING` → `PONG`.

use super::OutMessage;
use crate::LinkError;
use crate::Result;
use crate::wire::consts::{BaseMsg, BaseMsgc, MigrateFlags, NotifySeverity, NotifyVisibility};
use crate::wire::reader::Reader;
use crate::wire::types::ChannelWait;
use crate::wire::writer::Writer;

/// `SPICE_MSG_SET_ACK`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetAck {
    /// Generation, echoed in `ACK_SYNC`.
    pub generation: u32,
    /// Send one `ACK` every `window` messages (0 disables acks).
    pub window: u32,
}

/// `SPICE_MSG_PING`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ping<'a> {
    /// Ping id, echoed in `PONG`.
    pub id: u32,
    /// Server timestamp, echoed in `PONG`.
    pub timestamp: u64,
    /// Padding used by the server for bandwidth estimation. Not echoed.
    pub data: &'a [u8],
}

/// `SPICE_MSG_NOTIFY`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Notify<'a> {
    /// Server timestamp.
    pub time_stamp: u64,
    /// Severity.
    pub severity: NotifySeverity,
    /// Visibility.
    pub visibility: NotifyVisibility,
    /// Error / warning / info code.
    pub what: u32,
    /// Message text (not NUL-terminated; usually UTF-8).
    pub message: &'a [u8],
}

impl Notify<'_> {
    /// The message as text, with invalid UTF-8 replaced.
    pub fn message_lossy(&self) -> String {
        String::from_utf8_lossy(self.message).into_owned()
    }
}

/// `SPICE_MSG_DISCONNECTING` (and the client message of the same layout).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Disconnecting {
    /// Timestamp.
    pub time_stamp: u64,
    /// Reason.
    pub reason: LinkError,
}

/// A parsed common server → client message.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BaseServerMsg<'a> {
    /// `MIGRATE`.
    Migrate(MigrateFlags),
    /// `MIGRATE_DATA` (opaque).
    MigrateData(&'a [u8]),
    /// `SET_ACK`.
    SetAck(SetAck),
    /// `PING`.
    Ping(Ping<'a>),
    /// `WAIT_FOR_CHANNELS`.
    WaitForChannels(Vec<ChannelWait>),
    /// `DISCONNECTING`.
    Disconnecting(Disconnecting),
    /// `NOTIFY`.
    Notify(Notify<'a>),
}

impl<'a> BaseServerMsg<'a> {
    /// Parses a common message. Returns `Ok(None)` if `msg_type` is not a
    /// common message id (or is `LIST`, which the framing layer handles).
    pub fn parse(msg_type: u16, data: &'a [u8]) -> Result<Option<Self>> {
        let mut r = Reader::new(data);
        let m = match BaseMsg(msg_type) {
            BaseMsg::MIGRATE => BaseServerMsg::Migrate(MigrateFlags(r.u32()?)),
            BaseMsg::MIGRATE_DATA => BaseServerMsg::MigrateData(data),
            BaseMsg::SET_ACK => BaseServerMsg::SetAck(SetAck {
                generation: r.u32()?,
                window: r.u32()?,
            }),
            BaseMsg::PING => BaseServerMsg::Ping(Ping {
                id: r.u32()?,
                timestamp: r.u64()?,
                data: r.rest(),
            }),
            BaseMsg::WAIT_FOR_CHANNELS => {
                let n = r.u8()?;
                let n = r.check_count(u64::from(n), ChannelWait::SIZE)?;
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(ChannelWait::parse(&mut r)?);
                }
                BaseServerMsg::WaitForChannels(v)
            }
            BaseMsg::DISCONNECTING => BaseServerMsg::Disconnecting(Disconnecting {
                time_stamp: r.u64()?,
                reason: LinkError(r.u32()?),
            }),
            BaseMsg::NOTIFY => {
                let time_stamp = r.u64()?;
                let severity = NotifySeverity(r.u32()?);
                let visibility = NotifyVisibility(r.u32()?);
                let what = r.u32()?;
                let len = r.u32()?;
                let len = r.check_count(u64::from(len), 1)?;
                BaseServerMsg::Notify(Notify {
                    time_stamp,
                    severity,
                    visibility,
                    what,
                    message: r.bytes(len)?,
                })
            }
            _ => return Ok(None),
        };
        Ok(Some(m))
    }
}

/// Builds `ACK_SYNC`.
pub fn ack_sync(generation: u32) -> OutMessage {
    OutMessage::new(BaseMsgc::ACK_SYNC, generation.to_le_bytes().to_vec())
}

/// Builds `ACK`.
pub fn ack() -> OutMessage {
    OutMessage::empty(BaseMsgc::ACK)
}

/// Builds `PONG`: echoes the ping id and timestamp only, never the padding.
pub fn pong(ping: &Ping<'_>) -> OutMessage {
    let mut w = Writer::with_capacity(12);
    w.u32(ping.id).u64(ping.timestamp);
    OutMessage::new(BaseMsgc::PONG, w.into_vec())
}

/// Builds the client `DISCONNECTING`.
pub fn disconnecting(time_stamp: u64, reason: LinkError) -> OutMessage {
    let mut w = Writer::with_capacity(12);
    w.u64(time_stamp).u32(reason.0);
    OutMessage::new(BaseMsgc::DISCONNECTING, w.into_vec())
}

/// What the connection should do after [`CommonState::handle`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommonAction<'a> {
    /// Not a common message: dispatch to the channel-specific handler.
    NotCommon,
    /// Handled internally (e.g. `SET_ACK`, `PING`); nothing to report.
    Handled,
    /// A common message the embedder may want to know about (`NOTIFY`,
    /// `DISCONNECTING`, `WAIT_FOR_CHANNELS`, `MIGRATE*`).
    Event(BaseServerMsg<'a>),
}

/// Per-channel state for the common messages: the ack window.
///
/// The ack window counts **frames** (data headers), not logical messages:
/// spice-server counts every message it sends once, and a frame carrying a
/// sub-message list (full header) or a `SPICE_MSG_LIST` (mini header) is
/// one message to it. For each received frame, call
/// [`frame_received`](Self::frame_received) once, then
/// [`handle_message`](Self::handle_message) for each logical message it
/// carries; [`handle`](Self::handle) does both for a single-message frame.
/// Send the messages pushed into `out`, in order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommonState {
    window: u32,
    count: u32,
}

impl CommonState {
    /// Fresh state (acks disabled until `SET_ACK`).
    pub fn new() -> Self {
        Self::default()
    }

    /// The current ack window (0 = acks disabled).
    pub fn ack_window(&self) -> u32 {
        self.window
    }

    /// Counts one received frame toward the ack window, pushing an `ACK`
    /// when the window fills.
    pub fn frame_received(&mut self, out: &mut Vec<OutMessage>) {
        if self.window > 0 {
            self.count += 1;
            if self.count >= self.window {
                self.count = 0;
                out.push(ack());
            }
        }
    }

    /// Processes a frame holding exactly one message:
    /// [`frame_received`](Self::frame_received) then
    /// [`handle_message`](Self::handle_message).
    pub fn handle<'a>(
        &mut self,
        msg_type: u16,
        data: &'a [u8],
        out: &mut Vec<OutMessage>,
    ) -> Result<CommonAction<'a>> {
        self.frame_received(out);
        self.handle_message(msg_type, data, out)
    }

    /// Processes one logical message (without counting it toward the ack
    /// window): answers `SET_ACK` with `ACK_SYNC` and `PING` with `PONG`,
    /// and reports the remaining common messages as events.
    pub fn handle_message<'a>(
        &mut self,
        msg_type: u16,
        data: &'a [u8],
        out: &mut Vec<OutMessage>,
    ) -> Result<CommonAction<'a>> {
        let Some(m) = BaseServerMsg::parse(msg_type, data)? else {
            return Ok(CommonAction::NotCommon);
        };
        match m {
            BaseServerMsg::SetAck(s) => {
                self.window = s.window;
                self.count = 0;
                out.push(ack_sync(s.generation));
                Ok(CommonAction::Handled)
            }
            BaseServerMsg::Ping(p) => {
                out.push(pong(&p));
                Ok(CommonAction::Handled)
            }
            other => Ok(CommonAction::Event(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ping_and_pong_golden() {
        let mut w = Writer::new();
        w.u32(0x11).u64(0x2233).bytes(&[0xee; 100]);
        let body = w.into_vec();
        let Some(BaseServerMsg::Ping(p)) = BaseServerMsg::parse(4, &body).unwrap() else {
            panic!()
        };
        assert_eq!(p.id, 0x11);
        assert_eq!(p.timestamp, 0x2233);
        assert_eq!(p.data.len(), 100);
        let out = pong(&p);
        assert_eq!(out.msg_type, 3);
        assert_eq!(
            out.data,
            [0x11, 0, 0, 0, 0x33, 0x22, 0, 0, 0, 0, 0, 0],
            "PONG echoes id + timestamp only"
        );
    }

    #[test]
    fn parse_notify() {
        let mut w = Writer::new();
        w.u64(5).u32(1).u32(2).u32(0).u32(5).bytes(b"hello\0");
        let body = w.into_vec();
        let Some(BaseServerMsg::Notify(n)) = BaseServerMsg::parse(7, &body).unwrap() else {
            panic!()
        };
        assert_eq!(n.severity, NotifySeverity::WARN);
        assert_eq!(n.visibility, NotifyVisibility::HIGH);
        assert_eq!(n.message_lossy(), "hello");

        // Lying length.
        let mut w = Writer::new();
        w.u64(5).u32(1).u32(2).u32(0).u32(u32::MAX).bytes(b"x");
        assert!(BaseServerMsg::parse(7, &w.into_vec()).is_err());
    }

    #[test]
    fn parse_wait_disconnect_migrate() {
        let mut w = Writer::new();
        w.u8(2).u8(2).u8(0).u64(77).u8(4).u8(1).u64(78);
        let Some(BaseServerMsg::WaitForChannels(v)) =
            BaseServerMsg::parse(5, &w.into_vec()).unwrap()
        else {
            panic!()
        };
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].message_serial, 78);
        assert!(BaseServerMsg::parse(5, &[3, 0]).is_err());

        let mut w = Writer::new();
        w.u64(1).u32(7);
        assert_eq!(
            BaseServerMsg::parse(6, &w.into_vec()).unwrap(),
            Some(BaseServerMsg::Disconnecting(Disconnecting {
                time_stamp: 1,
                reason: LinkError::PERMISSION_DENIED
            }))
        );
        assert_eq!(
            BaseServerMsg::parse(1, &[3, 0, 0, 0]).unwrap(),
            Some(BaseServerMsg::Migrate(
                MigrateFlags::NEED_FLUSH | MigrateFlags::NEED_DATA_TRANSFER
            ))
        );
        assert_eq!(BaseServerMsg::parse(101, &[]).unwrap(), None);
        assert_eq!(BaseServerMsg::parse(8, &[]).unwrap(), None);
        assert!(BaseServerMsg::parse(3, &[0; 7]).is_err());
    }

    #[test]
    fn builders_golden() {
        assert_eq!(
            ack_sync(0x0102_0304),
            OutMessage {
                msg_type: 1,
                data: vec![4, 3, 2, 1]
            }
        );
        assert_eq!(ack(), OutMessage::empty(2u16));
        let d = disconnecting(1, LinkError::OK);
        assert_eq!(d.msg_type, 6);
        assert_eq!(d.data, [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn ack_window() {
        let mut st = CommonState::new();
        let mut out = vec![];
        let mut w = Writer::new();
        w.u32(9).u32(3);
        let set_ack = w.into_vec();
        assert_eq!(
            st.handle(3, &set_ack, &mut out).unwrap(),
            CommonAction::Handled
        );
        assert_eq!(out, vec![ack_sync(9)]);
        out.clear();
        for _ in 0..2 {
            assert_eq!(
                st.handle(101, &[], &mut out).unwrap(),
                CommonAction::NotCommon
            );
        }
        assert!(out.is_empty());
        st.handle(101, &[], &mut out).unwrap();
        assert_eq!(out, vec![ack()]);
        out.clear();

        let mut w = Writer::new();
        w.u64(0).u32(0).u32(0).u32(0).u32(0);
        let notify = w.into_vec();
        assert!(matches!(
            st.handle(7, &notify, &mut out).unwrap(),
            CommonAction::Event(BaseServerMsg::Notify(_))
        ));
    }

    #[test]
    fn ack_window_counts_frames() {
        let mut st = CommonState::new();
        let mut out = vec![];
        let mut w = Writer::new();
        w.u32(1).u32(2);
        st.handle(3, &w.into_vec(), &mut out).unwrap();
        out.clear();
        // One frame of three sub-messages counts once.
        st.frame_received(&mut out);
        for _ in 0..3 {
            st.handle_message(101, &[], &mut out).unwrap();
        }
        assert!(out.is_empty());
        st.frame_received(&mut out);
        assert_eq!(out, vec![ack()]);
    }
}
