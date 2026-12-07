//! The link handshake: `SpiceLinkMess` → `SpiceLinkReply` → auth mechanism
//! → encrypted ticket → 4-byte link result.
//!
//! The sequence, as implemented by the reference server (`reds.cpp`):
//!
//! 1. Client sends `SpiceLinkHeader` (`"REDQ"`, 2, 2, size) + `SpiceLinkMess`
//!    + common caps + channel caps.
//! 2. Server answers with `SpiceLinkHeader` + `SpiceLinkReply` (error,
//!    162-byte RSA-1024 SPKI, caps). Caps are located at `caps_offset`
//!    from the start of the reply body.
//! 3. If **the client** advertised `PROTOCOL_AUTH_SELECTION`, it sends a
//!    `u32` auth mechanism (`SPICE_COMMON_CAP_AUTH_SPICE` = 1).
//! 4. Client sends the password (plus a NUL terminator) encrypted with
//!    RSA-OAEP(SHA-1) to the server key: one modulus-sized block.
//! 5. Server answers with a `u32` `SpiceLinkErr`.
//!
//! After that, both sides use the mini header iff both advertised
//! `SPICE_COMMON_CAP_MINI_HEADER`.

use core::fmt;
use std::io::{Read, Write};

use purecrypto::hash::Sha1;
use purecrypto::rng::OsRng;
use purecrypto::rsa::BoxedRsaPublicKey;

use super::consts::{
    Caps, ChannelType, CommonCap, MAGIC, MAX_CAPS_WORDS, TICKET_PUBKEY_BYTES, VERSION_MAJOR,
    VERSION_MINOR,
};
use super::header::Framing;
use super::reader::Reader;
use super::writer::Writer;
use crate::{Error, LinkError, Result};

/// Size of `SpiceLinkHeader`.
pub const LINK_HEADER_LEN: usize = 16;
/// Size of the fixed part of `SpiceLinkMess`.
pub const LINK_MESS_LEN: usize = 18;
/// Size of the fixed part of `SpiceLinkReply`.
pub const LINK_REPLY_LEN: usize = 4 + TICKET_PUBKEY_BYTES + 12;
/// Largest `SpiceLinkReply` body accepted (fixed part plus 2 × 1024 caps
/// words, rounded up).
pub const MAX_LINK_REPLY_LEN: u32 = 16 * 1024;
/// Largest password (in bytes, without the terminating NUL) that fits in
/// one RSA-OAEP(SHA-1) block for a 1024-bit key: `128 - 2*20 - 2 - 1`.
pub const MAX_TICKET_PASSWORD_LEN: usize = 85;

/// `SpiceLinkHeader`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkHeader {
    /// Protocol major version.
    pub major_version: u32,
    /// Protocol minor version.
    pub minor_version: u32,
    /// Size of the body that follows.
    pub size: u32,
}

impl LinkHeader {
    /// Parses a link header, checking the magic.
    pub fn parse(buf: &[u8]) -> Result<Self> {
        let mut r = Reader::new(buf);
        if r.array::<4>()? != MAGIC {
            return Err(Error::Link(LinkError::INVALID_MAGIC));
        }
        Ok(LinkHeader {
            major_version: r.u32()?,
            minor_version: r.u32()?,
            size: r.u32()?,
        })
    }

    /// Serializes a link header.
    pub fn write(&self, w: &mut Writer) {
        w.bytes(&MAGIC)
            .u32(self.major_version)
            .u32(self.minor_version)
            .u32(self.size);
    }
}

/// The client's `SpiceLinkMess`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkMess {
    /// Session id from `MAIN_INIT`, or 0 for the main channel.
    pub connection_id: u32,
    /// Channel type.
    pub channel_type: ChannelType,
    /// Channel id.
    pub channel_id: u8,
    /// Common capabilities offered.
    pub common_caps: Caps,
    /// Channel capabilities offered.
    pub channel_caps: Caps,
}

