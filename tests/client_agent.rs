//! vdagent over the main channel: caps, clipboard, monitors, file
//! transfer, token flow.

mod common;

use std::io::Cursor;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use common::*;
use spice::agent::{
    AgentMessage, Capability, Caps as AgentCaps, ClipboardFormat as Fmt, ClipboardSelection as Sel,
    FileXferDetail, FileXferStatus, MonitorsConfigFlags, parse_file_xfer_keyfile,
};
use spice::client::Client;
use spice::handler::{Event, MonitorConfig};
use spice::wire::consts::MainMsgc;
use spice::wire::msg::main as main_msg;
use spice::{Error, LinkError};

/// Connects with an agent present (`tokens` client → agent tokens), runs
/// the caps exchange, and returns the client, main channel and agent.
fn connect_agent(tokens: u32, rec: &Arc<Recorder>) -> (Client, ServerChannel, FakeAgent) {
    connect_agent_with(tokens, true, rec)
}

fn connect_agent_with(
    tokens: u32,
    auto_tokens: bool,
    rec: &Arc<Recorder>,
) -> (Client, ServerChannel, FakeAgent) {
    let srv = MockServer::new();
    let script = srv.spawn(move |srv| {
        let mut main = srv.accept();
        let mut i = init(42, true);
        i.agent_tokens = tokens;
        serve_main(&mut main, &i, &[]);
        main
    });
    let client = Client::connect(srv.connector(), PASSWORD, rec.handlers()).unwrap();
    let mut main = script.join().unwrap();
    let mut agent = FakeAgent::new(FakeAgent::linux_caps());
    agent.auto_tokens = auto_tokens;

    // AGENT_START was sent before ATTACH_CHANNELS was answered, so it may
    // sit in `skipped`.
    let start = main
        .skipped
        .iter()
        .find(|(t, _)| *t == MainMsgc::AGENT_START.0)
        .map(|(_, d)| d.clone());
    let start = match start {
        Some(d) => d,
        None => main.recv_type(MainMsgc::AGENT_START),
    };
    assert_eq!(start, 10u32.to_le_bytes());
    let m = agent.recv(&mut main);
    let AgentMessage::AnnounceCapabilities { request, caps } = m else {
        panic!("expected caps, got {m:?}")
    };
    assert!(request);
    assert_eq!(caps, AgentCaps::client_default());
    agent.announce(&mut main, false);
    rec.wait_for(|r| *r == Rec::AgentCaps);
    assert!(client.agent_connected());
    (client, main, agent)
}

#[test]
fn caps_exchange_and_reannounce() {
    let rec = Recorder::new();
    let (client, mut main, mut agent) = connect_agent(10, &rec);
    rec.wait_for(|r| *r == Rec::AgentConnected(true));
    assert!(
        client
            .agent_caps()
            .unwrap()
            .has(Capability::CLIPBOARD_GRAB_SERIAL)
    );
    // Agent asks for our caps: we answer without request.
    agent.announce(&mut main, true);
    let m = agent.recv(&mut main);
    assert_eq!(
        m,
        AgentMessage::AnnounceCapabilities {
            request: false,
            caps: AgentCaps::client_default()
        }
    );
    client.close();
}

#[test]
fn clipboard_guest_to_client() {
    let rec = Recorder::new();
    let (client, mut main, mut agent) = connect_agent(10, &rec);
    agent.send(
        &mut main,
        &AgentMessage::ClipboardGrab {
            selection: Sel::CLIPBOARD,
            serial: Some(0),
            formats: vec![Fmt::UTF8_TEXT],
        },
    );
    rec.wait_for(|r| *r == Rec::Grabbed(Sel::CLIPBOARD, vec![Fmt::UTF8_TEXT]));

    let c = client.clone();
    let req = thread::spawn(move || c.request_clipboard(Sel::CLIPBOARD, Fmt::UTF8_TEXT, TIMEOUT));
    let m = agent.recv(&mut main);
    assert_eq!(
        m,
        AgentMessage::ClipboardRequest {
            selection: Sel::CLIPBOARD,
            format: Fmt::UTF8_TEXT
        }
    );
    // A large answer, split over many AGENT_DATA messages.
    let payload: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
    agent.send(
        &mut main,
        &AgentMessage::Clipboard {
            selection: Sel::CLIPBOARD,
            format: Fmt::UTF8_TEXT,
            data: payload.clone(),
        },
    );
    assert_eq!(req.join().unwrap().unwrap(), payload);

    // Guest cannot serve: NONE -> Unsupported.
    let c = client.clone();
    let req = thread::spawn(move || c.request_clipboard(Sel::PRIMARY, Fmt::UTF8_TEXT, TIMEOUT));
    let m = agent.recv(&mut main);
    assert!(
        matches!(m, AgentMessage::ClipboardRequest { selection, .. } if selection == Sel::PRIMARY)
    );
    agent.send(
        &mut main,
        &AgentMessage::Clipboard {
            selection: Sel::PRIMARY,
            format: Fmt::NONE,
            data: vec![],
        },
    );
    assert!(matches!(req.join().unwrap(), Err(Error::Unsupported(_))));

    // Timeout.
    let r = client.request_clipboard(Sel::CLIPBOARD, Fmt::IMAGE_PNG, Duration::from_millis(100));
    assert!(matches!(r, Err(Error::Timeout)));

    agent.send(
        &mut main,
        &AgentMessage::ClipboardRelease {
            selection: Sel::CLIPBOARD,
        },
    );
    rec.wait_for(|r| *r == Rec::Released(Sel::CLIPBOARD));
    client.close();
}

