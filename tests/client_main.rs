//! Client runtime and main channel against the mock server.

mod common;

use std::time::Duration;

use common::*;
use spice::client::{Client, ClientConfig};
use spice::handler::{Event, Handlers};
use spice::wire::consts::{BaseMsg, BaseMsgc, ChannelType, MainMsgc, MouseMode, NotifySeverity};
use spice::wire::msg::OutMessage;
use spice::wire::msg::main::{self as main_msg, MouseModeMsg};
use spice::wire::writer::Writer;
use spice::{Error, LinkError};

/// Connects a client to a server whose main channel lists `channels`.
fn connect(srv: &MockServer, rec: &std::sync::Arc<Recorder>) -> (Client, ServerChannel) {
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(
            &mut main,
            &init(0xabcd, false),
            &[
                chan(ChannelType::SMARTCARD, 0),
                chan(ChannelType::USBREDIR, 1),
                chan(ChannelType::USBREDIR, 0),
            ],
        );
        main
    });
    let client = Client::connect(srv.connector(), PASSWORD, rec.handlers()).unwrap();
    (client, script.join().unwrap())
}

#[test]
fn connect_init_and_channel_list() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        assert_eq!(main.connection_id, 0);
        // NAME_AND_UUID | AGENT_CONNECTED_TOKENS
        assert!(main.client_has_cap(1) && main.client_has_cap(2));
        main.send(&init(0x1234, false).encode());
        // Client mouse mode is allowed but not current: requested first.
        let d = main.expect(MainMsgc::MOUSE_MODE_REQUEST);
        assert_eq!(d, [2, 0]);
        main.expect(MainMsgc::ATTACH_CHANNELS);
        main.send(&main_msg::name(b"my-vm"));
        main.send(&main_msg::uuid([7; 16]));
        main.send(&main_msg::channels_list(&[
            chan(ChannelType::SMARTCARD, 0),
            chan(ChannelType::USBREDIR, 0),
        ]));
        main
    });
    let client = Client::connect(srv.connector(), PASSWORD, rec.handlers()).unwrap();
    let mut main = script.join().unwrap();

    assert_eq!(client.session_id(), 0x1234);
    assert!(client.mm_time() >= 1000);
    assert_eq!(client.mouse_mode(), MouseMode::SERVER);
    assert_eq!(client.name().as_deref(), Some("my-vm"));
    assert_eq!(client.uuid(), Some([7; 16]));
    assert_eq!(client.channels(), vec![(ChannelType::MAIN, 0)]);
    let ev = rec.events();
    assert!(ev.contains(&Event::ChannelSkipped {
        channel: ChannelType::USBREDIR,
        id: 0
    }));
    assert!(ev.contains(&Event::ChannelSkipped {
        channel: ChannelType::SMARTCARD,
        id: 0
    }));
    assert!(ev.contains(&Event::SessionInit {
        session_id: 0x1234,
        displays: 1,
        agent: false
    }));

    // Server confirms client mode.
    main.send(
        &MouseModeMsg {
            supported: MouseMode::SERVER | MouseMode::CLIENT,
            current: MouseMode::CLIENT,
        }
        .encode(),
    );
    rec.wait_event(
        |e| matches!(e, Event::MouseMode { current, .. } if *current == MouseMode::CLIENT),
    );
    assert_eq!(client.mouse_mode(), MouseMode::CLIENT);

    // Explicit request goes out as a flags16.
    client.request_mouse_mode(MouseMode::SERVER).unwrap();
    assert_eq!(main.recv_type(MainMsgc::MOUSE_MODE_REQUEST), [1, 0]);

    // Media time update.
    main.send(&main_msg::multi_media_time(1_000_000));
    let deadline = std::time::Instant::now() + TIMEOUT;
    while client.mm_time() < 1_000_000 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(client.clock().until(1_000_000 + 60_000) > Duration::from_secs(50));

    client.close();
    main.expect_eof(TIMEOUT);
    assert!(client.is_closed());
    assert_eq!(client.close_reason(), None);
    assert!(client.wait_closed(Some(Duration::from_secs(1))));
}

#[test]
fn no_client_mouse_request_when_disabled_or_unsupported() {
    let srv = MockServer::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        let mut i = init(1, false);
        i.supported_mouse_modes = MouseMode::SERVER;
        main.send(&i.encode());
        main.expect(MainMsgc::ATTACH_CHANNELS);
        main.send(&main_msg::channels_list(&[]));
        // Client mode becomes available: the client asks for it.
        main.send(
            &MouseModeMsg {
                supported: MouseMode::SERVER | MouseMode::CLIENT,
                current: MouseMode::SERVER,
            }
            .encode(),
        );
        assert_eq!(main.expect(MainMsgc::MOUSE_MODE_REQUEST), [2, 0]);
        main
    });
    let client = Client::connect(srv.connector(), PASSWORD, Handlers::new()).unwrap();
    let _main = script.join().unwrap();
    client.close();

    let srv = MockServer::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        main.send(&init(1, false).encode());
        main.expect(MainMsgc::ATTACH_CHANNELS);
        main.send(&main_msg::channels_list(&[]));
        main.expect_silence(Duration::from_millis(200), &[]);
        main
    });
    let client = Client::connect_with_config(
        srv.connector(),
        PASSWORD,
        Handlers::new(),
        ClientConfig::new().client_mouse(false),
    )
    .unwrap();
    script.join().unwrap();
    client.close();
}

