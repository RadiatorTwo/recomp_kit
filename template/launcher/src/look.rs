//! The launcher's look: GAMETITLE's own, in the style of its menus (colours, fonts, buttons).
//! What the launcher shows comes from recomp_kit; how it looks is decided here. Every method of
//! `Look` has a plain default (egui's look): override the ones the game's style needs, e.g.
//!
//! - `install`: the game's colours and fonts (`ctx.set_global_style`, `ctx.set_fonts`; a font
//!   file goes into launcher/assets with its licence, never one taken from the game);
//! - `background`, `panel`: the window and the frame around a tab, as the game's menu screens;
//! - `tab`, `button`, `big_button`: buttons drawn as the game's (`ui.allocate_exact_size` and
//!   the painter);
//! - `header`, `section`, `note`, `dialog_frame`, `dialog_title`, `error_colour`.
//!
//! No picture or other file of the game goes into the launcher: it ships without them.

use launcher::Look;

pub struct GameLook;

// TODO: the game's look
impl Look for GameLook {}