#[test]
fn clipboard_client_to_guest() {
    let rec = Recorder::new();
    *rec.clipboard_data.lock().unwrap() = Some(b"from client".to_vec());
    let (client, mut main, mut agent) = connect_agent(10, &rec);

    client
        .clipboard_grab(Sel::CLIPBOARD, &[Fmt::UTF8_TEXT, Fmt::IMAGE_PNG])
        .unwrap();
    let m = agent.recv(&mut main);
    assert_eq!(
        m,
        AgentMessage::ClipboardGrab {
            selection: Sel::CLIPBOARD,
            serial: Some(0),
            formats: vec![Fmt::UTF8_TEXT, Fmt::IMAGE_PNG]
        }
    );
    agent.send(
        &mut main,
        &AgentMessage::ClipboardRequest {
            selection: Sel::CLIPBOARD,
            format: Fmt::UTF8_TEXT,
        },
    );
    let m = agent.recv(&mut main);
    assert_eq!(
        m,
        AgentMessage::Clipboard {
            selection: Sel::CLIPBOARD,
            format: Fmt::UTF8_TEXT,
            data: b"from client".to_vec()
        }
    );
    rec.wait_for(|r| *r == Rec::ClipboardRequest(Sel::CLIPBOARD, Fmt::UTF8_TEXT));

    // Handler has nothing: the reply is format NONE.
    *rec.clipboard_data.lock().unwrap() = None;
    agent.send(
        &mut main,
        &AgentMessage::ClipboardRequest {
            selection: Sel::CLIPBOARD,
            format: Fmt::IMAGE_PNG,
        },
    );
    let m = agent.recv(&mut main);
    assert!(matches!(m, AgentMessage::Clipboard { format, .. } if format == Fmt::NONE));

    // Second grab bumps the serial; release.
    client
        .clipboard_grab(Sel::CLIPBOARD, &[Fmt::UTF8_TEXT])
        .unwrap();
    let m = agent.recv(&mut main);
    assert!(matches!(
        m,
        AgentMessage::ClipboardGrab {
            serial: Some(1),
            ..
        }
    ));
    client.clipboard_release(Sel::CLIPBOARD).unwrap();
    assert_eq!(
        agent.recv(&mut main),
        AgentMessage::ClipboardRelease {
            selection: Sel::CLIPBOARD
        }
    );
    client.close();
}

#[test]
fn clipboard_without_selection_cap() {
    let rec = Recorder::new();
    let srv = MockServer::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(&mut main, &init(1, true), &[]);
        main
    });
    let client = Client::connect(srv.connector(), PASSWORD, rec.handlers()).unwrap();
    let mut main = script.join().unwrap();
    // A Windows-like agent: clipboard by demand, no selection, no serial.
    let mut agent = FakeAgent::new(AgentCaps::from_caps(&[
        Capability::MONITORS_CONFIG,
        Capability::CLIPBOARD_BY_DEMAND,
    ]));
    agent.recv_until(&mut main, |m| {
        matches!(m, AgentMessage::AnnounceCapabilities { .. })
    });
    agent.announce(&mut main, false);
    rec.wait_for(|r| *r == Rec::AgentCaps);

    client
        .clipboard_grab(Sel::CLIPBOARD, &[Fmt::UTF8_TEXT])
        .unwrap();
    assert_eq!(
        agent.recv(&mut main),
        AgentMessage::ClipboardGrab {
            selection: Sel::CLIPBOARD,
            serial: None,
            formats: vec![Fmt::UTF8_TEXT]
        }
    );
    assert!(matches!(
        client.clipboard_grab(Sel::PRIMARY, &[Fmt::UTF8_TEXT]),
        Err(Error::Unsupported(_))
    ));
    client.close();
}

