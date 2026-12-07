//! Inputs channel runtime: keyboard, mouse and the guest's lock-key state.
//!
//! The public face is [`Inputs`], obtained with [`Client::inputs`]; its
//! docs describe mouse modes and motion flow control.

use std::sync::{Arc, Mutex, MutexGuard, Weak};

use super::conn::{ChannelCtx, ChannelHandler, ChannelSender};
use super::session::Session;
use super::{ChannelSpec, Client, Created};
use crate::handler::Event;
use crate::wire::consts::{
    Caps, ChannelType, InputsCap, KeyboardModifierFlags, MouseButton, MouseButtonMask, MouseMode,
};
use crate::wire::msg::inputs::{
    self as msg, INPUT_MOTION_ACK_BUNCH, InputsServerMsg, button_mask, scancode,
};
use crate::{Error, Result};

/// Most unacknowledged motion/position messages in flight.
const MAX_UNACKED: u32 = INPUT_MOTION_ACK_BUNCH * 2;

/// The inputs channel spec.
pub(crate) const SPEC: ChannelSpec = ChannelSpec {
    channel_type: ChannelType::INPUTS,
    caps: |_| Caps::from_bits([InputsCap::KEY_SCANCODE]),
    create,
};

fn create(ctx: &ChannelCtx) -> Result<Created> {
    let shared = Arc::new(InputsShared {
        sender: ctx.sender.clone(),
        session: Arc::downgrade(&ctx.session),
        state: Mutex::new(State::default()),
    });
    Ok(Created {
        handler: Box::new(InputsChannel(shared.clone())),
        state: Some(shared),
    })
}

/// Motion waiting for an acknowledgement.
#[derive(Clone, Copy, Debug)]
enum Pending {
    Motion { dx: i32, dy: i32 },
    Position { x: u32, y: u32, display: u8 },
}

#[derive(Default)]
struct State {
    buttons: MouseButtonMask,
    modifiers: KeyboardModifierFlags,
    /// Motion/position messages sent and not yet acknowledged.
    unacked: u32,
    pending: Option<Pending>,
}

/// State shared between the channel handler and [`Inputs`] handles.
pub(crate) struct InputsShared {
    sender: ChannelSender,
    /// Weak: the session holds this state, a strong ref would be a cycle.
    session: Weak<Session>,
    state: Mutex<State>,
}

impl InputsShared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mouse_mode(&self) -> Result<MouseMode> {
        self.session
            .upgrade()
            .map(|s| s.mouse_mode())
            .ok_or(Error::Closed)
    }

    /// Sends `p` (counted against the unacknowledged budget). A pending
    /// motion of the wrong kind for the current mode is dropped.
    fn send_motion(&self, st: &mut State, p: Pending) -> Result<()> {
        let client = self.mouse_mode()? == MouseMode::CLIENT;
        let m = match p {
            Pending::Motion { dx, dy } if !client => msg::mouse_motion(dx, dy, st.buttons),
            Pending::Position { x, y, display } if client => {
                msg::mouse_position(x, y, st.buttons, display)
            }
            _ => return Ok(()),
        };
        st.unacked = st.unacked.saturating_add(1);
        self.sender.send(&m)
    }

    /// Sends the pending coalesced motion, if any, regardless of the
    /// budget.
    fn flush(&self, st: &mut State) -> Result<()> {
        match st.pending.take() {
            Some(p) => self.send_motion(st, p),
            None => Ok(()),
        }
    }

    fn motion(&self, p: Pending) -> Result<()> {
        let mut st = self.lock();
        if st.unacked < MAX_UNACKED && st.pending.is_none() {
            return self.send_motion(&mut st, p);
        }
        if self.sender.is_closed() {
            return Err(Error::Closed);
        }
        st.pending = Some(match (st.pending, p) {
            (Some(Pending::Motion { dx, dy }), Pending::Motion { dx: ndx, dy: ndy }) => {
                Pending::Motion {
                    dx: dx.saturating_add(ndx),
                    dy: dy.saturating_add(ndy),
                }
            }
            _ => p,
        });
        Ok(())
    }

    fn ack(&self) -> Result<()> {
        let mut st = self.lock();
        st.unacked = st.unacked.saturating_sub(INPUT_MOTION_ACK_BUNCH);
        if st.unacked < MAX_UNACKED {
            self.flush(&mut st)?;
        }
        Ok(())
    }

    fn button(&self, button: MouseButton, down: bool) -> Result<()> {
        let bit = button_mask(button);
        if bit == MouseButtonMask::EMPTY {
            return Err(Error::Unsupported(format!("mouse button {}", button.0)));
        }
        let mut st = self.lock();
        self.flush(&mut st)?;
        let m = if down {
            st.buttons |= bit;
            msg::mouse_press(button, st.buttons)
        } else {
            st.buttons = MouseButtonMask(st.buttons.0 & !bit.0);
            msg::mouse_release(button, st.buttons)
        };
        self.sender.send(&m)
    }
}

