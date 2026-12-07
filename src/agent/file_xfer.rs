//! Client → guest file transfer (`VD_AGENT_FILE_XFER_*`), as a pollable
//! state machine.
//!
//! Flow: [`FileXferManager::start`] returns a `FILE_XFER_START` carrying a
//! GLib key file (`[vdagent-file-xfer]`, `name`, `size`). The agent answers
//! with `FILE_XFER_STATUS`: `CAN_SEND_DATA` lets the transfer stream
//! `FILE_XFER_DATA` messages (pulled with [`FileXferManager::next_data`] or
//! [`FileXferManager::pump`]); after the last byte the agent sends `SUCCESS`.
//! Any other status ends the transfer.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, Read};

use super::message::{AgentMessage, FileXferDetail};
use super::stream::AgentSender;
use super::types::*;
use crate::{Error, Result};

/// Payload bytes per `FILE_XFER_DATA` message (spice-gtk's
/// `FILE_XFER_CHUNK_SIZE`, `VD_AGENT_MAX_DATA_SIZE * 32`). The message is
/// then split into `AGENT_DATA` chunks by the [`AgentSender`].
pub const FILE_XFER_CHUNK_SIZE: usize = MAX_DATA_SIZE * 32;

/// Key file group used by `FILE_XFER_START`.
const GROUP: &str = "vdagent-file-xfer";

/// Escape a GLib key file string value the way `g_key_file_set_string`
/// does (`\\`, `\n`, `\t`, `\r`, leading spaces as `\s`). Trailing spaces
/// and tabs are escaped too, since GLib's parser strips them.
fn keyfile_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let lead = s.len() - s.trim_start_matches([' ', '\t']).len();
    let trail_start = s.trim_end_matches([' ', '\t']).len().max(lead);
    for (i, c) in s.char_indices() {
        let edge = i < lead || i >= trail_start;
        match c {
            ' ' if edge => out.push_str("\\s"),
            '\t' if edge => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out
}

fn keyfile_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('s') => out.push(' '),
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Build the `FILE_XFER_START` key file for `name` and `size`, NUL
/// terminated (the Linux agent parses it as a C string):
/// `"[vdagent-file-xfer]\nname=<escaped>\nsize=<size>\n\0"`.
///
/// `name` is the file name the guest should use (normally a base name, as
/// spice-gtk sends); it must not contain NUL.
pub fn file_xfer_keyfile(name: &str, size: u64) -> Result<Vec<u8>> {
    if name.contains('\0') {
        return Err(Error::unsupported("file name contains NUL"));
    }
    let mut s = format!("[{GROUP}]\nname={}\nsize={size}\n", keyfile_escape(name)).into_bytes();
    s.push(0);
    Ok(s)
}

/// Parse a `FILE_XFER_START` key file into `(name, size)`. Tolerates a
/// trailing NUL, comments, blank lines and other groups/keys.
pub fn parse_file_xfer_keyfile(data: &[u8]) -> Result<(String, u64)> {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    let text = core::str::from_utf8(&data[..end])
        .map_err(|_| Error::protocol("file-xfer key file is not UTF-8"))?;
    let mut in_group = false;
    let (mut name, mut size) = (None, None);
    for line in text.lines() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(g) = line.strip_prefix('[') {
            in_group = g.trim_end().strip_suffix(']') == Some(GROUP);
            continue;
        }
        if !in_group {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim_start().trim_end_matches([' ', '\t', '\r']);
        match k.trim_end() {
            "name" => name = Some(keyfile_unescape(v)),
            "size" => {
                size = Some(
                    v.parse::<u64>()
                        .map_err(|_| Error::protocol("file-xfer key file: bad size"))?,
                )
            }
            _ => {}
        }
    }
    match (name, size) {
        (Some(n), Some(s)) => Ok((n, s)),
        _ => Err(Error::protocol("file-xfer key file: missing name or size")),
    }
}

/// Why a transfer failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum FileXferError {
    /// The agent reported `ERROR`, possibly with detail.
    Agent {
        /// Error domain and code, when the agent sent them.
        detail: Option<(FileXferErrorType, u32)>,
    },
    /// Not enough space in the guest (free space in bytes, if sent).
    NotEnoughSpace {
        /// Free space reported by the guest.
        free_space: Option<u64>,
    },
    /// The guest session is locked.
    SessionLocked,
    /// No session agent is running in the guest.
    AgentNotConnected,
    /// File transfer is disabled in the guest.
    Disabled,
    /// Unknown status value from the agent.
    Status(FileXferStatus),
    /// Reading the source failed.
    Io(io::Error),
    /// The source ended before the announced size.
    ShortRead {
        /// Bytes sent before EOF.
        sent: u64,
        /// Announced size.
        size: u64,
    },
    /// The agent went away.
    Disconnected,
}