#[test]
fn monitors_config() {
    let rec = Recorder::new();
    let (client, mut main, mut agent) = connect_agent(10, &rec);
    client
        .set_monitors(&[
            MonitorConfig {
                width: 1920,
                height: 1080,
                depth: 32,
                x: 0,
                y: 0,
            },
            MonitorConfig {
                width: 1280,
                height: 1024,
                depth: 32,
                x: 1920,
                y: 0,
            },
        ])
        .unwrap();
    let AgentMessage::MonitorsConfig(mc) = agent.recv(&mut main) else {
        panic!()
    };
    assert_eq!(mc.flags, MonitorsConfigFlags::USE_POS);
    assert_eq!(mc.monitors.len(), 2);
    assert_eq!(mc.monitors[1].x, 1920);

    client.update_view(800, 600).unwrap();
    let AgentMessage::MonitorsConfig(mc) = agent.recv(&mut main) else {
        panic!()
    };
    assert_eq!((mc.monitors[0].width, mc.monitors[0].height), (800, 600));
    client.close();
}

#[test]
fn file_transfer() {
    let rec = Recorder::new();
    let (client, mut main, mut agent) = connect_agent(10, &rec);
    let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7) as u8).collect();
    let id = client
        .send_file("dir name.txt", data.len() as u64, Cursor::new(data.clone()))
        .unwrap();
    let AgentMessage::FileXferStart { id: sid, keyfile } = agent.recv(&mut main) else {
        panic!()
    };
    assert_eq!(sid, id);
    assert_eq!(
        parse_file_xfer_keyfile(&keyfile).unwrap(),
        ("dir name.txt".to_string(), data.len() as u64)
    );
    // No data before the agent says go.
    assert!(
        agent
            .recv_timeout(&mut main, Duration::from_millis(100))
            .is_none()
    );

    agent.send(
        &mut main,
        &AgentMessage::FileXferStatus {
            id,
            status: FileXferStatus::CAN_SEND_DATA,
            detail: FileXferDetail::None,
        },
    );
    let mut got = Vec::new();
    let mut sent_msgs = 0;
    while got.len() < data.len() {
        let m = agent.recv(&mut main);
        let AgentMessage::FileXferData { id: did, data: d } = m else {
            panic!("unexpected {m:?}")
        };
        assert_eq!(did, id);
        got.extend_from_slice(&d);
        sent_msgs += 1;
    }
    assert_eq!(got, data);
    assert!(sent_msgs >= 3);
    rec.wait_for(|r| *r == Rec::XferAccepted(id));
    rec.wait_for(|r| *r == Rec::XferProgress(id, data.len() as u64, data.len() as u64));
    agent.send(
        &mut main,
        &AgentMessage::FileXferStatus {
            id,
            status: FileXferStatus::SUCCESS,
            detail: FileXferDetail::None,
        },
    );
    rec.wait_for(|r| *r == Rec::XferCompleted(id));

    // A second transfer, cancelled locally.
    let id2 = client.send_file("b", 10, Cursor::new(vec![0; 10])).unwrap();
    assert_ne!(id2, id);
    assert!(matches!(
        agent.recv(&mut main),
        AgentMessage::FileXferStart { .. }
    ));
    assert!(client.cancel_file(id2));
    assert!(!client.cancel_file(id2));
    assert_eq!(
        agent.recv(&mut main),
        AgentMessage::FileXferStatus {
            id: id2,
            status: FileXferStatus::CANCELLED,
            detail: FileXferDetail::None
        }
    );
    rec.wait_for(|r| *r == Rec::XferCancelled(id2, false));

    // A third, refused by the guest.
    let id3 = client.send_file("c", 10, Cursor::new(vec![0; 10])).unwrap();
    agent.recv(&mut main);
    agent.send(
        &mut main,
        &AgentMessage::FileXferStatus {
            id: id3,
            status: FileXferStatus::NOT_ENOUGH_SPACE,
            detail: FileXferDetail::NotEnoughSpace { free_space: 5 },
        },
    );
    rec.wait_for(|r| matches!(r, Rec::XferFailed(i, e) if *i == id3 && e.contains("5 bytes")));
    client.close();
}

#[test]
fn token_gating_both_directions() {
    let rec = Recorder::new();
    // One client -> agent token: the caps announcement uses it.
    let (client, mut main, mut agent) = connect_agent_with(1, false, &rec);
    client.update_view(640, 480).unwrap();
    assert!(
        agent
            .recv_timeout(&mut main, Duration::from_millis(200))
            .is_none(),
        "sent without a token"
    );
    main.send(&main_msg::server_agent_token(1));
    assert!(matches!(
        agent.recv(&mut main),
        AgentMessage::MonitorsConfig(_)
    ));

    // Server -> client: 10 tokens granted; returned after half are used.
    // connect_agent already sent one AGENT_DATA (caps).
    for _ in 0..4 {
        agent.send(
            &mut main,
            &AgentMessage::Reply {
                msg_type: spice::agent::MessageType::MONITORS_CONFIG,
                error: spice::agent::ReplyError::SUCCESS,
            },
        );
    }
    let t = main.recv_type(MainMsgc::AGENT_TOKEN);
    assert_eq!(t, 5u32.to_le_bytes());
    client.close();
}

