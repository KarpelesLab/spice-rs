//! Agent message framing over main-channel `AGENT_DATA`: token-gated
//! chunking of outgoing messages, reassembly of incoming ones, and
//! server-token accounting.

use std::collections::VecDeque;

use super::message::{AgentHeader, AgentMessage};
use super::types::*;
use crate::{Error, Result};

/// Outgoing agent queue, gated by client→agent tokens.
///
/// Each call to [`next_chunk`](AgentSender::next_chunk) yields the payload of
/// one main-channel `AGENT_DATA` message (at most [`MAX_DATA_SIZE`] bytes)
/// and consumes one token. Tokens come from `MAIN_INIT.agent_tokens`,
/// `AGENT_CONNECTED_TOKENS` and `AGENT_TOKEN`.
///
/// A chunk never spans two agent messages: the server's agent message
/// filter expects every agent message to start at the beginning of an
/// `AGENT_DATA` payload.
#[derive(Debug, Default)]
pub struct AgentSender {
    tokens: u32,
    queue: VecDeque<Vec<u8>>,
    /// Bytes of `queue[0]` already sent.
    offset: usize,
    queued_bytes: usize,
}

impl AgentSender {
    /// Empty queue with no tokens.
    pub fn new() -> AgentSender {
        AgentSender::default()
    }

    /// Queue a fully serialized agent message (header + payload, as produced
    /// by [`AgentMessage::encode`]). Empty buffers are ignored.
    pub fn push(&mut self, msg: Vec<u8>) {
        if msg.is_empty() {
            return;
        }
        self.queued_bytes += msg.len();
        self.queue.push_back(msg);
    }

    /// Serialize `msg` with the negotiated `caps` and queue it.
    pub fn push_message(&mut self, msg: &AgentMessage, caps: &Caps) -> Result<()> {
        self.push(msg.encode(caps)?);
        Ok(())
    }

    /// Add client→agent tokens (`AGENT_TOKEN`). Saturates.
    pub fn add_tokens(&mut self, n: u32) {
        self.tokens = self.tokens.saturating_add(n);
    }

    /// Replace the token count (`MAIN_INIT`, `AGENT_CONNECTED_TOKENS`).
    pub fn set_tokens(&mut self, n: u32) {
        self.tokens = n;
    }

    /// Tokens currently available.
    pub fn tokens(&self) -> u32 {
        self.tokens
    }

    /// Bytes not yet handed out by [`next_chunk`](AgentSender::next_chunk).
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }

    /// Messages not yet completely sent.
    pub fn queued_messages(&self) -> usize {
        self.queue.len()
    }

    /// Nothing left to send.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Drop every queued message (agent disconnected). Tokens are kept.
    pub fn clear(&mut self) {
        self.queue.clear();
        self.offset = 0;
        self.queued_bytes = 0;
    }

    /// Next `AGENT_DATA` payload, if there is data and a token. Consumes one
    /// token.
    pub fn next_chunk(&mut self) -> Option<Vec<u8>> {
        if self.tokens == 0 {
            return None;
        }
        let front = self.queue.front()?;
        let end = (self.offset + MAX_DATA_SIZE).min(front.len());
        let chunk = front[self.offset..end].to_vec();
        self.queued_bytes -= chunk.len();
        if end == front.len() {
            self.queue.pop_front();
            self.offset = 0;
        } else {
            self.offset = end;
        }
        self.tokens -= 1;
        Some(chunk)
    }
}

/// A reassembled incoming agent message, not yet decoded (decoding depends
/// on capabilities that may change between messages).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawAgentMessage {
    /// Message type.
    pub msg_type: MessageType,
    /// Opaque header value.
    pub opaque: u64,
    /// Payload.
    pub data: Vec<u8>,
}

impl RawAgentMessage {
    /// Decode with the negotiated capabilities.
    pub fn decode(&self, caps: &Caps) -> Result<AgentMessage> {
        AgentMessage::decode(self.msg_type, &self.data, caps)
    }
}

/// Reassembles the agent message stream carried by `AGENT_DATA` payloads.
///
/// The payloads form a byte stream of back-to-back `VDAgentMessage`s split
/// at arbitrary points: one payload may hold part of a header, several
/// messages, or the tail of one message and the head of the next.
///
/// Messages larger than the configured maximum, or whose header has a
/// protocol other than [`PROTOCOL`], are skipped (their payload is discarded
/// as it arrives, without buffering) so the stream stays in sync;
/// [`feed`](AgentReceiver::feed) reports that as an error.
#[derive(Debug)]
pub struct AgentReceiver {
    max_size: u32,
    hdr: [u8; HEADER_SIZE],
    hdr_len: usize,
    body: Option<(AgentHeader, Vec<u8>)>,
    skip: u64,
    out: VecDeque<RawAgentMessage>,
}

