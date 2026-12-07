//! End-to-end link handshake against a mock SPICE server on 127.0.0.1:0
//! with a real RSA-1024 ticket key.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::OnceLock;
use std::thread;

use purecrypto::bignum::BoxedUint;
use purecrypto::hash::Sha1;
use purecrypto::rng::OsRng;
use purecrypto::rsa::BoxedRsaPrivateKey;
use spice::wire::consts::{BaseMsgc, Caps, ChannelType, CommonCap, MainCap, TICKET_PUBKEY_BYTES};
use spice::wire::header::Framing;
use spice::wire::link::{LinkParams, handshake};
use spice::{Error, LinkError};

fn key() -> &'static BoxedRsaPrivateKey {
    static KEY: OnceLock<BoxedRsaPrivateKey> = OnceLock::new();
    KEY.get_or_init(|| {
        BoxedRsaPrivateKey::generate(1024, BoxedUint::from_u64(65537), &mut OsRng, 12)
    })
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

/// Mock server behaviour knobs.
#[derive(Clone)]
struct Server {
    password: &'static str,
    common_caps: Vec<u32>,
    channel_caps: Vec<u32>,
    /// Extra bytes between the fixed reply and the caps (tests caps_offset).
    caps_gap: usize,
    /// Non-zero: reply with this link error instead of OK.
    reply_error: u32,
}

impl Default for Server {
    fn default() -> Self {
        Server {
            password: "s3cret",
            common_caps: vec![(1 << 0) | (1 << 1) | (1 << 3)],
            channel_caps: vec![0b1111, 0x8000_0000],
            caps_gap: 0,
            reply_error: 0,
        }
    }
}

/// What the server observed: client common caps, client channel caps and
/// the body of the first data message (if the link succeeded).
type Observed = (Vec<u32>, Vec<u32>, Option<Vec<u8>>);

/// Serves one link.
fn serve(mut s: TcpStream, cfg: Server) -> Observed {
    let mut hdr = [0u8; 16];
    s.read_exact(&mut hdr).unwrap();
    assert_eq!(&hdr[..4], b"REDQ");
    assert_eq!(u32_at(&hdr, 4), 2);
    assert_eq!(u32_at(&hdr, 8), 2);
    let size = u32_at(&hdr, 12) as usize;
    let mut mess = vec![0u8; size];
    s.read_exact(&mut mess).unwrap();
    assert_eq!(mess[4], ChannelType::MAIN.0);
    let n_common = u32_at(&mess, 6) as usize;
    let n_channel = u32_at(&mess, 10) as usize;
    let caps_offset = u32_at(&mess, 14) as usize;
    assert_eq!(caps_offset, 18);
    assert_eq!(size, caps_offset + 4 * (n_common + n_channel));
    let words: Vec<u32> = (0..n_common + n_channel)
        .map(|i| u32_at(&mess, caps_offset + 4 * i))
        .collect();
    let (client_common, client_channel) = words.split_at(n_common);

    // SpiceLinkReply.
    let spki = key().public_key().to_spki_der();
    assert_eq!(spki.len(), TICKET_PUBKEY_BYTES);
    let reply_len = 4 + 162 + 12;
    let mut body = Vec::new();
    body.extend_from_slice(&cfg.reply_error.to_le_bytes());
    body.extend_from_slice(&spki);
    body.extend_from_slice(&(cfg.common_caps.len() as u32).to_le_bytes());
    body.extend_from_slice(&(cfg.channel_caps.len() as u32).to_le_bytes());
    body.extend_from_slice(&((reply_len + cfg.caps_gap) as u32).to_le_bytes());
    body.extend(std::iter::repeat_n(0xa5u8, cfg.caps_gap));
    for c in cfg.common_caps.iter().chain(&cfg.channel_caps) {
        body.extend_from_slice(&c.to_le_bytes());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"REDQ");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    s.write_all(&out).unwrap();
    if cfg.reply_error != 0 {
        return (client_common.to_vec(), client_channel.to_vec(), None);
    }

    // Auth selection: the client offered it, so it must send AUTH_SPICE.
    assert!(client_common[0] & 1 != 0);
    let mut mech = [0u8; 4];
    s.read_exact(&mut mech).unwrap();
    assert_eq!(u32::from_le_bytes(mech), CommonCap::AUTH_SPICE.0);

    // Ticket: one 128-byte OAEP-SHA1 block.
    let mut ticket = [0u8; 128];
    s.read_exact(&mut ticket).unwrap();
    let pw = key().decrypt_oaep::<Sha1>(&ticket, &[]).unwrap();
    // reds.cpp compares with strcmp, so the client sends a NUL terminator.
    let mut expected = cfg.password.as_bytes().to_vec();
    expected.push(0);
    let ok = pw == expected;
    let result: u32 = if ok { 0 } else { 7 };
    s.write_all(&result.to_le_bytes()).unwrap();
    if !ok {
        return (client_common.to_vec(), client_channel.to_vec(), None);
    }

    // Read one data message in whatever framing was negotiated.
    let mini = client_common[0] & cfg.common_caps.first().copied().unwrap_or(0) & (1 << 3) != 0;
    let frame = Framing::new(mini).read_frame(&mut s).unwrap();
    assert_eq!(frame.header.msg_type, BaseMsgc::ACK_SYNC.0);
    (
        client_common.to_vec(),
        client_channel.to_vec(),
        Some(frame.data),
    )
}

