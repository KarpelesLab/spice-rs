//! Clipboard state: grab serials, ownership, and matching of outstanding
//! requests with the agent's `CLIPBOARD` replies.

use std::collections::{BTreeMap, VecDeque};

use super::message::AgentMessage;
use super::types::*;
use crate::{Error, Result};

/// Identifies one outstanding [`ClipboardState::request`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(pub u64);

/// Result of [`ClipboardState::on_message`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClipboardEvent {
    /// The guest took ownership of `selection` and offers `formats`.
    Grabbed {
        /// Selection.
        selection: ClipboardSelection,
        /// Offered formats.
        formats: Vec<ClipboardFormat>,
    },
    /// A guest grab lost a race against our own grab (same serial) and was
    /// ignored.
    GrabDiscarded {
        /// Selection.
        selection: ClipboardSelection,
        /// The guest's serial.
        serial: u32,
    },
    /// The guest released `selection`. Requests still pending for it were
    /// dropped and are listed in `failed`.
    Released {
        /// Selection.
        selection: ClipboardSelection,
        /// Requests that can no longer be answered.
        failed: Vec<RequestId>,
    },
    /// The guest asks for our clipboard data; answer with
    /// [`ClipboardState::data`] (format `NONE` and no data on failure).
    Requested {
        /// Selection.
        selection: ClipboardSelection,
        /// Requested format.
        format: ClipboardFormat,
    },
    /// Clipboard data from the guest. `request` is the pending request it
    /// answers, if any. `format` is `NONE` when the guest could not serve
    /// the request.
    Data {
        /// Matching request.
        request: Option<RequestId>,
        /// Selection.
        selection: ClipboardSelection,
        /// Format.
        format: ClipboardFormat,
        /// Data.
        data: Vec<u8>,
    },
}

#[derive(Debug, Default)]
struct Sel {
    /// Next serial expected on either side (`CLIPBOARD_GRAB_SERIAL`).
    serial: u32,
    client_owns: bool,
    agent_formats: Option<Vec<ClipboardFormat>>,
}

/// Client-side clipboard bookkeeping. It produces the messages to send
/// (the caller queues them on an [`AgentSender`](super::AgentSender) with
/// the same caps) and interprets the guest's clipboard messages.
///
/// `caps` arguments are the negotiated capabilities
/// ([`Caps::intersection`] of ours and the agent's).
#[derive(Debug, Default)]
pub struct ClipboardState {
    sels: BTreeMap<u8, Sel>,
    pending: VecDeque<(RequestId, ClipboardSelection, ClipboardFormat)>,
    next_id: u64,
    max_clipboard: Option<usize>,
}

impl ClipboardState {
    /// Fresh state.
    pub fn new() -> ClipboardState {
        ClipboardState::default()
    }

    /// Forget everything (new agent session: the agent resets its serials
    /// when it receives our capabilities with `request` set). Returns the
    /// requests that were pending.
    pub fn reset(&mut self) -> Vec<RequestId> {
        self.sels.clear();
        self.max_clipboard = None;
        self.pending.drain(..).map(|p| p.0).collect()
    }

    fn sel(&mut self, s: ClipboardSelection) -> &mut Sel {
        self.sels.entry(s.0).or_default()
    }

    /// Limit for data we send (`VD_AGENT_MAX_CLIPBOARD` semantics, `None` =
    /// unlimited). [`data`](ClipboardState::data) refuses larger payloads.
    pub fn set_max_outgoing(&mut self, max: Option<usize>) {
        self.max_clipboard = max;
    }

    /// Whether we currently own `selection`.
    pub fn client_owns(&self, selection: ClipboardSelection) -> bool {
        self.sels.get(&selection.0).is_some_and(|s| s.client_owns)
    }

    /// Formats offered by the guest for `selection`, if the guest owns it.
    pub fn agent_formats(&self, selection: ClipboardSelection) -> Option<&[ClipboardFormat]> {
        self.sels
            .get(&selection.0)
            .and_then(|s| s.agent_formats.as_deref())
    }