#[test]
fn agent_disconnect_and_reconnect() {
    let rec = Recorder::new();
    let (client, mut main, mut agent) = connect_agent(10, &rec);
    agent.send(
        &mut main,
        &AgentMessage::ClipboardGrab {
            selection: Sel::CLIPBOARD,
            serial: Some(0),
            formats: vec![Fmt::UTF8_TEXT],
        },
    );
    rec.wait_for(|r| matches!(r, Rec::Grabbed(..)));
    let c = client.clone();
    let req = thread::spawn(move || c.request_clipboard(Sel::CLIPBOARD, Fmt::UTF8_TEXT, TIMEOUT));
    agent.recv(&mut main);
    main.send(&main_msg::agent_disconnected(LinkError::OK));
    assert!(matches!(req.join().unwrap(), Err(Error::Unsupported(_))));
    rec.wait_for(|r| *r == Rec::AgentConnected(false));
    assert!(!client.agent_connected());
    assert!(matches!(
        client.update_view(1, 1),
        Err(Error::Unsupported(_))
    ));

    // Reconnect with tokens: AGENT_START + caps again.
    main.send(&main_msg::agent_connected_tokens(3));
    let mut agent = FakeAgent::new(FakeAgent::linux_caps());
    let m = agent.recv(&mut main);
    assert!(matches!(
        m,
        AgentMessage::AnnounceCapabilities { request: true, .. }
    ));
    assert_eq!(agent.starts, vec![10]);
    assert!(client.agent_connected());
    client.close();
}

#[test]
fn malformed_agent_stream_is_reported() {
    let rec = Recorder::new();
    let (client, mut main, mut agent) = connect_agent(10, &rec);
    // Wrong protocol number: skipped with an event, stream stays in sync.
    let mut bad = vec![9, 0, 0, 0, 1, 0, 0, 0];
    bad.extend_from_slice(&[0; 8]);
    bad.extend_from_slice(&4u32.to_le_bytes());
    bad.extend_from_slice(&[1, 2, 3, 4]);
    main.send(&main_msg::server_agent_data(&bad));
    rec.wait_event(|e| matches!(e, Event::AgentError(_)));
    // Truncated clipboard grab payload: decode error, not fatal.
    let mut hdr = vec![1, 0, 0, 0, 7, 0, 0, 0];
    hdr.extend_from_slice(&[0; 8]);
    hdr.extend_from_slice(&2u32.to_le_bytes());
    hdr.extend_from_slice(&[0, 0]);
    main.send(&main_msg::server_agent_data(&hdr));
    agent.announce(&mut main, true);
    assert!(matches!(
        agent.recv(&mut main),
        AgentMessage::AnnounceCapabilities { request: false, .. }
    ));
    assert!(!client.is_closed());
    client.close();
}

#[test]
fn closing_fails_pending_clipboard_request() {
    let rec = Recorder::new();
    let (client, mut main, mut agent) = connect_agent(10, &rec);
    let c = client.clone();
    let req = thread::spawn(move || c.request_clipboard(Sel::CLIPBOARD, Fmt::UTF8_TEXT, TIMEOUT));
    agent.recv(&mut main);
    main.close();
    assert!(matches!(req.join().unwrap(), Err(Error::Closed)));
    assert!(client.wait_closed(Some(TIMEOUT)));
}

struct PanicClip;
impl spice::handler::ClipboardHandler for PanicClip {
    fn grabbed(&self, _: Sel, _: &[Fmt]) {
        panic!("embedder bug (expected by the test)");
    }
}

#[test]
fn panicking_handler_closes_session() {
    let rec = Recorder::new();
    let srv = MockServer::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(&mut main, &init(1, true), &[]);
        main
    });
    let handlers = rec.handlers().with_clipboard(Arc::new(PanicClip));
    let client = Client::connect(srv.connector(), PASSWORD, handlers).unwrap();
    let mut main = script.join().unwrap();
    let mut agent = FakeAgent::new(FakeAgent::linux_caps());
    agent.recv_until(&mut main, |m| {
        matches!(m, AgentMessage::AnnounceCapabilities { .. })
    });
    agent.announce(&mut main, false);
    agent.send(
        &mut main,
        &AgentMessage::ClipboardGrab {
            selection: Sel::CLIPBOARD,
            serial: Some(0),
            formats: vec![Fmt::UTF8_TEXT],
        },
    );
    assert!(client.wait_closed(Some(TIMEOUT)));
    assert_eq!(
        client.close_reason().as_deref(),
        Some("channel thread panicked")
    );
    main.expect_eof(TIMEOUT);
}
