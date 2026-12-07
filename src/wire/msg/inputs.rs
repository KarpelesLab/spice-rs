//! `inputs` channel messages (`InputsChannel` in `spice.proto`).
//!
//! Server → client: [`InputsServerMsg`] (`INIT`, `KEY_MODIFIERS`,
//! `MOUSE_MOTION_ACK`). Client → server: the builder functions
//! ([`key_down`], [`mouse_position`], ...).
//!
//! # Keyboard encoding
//!
//! Keys are sent as PC/XT **scancode set 1** bytes. `KEY_DOWN` / `KEY_UP`
//! carry a `u32` that the server unpacks as up to four bytes, **least
//! significant byte first**, stopping at the first zero byte
//! (`spice-server` `inputs-channel.cpp`). So a plain key is just its make
//! code (`0x1e` for `A` down, `0x9e` up), and an `E0`-prefixed extended key
//! puts `0xE0` in the low byte and the code in the next one: Right Ctrl down
//! is `0x1DE0` (bytes `E0 1D`), up is `0x9DE0` (bytes `E0 9D`). This matches
//! what spice-gtk and spice-html5 send. The [`scancode`] module has
//! constants for common keys and [`scancode::down`] / [`scancode::up`]
//! to produce these codes.
//!
//! Sequences that do not fit that scheme (Pause is `E1 1D 45 E1 9D C5`) must
//! go through [`key_scancode`] (requires [`InputsCap::KEY_SCANCODE`]), which
//! carries an arbitrary raw byte sequence.
//!
//! [`InputsCap::KEY_SCANCODE`]: crate::wire::consts::InputsCap::KEY_SCANCODE

use super::OutMessage;
use crate::Result;
use crate::wire::consts::{
    InputsMsg, InputsMsgc, KeyboardModifierFlags, MouseButton, MouseButtonMask,
};
use crate::wire::reader::Reader;
use crate::wire::writer::Writer;

pub use crate::wire::consts::INPUT_MOTION_ACK_BUNCH;

/// A parsed inputs-channel server → client message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputsServerMsg {
    /// `INIT`: the guest's keyboard LED state when the channel opens.
    Init(KeyboardModifierFlags),
    /// `KEY_MODIFIERS`: the guest's keyboard LED state changed.
    KeyModifiers(KeyboardModifierFlags),
    /// `MOUSE_MOTION_ACK`: the server processed
    /// [`INPUT_MOTION_ACK_BUNCH`] motion/position messages.
    MouseMotionAck,
}

impl InputsServerMsg {
    /// Parses an inputs-channel message. Returns `Ok(None)` for ids that are
    /// not inputs-channel messages.
    ///
    /// The modifier field is a `flags16` in `spice.proto` (two bytes, not
    /// four).
    pub fn parse(msg_type: u16, data: &[u8]) -> Result<Option<Self>> {
        let mut r = Reader::new(data);
        let m = match InputsMsg(msg_type) {
            InputsMsg::INIT => InputsServerMsg::Init(KeyboardModifierFlags(r.u16()?)),
            InputsMsg::KEY_MODIFIERS => {
                InputsServerMsg::KeyModifiers(KeyboardModifierFlags(r.u16()?))
            }
            InputsMsg::MOUSE_MOTION_ACK => InputsServerMsg::MouseMotionAck,
            _ => return Ok(None),
        };
        Ok(Some(m))
    }
}

/// The [`MouseButtonMask`] bit for a [`MouseButton`] (empty for `INVALID`
/// or unknown buttons).
///
/// Note that `MouseButton::LEFT` is 1 but its mask bit is `1 << 0`.
pub fn button_mask(button: MouseButton) -> MouseButtonMask {
    match button.0 {
        1..=7 => MouseButtonMask(1 << (button.0 - 1)),
        _ => MouseButtonMask::EMPTY,
    }
}

/// Builds `KEY_DOWN` with a packed scancode (see the [module docs](self)).
pub fn key_down(code: u32) -> OutMessage {
    OutMessage::new(InputsMsgc::KEY_DOWN, code.to_le_bytes().to_vec())
}