fn run(cfg: Server, params: LinkParams) -> (spice::Result<spice::wire::link::LinkInfo>, Observed) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    key(); // generate outside the server thread's timing
    let srv = thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        serve(s, cfg)
    });
    let mut c = TcpStream::connect(addr).unwrap();
    let res = handshake(&mut c, &params);
    if let Ok(info) = &res {
        info.framing()
            .write_message(&mut c, 1, BaseMsgc::ACK_SYNC.0, &42u32.to_le_bytes())
            .unwrap();
    }
    drop(c);
    (res, srv.join().unwrap())
}

fn main_params(password: &str) -> LinkParams {
    LinkParams::new(0, ChannelType::MAIN, 0, password).with_channel_caps(Caps::from_bits([
        MainCap::NAME_AND_UUID,
        MainCap::AGENT_CONNECTED_TOKENS,
    ]))
}

#[test]
fn handshake_ok_with_mini_header() {
    let (res, (common, channel, data)) = run(Server::default(), main_params("s3cret"));
    let info = res.unwrap();
    assert_eq!(common, vec![0b1011]);
    assert_eq!(channel, vec![0b0110]);
    assert!(info.mini_header);
    assert_eq!(info.server_major, 2);
    assert_eq!(info.common_caps.words(), &[0b1011]);
    assert_eq!(info.channel_caps.words(), &[0b0110]);
    assert_eq!(info.server_channel_caps.words(), &[0b1111, 0x8000_0000]);
    assert_eq!(data.unwrap(), 42u32.to_le_bytes());
}

#[test]
fn handshake_full_header_and_caps_offset() {
    let cfg = Server {
        common_caps: vec![0b0011], // no MINI_HEADER
        caps_gap: 12,
        ..Server::default()
    };
    let (res, (_, _, data)) = run(cfg, main_params("s3cret"));
    let info = res.unwrap();
    assert!(!info.mini_header);
    assert_eq!(info.common_caps.words(), &[0b0011]);
    assert_eq!(info.channel_caps.words(), &[0b0110]);
    assert_eq!(data.unwrap(), 42u32.to_le_bytes());
}

#[test]
fn handshake_empty_password() {
    let cfg = Server {
        password: "",
        ..Server::default()
    };
    let (res, _) = run(cfg, main_params(""));
    res.unwrap();
}

#[test]
fn handshake_wrong_password() {
    let (res, _) = run(Server::default(), main_params("nope"));
    assert!(matches!(
        res,
        Err(Error::Link(LinkError::PERMISSION_DENIED))
    ));
}

#[test]
fn handshake_link_error_reply() {
    let cfg = Server {
        reply_error: LinkError::NEED_SECURED.0,
        ..Server::default()
    };
    let (res, _) = run(cfg, main_params("s3cret"));
    assert!(matches!(res, Err(Error::Link(LinkError::NEED_SECURED))));
}

#[test]
fn password_limits() {
    // Longest password that fits: 85 bytes + NUL = 86 = OAEP-SHA1 limit.
    let spki = key().public_key().to_spki_der();
    let pw = "x".repeat(85);
    let ct = spice::wire::link::encrypt_ticket(&spki, pw.as_bytes()).unwrap();
    assert_eq!(ct.len(), 128);
    let pt = key().decrypt_oaep::<Sha1>(&ct, &[]).unwrap();
    assert_eq!(&pt[..85], pw.as_bytes());
    assert_eq!(pt[85], 0);
    assert!(matches!(
        spice::wire::link::encrypt_ticket(&spki, "x".repeat(86).as_bytes()),
        Err(Error::Auth(_))
    ));

    // handshake() rejects it before connecting anywhere.
    let mut sink = std::io::Cursor::new(Vec::new());
    let r = handshake(&mut sink, &main_params(&"y".repeat(86)));
    assert!(matches!(r, Err(Error::Auth(_))));
    assert!(sink.get_ref().is_empty());
}