#[test]
fn set_ack_ping_and_notify() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, mut main) = connect(&srv, &rec);

    main.set_ack(7, 2);
    // PING: the PONG echoes id + timestamp only.
    let mut w = Writer::new();
    w.u32(3).u64(0x99).bytes(&[0xee; 100]);
    main.send_raw(BaseMsg::PING.0, &w.into_vec());
    let pong = main.recv_type(BaseMsgc::PONG);
    assert_eq!(pong, [3, 0, 0, 0, 0x99, 0, 0, 0, 0, 0, 0, 0]);
    // PING was message 1 of the window; this is message 2 -> ACK.
    main.send(&main_msg::multi_media_time(5));
    let (t, d) = main.recv();
    assert_eq!(t, BaseMsgc::ACK.0);
    assert!(d.is_empty());

    let mut w = Writer::new();
    w.u64(1).u32(1).u32(2).u32(0).u32(5).bytes(b"hello");
    main.send_raw(BaseMsg::NOTIFY.0, &w.into_vec());
    let e = rec.wait_event(|e| matches!(e, Event::Notify { .. }));
    let Event::Notify {
        channel,
        severity,
        message,
        ..
    } = e
    else {
        unreachable!()
    };
    assert_eq!(channel, ChannelType::MAIN);
    assert_eq!(severity, NotifySeverity::WARN);
    assert_eq!(message, "hello");

    // Unknown and malformed messages are reported, not fatal.
    main.send_raw(999, b"x");
    rec.wait_event(|e| matches!(e, Event::UnknownMessage { msg_type: 999, .. }));
    main.send_raw(spice::wire::consts::MainMsg::AGENT_TOKEN.0, b"x");
    rec.wait_event(|e| matches!(e, Event::MessageError { msg_type: 110, .. }));
    assert!(!client.is_closed());
    client.close();
}

#[test]
fn message_lists_are_split() {
    for full in [false, true] {
        let mut srv = MockServer::new();
        if full {
            srv = srv.full_header();
        }
        let rec = Recorder::new();
        let (client, mut main) = connect(&srv, &rec);
        main.send_list(&[
            main_msg::name(b"listed"),
            OutMessage::new(BaseMsg::PING.0, {
                let mut w = Writer::new();
                w.u32(9).u64(1);
                w.into_vec()
            }),
        ]);
        let pong = main.recv_type(BaseMsgc::PONG);
        assert_eq!(&pong[..4], &[9, 0, 0, 0]);
        rec.wait_event(|e| matches!(e, Event::Name(n) if n == "listed"));
        client.close();
    }
}

#[test]
fn ack_window_counts_frames() {
    for full in [false, true] {
        let mut srv = MockServer::new();
        if full {
            srv = srv.full_header();
        }
        let rec = Recorder::new();
        let (client, mut main) = connect(&srv, &rec);
        main.set_ack(1, 2);
        // One frame of three messages counts once (spice-server counts
        // frames), so the ACK comes with the next frame, not inside the
        // list.
        main.send_list(&[
            main_msg::multi_media_time(5),
            main_msg::multi_media_time(6),
            main_msg::multi_media_time(7),
        ]);
        main.send(&main_msg::multi_media_time(8));
        let mut w = Writer::new();
        w.u32(4).u64(1);
        main.send_raw(BaseMsg::PING.0, &w.into_vec());
        let mut seen = Vec::new();
        loop {
            let (t, _) = main.recv();
            if t == BaseMsgc::ACK.0 || t == BaseMsgc::PONG.0 {
                seen.push(t);
            }
            if t == BaseMsgc::PONG.0 {
                break;
            }
        }
        assert_eq!(
            seen,
            [BaseMsgc::ACK.0, BaseMsgc::PONG.0],
            "full header: {full}"
        );
        client.close();
    }
}

/// Accepts one TCP connection and never answers; returns once the client
/// closes it.
fn silent(srv: &MockServer) {
    use std::io::Read;
    let mut s = srv.accept_tcp();
    let mut buf = [0u8; 256];
    while matches!(s.read(&mut buf), Ok(n) if n > 0) {}
}