/// Builds `KEY_UP` with a packed scancode, release bit included (see the
/// [module docs](self)).
pub fn key_up(code: u32) -> OutMessage {
    OutMessage::new(InputsMsgc::KEY_UP, code.to_le_bytes().to_vec())
}

/// Builds the client `KEY_MODIFIERS` (sets the guest's lock-key state).
pub fn key_modifiers(modifiers: KeyboardModifierFlags) -> OutMessage {
    OutMessage::new(
        InputsMsgc::KEY_MODIFIERS,
        modifiers.0.to_le_bytes().to_vec(),
    )
}

/// Builds `KEY_SCANCODE`: a raw scancode byte sequence, injected as is.
/// Only send this if the server advertised
/// [`InputsCap::KEY_SCANCODE`](crate::wire::consts::InputsCap::KEY_SCANCODE).
pub fn key_scancode(bytes: &[u8]) -> OutMessage {
    OutMessage::new(InputsMsgc::KEY_SCANCODE, bytes.to_vec())
}

/// Builds `MOUSE_MOTION` (relative motion, server mouse mode).
pub fn mouse_motion(dx: i32, dy: i32, buttons: MouseButtonMask) -> OutMessage {
    let mut w = Writer::with_capacity(10);
    w.i32(dx).i32(dy).u16(buttons.0);
    OutMessage::new(InputsMsgc::MOUSE_MOTION, w.into_vec())
}

/// Builds `MOUSE_POSITION` (absolute position on `display_id`, client
/// mouse mode).
pub fn mouse_position(x: u32, y: u32, buttons: MouseButtonMask, display_id: u8) -> OutMessage {
    let mut w = Writer::with_capacity(11);
    w.u32(x).u32(y).u16(buttons.0).u8(display_id);
    OutMessage::new(InputsMsgc::MOUSE_POSITION, w.into_vec())
}

/// Builds `MOUSE_PRESS`. `buttons` is the button state **after** the press
/// (i.e. including [`button_mask`]`(button)`).
pub fn mouse_press(button: MouseButton, buttons: MouseButtonMask) -> OutMessage {
    let mut w = Writer::with_capacity(3);
    w.u8(button.0).u16(buttons.0);
    OutMessage::new(InputsMsgc::MOUSE_PRESS, w.into_vec())
}

/// Builds `MOUSE_RELEASE`. `buttons` is the button state **after** the
/// release.
pub fn mouse_release(button: MouseButton, buttons: MouseButtonMask) -> OutMessage {
    let mut w = Writer::with_capacity(3);
    w.u8(button.0).u16(buttons.0);
    OutMessage::new(InputsMsgc::MOUSE_RELEASE, w.into_vec())
}

/// PC/XT scancode set 1 constants and helpers.
///
/// A key is a `u16`: plain keys are their one-byte make code (`0x00xx`);
/// `E0`-prefixed extended keys are `0xE0xx`. Use [`down`] / [`up`] to get
/// the packed `u32` for [`key_down`](super::key_down) /
/// [`key_up`](super::key_up).
pub mod scancode {
    /// Packs a set-1 key (see the [module docs](self)) into a `KEY_DOWN`
    /// code: `0x00xx` → `0xxx`, `0xE0xx` → `0xxxE0`.
    pub fn down(key: u16) -> u32 {
        pack(key, false)
    }

    /// Packs a set-1 key into a `KEY_UP` code (break code: make code with
    /// bit 7 set): `0x00xx` → `0xxx | 0x80`, `0xE0xx` → `(0xxx | 0x80) << 8 | 0xE0`.
    pub fn up(key: u16) -> u32 {
        pack(key, true)
    }

    fn pack(key: u16, release: bool) -> u32 {
        let code = u32::from(key & 0x7f) | if release { 0x80 } else { 0 };
        match key >> 8 {
            0 => code,
            prefix => u32::from(prefix) | (code << 8),
        }
    }

    /// `true` for `E0`-prefixed keys.
    pub fn is_extended(key: u16) -> bool {
        key >> 8 == 0xE0
    }

    /// Pause/Break as a raw byte sequence for
    /// [`key_scancode`](super::key_scancode) (make and break in one go; the
    /// key has no separate release).
    pub const PAUSE_SEQUENCE: [u8; 6] = [0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5];

