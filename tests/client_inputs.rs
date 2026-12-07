//! Inputs channel runtime against the mock server.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use spice::Error;
use spice::client::Client;
use spice::handler::Event;
use spice::wire::consts::{
    ChannelType, InputsCap, InputsMsg, InputsMsgc, KeyboardModifierFlags, MouseButton,
    MouseButtonMask, MouseMode,
};
use spice::wire::msg::inputs::scancode;
use spice::wire::msg::main::MouseModeMsg;

const SILENCE: Duration = Duration::from_millis(150);

/// Connects a client to `srv` with one inputs channel. Returns the client,
/// the main and the inputs server channels.
fn connect(srv: &MockServer, rec: &Arc<Recorder>) -> (Client, ServerChannel, ServerChannel) {
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(&mut main, &init(42, false), &[chan(ChannelType::INPUTS, 0)]);
        let inputs = srv.accept();
        assert_eq!(inputs.channel_type, ChannelType::INPUTS);
        assert_eq!(inputs.connection_id, 42);
        (main, inputs)
    });
    let client = Client::connect(srv.connector(), PASSWORD, rec.handlers()).unwrap();
    let (main, inputs) = script.join().unwrap();
    (client, main, inputs)
}

fn set_mouse_mode(main: &mut ServerChannel, rec: &Recorder, client: &Client, mode: MouseMode) {
    main.send(
        &MouseModeMsg {
            supported: MouseMode::SERVER | MouseMode::CLIENT,
            current: mode,
        }
        .encode(),
    );
    rec.wait_event(|e| matches!(e, Event::MouseMode { current, .. } if *current == mode));
    assert_eq!(client.mouse_mode(), mode);
}

fn motion(dx: i32, dy: i32, buttons: u16) -> Vec<u8> {
    let mut v = dx.to_le_bytes().to_vec();
    v.extend_from_slice(&dy.to_le_bytes());
    v.extend_from_slice(&buttons.to_le_bytes());
    v
}

fn position(x: u32, y: u32, buttons: u16, display: u8) -> Vec<u8> {
    let mut v = x.to_le_bytes().to_vec();
    v.extend_from_slice(&y.to_le_bytes());
    v.extend_from_slice(&buttons.to_le_bytes());
    v.push(display);
    v
}

fn ack(inputs: &mut ServerChannel) {
    inputs.send_raw(InputsMsg::MOUSE_MOTION_ACK.0, &[]);
}