    /// Requests not yet answered.
    pub fn pending(&self) -> impl Iterator<Item = RequestId> + '_ {
        self.pending.iter().map(|p| p.0)
    }

    /// Take ownership of `selection`, offering `formats`.
    pub fn grab(
        &mut self,
        selection: ClipboardSelection,
        formats: Vec<ClipboardFormat>,
        caps: &Caps,
    ) -> Result<AgentMessage> {
        check_selection(selection, caps)?;
        let serial = if caps.has(Capability::CLIPBOARD_GRAB_SERIAL) {
            let s = self.sel(selection);
            let v = s.serial;
            s.serial = s.serial.wrapping_add(1);
            Some(v)
        } else {
            None
        };
        let s = self.sel(selection);
        s.client_owns = true;
        s.agent_formats = None;
        Ok(AgentMessage::ClipboardGrab {
            selection,
            serial,
            formats,
        })
    }

    /// Give up ownership of `selection`.
    pub fn release(&mut self, selection: ClipboardSelection, caps: &Caps) -> Result<AgentMessage> {
        check_selection(selection, caps)?;
        self.sel(selection).client_owns = false;
        Ok(AgentMessage::ClipboardRelease { selection })
    }

    /// Ask the guest for its data; the answer arrives as
    /// [`ClipboardEvent::Data`] with this id. Timeouts are the caller's job
    /// (see [`cancel`](ClipboardState::cancel)).
    pub fn request(
        &mut self,
        selection: ClipboardSelection,
        format: ClipboardFormat,
        caps: &Caps,
    ) -> Result<(RequestId, AgentMessage)> {
        check_selection(selection, caps)?;
        let id = RequestId(self.next_id);
        self.next_id += 1;
        self.pending.push_back((id, selection, format));
        Ok((id, AgentMessage::ClipboardRequest { selection, format }))
    }

    /// Forget a pending request (timed out). A late answer will then be
    /// reported with `request: None`.
    pub fn cancel(&mut self, id: RequestId) -> bool {
        let before = self.pending.len();
        self.pending.retain(|p| p.0 != id);
        before != self.pending.len()
    }

    /// Answer a guest [`ClipboardEvent::Requested`].
    pub fn data(
        &self,
        selection: ClipboardSelection,
        format: ClipboardFormat,
        data: Vec<u8>,
        caps: &Caps,
    ) -> Result<AgentMessage> {
        check_selection(selection, caps)?;
        if let Some(max) = self.max_clipboard
            && data.len() > max
        {
            return Err(Error::unsupported(format!(
                "clipboard data of {} bytes exceeds limit of {max}",
                data.len()
            )));
        }
        Ok(AgentMessage::Clipboard {
            selection,
            format,
            data,
        })
    }

    /// Interpret a message from the agent. Non-clipboard messages are handed
    /// back unchanged as `Err(msg)`.
    pub fn on_message(
        &mut self,
        msg: AgentMessage,
    ) -> core::result::Result<ClipboardEvent, AgentMessage> {
        Ok(match msg {
            AgentMessage::ClipboardGrab {
                selection,
                serial,
                formats,
            } => {
                let s = self.sel(selection);
                if let Some(serial) = serial {
                    if s.client_owns && serial == s.serial.wrapping_sub(1) {
                        // Both sides grabbed with the same serial: the agent
                        // lets the client win, so must we.
                        return Ok(ClipboardEvent::GrabDiscarded { selection, serial });
                    }
                    s.serial = serial.wrapping_add(1);
                }
                s.client_owns = false;
                s.agent_formats = Some(formats.clone());
                ClipboardEvent::Grabbed { selection, formats }
            }
            AgentMessage::ClipboardRelease { selection } => {
                self.sel(selection).agent_formats = None;
                let mut failed = Vec::new();
                self.pending.retain(|p| {
                    if p.1 == selection {
                        failed.push(p.0);
                        false
                    } else {
                        true
                    }
                });
                ClipboardEvent::Released { selection, failed }
            }
            AgentMessage::ClipboardRequest { selection, format } => {
                ClipboardEvent::Requested { selection, format }
            }
            AgentMessage::Clipboard {
                selection,
                format,
                data,
            } => {
                let pos = self.pending.iter().position(|p| {
                    p.1 == selection && (p.2 == format || format == ClipboardFormat::NONE)
                });
                let request = pos.and_then(|i| self.pending.remove(i)).map(|p| p.0);
                ClipboardEvent::Data {
                    request,
                    selection,
                    format,
                    data,
                }
            }
            other => return Err(other),
        })
    }
}