    /// Escape.
    pub const ESC: u16 = 0x01;
    /// `1`.
    pub const DIGIT1: u16 = 0x02;
    /// `2`.
    pub const DIGIT2: u16 = 0x03;
    /// `3`.
    pub const DIGIT3: u16 = 0x04;
    /// `4`.
    pub const DIGIT4: u16 = 0x05;
    /// `5`.
    pub const DIGIT5: u16 = 0x06;
    /// `6`.
    pub const DIGIT6: u16 = 0x07;
    /// `7`.
    pub const DIGIT7: u16 = 0x08;
    /// `8`.
    pub const DIGIT8: u16 = 0x09;
    /// `9`.
    pub const DIGIT9: u16 = 0x0A;
    /// `0`.
    pub const DIGIT0: u16 = 0x0B;
    /// `-`.
    pub const MINUS: u16 = 0x0C;
    /// `=`.
    pub const EQUAL: u16 = 0x0D;
    /// Backspace.
    pub const BACKSPACE: u16 = 0x0E;
    /// Tab.
    pub const TAB: u16 = 0x0F;
    /// `Q`.
    pub const Q: u16 = 0x10;
    /// `W`.
    pub const W: u16 = 0x11;
    /// `E`.
    pub const E: u16 = 0x12;
    /// `R`.
    pub const R: u16 = 0x13;
    /// `T`.
    pub const T: u16 = 0x14;
    /// `Y`.
    pub const Y: u16 = 0x15;
    /// `U`.
    pub const U: u16 = 0x16;
    /// `I`.
    pub const I: u16 = 0x17;
    /// `O`.
    pub const O: u16 = 0x18;
    /// `P`.
    pub const P: u16 = 0x19;
    /// `[`.
    pub const BRACKET_LEFT: u16 = 0x1A;
    /// `]`.
    pub const BRACKET_RIGHT: u16 = 0x1B;
    /// Enter (main keyboard).
    pub const ENTER: u16 = 0x1C;
    /// Left Ctrl.
    pub const LEFT_CTRL: u16 = 0x1D;
    /// `A`.
    pub const A: u16 = 0x1E;
    /// `S`.
    pub const S: u16 = 0x1F;
    /// `D`.
    pub const D: u16 = 0x20;
    /// `F`.
    pub const F: u16 = 0x21;
    /// `G`.
    pub const G: u16 = 0x22;
    /// `H`.
    pub const H: u16 = 0x23;
    /// `J`.
    pub const J: u16 = 0x24;
    /// `K`.
    pub const K: u16 = 0x25;
    /// `L`.
    pub const L: u16 = 0x26;
    /// `;`.
    pub const SEMICOLON: u16 = 0x27;
    /// `'`.
    pub const QUOTE: u16 = 0x28;
    /// `` ` ``.
    pub const BACKQUOTE: u16 = 0x29;
    /// Left Shift.
    pub const LEFT_SHIFT: u16 = 0x2A;
    /// `\`.
    pub const BACKSLASH: u16 = 0x2B;
    /// `Z`.
    pub const Z: u16 = 0x2C;
    /// `X`.
    pub const X: u16 = 0x2D;
    /// `C`.
    pub const C: u16 = 0x2E;
    /// `V`.
    pub const V: u16 = 0x2F;
    /// `B`.
    pub const B: u16 = 0x30;
    /// `N`.
    pub const N: u16 = 0x31;
    /// `M`.
    pub const M: u16 = 0x32;
    /// `,`.
    pub const COMMA: u16 = 0x33;
    /// `.`.
    pub const PERIOD: u16 = 0x34;
    /// `/`.
    pub const SLASH: u16 = 0x35;
    /// Right Shift.
    pub const RIGHT_SHIFT: u16 = 0x36;
    /// Keypad `*`.
    pub const KP_MULTIPLY: u16 = 0x37;
    /// Left Alt.
    pub const LEFT_ALT: u16 = 0x38;
    /// Space.
    pub const SPACE: u16 = 0x39;
    /// Caps Lock.
    pub const CAPS_LOCK: u16 = 0x3A;
    /// F1.
    pub const F1: u16 = 0x3B;
    /// F2.
    pub const F2: u16 = 0x3C;
    /// F3.
    pub const F3: u16 = 0x3D;
    /// F4.
    pub const F4: u16 = 0x3E;
    /// F5.
    pub const F5: u16 = 0x3F;
    /// F6.
    pub const F6: u16 = 0x40;
    /// F7.
    pub const F7: u16 = 0x41;
    /// F8.
    pub const F8: u16 = 0x42;
    /// F9.
    pub const F9: u16 = 0x43;
    /// F10.
    pub const F10: u16 = 0x44;
    /// Num Lock.
    pub const NUM_LOCK: u16 = 0x45;
    /// Scroll Lock.
    pub const SCROLL_LOCK: u16 = 0x46;
    /// Keypad 7 / Home.
    pub const KP7: u16 = 0x47;
    /// Keypad 8 / Up.
    pub const KP8: u16 = 0x48;
    /// Keypad 9 / PgUp.
    pub const KP9: u16 = 0x49;
    /// Keypad `-`.
    pub const KP_MINUS: u16 = 0x4A;
    /// Keypad 4 / Left.
    pub const KP4: u16 = 0x4B;
    /// Keypad 5.
    pub const KP5: u16 = 0x4C;
    /// Keypad 6 / Right.
    pub const KP6: u16 = 0x4D;
    /// Keypad `+`.
    pub const KP_PLUS: u16 = 0x4E;
    /// Keypad 1 / End.
    pub const KP1: u16 = 0x4F;
    /// Keypad 2 / Down.
    pub const KP2: u16 = 0x50;
    /// Keypad 3 / PgDn.
    pub const KP3: u16 = 0x51;
    /// Keypad 0 / Ins.
    pub const KP0: u16 = 0x52;
    /// Keypad `.` / Del.
    pub const KP_DECIMAL: u16 = 0x53;
    /// The extra `\ |` key on ISO keyboards (102nd key).
    pub const INTL_BACKSLASH: u16 = 0x56;
    /// F11.
    pub const F11: u16 = 0x57;
    /// F12.
    pub const F12: u16 = 0x58;