#[test]
fn keys_modifiers_and_scancode_fallback() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, _main, mut inputs) = connect(&srv, &rec);
    // We offer KEY_SCANCODE; this server does not.
    assert!(inputs.client_has_cap(InputsCap::KEY_SCANCODE.0));
    let inp = client.inputs().expect("inputs channel");
    assert!(!inp.has_scancode_cap());

    inp.key_down(scancode::A).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::KEY_DOWN), [0x1e, 0, 0, 0]);
    inp.key_up(scancode::A).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::KEY_UP), [0x9e, 0, 0, 0]);
    // Extended key: E0 prefix in the low byte.
    inp.key_press(scancode::RIGHT_CTRL).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::KEY_DOWN), [0xE0, 0x1D, 0, 0]);
    assert_eq!(inputs.expect(InputsMsgc::KEY_UP), [0xE0, 0x9D, 0, 0]);

    // Pause without KEY_SCANCODE: two packed KEY_DOWNs.
    inp.pause().unwrap();
    assert_eq!(inputs.expect(InputsMsgc::KEY_DOWN), [0xE1, 0x1D, 0x45, 0]);
    assert_eq!(inputs.expect(InputsMsgc::KEY_DOWN), [0xE1, 0x9D, 0xC5, 0]);
    // Arbitrary sequences are chunked by four.
    inp.send_scancode(&[1, 2, 3, 4, 5]).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::KEY_DOWN), [1, 2, 3, 4]);
    assert_eq!(inputs.expect(InputsMsgc::KEY_DOWN), [5, 0, 0, 0]);
    assert!(matches!(
        inp.send_scancode(&[0x1e, 0]),
        Err(Error::Unsupported(_))
    ));
    inp.send_scancode(&[]).unwrap();

    // Client → server lock keys.
    inp.set_modifiers(KeyboardModifierFlags::NUM_LOCK | KeyboardModifierFlags::CAPS_LOCK)
        .unwrap();
    assert_eq!(inputs.expect(InputsMsgc::KEY_MODIFIERS), [6, 0]);
    inputs.expect_silence(SILENCE, &[]);

    // Server → client LED state.
    assert_eq!(inp.modifiers(), KeyboardModifierFlags::EMPTY);
    inputs.send_raw(InputsMsg::INIT.0, &[1, 0]);
    rec.wait_event(|e| *e == Event::KeyboardModifiers(KeyboardModifierFlags::SCROLL_LOCK));
    assert_eq!(inp.modifiers(), KeyboardModifierFlags::SCROLL_LOCK);
    inputs.send_raw(InputsMsg::KEY_MODIFIERS.0, &[4, 0]);
    rec.wait_event(|e| *e == Event::KeyboardModifiers(KeyboardModifierFlags::CAPS_LOCK));
    assert_eq!(inp.modifiers(), KeyboardModifierFlags::CAPS_LOCK);
    // A truncated one is a message error, not fatal.
    inputs.send_raw(InputsMsg::KEY_MODIFIERS.0, &[4]);
    rec.wait_event(
        |e| matches!(e, Event::MessageError { channel, .. } if *channel == ChannelType::INPUTS),
    );
    assert!(!inp.is_closed());

    // Losing the channel: the handle fails, the accessor goes away.
    inputs.close();
    let deadline = std::time::Instant::now() + TIMEOUT;
    while client.inputs().is_some() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(inp.key_down(scancode::A), Err(Error::Closed)));
    assert!(!client.is_closed());
    client.close();
}

#[test]
fn scancode_cap() {
    let srv = MockServer::new().with_channel_caps(ChannelType::INPUTS, vec![1]);
    let rec = Recorder::new();
    let (client, _main, mut inputs) = connect(&srv, &rec);
    let inp = client.inputs().unwrap();
    assert!(inp.has_scancode_cap());
    inp.pause().unwrap();
    assert_eq!(
        inputs.expect(InputsMsgc::KEY_SCANCODE),
        scancode::PAUSE_SEQUENCE
    );
    inp.send_scancode(&[0xE0, 0x00, 0x2A]).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::KEY_SCANCODE), [0xE0, 0x00, 0x2A]);
    client.close();
}

#[test]
fn buttons_and_server_mode_motion() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, _main, mut inputs) = connect(&srv, &rec);
    assert_eq!(client.mouse_mode(), MouseMode::SERVER);
    let inp = client.inputs().unwrap();

    inp.mouse_button_down(MouseButton::LEFT).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_PRESS), [1, 1, 0]);
    inp.mouse_button_down(MouseButton::RIGHT).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_PRESS), [3, 5, 0]);
    assert_eq!(
        inp.buttons(),
        MouseButtonMask::LEFT | MouseButtonMask::RIGHT
    );
    // Motion carries the held buttons.
    inp.mouse_motion(-3, 4).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_MOTION), motion(-3, 4, 5));
    inp.mouse_button_up(MouseButton::LEFT).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_RELEASE), [1, 4, 0]);
    inp.mouse_button_up(MouseButton::RIGHT).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_RELEASE), [3, 0, 0]);
    inp.mouse_click(MouseButton::MIDDLE).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_PRESS), [2, 2, 0]);
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_RELEASE), [2, 0, 0]);
    inp.wheel_up().unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_PRESS), [4, 8, 0]);
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_RELEASE), [4, 0, 0]);
    inp.wheel_down().unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_PRESS), [5, 16, 0]);
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_RELEASE), [5, 0, 0]);
    inp.mouse_button_down(MouseButton::SIDE).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_PRESS), [6, 0x20, 0]);
    inp.mouse_button_down(MouseButton::EXTRA).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_PRESS), [7, 0x60, 0]);
    // Releasing a button that is not held keeps the mask.
    inp.mouse_button_up(MouseButton::LEFT).unwrap();
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_RELEASE), [1, 0x60, 0]);

    assert!(matches!(
        inp.mouse_button_down(MouseButton::INVALID),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        inp.mouse_button_down(MouseButton(9)),
        Err(Error::Unsupported(_))
    ));
    // Absolute positions need client mode.
    assert!(matches!(
        inp.mouse_position(1, 2, 0),
        Err(Error::Unsupported(_))
    ));
    inputs.expect_silence(SILENCE, &[]);
    client.close();
}

