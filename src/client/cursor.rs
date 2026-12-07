//! Cursor channel runtime: pointer shape, visibility and (server mouse
//! mode) position, delivered to the
//! [`CursorHandler`](crate::handler::CursorHandler).
//!
//! | message      | handler call |
//! |--------------|--------------|
//! | `INIT`       | cache cleared; `move_cursor`, [`Event::CursorTrail`], then `set_cursor` (visible with a shape) or `hide_cursor` |
//! | `SET`        | `set_cursor`, or `hide_cursor` if not visible or no shape (a `CACHE_ME` shape is cached either way) |
//! | `MOVE`       | `move_cursor` |
//! | `HIDE`       | `hide_cursor` |
//! | `RESET`      | cache cleared; `reset_cursor` |
//! | `TRAIL`      | [`Event::CursorTrail`] |
//! | `INVAL_ONE` / `INVAL_ALL` | cache only |
//!
//! A shape that cannot be decoded, or a `FROM_CACHE` reference to a shape
//! that is not cached, is reported as [`Event::MessageError`] and the
//! previous cursor is kept.

use super::conn::{ChannelCtx, ChannelHandler};
use super::{ChannelSpec, Created};
use crate::Result;
use crate::cursor::{CursorCache, CursorShape};
use crate::handler::{CursorImage, Event};
use crate::wire::consts::{Caps, ChannelType};
use crate::wire::msg::cursor::{Cursor, CursorServerMsg};

/// The cursor channel spec.
pub(crate) const SPEC: ChannelSpec = ChannelSpec {
    channel_type: ChannelType::CURSOR,
    caps: |_| Caps::new(),
    create: |_| {
        Ok(Created {
            handler: Box::new(CursorChannel {
                cache: CursorCache::new(),
            }),
            state: None,
        })
    },
};

struct CursorChannel {
    cache: CursorCache,
}

fn image(shape: &CursorShape) -> CursorImage {
    CursorImage {
        hot_x: u16::try_from(shape.hot_x).unwrap_or(u16::MAX),
        hot_y: u16::try_from(shape.hot_y).unwrap_or(u16::MAX),
        pixels: shape.pixmap.clone(),
    }
}

impl CursorChannel {
    /// Resolves `cursor` and shows it (or hides the pointer if invisible or
    /// shapeless). On error nothing is shown.
    fn show(&mut self, ctx: &ChannelCtx, cursor: &Cursor<'_>, visible: bool) -> Result<()> {
        let shape = self.cache.resolve(cursor)?;
        let h = ctx.session.handlers.cursor();
        match shape {
            Some(s) if visible => h.set_cursor(&image(&s)),
            _ => h.hide_cursor(),
        }
        Ok(())
    }
}

impl ChannelHandler for CursorChannel {
    fn handle(&mut self, ctx: &ChannelCtx, msg_type: u16, data: &[u8]) -> Result<()> {
        let Some(m) = CursorServerMsg::parse(msg_type, data)? else {
            ctx.unknown_message(msg_type, data);
            return Ok(());
        };
        let h = ctx.session.handlers.cursor();
        match m {
            CursorServerMsg::Init(init) => {
                self.cache.clear();
                h.move_cursor(init.position.x.into(), init.position.y.into());
                ctx.event(Event::CursorTrail {
                    length: init.trail_length,
                    frequency: init.trail_frequency,
                });
                self.show(ctx, &init.cursor, init.visible)?;
            }
            CursorServerMsg::Set(set) => self.show(ctx, &set.cursor, set.visible)?,
            CursorServerMsg::Move(p) => h.move_cursor(p.x.into(), p.y.into()),
            CursorServerMsg::Hide => h.hide_cursor(),
            CursorServerMsg::Reset => {
                self.cache.clear();
                h.reset_cursor();
            }
            CursorServerMsg::Trail { length, frequency } => {
                ctx.event(Event::CursorTrail { length, frequency });
            }
            CursorServerMsg::InvalOne(unique) => {
                self.cache.remove(unique);
            }
            CursorServerMsg::InvalAll => self.cache.clear(),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pixmap::Pixmap;
    use crate::wire::consts::CursorType;

    #[test]
    fn image_clamps_hotspot() {
        let shape = CursorShape {
            unique: 1,
            cursor_type: CursorType::ALPHA,
            width: 1,
            height: 1,
            hot_x: 70_000,
            hot_y: 3,
            pixmap: Pixmap::new(1, 1).unwrap(),
        };
        let img = image(&shape);
        assert_eq!((img.hot_x, img.hot_y), (u16::MAX, 3));
        assert_eq!(img.pixels.width, 1);
    }
}