    /// Keypad Enter.
    pub const KP_ENTER: u16 = 0xE01C;
    /// Right Ctrl.
    pub const RIGHT_CTRL: u16 = 0xE01D;
    /// Keypad `/`.
    pub const KP_DIVIDE: u16 = 0xE035;
    /// Print Screen / SysRq (the `E0 37` form).
    pub const PRINT_SCREEN: u16 = 0xE037;
    /// Right Alt (AltGr).
    pub const RIGHT_ALT: u16 = 0xE038;
    /// Home.
    pub const HOME: u16 = 0xE047;
    /// Up arrow.
    pub const UP: u16 = 0xE048;
    /// Page Up.
    pub const PAGE_UP: u16 = 0xE049;
    /// Left arrow.
    pub const LEFT: u16 = 0xE04B;
    /// Right arrow.
    pub const RIGHT: u16 = 0xE04D;
    /// End.
    pub const END: u16 = 0xE04F;
    /// Down arrow.
    pub const DOWN: u16 = 0xE050;
    /// Page Down.
    pub const PAGE_DOWN: u16 = 0xE051;
    /// Insert.
    pub const INSERT: u16 = 0xE052;
    /// Delete.
    pub const DELETE: u16 = 0xE053;
    /// Left Windows / Super / Meta.
    pub const LEFT_META: u16 = 0xE05B;
    /// Right Windows / Super / Meta.
    pub const RIGHT_META: u16 = 0xE05C;
    /// Menu / Application.
    pub const MENU: u16 = 0xE05D;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_server_messages() {
        assert_eq!(
            InputsServerMsg::parse(101, &[0x05, 0x00]).unwrap(),
            Some(InputsServerMsg::Init(
                KeyboardModifierFlags::SCROLL_LOCK | KeyboardModifierFlags::CAPS_LOCK
            ))
        );
        assert_eq!(
            InputsServerMsg::parse(102, &[0x02, 0x00, 0xff, 0xff]).unwrap(),
            Some(InputsServerMsg::KeyModifiers(
                KeyboardModifierFlags::NUM_LOCK
            ))
        );
        assert_eq!(
            InputsServerMsg::parse(111, &[]).unwrap(),
            Some(InputsServerMsg::MouseMotionAck)
        );
        assert!(InputsServerMsg::parse(101, &[1]).is_err());
        assert!(InputsServerMsg::parse(102, &[]).is_err());
        assert_eq!(InputsServerMsg::parse(103, &[0, 0]).unwrap(), None);
        assert_eq!(InputsServerMsg::parse(1, &[]).unwrap(), None);
        assert_eq!(INPUT_MOTION_ACK_BUNCH, 4);
    }