impl fmt::Display for FileXferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileXferError::Agent { detail: None } => f.write_str("guest agent error"),
            FileXferError::Agent {
                detail: Some((t, c)),
            } => write!(f, "guest agent error ({t:?} code {c})"),
            FileXferError::NotEnoughSpace {
                free_space: Some(n),
            } => write!(f, "not enough space in guest ({n} bytes free)"),
            FileXferError::NotEnoughSpace { free_space: None } => {
                f.write_str("not enough space in guest")
            }
            FileXferError::SessionLocked => f.write_str("guest session is locked"),
            FileXferError::AgentNotConnected => f.write_str("guest session agent not running"),
            FileXferError::Disabled => f.write_str("file transfer disabled in guest"),
            FileXferError::Status(s) => write!(f, "unexpected status {s:?}"),
            FileXferError::Io(e) => write!(f, "reading source: {e}"),
            FileXferError::ShortRead { sent, size } => {
                write!(f, "source ended after {sent} of {size} bytes")
            }
            FileXferError::Disconnected => f.write_str("agent disconnected"),
        }
    }
}

impl std::error::Error for FileXferError {}

/// Progress/outcome notifications, from [`FileXferManager::poll_event`].
#[derive(Debug)]
#[non_exhaustive]
pub enum FileXferEvent {
    /// The agent accepted the transfer and data is flowing.
    Accepted {
        /// Transfer id.
        id: u32,
    },
    /// `sent` of `total` bytes have been produced.
    Progress {
        /// Transfer id.
        id: u32,
        /// Bytes produced so far.
        sent: u64,
        /// File size.
        total: u64,
    },
    /// The guest confirmed the complete file.
    Completed {
        /// Transfer id.
        id: u32,
    },
    /// Cancelled locally ([`FileXferManager::cancel`]) or by the guest.
    Cancelled {
        /// Transfer id.
        id: u32,
        /// The guest cancelled.
        by_agent: bool,
    },
    /// The transfer failed.
    Failed {
        /// Transfer id.
        id: u32,
        /// Reason.
        error: FileXferError,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// START sent, waiting for CAN_SEND_DATA.
    WaitingAgent,
    /// Producing DATA.
    Sending,
    /// All data produced, waiting for SUCCESS.
    WaitingSuccess,
}

struct Xfer {
    size: u64,
    sent: u64,
    reader: Box<dyn Read + Send>,
    state: State,
}

/// Tracks client → guest transfers. The caller drives it: send the messages
/// it returns, feed it agent `FILE_XFER_STATUS` messages, pull data when the
/// sender has room, and drain events.
///
/// Reading the source happens inside [`next_data`](FileXferManager::next_data)
/// / [`pump`](FileXferManager::pump), synchronously.
pub struct FileXferManager {
    next_id: u32,
    xfers: BTreeMap<u32, Xfer>,
    /// Round-robin position: the last id that produced data.
    cursor: u32,
    events: VecDeque<FileXferEvent>,
    buf: Vec<u8>,
}

impl fmt::Debug for FileXferManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileXferManager")
            .field("active", &self.xfers.keys().collect::<Vec<_>>())
            .field("pending_events", &self.events.len())
            .finish()
    }
}

impl Default for FileXferManager {
    fn default() -> Self {
        FileXferManager::new()
    }
}

impl FileXferManager {
    /// No transfers.
    pub fn new() -> FileXferManager {
        FileXferManager {
            next_id: 1,
            xfers: BTreeMap::new(),
            cursor: 0,
            events: VecDeque::new(),
            buf: Vec::new(),
        }
    }