impl Default for AgentReceiver {
    fn default() -> Self {
        AgentReceiver::new()
    }
}

/// Initial buffer reservation for a message body; larger bodies grow as
/// data actually arrives, so a lying header cannot force a big allocation.
const INITIAL_BODY_CAPACITY: usize = 64 * 1024;

impl AgentReceiver {
    /// Receiver with the [`DEFAULT_MAX_MESSAGE_SIZE`] limit.
    pub fn new() -> AgentReceiver {
        AgentReceiver::with_max_message_size(DEFAULT_MAX_MESSAGE_SIZE)
    }

    /// Receiver accepting messages whose payload is at most `max` bytes.
    pub fn with_max_message_size(max: u32) -> AgentReceiver {
        AgentReceiver {
            max_size: max,
            hdr: [0; HEADER_SIZE],
            hdr_len: 0,
            body: None,
            skip: 0,
            out: VecDeque::new(),
        }
    }

    /// Configured payload size limit.
    pub fn max_message_size(&self) -> u32 {
        self.max_size
    }

    /// Discard any partial message (agent disconnected / reconnected).
    /// Completed messages not yet popped are kept.
    pub fn reset(&mut self) {
        self.hdr_len = 0;
        self.body = None;
        self.skip = 0;
    }

    /// Feed one `AGENT_DATA` payload. All bytes are always consumed; complete
    /// messages become available from [`pop`](AgentReceiver::pop). Returns
    /// the first error encountered (oversized or wrong-protocol message being
    /// skipped); later messages in `data` are still processed.
    pub fn feed(&mut self, mut data: &[u8]) -> Result<()> {
        let mut err = None;
        while !data.is_empty() {
            if self.skip > 0 {
                let n = usize::try_from(self.skip)
                    .unwrap_or(usize::MAX)
                    .min(data.len());
                self.skip -= n as u64;
                data = &data[n..];
                continue;
            }
            if let Some((hdr, body)) = &mut self.body {
                let want = hdr.size as usize - body.len();
                let n = want.min(data.len());
                body.extend_from_slice(&data[..n]);
                data = &data[n..];
                if body.len() == hdr.size as usize {
                    self.finish_body();
                }
                continue;
            }
            let n = (HEADER_SIZE - self.hdr_len).min(data.len());
            self.hdr[self.hdr_len..self.hdr_len + n].copy_from_slice(&data[..n]);
            self.hdr_len += n;
            data = &data[n..];
            if self.hdr_len < HEADER_SIZE {
                continue;
            }
            self.hdr_len = 0;
            let hdr = AgentHeader::from_bytes(&self.hdr);
            if hdr.protocol != PROTOCOL || hdr.size > self.max_size {
                self.skip = u64::from(hdr.size);
                if err.is_none() {
                    err = Some(if hdr.protocol != PROTOCOL {
                        Error::protocol(format!(
                            "agent message with protocol {} (type {:?}, {} bytes) skipped",
                            hdr.protocol, hdr.msg_type, hdr.size
                        ))
                    } else {
                        Error::protocol(format!(
                            "agent message {:?} of {} bytes exceeds limit of {} bytes; skipped",
                            hdr.msg_type, hdr.size, self.max_size
                        ))
                    });
                }
                continue;
            }
            let cap = (hdr.size as usize).min(INITIAL_BODY_CAPACITY);
            self.body = Some((hdr, Vec::with_capacity(cap)));
            if hdr.size == 0 {
                self.finish_body();
            }
        }
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn finish_body(&mut self) {
        if let Some((hdr, data)) = self.body.take() {
            self.out.push_back(RawAgentMessage {
                msg_type: hdr.msg_type,
                opaque: hdr.opaque,
                data,
            });
        }
    }

    /// Next complete message.
    pub fn pop(&mut self) -> Option<RawAgentMessage> {
        self.out.pop_front()
    }

    /// Whether a message is partially received.
    pub fn is_mid_message(&self) -> bool {
        self.hdr_len > 0 || self.body.is_some() || self.skip > 0
    }
}

/// Server→client agent token accounting.
///
/// The client grants the server `window` tokens in `AGENT_START`; each
/// main-channel `AGENT_DATA` message the server sends consumes one,
/// regardless of how many agent messages it contains. Call
/// [`on_agent_data`](ServerTokens::on_agent_data) once per received
/// `AGENT_DATA`; when it returns `Some(n)`, send `AGENT_TOKEN(n)`.
///
/// Tokens are returned once half the window is used so the server never
/// stalls waiting for them. A window of `u32::MAX` means unlimited (what
/// spice-gtk does): no `AGENT_TOKEN` is ever needed.
#[derive(Clone, Debug)]
pub struct ServerTokens {
    window: u32,
    consumed: u32,
}

impl Default for ServerTokens {
    fn default() -> Self {
        ServerTokens::new(SERVER_TOKEN_AMOUNT)
    }
}

impl ServerTokens {
    /// Accounting for a window of `window` tokens (at least 1).
    pub fn new(window: u32) -> ServerTokens {
        ServerTokens {
            window: window.max(1),
            consumed: 0,
        }
    }