    #[test]
    fn builders_golden() {
        assert_eq!(
            key_down(0x1e),
            OutMessage {
                msg_type: 101,
                data: vec![0x1e, 0, 0, 0]
            }
        );
        assert_eq!(
            key_up(0x9DE0),
            OutMessage {
                msg_type: 102,
                data: vec![0xE0, 0x9D, 0, 0]
            }
        );
        assert_eq!(
            key_modifiers(KeyboardModifierFlags::NUM_LOCK),
            OutMessage {
                msg_type: 103,
                data: vec![2, 0]
            }
        );
        assert_eq!(
            key_scancode(&scancode::PAUSE_SEQUENCE),
            OutMessage {
                msg_type: 104,
                data: vec![0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5]
            }
        );
        assert_eq!(
            mouse_motion(-1, 2, MouseButtonMask::LEFT | MouseButtonMask::RIGHT),
            OutMessage {
                msg_type: 111,
                data: vec![0xff, 0xff, 0xff, 0xff, 2, 0, 0, 0, 5, 0]
            }
        );
        assert_eq!(
            mouse_position(0x0102, 0x0304, MouseButtonMask::EXTRA, 3),
            OutMessage {
                msg_type: 112,
                data: vec![2, 1, 0, 0, 4, 3, 0, 0, 0x40, 0, 3]
            }
        );
        assert_eq!(
            mouse_press(MouseButton::MIDDLE, MouseButtonMask::MIDDLE),
            OutMessage {
                msg_type: 113,
                data: vec![2, 2, 0]
            }
        );
        assert_eq!(
            mouse_release(MouseButton::SIDE, MouseButtonMask::EMPTY),
            OutMessage {
                msg_type: 114,
                data: vec![6, 0, 0]
            }
        );
    }

    #[test]
    fn button_masks() {
        assert_eq!(button_mask(MouseButton::LEFT), MouseButtonMask::LEFT);
        assert_eq!(button_mask(MouseButton::MIDDLE), MouseButtonMask::MIDDLE);
        assert_eq!(button_mask(MouseButton::RIGHT), MouseButtonMask::RIGHT);
        assert_eq!(button_mask(MouseButton::UP), MouseButtonMask::UP);
        assert_eq!(button_mask(MouseButton::DOWN), MouseButtonMask::DOWN);
        assert_eq!(button_mask(MouseButton::SIDE), MouseButtonMask::SIDE);
        assert_eq!(button_mask(MouseButton::EXTRA), MouseButtonMask::EXTRA);
        assert_eq!(button_mask(MouseButton::INVALID), MouseButtonMask::EMPTY);
        assert_eq!(button_mask(MouseButton(200)), MouseButtonMask::EMPTY);
    }

    #[test]
    fn scancode_packing() {
        assert_eq!(scancode::down(scancode::A), 0x1e);
        assert_eq!(scancode::up(scancode::A), 0x9e);
        assert_eq!(scancode::down(scancode::RIGHT_CTRL), 0x1DE0);
        assert_eq!(scancode::up(scancode::RIGHT_CTRL), 0x9DE0);
        assert_eq!(scancode::up(scancode::DELETE), 0xD3E0);
        assert!(scancode::is_extended(scancode::UP));
        assert!(!scancode::is_extended(scancode::KP8));
        // Byte order the server unpacks: E0 first.
        assert_eq!(
            key_down(scancode::down(scancode::LEFT_META)).data,
            [0xE0, 0x5B, 0, 0]
        );
    }
}