    /// Number of transfers in progress.
    pub fn active(&self) -> usize {
        self.xfers.len()
    }

    /// Whether any transfer has data ready to send.
    pub fn has_data(&self) -> bool {
        self.xfers.values().any(|x| x.state == State::Sending)
    }

    /// Start sending `size` bytes read from `reader` as `name`. Returns the
    /// transfer id and the `FILE_XFER_START` message to queue.
    ///
    /// `agent_caps` are the agent's announced capabilities; fails with
    /// [`Error::Unsupported`] if the agent announced `FILE_XFER_DISABLED`.
    pub fn start(
        &mut self,
        name: &str,
        size: u64,
        reader: Box<dyn Read + Send>,
        agent_caps: &Caps,
    ) -> Result<(u32, AgentMessage)> {
        if agent_caps.has(Capability::FILE_XFER_DISABLED) {
            return Err(Error::unsupported("file transfer is disabled in the guest"));
        }
        let keyfile = file_xfer_keyfile(name, size)?;
        let mut id = self.next_id;
        while id == 0 || self.xfers.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        self.next_id = id.wrapping_add(1);
        self.xfers.insert(
            id,
            Xfer {
                size,
                sent: 0,
                reader,
                state: State::WaitingAgent,
            },
        );
        Ok((id, AgentMessage::FileXferStart { id, keyfile }))
    }

    /// Cancel transfer `id`; returns the `STATUS CANCELLED` message to queue,
    /// or `None` if the id is unknown.
    pub fn cancel(&mut self, id: u32) -> Option<AgentMessage> {
        self.xfers.remove(&id)?;
        self.events.push_back(FileXferEvent::Cancelled {
            id,
            by_agent: false,
        });
        Some(status_msg(id, FileXferStatus::CANCELLED))
    }

    /// Fail every transfer (the agent disconnected).
    pub fn agent_disconnected(&mut self) {
        for id in core::mem::take(&mut self.xfers).into_keys() {
            self.events.push_back(FileXferEvent::Failed {
                id,
                error: FileXferError::Disconnected,
            });
        }
    }

    /// Handle a message from the agent. File transfer statuses are consumed
    /// (`Ok(())`); anything else is handed back as `Err(msg)`.
    pub fn on_message(&mut self, msg: AgentMessage) -> core::result::Result<(), AgentMessage> {
        match msg {
            AgentMessage::FileXferStatus { id, status, detail } => {
                self.on_status(id, status, detail);
                Ok(())
            }
            other => Err(other),
        }
    }

    /// Handle `FILE_XFER_STATUS` for `id`. Unknown ids are ignored (e.g. a
    /// status crossing our cancel).
    pub fn on_status(&mut self, id: u32, status: FileXferStatus, detail: FileXferDetail) {
        let Some(x) = self.xfers.get_mut(&id) else {
            return;
        };
        if status == FileXferStatus::CAN_SEND_DATA {
            if x.state == State::WaitingAgent {
                x.state = State::Sending;
                self.events.push_back(FileXferEvent::Accepted { id });
            }
            return;
        }
        self.xfers.remove(&id);
        let error = match status {
            FileXferStatus::SUCCESS => {
                self.events.push_back(FileXferEvent::Completed { id });
                return;
            }
            FileXferStatus::CANCELLED => {
                self.events
                    .push_back(FileXferEvent::Cancelled { id, by_agent: true });
                return;
            }
            FileXferStatus::ERROR => FileXferError::Agent {
                detail: match detail {
                    FileXferDetail::Error { error_type, code } => Some((error_type, code)),
                    _ => None,
                },
            },
            FileXferStatus::NOT_ENOUGH_SPACE => FileXferError::NotEnoughSpace {
                free_space: match detail {
                    FileXferDetail::NotEnoughSpace { free_space } => Some(free_space),
                    _ => None,
                },
            },
            FileXferStatus::SESSION_LOCKED => FileXferError::SessionLocked,
            FileXferStatus::VDAGENT_NOT_CONNECTED => FileXferError::AgentNotConnected,
            FileXferStatus::DISABLED => FileXferError::Disabled,
            s => FileXferError::Status(s),
        };
        self.events.push_back(FileXferEvent::Failed { id, error });
    }