impl LinkMess {
    /// Serializes the full link packet: `SpiceLinkHeader` + `SpiceLinkMess`
    /// + caps (common caps first, at `caps_offset` = 18).
    pub fn to_bytes(&self) -> Vec<u8> {
        let nc = self.common_caps.words().len().min(MAX_CAPS_WORDS);
        let nch = self.channel_caps.words().len().min(MAX_CAPS_WORDS);
        let size = LINK_MESS_LEN + 4 * (nc + nch);
        let mut w = Writer::with_capacity(LINK_HEADER_LEN + size);
        LinkHeader {
            major_version: VERSION_MAJOR,
            minor_version: VERSION_MINOR,
            size: size as u32,
        }
        .write(&mut w);
        w.u32(self.connection_id)
            .u8(self.channel_type.0)
            .u8(self.channel_id)
            .u32(nc as u32)
            .u32(nch as u32)
            .u32(LINK_MESS_LEN as u32);
        for &c in &self.common_caps.words()[..nc] {
            w.u32(c);
        }
        for &c in &self.channel_caps.words()[..nch] {
            w.u32(c);
        }
        w.into_vec()
    }
}

/// The server's `SpiceLinkReply` (when `error` is OK).
#[derive(Clone, PartialEq, Eq)]
pub struct LinkReply {
    /// DER `SubjectPublicKeyInfo` of the server's RSA-1024 ticket key
    /// (zero-padded to 162 bytes).
    pub pub_key: [u8; TICKET_PUBKEY_BYTES],
    /// Server common capabilities.
    pub common_caps: Caps,
    /// Server channel capabilities.
    pub channel_caps: Caps,
}

impl fmt::Debug for LinkReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkReply")
            .field("pub_key", &format_args!("[{} bytes]", self.pub_key.len()))
            .field("common_caps", &self.common_caps)
            .field("channel_caps", &self.channel_caps)
            .finish()
    }
}

impl LinkReply {
    /// Parses a `SpiceLinkReply` body (without the link header).
    ///
    /// A non-OK `error` field is returned as [`Error::Link`]. Caps are read
    /// at `caps_offset` (relative to the start of the body), as the
    /// protocol specifies.
    pub fn parse(body: &[u8]) -> Result<Self> {
        let mut r = Reader::new(body);
        let err = LinkError(r.u32()?);
        if err != LinkError::OK {
            return Err(Error::Link(err));
        }
        let pub_key = r.array::<TICKET_PUBKEY_BYTES>()?;
        let n_common = r.u32()?;
        let n_channel = r.u32()?;
        let caps_offset = r.u32()?;
        if n_common as usize > MAX_CAPS_WORDS || n_channel as usize > MAX_CAPS_WORDS {
            return Err(Error::protocol(format!(
                "link reply advertises {n_common}+{n_channel} caps words"
            )));
        }
        let mut caps = r.at(caps_offset)?;
        let mut read_words = |n: u32| -> Result<Caps> {
            let n = caps.check_count(u64::from(n), 4)?;
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                v.push(caps.u32()?);
            }
            Ok(Caps::from_words(v))
        };
        let common_caps = read_words(n_common)?;
        let channel_caps = read_words(n_channel)?;
        Ok(LinkReply {
            pub_key,
            common_caps,
            channel_caps,
        })
    }

    /// The DER SPKI with any zero padding after the outer SEQUENCE removed.
    pub fn spki_der(&self) -> &[u8] {
        let k = &self.pub_key;
        let total = match (k[0], k[1]) {
            (0x30, l) if l < 0x80 => Some(2 + l as usize),
            (0x30, 0x81) => Some(3 + k[2] as usize),
            (0x30, 0x82) => Some(4 + (usize::from(k[2]) << 8 | usize::from(k[3]))),
            _ => None,
        };
        match total {
            Some(t) if t <= k.len() => &k[..t],
            _ => k,
        }
    }
}