fn check_selection(selection: ClipboardSelection, caps: &Caps) -> Result<()> {
    if selection != ClipboardSelection::CLIPBOARD && !caps.has(Capability::CLIPBOARD_SELECTION) {
        return Err(Error::unsupported(
            "agent did not negotiate CLIPBOARD_SELECTION; only CLIPBOARD is available",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> Caps {
        Caps::from_caps(&[
            Capability::CLIPBOARD_SELECTION,
            Capability::CLIPBOARD_GRAB_SERIAL,
        ])
    }

    #[test]
    fn serials_follow_agent() {
        let c = caps();
        let mut st = ClipboardState::new();
        let sel = ClipboardSelection::CLIPBOARD;
        let m = st.grab(sel, vec![ClipboardFormat::UTF8_TEXT], &c).unwrap();
        assert!(matches!(
            m,
            AgentMessage::ClipboardGrab {
                serial: Some(0),
                ..
            }
        ));
        assert!(st.client_owns(sel));
        // Agent grabs with the next serial: accepted.
        let ev = st
            .on_message(AgentMessage::ClipboardGrab {
                selection: sel,
                serial: Some(1),
                formats: vec![ClipboardFormat::IMAGE_PNG],
            })
            .unwrap();
        assert!(matches!(ev, ClipboardEvent::Grabbed { .. }));
        assert!(!st.client_owns(sel));
        assert_eq!(
            st.agent_formats(sel),
            Some(&[ClipboardFormat::IMAGE_PNG][..])
        );
        // Our next grab uses serial 2.
        let m = st.grab(sel, vec![], &c).unwrap();
        assert!(matches!(
            m,
            AgentMessage::ClipboardGrab {
                serial: Some(2),
                ..
            }
        ));
        // Racing agent grab with the same serial loses.
        let ev = st
            .on_message(AgentMessage::ClipboardGrab {
                selection: sel,
                serial: Some(2),
                formats: vec![],
            })
            .unwrap();
        assert_eq!(
            ev,
            ClipboardEvent::GrabDiscarded {
                selection: sel,
                serial: 2
            }
        );
        assert!(st.client_owns(sel));
        // Without the serial cap, no serial is sent.
        let m = st
            .grab(
                sel,
                vec![],
                &Caps::from_caps(&[Capability::CLIPBOARD_SELECTION]),
            )
            .unwrap();
        assert!(matches!(
            m,
            AgentMessage::ClipboardGrab { serial: None, .. }
        ));
    }

    #[test]
    fn request_matching() {
        let c = caps();
        let mut st = ClipboardState::new();
        let (a, _) = st
            .request(
                ClipboardSelection::CLIPBOARD,
                ClipboardFormat::UTF8_TEXT,
                &c,
            )
            .unwrap();
        let (b, _) = st
            .request(ClipboardSelection::PRIMARY, ClipboardFormat::UTF8_TEXT, &c)
            .unwrap();
        let (d, _) = st
            .request(
                ClipboardSelection::CLIPBOARD,
                ClipboardFormat::IMAGE_PNG,
                &c,
            )
            .unwrap();
        // Reply for PRIMARY matches b only.
        let ev = st
            .on_message(AgentMessage::Clipboard {
                selection: ClipboardSelection::PRIMARY,
                format: ClipboardFormat::UTF8_TEXT,
                data: b"p".to_vec(),
            })
            .unwrap();
        assert!(matches!(ev, ClipboardEvent::Data { request: Some(x), .. } if x == b));
        // PNG reply matches d even though a is older.
        let ev = st
            .on_message(AgentMessage::Clipboard {
                selection: ClipboardSelection::CLIPBOARD,
                format: ClipboardFormat::IMAGE_PNG,
                data: vec![],
            })
            .unwrap();
        assert!(matches!(ev, ClipboardEvent::Data { request: Some(x), .. } if x == d));
        // NONE answers the oldest pending request on that selection.
        let ev = st
            .on_message(AgentMessage::Clipboard {
                selection: ClipboardSelection::CLIPBOARD,
                format: ClipboardFormat::NONE,
                data: vec![],
            })
            .unwrap();
        assert!(matches!(ev, ClipboardEvent::Data { request: Some(x), .. } if x == a));
        assert_eq!(st.pending().count(), 0);
        // Unsolicited data.
        let ev = st
            .on_message(AgentMessage::Clipboard {
                selection: ClipboardSelection::CLIPBOARD,
                format: ClipboardFormat::UTF8_TEXT,
                data: vec![],
            })
            .unwrap();
        assert!(matches!(ev, ClipboardEvent::Data { request: None, .. }));
    }

    #[test]
    fn release_fails_pending_and_caps_checks() {
        let c = caps();
        let mut st = ClipboardState::new();
        let (a, _) = st
            .request(ClipboardSelection::PRIMARY, ClipboardFormat::UTF8_TEXT, &c)
            .unwrap();
        let (b, _) = st
            .request(
                ClipboardSelection::CLIPBOARD,
                ClipboardFormat::UTF8_TEXT,
                &c,
            )
            .unwrap();
        let ev = st
            .on_message(AgentMessage::ClipboardRelease {
                selection: ClipboardSelection::PRIMARY,
            })
            .unwrap();
        assert_eq!(
            ev,
            ClipboardEvent::Released {
                selection: ClipboardSelection::PRIMARY,
                failed: vec![a]
            }
        );
        assert!(st.cancel(b));
        assert!(!st.cancel(b));
        let none = Caps::new();
        assert!(
            st.request(
                ClipboardSelection::PRIMARY,
                ClipboardFormat::UTF8_TEXT,
                &none
            )
            .is_err()
        );
        assert!(st.release(ClipboardSelection::SECONDARY, &none).is_err());
        st.set_max_outgoing(Some(3));
        assert!(
            st.data(
                ClipboardSelection::CLIPBOARD,
                ClipboardFormat::UTF8_TEXT,
                vec![0; 4],
                &none
            )
            .is_err()
        );
        assert!(
            st.data(
                ClipboardSelection::CLIPBOARD,
                ClipboardFormat::UTF8_TEXT,
                vec![0; 3],
                &none
            )
            .is_ok()
        );
        let other = AgentMessage::ClientDisconnected;
        assert_eq!(st.on_message(other.clone()), Err(other));
    }
}