#[test]
fn link_timeout_on_main() {
    let srv = MockServer::new();
    let script = srv.spawn(|srv| silent(&srv));
    let start = std::time::Instant::now();
    let r = Client::connect_with_config(
        srv.connector(),
        PASSWORD,
        Handlers::new(),
        ClientConfig::new().link_timeout(Duration::from_millis(300)),
    );
    assert!(matches!(r, Err(Error::Timeout)), "{r:?}");
    assert!(start.elapsed() < Duration::from_secs(5));
    script.join().unwrap();
}

#[test]
fn link_timeout_on_sub_channel() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(&mut main, &init(5, false), &[chan(ChannelType::CURSOR, 0)]);
        silent(&srv);
        main
    });
    let start = std::time::Instant::now();
    let client = Client::connect_with_config(
        srv.connector(),
        PASSWORD,
        rec.handlers(),
        ClientConfig::new().link_timeout(Duration::from_millis(300)),
    )
    .unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
    let _main = script.join().unwrap();
    rec.wait_event(|e| {
        matches!(e, Event::ChannelConnectFailed { channel, .. } if *channel == ChannelType::CURSOR)
    });
    assert_eq!(client.channels(), vec![(ChannelType::MAIN, 0)]);
    assert!(!client.is_closed());
    client.close();
}

#[test]
fn server_disconnect_closes_client() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, main) = connect(&srv, &rec);
    main.close();
    assert!(client.wait_closed(Some(TIMEOUT)));
    assert!(client.is_closed());
    assert!(client.close_reason().is_some());
    rec.wait_event(|e| *e == Event::SessionClosed);
    rec.wait_event(|e| {
        matches!(e, Event::ChannelClosed { channel, error: Some(_), .. } if *channel == ChannelType::MAIN)
    });
    assert!(matches!(
        client.request_mouse_mode(MouseMode::CLIENT),
        Err(Error::Closed)
    ));
    // close() after the fact is a no-op.
    client.close();
}

#[test]
fn dropping_last_handle_closes() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, mut main) = connect(&srv, &rec);
    let c2 = client.clone();
    drop(client);
    assert!(!c2.is_closed());
    drop(c2);
    main.expect_eof(TIMEOUT);
    rec.wait_event(|e| *e == Event::SessionClosed);
}

#[test]
fn disconnecting_and_full_header() {
    let srv = MockServer::new().full_header();
    let rec = Recorder::new();
    let (client, mut main) = connect(&srv, &rec);
    main.set_ack(1, 1);
    let mut w = Writer::new();
    w.u64(0).u32(LinkError::OK.0);
    main.send_raw(BaseMsg::DISCONNECTING.0, &w.into_vec());
    rec.wait_event(|e| matches!(e, Event::Disconnecting { .. }));
    client.close();
}

#[test]
fn wrong_password() {
    let srv = MockServer::new();
    let script = srv.spawn(|srv| {
        let s = srv.accept_tcp();
        assert!(srv.link(s).is_err());
    });
    let r = Client::connect(srv.connector(), "nope", Handlers::new());
    assert!(matches!(r, Err(Error::Link(LinkError::PERMISSION_DENIED))));
    script.join().unwrap();
}

#[test]
fn channel_list_timeout() {
    let srv = MockServer::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        main.send(&init(1, false).encode());
        main.expect_eof(TIMEOUT);
    });
    let r = Client::connect_with_config(
        srv.connector(),
        PASSWORD,
        Handlers::new(),
        ClientConfig::new().channel_list_timeout(Duration::from_millis(300)),
    );
    assert!(matches!(r, Err(Error::Timeout)));
    script.join().unwrap();
}

#[test]
fn main_closed_before_list() {
    let srv = MockServer::new();
    let script = srv.spawn(|srv| {
        let main = srv.accept();
        main.close();
    });
    let r = Client::connect(srv.connector(), PASSWORD, Handlers::new());
    assert!(matches!(r, Err(Error::Protocol(_))), "{r:?}");
    script.join().unwrap();
}

#[test]
fn oversized_message_closes_session() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(&mut main, &init(1, false), &[]);
        main
    });
    let client = Client::connect_with_config(
        srv.connector(),
        PASSWORD,
        rec.handlers(),
        ClientConfig::new().max_message_size(64),
    )
    .unwrap();
    let mut main = script.join().unwrap();
    main.send_raw(999, &[0; 65]);
    assert!(client.wait_closed(Some(TIMEOUT)));
    assert!(client.close_reason().unwrap().contains("limit"));
}

#[test]
fn late_channel_list_is_accepted() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, mut main) = connect(&srv, &rec);
    main.send(&main_msg::channels_list(&[chan(ChannelType::SMARTCARD, 0)]));
    rec.wait_event(
        |e| matches!(e, Event::ChannelSkipped { channel, .. } if *channel == ChannelType::SMARTCARD),
    );
    client.close();
}