/// Encrypts a SPICE ticket: `password` followed by a NUL byte, with
/// RSA-OAEP (SHA-1, empty label) to the server's SPKI DER key.
///
/// Fails with [`Error::Auth`] if the key cannot be parsed, the password
/// contains a NUL byte, or it is too long for one OAEP block (85 bytes for
/// the 1024-bit keys SPICE servers use).
pub fn encrypt_ticket(spki_der: &[u8], password: &[u8]) -> Result<Vec<u8>> {
    if password.contains(&0) {
        return Err(Error::Auth("password contains a NUL byte".into()));
    }
    let key = BoxedRsaPublicKey::from_spki_der(spki_der)
        .map_err(|e| Error::Auth(format!("invalid server public key: {e:?}")))?;
    let mut msg = Vec::with_capacity(password.len() + 1);
    msg.extend_from_slice(password);
    msg.push(0);
    key.encrypt_oaep::<Sha1, _>(&msg, &[], &mut OsRng)
        .map_err(|e| match e {
            purecrypto::rsa::Error::MessageTooLong => Error::Auth(format!(
                "password too long ({} bytes) for the server's RSA key",
                password.len()
            )),
            e => Error::Auth(format!("ticket encryption failed: {e}")),
        })
}

/// Parses the 4-byte link result sent after the ticket.
pub fn parse_link_result(buf: [u8; 4]) -> Result<()> {
    match LinkError(u32::from_le_bytes(buf)) {
        LinkError::OK => Ok(()),
        e => Err(Error::Link(e)),
    }
}

/// The common caps this crate offers by default:
/// `PROTOCOL_AUTH_SELECTION`, `AUTH_SPICE`, `MINI_HEADER`.
pub fn default_common_caps() -> Caps {
    Caps::from_bits([
        CommonCap::PROTOCOL_AUTH_SELECTION,
        CommonCap::AUTH_SPICE,
        CommonCap::MINI_HEADER,
    ])
}

/// Parameters for [`handshake`].
#[derive(Clone)]
pub struct LinkParams {
    /// Session id (0 for the main channel, then `MAIN_INIT.session_id`).
    pub connection_id: u32,
    /// Channel type.
    pub channel_type: ChannelType,
    /// Channel id.
    pub channel_id: u8,
    /// Password (ticket). Empty when the server has ticketing disabled.
    pub password: String,
    /// Common caps to offer; see [`default_common_caps`].
    pub common_caps: Caps,
    /// Channel caps to offer.
    pub channel_caps: Caps,
}

impl LinkParams {
    /// Parameters with the default common caps and no channel caps.
    pub fn new(
        connection_id: u32,
        channel_type: ChannelType,
        channel_id: u8,
        password: impl Into<String>,
    ) -> Self {
        LinkParams {
            connection_id,
            channel_type,
            channel_id,
            password: password.into(),
            common_caps: default_common_caps(),
            channel_caps: Caps::new(),
        }
    }

    /// Returns a copy offering `caps` as channel caps.
    pub fn with_channel_caps(mut self, caps: Caps) -> Self {
        self.channel_caps = caps;
        self
    }

    /// The `SpiceLinkMess` these parameters produce.
    pub fn link_mess(&self) -> LinkMess {
        LinkMess {
            connection_id: self.connection_id,
            channel_type: self.channel_type,
            channel_id: self.channel_id,
            common_caps: self.common_caps.clone(),
            channel_caps: self.channel_caps.clone(),
        }
    }
}

impl fmt::Debug for LinkParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkParams")
            .field("connection_id", &self.connection_id)
            .field("channel_type", &self.channel_type)
            .field("channel_id", &self.channel_id)
            .field("password", &"<redacted>")
            .field("common_caps", &self.common_caps)
            .field("channel_caps", &self.channel_caps)
            .finish()
    }
}

/// Outcome of a successful [`handshake`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkInfo {
    /// Server protocol major version.
    pub server_major: u32,
    /// Server protocol minor version.
    pub server_minor: u32,
    /// Common caps the server advertised.
    pub server_common_caps: Caps,
    /// Channel caps the server advertised.
    pub server_channel_caps: Caps,
    /// Common caps both sides support.
    pub common_caps: Caps,
    /// Channel caps both sides support (all words intersected).
    pub channel_caps: Caps,
    /// Whether the mini header is in use from now on.
    pub mini_header: bool,
}

impl LinkInfo {
    /// The framing to use on this connection (default size limit).
    pub fn framing(&self) -> Framing {
        Framing::new(self.mini_header)
    }
}