/// Reader-side handler.
struct InputsChannel(Arc<InputsShared>);

impl ChannelHandler for InputsChannel {
    fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()> {
        match InputsServerMsg::parse(msg_type, data)? {
            Some(InputsServerMsg::Init(m) | InputsServerMsg::KeyModifiers(m)) => {
                self.0.lock().modifiers = m;
                ctx.event(Event::KeyboardModifiers(m));
            }
            Some(InputsServerMsg::MouseMotionAck) => match self.0.ack() {
                Err(Error::Closed) => {}
                r => r?,
            },
            _ => ctx.unknown_message(msg_type, data),
        }
        Ok(())
    }
}

/// Keyboard and mouse input for the guest (the inputs channel). Cheap to
/// clone. Obtained with [`Client::inputs`]; once the channel closes every
/// send fails with [`Error::Closed`].
///
/// Keys are PC/XT scancode set 1 values as described in
/// [`wire::msg::inputs::scancode`](crate::wire::msg::inputs::scancode):
/// `0x00xx` for plain keys, `0xE0xx` for extended ones.
///
/// # Mouse modes
///
/// In **client** mouse mode the client owns the pointer and sends absolute
/// positions ([`Inputs::mouse_position`]); in **server** mode the guest
/// owns it and the client sends relative motion ([`Inputs::mouse_motion`]),
/// with the guest's pointer position coming back on the cursor channel
/// ([`CursorHandler::move_cursor`](crate::handler::CursorHandler::move_cursor)).
/// The mode in effect is [`Client::mouse_mode`]; calling the method that
/// does not match it fails with [`Error::Unsupported`] (there is no
/// meaningful conversion: the client does not know where the guest
/// pointer is in client terms, and the guest ignores relative motion in
/// client mode). Button presses work in both modes.
///
/// # Motion flow control
///
/// The server acknowledges every [`INPUT_MOTION_ACK_BUNCH`] motion or
/// position messages. Like spice-gtk, at most `2 * INPUT_MOTION_ACK_BUNCH`
/// of them are kept unacknowledged; beyond that, motion is coalesced
/// (relative deltas summed, absolute positions replaced by the latest) and
/// sent when an acknowledgement arrives. A pending coalesced motion is
/// also flushed before any button press or release, so clicks land where
/// the pointer was last put.
///
/// # Example
///
/// ```no_run
/// # fn f(client: &spice::client::Client) -> spice::Result<()> {
/// use spice::wire::consts::MouseButton;
/// use spice::wire::msg::inputs::scancode;
///
/// let inputs = client.inputs().expect("no inputs channel");
/// inputs.key_press(scancode::A)?;
/// inputs.mouse_position(100, 200, 0)?; // client mouse mode
/// inputs.mouse_click(MouseButton::LEFT)?;
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct Inputs(Arc<InputsShared>);

impl std::fmt::Debug for Inputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.0.lock();
        f.debug_struct("Inputs")
            .field("buttons", &st.buttons)
            .field("modifiers", &st.modifiers)
            .field("closed", &self.0.sender.is_closed())
            .finish_non_exhaustive()
    }
}

impl Inputs {
    /// Presses `key` (`KEY_DOWN`).
    pub fn key_down(&self, key: u16) -> Result<()> {
        self.0.sender.send(&msg::key_down(scancode::down(key)))
    }

    /// Releases `key` (`KEY_UP`).
    pub fn key_up(&self, key: u16) -> Result<()> {
        self.0.sender.send(&msg::key_up(scancode::up(key)))
    }

    /// Presses and releases `key`.
    pub fn key_press(&self, key: u16) -> Result<()> {
        self.key_down(key)?;
        self.key_up(key)
    }

    /// Whether the server accepts raw scancode sequences (`KEY_SCANCODE`
    /// capability).
    pub fn has_scancode_cap(&self) -> bool {
        self.0.sender.has_cap(InputsCap::KEY_SCANCODE)
    }