#[test]
fn client_mode_position_and_coalescing() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, mut main, mut inputs) = connect(&srv, &rec);
    set_mouse_mode(&mut main, &rec, &client, MouseMode::CLIENT);
    let inp = client.inputs().unwrap();

    assert!(matches!(inp.mouse_motion(1, 1), Err(Error::Unsupported(_))));
    for i in 0..8 {
        inp.mouse_position(i, 2 * i, 1).unwrap();
        assert_eq!(
            inputs.expect(InputsMsgc::MOUSE_POSITION),
            position(i, 2 * i, 0, 1)
        );
    }
    // Eight unacknowledged: further positions are coalesced to the latest.
    inp.mouse_position(100, 100, 0).unwrap();
    inp.mouse_position(200, 300, 0).unwrap();
    inputs.expect_silence(SILENCE, &[]);
    ack(&mut inputs);
    assert_eq!(
        inputs.expect(InputsMsgc::MOUSE_POSITION),
        position(200, 300, 0, 0)
    );
    // 5 in flight: three more go straight out, the next is held...
    for i in 0..3 {
        inp.mouse_position(i, i, 0).unwrap();
        assert_eq!(
            inputs.expect(InputsMsgc::MOUSE_POSITION),
            position(i, i, 0, 0)
        );
    }
    inp.mouse_position(640, 480, 0).unwrap();
    inputs.expect_silence(SILENCE, &[]);
    // ...and flushed before a click, so the click lands there.
    inp.mouse_button_down(MouseButton::LEFT).unwrap();
    assert_eq!(
        inputs.expect(InputsMsgc::MOUSE_POSITION),
        position(640, 480, 0, 0)
    );
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_PRESS), [1, 1, 0]);
    // 9 in flight: two acks bring it to 1, nothing pending to send.
    ack(&mut inputs);
    ack(&mut inputs);
    inputs.expect_silence(SILENCE, &[]);
    inp.mouse_position(5, 6, 0).unwrap();
    assert_eq!(
        inputs.expect(InputsMsgc::MOUSE_POSITION),
        position(5, 6, 1, 0)
    );
    client.close();
}

#[test]
fn server_mode_motion_is_summed_while_throttled() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let (client, mut main, mut inputs) = connect(&srv, &rec);
    let inp = client.inputs().unwrap();

    for _ in 0..8 {
        inp.mouse_motion(1, -1).unwrap();
        assert_eq!(inputs.expect(InputsMsgc::MOUSE_MOTION), motion(1, -1, 0));
    }
    inp.mouse_motion(2, 0).unwrap();
    inp.mouse_motion(3, 5).unwrap();
    inp.mouse_motion(4, -2).unwrap();
    inputs.expect_silence(SILENCE, &[]);
    ack(&mut inputs);
    assert_eq!(inputs.expect(InputsMsgc::MOUSE_MOTION), motion(9, 3, 0));

    // A held relative motion is dropped if the mode changes to client
    // before it can be sent.
    for _ in 0..3 {
        inp.mouse_motion(1, 1).unwrap();
        inputs.expect(InputsMsgc::MOUSE_MOTION);
    }
    inp.mouse_motion(7, 7).unwrap();
    inputs.expect_silence(SILENCE, &[]);
    set_mouse_mode(&mut main, &rec, &client, MouseMode::CLIENT);
    ack(&mut inputs);
    inputs.expect_silence(SILENCE, &[]);
    inp.mouse_position(1, 1, 0).unwrap();
    assert_eq!(
        inputs.expect(InputsMsgc::MOUSE_POSITION),
        position(1, 1, 0, 0)
    );
    client.close();
}