/// Performs the blocking link handshake on `stream`.
///
/// On success the stream is positioned at the first data message.
pub fn handshake<S: Read + Write + ?Sized>(
    stream: &mut S,
    params: &LinkParams,
) -> Result<LinkInfo> {
    // Validate locally before touching the network.
    let pw = params.password.as_bytes();
    if pw.contains(&0) {
        return Err(Error::Auth("password contains a NUL byte".into()));
    }
    if pw.len() > MAX_TICKET_PASSWORD_LEN {
        return Err(Error::Auth(format!(
            "password too long ({} bytes, max {MAX_TICKET_PASSWORD_LEN})",
            pw.len()
        )));
    }

    stream.write_all(&params.link_mess().to_bytes())?;
    stream.flush()?;

    let mut hdr = [0u8; LINK_HEADER_LEN];
    stream.read_exact(&mut hdr)?;
    let hdr = LinkHeader::parse(&hdr)?;
    if hdr.size > MAX_LINK_REPLY_LEN {
        return Err(Error::protocol(format!(
            "link reply of {} bytes is too large",
            hdr.size
        )));
    }
    let mut body = vec![0u8; hdr.size as usize];
    stream.read_exact(&mut body)?;
    // The server reports errors with its own version numbers, so look at
    // the error code before the version.
    let reply = LinkReply::parse(&body)?;
    if hdr.major_version != VERSION_MAJOR {
        return Err(Error::Link(LinkError::VERSION_MISMATCH));
    }

    let server_common = &reply.common_caps;
    if server_common.test(CommonCap::AUTH_SASL) && !server_common.test(CommonCap::AUTH_SPICE) {
        return Err(Error::unsupported("server requires SASL authentication"));
    }

    // The server reads an auth mechanism iff *we* offered auth selection.
    if params.common_caps.test(CommonCap::PROTOCOL_AUTH_SELECTION) {
        stream.write_all(&CommonCap::AUTH_SPICE.0.to_le_bytes())?;
    }
    let ticket = encrypt_ticket(reply.spki_der(), pw)?;
    stream.write_all(&ticket)?;
    stream.flush()?;

    let mut res = [0u8; 4];
    stream.read_exact(&mut res)?;
    parse_link_result(res)?;

    let common_caps = params.common_caps.intersect(&reply.common_caps);
    let channel_caps = params.channel_caps.intersect(&reply.channel_caps);
    let mini_header = common_caps.test(CommonCap::MINI_HEADER);
    Ok(LinkInfo {
        server_major: hdr.major_version,
        server_minor: hdr.minor_version,
        server_common_caps: reply.common_caps,
        server_channel_caps: reply.channel_caps,
        common_caps,
        channel_caps,
        mini_header,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::consts::{DisplayCap, MainCap};

    #[test]
    fn link_mess_golden() {
        let m = LinkMess {
            connection_id: 0x1234_5678,
            channel_type: ChannelType::DISPLAY,
            channel_id: 1,
            common_caps: default_common_caps(),
            channel_caps: Caps::from_bits([DisplayCap::SIZED_STREAM, DisplayCap::CODEC_MJPEG]),
        };
        let expected: &[u8] = &[
            b'R', b'E', b'D', b'Q', // magic
            2, 0, 0, 0, // major
            2, 0, 0, 0, // minor
            26, 0, 0, 0, // size = 18 + 2*4
            0x78, 0x56, 0x34, 0x12, // connection_id
            2,    // channel_type
            1,    // channel_id
            1, 0, 0, 0, // num_common_caps
            1, 0, 0, 0, // num_channel_caps
            18, 0, 0, 0, // caps_offset
            0x0b, 0, 0, 0, // common caps: bits 0,1,3
            0x01, 0x02, 0, 0, // channel caps: bits 0, 9
        ];
        assert_eq!(m.to_bytes(), expected);
    }

    fn reply_body(caps_offset: u32, common: &[u32], channel: &[u32], gap: usize) -> Vec<u8> {
        let mut w = Writer::new();
        w.u32(0);
        w.bytes(&[0x30; TICKET_PUBKEY_BYTES]);
        w.u32(common.len() as u32)
            .u32(channel.len() as u32)
            .u32(caps_offset);
        w.bytes(&vec![0xee; gap]);
        for &c in common.iter().chain(channel) {
            w.u32(c);
        }
        w.into_vec()
    }

    #[test]
    fn link_reply_golden() {
        let body = reply_body(LINK_REPLY_LEN as u32, &[0x0b], &[0x05, 0x01], 0);
        assert_eq!(body.len(), 178 + 12);
        let r = LinkReply::parse(&body).unwrap();
        assert_eq!(r.common_caps.words(), &[0x0b]);
        assert_eq!(r.channel_caps.words(), &[0x05, 0x01]);
        assert!(r.channel_caps.test(MainCap::AGENT_CONNECTED_TOKENS));
        assert!(r.channel_caps.test(32u32));
    }

    #[test]
    fn link_reply_honours_caps_offset() {
        // Caps placed 8 bytes after the fixed part: Go would misread them.
        let body = reply_body(LINK_REPLY_LEN as u32 + 8, &[0x08], &[0x02], 8);
        let r = LinkReply::parse(&body).unwrap();
        assert_eq!(r.common_caps.words(), &[0x08]);
        assert_eq!(r.channel_caps.words(), &[0x02]);
    }

    #[test]
    fn link_reply_errors() {
        // Server error.
        let mut body = reply_body(LINK_REPLY_LEN as u32, &[], &[], 0);
        body[0] = 7;
        assert!(matches!(
            LinkReply::parse(&body),
            Err(Error::Link(LinkError::PERMISSION_DENIED))
        ));
        assert!(matches!(
            LinkReply::parse(&[9, 0, 0, 0]),
            Err(Error::Link(LinkError::CHANNEL_NOT_AVAILABLE))
        ));
        // Truncated.
        let body = reply_body(LINK_REPLY_LEN as u32, &[1], &[], 0);
        assert!(LinkReply::parse(&body[..body.len() - 1]).is_err());
        assert!(LinkReply::parse(&body[..100]).is_err());
        // caps_offset out of bounds.
        let body = reply_body(u32::MAX, &[1], &[], 0);
        assert!(LinkReply::parse(&body).is_err());
        // Absurd caps counts.
        let mut body = reply_body(LINK_REPLY_LEN as u32, &[], &[], 0);
        body[166..170].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(LinkReply::parse(&body).is_err());
    }

    #[test]
    fn link_header_magic() {
        assert!(matches!(
            LinkHeader::parse(b"REDX\x02\0\0\0\x02\0\0\0\0\0\0\0"),
            Err(Error::Link(LinkError::INVALID_MAGIC))
        ));
        let h = LinkHeader::parse(b"REDQ\x02\0\0\0\x02\0\0\0\xb2\0\0\0").unwrap();
        assert_eq!(h.size, 178);
    }

    #[test]
    fn link_result() {
        assert!(parse_link_result([0; 4]).is_ok());
        assert!(matches!(
            parse_link_result([7, 0, 0, 0]),
            Err(Error::Link(LinkError::PERMISSION_DENIED))
        ));
    }

    #[test]
    fn spki_trim() {
        let mut r = LinkReply {
            pub_key: [0; TICKET_PUBKEY_BYTES],
            common_caps: Caps::new(),
            channel_caps: Caps::new(),
        };
        r.pub_key[0] = 0x30;
        r.pub_key[1] = 0x81;
        r.pub_key[2] = 0x9c; // 156 + 3 = 159
        assert_eq!(r.spki_der().len(), 159);
        r.pub_key[2] = 0xff; // would overrun: keep everything
        assert_eq!(r.spki_der().len(), TICKET_PUBKEY_BYTES);
    }

    #[test]
    fn ticket_rejects_bad_input() {
        assert!(matches!(
            encrypt_ticket(&[0x30, 0], b"pw"),
            Err(Error::Auth(_))
        ));
        assert!(matches!(
            encrypt_ticket(&[0x30, 0], b"p\0w"),
            Err(Error::Auth(_))
        ));
    }
}