    /// Injects a raw scancode byte sequence. Uses `KEY_SCANCODE` when the
    /// server supports it; otherwise the bytes are sent as `KEY_DOWN`
    /// messages of up to four bytes each (which the server injects the
    /// same way). Without the capability, sequences containing a zero byte
    /// cannot be encoded and fail with [`Error::Unsupported`]. An empty
    /// sequence sends nothing.
    pub fn send_scancode(&self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.has_scancode_cap() {
            return self.0.sender.send(&msg::key_scancode(bytes));
        }
        if bytes.contains(&0) {
            return Err(Error::Unsupported(
                "zero scancode byte without KEY_SCANCODE".into(),
            ));
        }
        for chunk in bytes.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            self.0.sender.send(&msg::key_down(u32::from_le_bytes(b)))?;
        }
        Ok(())
    }

    /// Presses and releases Pause/Break
    /// ([`scancode::PAUSE_SEQUENCE`], which has no
    /// `KEY_DOWN`/`KEY_UP` form of its own).
    pub fn pause(&self) -> Result<()> {
        if self.has_scancode_cap() {
            self.send_scancode(&scancode::PAUSE_SEQUENCE)
        } else {
            // E1 1D 45 / E1 9D C5, as spice-gtk sends it.
            let (make, brk) = scancode::PAUSE_SEQUENCE.split_at(3);
            self.send_scancode(make)?;
            self.send_scancode(brk)
        }
    }

    /// Sets the guest's lock-key state (`KEY_MODIFIERS`). The guest
    /// confirms with its own `KEY_MODIFIERS`, reflected in
    /// [`modifiers`](Self::modifiers) and [`Event::KeyboardModifiers`].
    pub fn set_modifiers(&self, modifiers: KeyboardModifierFlags) -> Result<()> {
        self.0.sender.send(&msg::key_modifiers(modifiers))
    }

    /// The guest's lock-key (LED) state, as last reported by the server.
    pub fn modifiers(&self) -> KeyboardModifierFlags {
        self.0.lock().modifiers
    }

    /// Moves the pointer to `x`, `y` on display `display_id` (client mouse
    /// mode only; [`Error::Unsupported`] in server mode). May be coalesced
    /// with later positions (see [`Inputs`]).
    pub fn mouse_position(&self, x: u32, y: u32, display_id: u8) -> Result<()> {
        if self.0.mouse_mode()? != MouseMode::CLIENT {
            return Err(Error::Unsupported(
                "mouse_position needs client mouse mode".into(),
            ));
        }
        self.0.motion(Pending::Position {
            x,
            y,
            display: display_id,
        })
    }

    /// Moves the pointer by `dx`, `dy` (server mouse mode only;
    /// [`Error::Unsupported`] in client mode). May be coalesced with later
    /// motion (see [`Inputs`]).
    pub fn mouse_motion(&self, dx: i32, dy: i32) -> Result<()> {
        if self.0.mouse_mode()? == MouseMode::CLIENT {
            return Err(Error::Unsupported(
                "mouse_motion needs server mouse mode".into(),
            ));
        }
        self.0.motion(Pending::Motion { dx, dy })
    }

    /// Presses `button` (`MOUSE_PRESS` with the updated button mask).
    /// [`Error::Unsupported`] for `INVALID` or unknown buttons.
    pub fn mouse_button_down(&self, button: MouseButton) -> Result<()> {
        self.0.button(button, true)
    }

    /// Releases `button` (`MOUSE_RELEASE` with the updated button mask).
    pub fn mouse_button_up(&self, button: MouseButton) -> Result<()> {
        self.0.button(button, false)
    }

    /// Presses and releases `button`.
    pub fn mouse_click(&self, button: MouseButton) -> Result<()> {
        self.mouse_button_down(button)?;
        self.mouse_button_up(button)
    }

    /// One wheel step up (press and release of [`MouseButton::UP`]).
    pub fn wheel_up(&self) -> Result<()> {
        self.mouse_click(MouseButton::UP)
    }

    /// One wheel step down (press and release of [`MouseButton::DOWN`]).
    pub fn wheel_down(&self) -> Result<()> {
        self.mouse_click(MouseButton::DOWN)
    }

    /// The buttons currently held, as sent to the server.
    pub fn buttons(&self) -> MouseButtonMask {
        self.0.lock().buttons
    }

    /// Whether the inputs channel is closed.
    pub fn is_closed(&self) -> bool {
        self.0.sender.is_closed()
    }
}

impl Client {
    /// The inputs channel, if the server offered one and it is connected.
    pub fn inputs(&self) -> Option<Inputs> {
        self.channel_state::<InputsShared>(ChannelType::INPUTS, 0)
            .map(Inputs)
    }
}