    /// Produce the next message to send: a `FILE_XFER_DATA` of up to
    /// [`FILE_XFER_CHUNK_SIZE`] bytes from the next transfer (round-robin),
    /// or a `STATUS ERROR` if reading its source failed. `None` when no
    /// transfer is ready to send.
    pub fn next_data(&mut self) -> Option<AgentMessage> {
        let id = self
            .xfers
            .range(self.cursor.saturating_add(1)..)
            .chain(self.xfers.range(..=self.cursor))
            .find(|(_, x)| x.state == State::Sending)
            .map(|(&id, _)| id)?;
        self.cursor = id;
        let x = self.xfers.get_mut(&id)?;
        let want = usize::try_from(x.size - x.sent)
            .unwrap_or(usize::MAX)
            .min(FILE_XFER_CHUNK_SIZE);
        self.buf.resize(want, 0);
        let mut got = 0;
        let mut err = None;
        while got < want {
            match x.reader.read(&mut self.buf[got..want]) {
                Ok(0) => break,
                Ok(n) => got += n.min(want - got),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    err = Some(FileXferError::Io(e));
                    break;
                }
            }
        }
        if err.is_none() && got < want {
            err = Some(FileXferError::ShortRead {
                sent: x.sent + got as u64,
                size: x.size,
            });
        }
        if let Some(error) = err {
            self.xfers.remove(&id);
            self.events.push_back(FileXferEvent::Failed { id, error });
            return Some(status_msg(id, FileXferStatus::ERROR));
        }
        x.sent += got as u64;
        if x.sent == x.size {
            // An empty file still gets one (empty) DATA message.
            x.state = State::WaitingSuccess;
        }
        self.events.push_back(FileXferEvent::Progress {
            id,
            sent: x.sent,
            total: x.size,
        });
        Some(AgentMessage::FileXferData {
            id,
            data: self.buf[..got].to_vec(),
        })
    }

    /// Queue data on `sender` while it holds fewer than `high_water` bytes,
    /// so file data never floods the queue ahead of interactive messages.
    /// Returns the number of messages queued.
    pub fn pump(
        &mut self,
        sender: &mut AgentSender,
        caps: &Caps,
        high_water: usize,
    ) -> Result<usize> {
        let mut n = 0;
        while sender.queued_bytes() < high_water {
            let Some(m) = self.next_data() else { break };
            sender.push_message(&m, caps)?;
            n += 1;
        }
        Ok(n)
    }

    /// Next event.
    pub fn poll_event(&mut self) -> Option<FileXferEvent> {
        self.events.pop_front()
    }
}