    /// Unlimited tokens.
    pub fn unlimited() -> ServerTokens {
        ServerTokens::new(u32::MAX)
    }

    /// Value to send in `AGENT_START.num_tokens`.
    pub fn initial(&self) -> u32 {
        self.window
    }

    /// Restart accounting (a new `AGENT_START` was sent).
    pub fn reset(&mut self) {
        self.consumed = 0;
    }

    /// Record one received `AGENT_DATA`; returns the number of tokens to
    /// give back with `AGENT_TOKEN`, if it is time to.
    pub fn on_agent_data(&mut self) -> Option<u32> {
        if self.window == u32::MAX {
            return None;
        }
        self.consumed = self.consumed.saturating_add(1);
        if self.consumed >= self.window.div_ceil(2) {
            Some(core::mem::take(&mut self.consumed))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small deterministic PRNG (xorshift64*).
    pub(crate) struct Rng(u64);
    impl Rng {
        pub(crate) fn new(seed: u64) -> Rng {
            Rng(seed.max(1))
        }
        pub(crate) fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        pub(crate) fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    fn sample_messages() -> Vec<AgentMessage> {
        vec![
            AgentMessage::AnnounceCapabilities {
                request: false,
                caps: Caps::client_default(),
            },
            AgentMessage::ClientDisconnected,
            AgentMessage::Clipboard {
                selection: ClipboardSelection::CLIPBOARD,
                format: ClipboardFormat::IMAGE_PNG,
                data: (0..10_000u32).map(|i| (i * 7) as u8).collect(),
            },
            AgentMessage::ClipboardGrab {
                selection: ClipboardSelection::PRIMARY,
                serial: Some(3),
                formats: vec![ClipboardFormat::UTF8_TEXT],
            },
            AgentMessage::FileXferStatus {
                id: 9,
                status: FileXferStatus::SUCCESS,
                detail: super::super::FileXferDetail::None,
            },
            AgentMessage::Unknown {
                msg_type: MessageType(200),
                data: vec![],
            },
            AgentMessage::Clipboard {
                selection: ClipboardSelection::SECONDARY,
                format: ClipboardFormat::UTF8_TEXT,
                data: b"x".repeat(2048 - 28),
            },
        ]
    }

    fn caps() -> Caps {
        Caps::from_caps(&[
            Capability::CLIPBOARD_SELECTION,
            Capability::CLIPBOARD_GRAB_SERIAL,
        ])
    }

    #[test]
    fn sender_chunks_and_tokens() {
        let mut s = AgentSender::new();
        let big = AgentMessage::Clipboard {
            selection: ClipboardSelection::CLIPBOARD,
            format: ClipboardFormat::UTF8_TEXT,
            data: vec![b'a'; 5000],
        };
        s.push_message(&big, &caps()).unwrap();
        s.push_message(&AgentMessage::ClientDisconnected, &caps())
            .unwrap();
        assert_eq!(s.queued_bytes(), 20 + 8 + 5000 + 20);
        assert_eq!(s.next_chunk(), None, "no tokens");
        s.add_tokens(2);
        assert_eq!(s.next_chunk().unwrap().len(), 2048);
        assert_eq!(s.next_chunk().unwrap().len(), 2048);
        assert_eq!(s.next_chunk(), None, "tokens exhausted");
        assert_eq!(s.tokens(), 0);
        s.add_tokens(10);
        // The tail of the first message is not merged with the next message.
        assert_eq!(s.next_chunk().unwrap().len(), 5028 - 4096);
        assert_eq!(s.next_chunk().unwrap().len(), 20);
        assert_eq!(s.next_chunk(), None);
        assert_eq!(s.tokens(), 8);
        assert!(s.is_empty());
        assert_eq!(s.queued_bytes(), 0);
    }

    #[test]
    fn reassembly_random_splits() {
        let caps = caps();
        let msgs = sample_messages();
        let mut stream = Vec::new();
        for m in &msgs {
            stream.extend(m.encode(&caps).unwrap());
        }
        let mut rng = Rng::new(0x5eed);
        for round in 0..300 {
            let mut r = AgentReceiver::new();
            let mut out = Vec::new();
            let mut pos = 0;
            while pos < stream.len() {
                let max = if round % 3 == 0 { 8 } else { 4096 };
                let n = (1 + rng.below(max)).min(stream.len() - pos);
                r.feed(&stream[pos..pos + n]).unwrap();
                pos += n;
                while let Some(m) = r.pop() {
                    out.push(m.decode(&caps).unwrap());
                }
            }
            assert_eq!(out, msgs, "round {round}");
            assert!(!r.is_mid_message());
        }
    }

    #[test]
    fn sender_to_receiver_roundtrip() {
        let caps = caps();
        let msgs = sample_messages();
        let mut s = AgentSender::new();
        for m in &msgs {
            s.push_message(m, &caps).unwrap();
        }
        s.add_tokens(u32::MAX);
        let mut r = AgentReceiver::new();
        while let Some(c) = s.next_chunk() {
            assert!(c.len() <= MAX_DATA_SIZE);
            r.feed(&c).unwrap();
        }
        let out: Vec<_> = std::iter::from_fn(|| r.pop())
            .map(|m| m.decode(&caps).unwrap())
            .collect();
        assert_eq!(out, msgs);
    }

    #[test]
    fn oversized_and_bad_protocol_are_skipped() {
        let caps = Caps::new();
        let good = AgentMessage::MaxClipboard { max: 5 }.encode(&caps).unwrap();
        let mut big = AgentMessage::Unknown {
            msg_type: MessageType(50),
            data: vec![0; 1000],
        }
        .encode(&caps)
        .unwrap();
        let mut bad_proto = good.clone();
        bad_proto[0] = 2;
        let mut stream = good.clone();
        stream.append(&mut big);
        stream.extend_from_slice(&bad_proto);
        stream.extend_from_slice(&good);

        let mut r = AgentReceiver::with_max_message_size(100);
        assert!(r.feed(&stream).is_err());
        let a = r.pop().unwrap();
        let b = r.pop().unwrap();
        assert!(r.pop().is_none());
        assert_eq!(a.msg_type, MessageType::MAX_CLIPBOARD);
        assert_eq!(b, a);

        // Same thing split byte by byte.
        let mut r = AgentReceiver::with_max_message_size(100);
        let errs = stream.chunks(1).filter(|c| r.feed(c).is_err()).count();
        assert_eq!(errs, 2);
        assert_eq!(std::iter::from_fn(|| r.pop()).count(), 2);
    }

    #[test]
    fn hostile_header_no_allocation() {
        // Header claiming 4 GiB is refused by the default limit, and one just
        // under the limit does not allocate up front.
        let mut h = AgentHeader {
            protocol: 1,
            msg_type: MessageType::CLIPBOARD,
            opaque: 0,
            size: u32::MAX,
        }
        .to_bytes();
        let mut r = AgentReceiver::new();
        assert!(r.feed(&h).is_err());
        assert!(r.is_mid_message());
        h[16..20].copy_from_slice(&DEFAULT_MAX_MESSAGE_SIZE.to_le_bytes());
        let mut r = AgentReceiver::new();
        r.feed(&h).unwrap();
        r.feed(&[0; 10]).unwrap();
        assert!(r.pop().is_none());
        r.reset();
        assert!(!r.is_mid_message());
    }

    #[test]
    fn random_garbage_never_panics() {
        let mut rng = Rng::new(42);
        let caps = Caps::from_caps(&[
            Capability::CLIPBOARD_SELECTION,
            Capability::CLIPBOARD_GRAB_SERIAL,
        ]);
        // Start from a valid stream and mutate it.
        let mut base = Vec::new();
        for m in sample_messages() {
            base.extend(m.encode(&caps).unwrap());
        }
        for _ in 0..2000 {
            let mut s = base.clone();
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(s.len());
                s[i] = rng.next() as u8;
            }
            if rng.below(4) == 0 {
                s.truncate(rng.below(s.len()));
            }
            let mut r = AgentReceiver::with_max_message_size(1 << 20);
            let mut pos = 0;
            while pos < s.len() {
                let n = (1 + rng.below(300)).min(s.len() - pos);
                let _ = r.feed(&s[pos..pos + n]);
                pos += n;
                while let Some(m) = r.pop() {
                    let _ = m.decode(&caps);
                    let _ = m.decode(&Caps::new());
                }
            }
        }
    }

    #[test]
    fn server_tokens() {
        let mut t = ServerTokens::default();
        assert_eq!(t.initial(), 10);
        let returned: Vec<_> = (0..20).filter_map(|_| t.on_agent_data()).collect();
        assert_eq!(returned, vec![5, 5, 5, 5]);
        let mut t = ServerTokens::new(1);
        assert_eq!(t.on_agent_data(), Some(1));
        let mut t = ServerTokens::new(3);
        assert_eq!(t.on_agent_data(), None);
        assert_eq!(t.on_agent_data(), Some(2));
        let mut u = ServerTokens::unlimited();
        assert_eq!(u.initial(), u32::MAX);
        assert!((0..100).all(|_| u.on_agent_data().is_none()));
    }
}