fn status_msg(id: u32, status: FileXferStatus) -> AgentMessage {
    // Client → agent statuses never carry detail: the agent requires the
    // message to be exactly 8 bytes.
    AgentMessage::FileXferStatus {
        id,
        status,
        detail: FileXferDetail::None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::stream::AgentReceiver;
    use super::*;
    use std::io::Cursor;

    #[test]
    fn keyfile_format() {
        let k = file_xfer_keyfile("report.pdf", 1234).unwrap();
        assert_eq!(k, b"[vdagent-file-xfer]\nname=report.pdf\nsize=1234\n\0");
        let k = file_xfer_keyfile(" a b\\c\nd\t ", 0).unwrap();
        assert_eq!(
            k,
            b"[vdagent-file-xfer]\nname=\\sa b\\\\c\\nd\\t\\s\nsize=0\n\0"
        );
        assert_eq!(
            parse_file_xfer_keyfile(&k).unwrap(),
            (" a b\\c\nd\t ".into(), 0)
        );
        assert!(file_xfer_keyfile("a\0b", 1).is_err());
        let other = b"# c\n[other]\nname=x\n\n[vdagent-file-xfer]\nsize = 7\nname = f\xc3\xa9\nfile-xfer-nr=1\n";
        assert_eq!(
            parse_file_xfer_keyfile(other).unwrap(),
            ("f\u{e9}".into(), 7)
        );
        assert!(parse_file_xfer_keyfile(b"[vdagent-file-xfer]\nname=x\n").is_err());
        assert!(parse_file_xfer_keyfile(b"[vdagent-file-xfer]\nname=x\nsize=-1\n").is_err());
        assert!(parse_file_xfer_keyfile(b"\xff\xfe").is_err());
    }

    /// Minimal fake guest agent: parses what the client sends and answers
    /// like the Linux vdagent.
    struct FakeAgent {
        rx: AgentReceiver,
        files: BTreeMap<u32, (String, u64, Vec<u8>)>,
        done: Vec<(String, Vec<u8>)>,
        free_space: u64,
        replies: Vec<AgentMessage>,
    }

    impl FakeAgent {
        fn new(free_space: u64) -> FakeAgent {
            FakeAgent {
                rx: AgentReceiver::new(),
                files: BTreeMap::new(),
                done: Vec::new(),
                free_space,
                replies: Vec::new(),
            }
        }
        fn feed(&mut self, chunk: &[u8]) {
            assert!(chunk.len() <= MAX_DATA_SIZE);
            self.rx.feed(chunk).unwrap();
            while let Some(raw) = self.rx.pop() {
                match raw.decode(&Caps::new()).unwrap() {
                    AgentMessage::FileXferStart { id, keyfile } => {
                        let (name, size) = parse_file_xfer_keyfile(&keyfile).unwrap();
                        let (status, detail) = if size > self.free_space {
                            (
                                FileXferStatus::NOT_ENOUGH_SPACE,
                                FileXferDetail::NotEnoughSpace {
                                    free_space: self.free_space,
                                },
                            )
                        } else {
                            self.files.insert(id, (name, size, Vec::new()));
                            (FileXferStatus::CAN_SEND_DATA, FileXferDetail::None)
                        };
                        self.replies
                            .push(AgentMessage::FileXferStatus { id, status, detail });
                    }
                    AgentMessage::FileXferData { id, data } => {
                        let Some(f) = self.files.get_mut(&id) else {
                            continue;
                        };
                        f.2.extend_from_slice(&data);
                        if f.2.len() as u64 >= f.1 {
                            let (name, size, d) = self.files.remove(&id).unwrap();
                            let status = if d.len() as u64 == size {
                                FileXferStatus::SUCCESS
                            } else {
                                FileXferStatus::ERROR
                            };
                            self.done.push((name, d));
                            self.replies.push(AgentMessage::FileXferStatus {
                                id,
                                status,
                                detail: FileXferDetail::None,
                            });
                        }
                    }
                    AgentMessage::FileXferStatus { id, status, detail } => {
                        assert_eq!(detail, FileXferDetail::None);
                        assert_ne!(status, FileXferStatus::CAN_SEND_DATA);
                        self.files.remove(&id);
                    }
                    m => panic!("unexpected {m:?}"),
                }
            }
        }
    }

    /// Run client and agent until quiescent; returns client events.
    fn run(
        mgr: &mut FileXferManager,
        sender: &mut AgentSender,
        agent: &mut FakeAgent,
    ) -> Vec<FileXferEvent> {
        let caps = Caps::new();
        let mut events = Vec::new();
        for _ in 0..100_000 {
            mgr.pump(sender, &caps, 4 * FILE_XFER_CHUNK_SIZE).unwrap();
            let mut progressed = false;
            while let Some(c) = sender.next_chunk() {
                agent.feed(&c);
                sender.add_tokens(1); // the server hands the token back
                progressed = true;
            }
            for r in agent.replies.drain(..) {
                mgr.on_message(r).unwrap();
                progressed = true;
            }
            while let Some(e) = mgr.poll_event() {
                events.push(e);
            }
            if !progressed && !mgr.has_data() {
                break;
            }
        }
        events
    }

    fn content(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    #[test]
    fn end_to_end_multiple_files() {
        let mut mgr = FileXferManager::new();
        let mut sender = AgentSender::new();
        sender.set_tokens(10);
        let mut agent = FakeAgent::new(u64::MAX);
        let caps = Caps::new();
        let a = content(200_000, 1);
        let b = content(5, 2);
        let (ia, m) = mgr
            .start(
                "a.bin",
                a.len() as u64,
                Box::new(Cursor::new(a.clone())),
                &caps,
            )
            .unwrap();
        sender.push_message(&m, &caps).unwrap();
        let (ib, m) = mgr
            .start(
                "b b.txt",
                b.len() as u64,
                Box::new(Cursor::new(b.clone())),
                &caps,
            )
            .unwrap();
        sender.push_message(&m, &caps).unwrap();
        let (ic, m) = mgr.start("empty", 0, Box::new(io::empty()), &caps).unwrap();
        sender.push_message(&m, &caps).unwrap();
        assert_eq!(mgr.active(), 3);

        let events = run(&mut mgr, &mut sender, &mut agent);
        assert_eq!(mgr.active(), 0);
        let mut done = agent.done.clone();
        done.sort();
        assert_eq!(
            done,
            vec![
                ("a.bin".into(), a.clone()),
                ("b b.txt".into(), b),
                ("empty".into(), vec![])
            ]
        );
        for id in [ia, ib, ic] {
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, FileXferEvent::Completed { id: x } if *x == id))
            );
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, FileXferEvent::Accepted { id: x } if *x == id))
            );
        }
        let last_progress_a = events
            .iter()
            .filter_map(|e| match e {
                FileXferEvent::Progress { id, sent, total } if *id == ia => Some((*sent, *total)),
                _ => None,
            })
            .next_back();
        assert_eq!(last_progress_a, Some((a.len() as u64, a.len() as u64)));
    }

    #[test]
    fn not_enough_space_detail() {
        let mut mgr = FileXferManager::new();
        let mut sender = AgentSender::new();
        sender.set_tokens(10);
        let mut agent = FakeAgent::new(100);
        let caps = Caps::new();
        let (id, m) = mgr
            .start("big", 1000, Box::new(Cursor::new(vec![0; 1000])), &caps)
            .unwrap();
        sender.push_message(&m, &caps).unwrap();
        let events = run(&mut mgr, &mut sender, &mut agent);
        assert!(matches!(
            events.as_slice(),
            [FileXferEvent::Failed {
                id: x,
                error: FileXferError::NotEnoughSpace { free_space: Some(100) }
            }] if *x == id
        ));
        assert!(agent.done.is_empty());
    }

    #[test]
    fn short_read_and_io_error() {
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("boom"))
            }
        }
        let mut mgr = FileXferManager::new();
        let mut sender = AgentSender::new();
        sender.set_tokens(10);
        let mut agent = FakeAgent::new(u64::MAX);
        let caps = Caps::new();
        let (i1, m) = mgr
            .start("short", 100, Box::new(Cursor::new(vec![1; 10])), &caps)
            .unwrap();
        sender.push_message(&m, &caps).unwrap();
        let (i2, m) = mgr.start("fail", 100, Box::new(Failing), &caps).unwrap();
        sender.push_message(&m, &caps).unwrap();
        let events = run(&mut mgr, &mut sender, &mut agent);
        assert!(events.iter().any(|e| matches!(e,
            FileXferEvent::Failed { id, error: FileXferError::ShortRead { sent: 10, size: 100 } } if *id == i1)));
        assert!(events.iter().any(
            |e| matches!(e, FileXferEvent::Failed { id, error: FileXferError::Io(_) } if *id == i2)
        ));
        assert!(agent.files.is_empty(), "agent got the ERROR status");
        assert_eq!(mgr.active(), 0);
    }

    #[test]
    fn cancel_and_statuses() {
        let caps = Caps::new();
        let mut mgr = FileXferManager::new();
        let (id, _) = mgr.start("x", 10, Box::new(io::repeat(0)), &caps).unwrap();
        assert!(mgr.next_data().is_none(), "not accepted yet");
        mgr.on_status(id, FileXferStatus::CAN_SEND_DATA, FileXferDetail::None);
        assert!(mgr.has_data());
        assert_eq!(
            mgr.cancel(id),
            Some(AgentMessage::FileXferStatus {
                id,
                status: FileXferStatus::CANCELLED,
                detail: FileXferDetail::None
            })
        );
        assert!(mgr.cancel(id).is_none());
        assert!(mgr.next_data().is_none());
        // A late status for the cancelled id is ignored.
        mgr.on_status(id, FileXferStatus::SUCCESS, FileXferDetail::None);
        let ev: Vec<_> = std::iter::from_fn(|| mgr.poll_event()).collect();
        assert!(matches!(
            ev.as_slice(),
            [
                FileXferEvent::Accepted { .. },
                FileXferEvent::Cancelled {
                    by_agent: false,
                    ..
                }
            ]
        ));

        let cases = [
            (FileXferStatus::CANCELLED, FileXferDetail::None),
            (
                FileXferStatus::ERROR,
                FileXferDetail::Error {
                    error_type: FileXferErrorType::GLIB_IO,
                    code: 3,
                },
            ),
            (FileXferStatus::ERROR, FileXferDetail::None),
            (FileXferStatus::SESSION_LOCKED, FileXferDetail::None),
            (FileXferStatus::VDAGENT_NOT_CONNECTED, FileXferDetail::None),
            (FileXferStatus::DISABLED, FileXferDetail::None),
            (FileXferStatus(77), FileXferDetail::None),
        ];
        for (status, detail) in cases {
            let (id, _) = mgr.start("y", 1, Box::new(io::repeat(0)), &caps).unwrap();
            mgr.on_status(id, status, detail);
            let e = mgr.poll_event().unwrap();
            let s = format!("{e:?}");
            match e {
                FileXferEvent::Cancelled { by_agent: true, .. } => {
                    assert_eq!(status, FileXferStatus::CANCELLED)
                }
                FileXferEvent::Failed { error, .. } => {
                    let _ = error.to_string();
                    match status {
                        FileXferStatus::ERROR => {
                            assert!(matches!(error, FileXferError::Agent { .. }))
                        }
                        FileXferStatus::SESSION_LOCKED => {
                            assert!(matches!(error, FileXferError::SessionLocked))
                        }
                        FileXferStatus::VDAGENT_NOT_CONNECTED => {
                            assert!(matches!(error, FileXferError::AgentNotConnected))
                        }
                        FileXferStatus::DISABLED => {
                            assert!(matches!(error, FileXferError::Disabled))
                        }
                        _ => assert!(matches!(error, FileXferError::Status(FileXferStatus(77)))),
                    }
                }
                _ => panic!("{s}"),
            }
        }
        assert_eq!(mgr.active(), 0);

        // Disabled by caps.
        let disabled = Caps::from_caps(&[Capability::FILE_XFER_DISABLED]);
        assert!(mgr.start("z", 1, Box::new(io::empty()), &disabled).is_err());

        // Agent disconnect fails everything.
        mgr.start("z", 1, Box::new(io::empty()), &caps).unwrap();
        mgr.agent_disconnected();
        assert!(matches!(
            mgr.poll_event(),
            Some(FileXferEvent::Failed {
                error: FileXferError::Disconnected,
                ..
            })
        ));
        assert_eq!(
            mgr.on_message(AgentMessage::ClientDisconnected),
            Err(AgentMessage::ClientDisconnected)
        );
    }

    #[test]
    fn round_robin_and_chunk_size() {
        let caps = Caps::new();
        let mut mgr = FileXferManager::new();
        let mut ids = Vec::new();
        for _ in 0..3 {
            let (id, _) = mgr
                .start(
                    "f",
                    3 * FILE_XFER_CHUNK_SIZE as u64,
                    Box::new(io::repeat(7)),
                    &caps,
                )
                .unwrap();
            mgr.on_status(id, FileXferStatus::CAN_SEND_DATA, FileXferDetail::None);
            ids.push(id);
        }
        let order: Vec<u32> = (0..6)
            .map(|_| match mgr.next_data().unwrap() {
                AgentMessage::FileXferData { id, data } => {
                    assert_eq!(data.len(), FILE_XFER_CHUNK_SIZE);
                    id
                }
                m => panic!("{m:?}"),
            })
            .collect();
        assert_eq!(order, [ids.clone(), ids].concat());
    }
}
