//! What a game tells the platform layer: who it is (`Identity`: names, paths, registry key,
//! the CD it checks for) and where it goes beyond plain Windows (`Game`: hooks, its own
//! imports, menus by gamepad, dialog extensions, Glide extras, scripted-input names).
//!
//! A game crate implements `Game` on a static and calls `run(&GAME)` from its `main`. Every
//! method has a default that does nothing, so a new port starts with only `identity`.

use crate::platform::Import;
use crate::platform::dialog::Dialog;
use crate::platform::dialog::template::Template;
use recomp::rt::{Cpu, Hook};
use recomp::smc::SmcSpec;
use recomp::ver::Version;
use std::sync::OnceLock;

/// An edition of the game: a language's release with CDs of its own. One is installed at a
/// time; `setup` changes over when the player's CD images are another one's.
#[derive(Debug)]
pub struct Edition {
    /// "German": for messages, and the folder the edition's files wait in while another is
    /// installed
    pub name: &'static str,
    /// the game's name in this edition, shown by the launcher: "Dementia"
    pub title: &'static str,
    /// the names of its EXE's versions (`Version::name`)
    pub versions: &'static [&'static str],
    /// the volume labels of its CDs in order ("GRANNY1", ...); empty: one CD
    pub discs: &'static [&'static str],
    /// the folder on its CDs the game's files are in ("GERMAN"; "": the top): `Identity::z_archive`
    /// and `vfs::Target::Disc` paths are below it
    pub cd_dir: &'static str,
}

/// Who the game is: names, paths and what its installer and CD leave behind.
pub struct Identity {
    /// shown in the window's and the splash's title: "Future Cop: L.A.P.D."
    pub title: &'static str,
    /// the port's version, for the log ("system:" lines): `env!("CARGO_PKG_VERSION")`
    pub version: &'static str,
    /// the EXE's file name: "FCopLAPD.exe"
    pub exe: &'static str,
    /// the known versions of the EXE (SHA-256, map); the first is the reference version
    pub versions: &'static [Version],
    /// where the installer put the game, as the game sees it: "C:\\FCopLAPD"
    pub install_dir: &'static str,
    /// the game's folder on its CD ("D:\\FCopLAPD\\Missions\\..." is the game folder), if any
    pub cd_folder: Option<&'static str>,
    /// the CD's volume label and serial number (games check them), if the game has a CD
    pub cd: Option<(&'static str, u32)>,
    /// the game's editions (languages) when they differ in their CDs: `setup::edition` is the
    /// one the player's CD images are (else the installed one, else the first). Empty: one
    /// edition, one CD, files at the CD's top
    pub editions: &'static [Edition],
    /// GetComputerNameA
    pub computer_name: &'static str,
    /// the game's registry key: "HKEY_LOCAL_MACHINE\\Software\\Electronic Arts\\Future Cop"
    pub registry_key: &'static str,
    /// REG_SZ values the installer wrote into that key (Future Cop: Group = 3Dfx)
    pub registry_seed: &'static [(&'static str, &'static str)],
    /// the game folder's name in `game_files` (and on the CD): "FCopLAPD"
    pub folder: &'static str,
    /// files and folders next to the EXE the game cannot run without: "febmp.bin", "missions"
    pub required: &'static [&'static str],
    /// other files of the game folder (saves, the game's settings): "save.cfg", or "*.sav"
    /// for every file that ends so (`setup::matching`); `setup` moves them along when it finds
    /// the game somewhere else (it never deletes anything)
    pub game_files: &'static [&'static str],
    /// a file in the CD's video folder (`setup` copies that folder), if the game has one
    pub video_marker: Option<&'static str>,
    /// the game is on its CD only inside InstallShield cabinets (data1.cab, or data1.hdr with
    /// data1.cab, data2.cab...): `setup` installs it from them, every file group but these
    /// (the uninstaller, drivers, the videos the CD also has loose). None: the game's files lie
    /// on the CD as they are
    pub cab_left_out: Option<&'static [&'static str]>,
    /// the game is on its CD only inside an InstallShield 3 archive: its path on the CD below
    /// the edition's folder ("DATA.Z" is GERMAN/DATA.Z). `setup` installs every file of it into
    /// the game folder, without the archive's folders. None: no such archive
    pub z_archive: Option<&'static str>,
    /// 8 bytes each: the network discovery question and answer (UDP)
    pub net_magic: (&'static [u8; 8], &'static [u8; 8]),
    /// the log file next to the program in release builds: "fcop.log"
    pub log_file: &'static str,
}

/// The key the pad's Start is (`Game::pad_start`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PadStart {
    Escape,
    Enter,
    Nothing,
}

/// Whether the window shows the game's menu bar (`Game::menu_bar`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum MenuBar {
    /// not shown: the game draws its own screens (an MFC frame's menu)
    Hidden,
    /// shown as an overlay menu while the game has one set (its pause), its menus as pages;
    /// Escape, the pad's B and Start choose `back` (none: the menu stays). The commands in
    /// `hidden` are left out (a dialog that does not work here, replaced by the port's menu).
    Shown {
        back: Option<u32>,
        hidden: &'static [u32],
    },
}

/// The colours of our overlays (the game's dialogs, the settings menu, its menu bar), ARGB: a
/// port gives its game's (`Game::palette`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Palette {
    /// over the game around a menu
    pub dim: u32,
    pub panel: u32,
    pub caption: u32,
    pub edge: u32,
    pub edge_hi: u32,
    /// buttons and rows: at rest, under the mouse or chosen, pressed
    pub face: u32,
    pub face_hot: u32,
    pub face_down: u32,
    /// behind text fields and lists
    pub well: u32,
    pub text: u32,
    pub text_off: u32,
    /// check marks, arrows, "Press..."
    pub mark: u32,
    /// selected text and list rows
    pub select: u32,
    /// the gamepad's focus frame
    pub focus: u32,
    /// a shadow one pixel right and down of each text (0: none)
    pub shadow: u32,
}

impl Palette {
    /// Dark blue panels, light blue outlines, pale text.
    pub const BLUE: Palette = Palette {
        dim: 0x8000_0000,
        panel: 0xf00a_1440,
        caption: 0xff1c_3c9c,
        edge: 0xff3c_64d2,
        edge_hi: 0xff6a_9cff,
        face: 0xff0c_1e5a,
        face_hot: 0xff1a_3a9a,
        face_down: 0xff2e_58c8,
        well: 0xff05_0a28,
        text: 0xffe8_f0ff,
        text_off: 0xff8a_9aca,
        mark: 0xff7f_d0ff,
        select: 0xff2e_58c8,
        focus: 0xffff_d040,
        shadow: 0,
    };
}

/// A game's own behaviour on top of the platform layer. Addresses are in the version that
/// runs (`recomp::ver::Us::at`).
pub trait Game: Sync {
    fn identity(&self) -> &'static Identity;

    /// The game's functions: (start, end, name), sorted. Default: none (the caller must give
    /// a Ghidra export or run `recomp::discover::find_functions`).
    fn functions(&self, _img: &recomp::image::Image) -> Vec<(u32, u32, String)> {
        Vec::new()
    }

    /// A division by zero goes on (divided by 1, logged once per place) instead of stopping
    /// the game: for ports of PlayStation games, whose division does not trap.
    fn div_by_zero_goes_on(&self) -> bool {
        false
    }

    /// Self-modifying code beyond `mov [code], x` (patch tables, rewritten immediates).
    fn smc(&self) -> SmcSpec {
        SmcSpec::default()
    }

    /// Changes to the game's code before it is compiled: (address, its bytes, the new ones).
    /// Code is compiled ahead, so a change written into guest memory later (`on_start`) does
    /// not reach it. For checks the port does not want (a mode the game allows only at one
    /// resolution, ...): a jump over the check, nops. The old bytes are checked: another
    /// version of the EXE stops with an error instead of being patched wrong.
    fn code_patches(&self) -> Vec<(u32, &'static [u8], &'static [u8])> {
        Vec::new()
    }

    /// Code among the data: (start, end) of hand-written assembly in a section that is not
    /// executable (the linker put it there). Compiled like the rest (`Image::mark_code`).
    fn code_in_data(&self) -> Vec<(u32, u32)> {
        Vec::new()
    }

    /// Game functions replaced by Rust functions (`rt::call_original` runs the original).
    fn hooks(&self) -> Vec<(u32, Hook)> {
        Vec::new()
    }

    /// DLLs from the game folder recompiled with the EXE (file name, base): the MFC and C
    /// runtime the game shipped with, its own DLLs. Their exports answer the imports of the EXE
    /// and of each other; their imports are bound like the EXE's (`platform::module`).
    fn dlls(&self) -> &'static [(&'static str, u32)] {
        &[]
    }

    /// An import of the game's own (checked before ours): e.g. a DLL only it uses.
    fn import(&self, _dll: &str, _name: &str) -> Option<&'static Import> {
        None
    }

    /// Paths of the game that are not plain files of the game folder (`platform::vfs`): other
    /// folders of the installed game, and files read straight from the CD images.
    fn mounts(&self) -> Vec<crate::platform::vfs::Mount> {
        Vec::new()
    }

    /// Once guest memory holds the EXE, before its first instruction (patch tables, defaults).
    fn on_start(&self) {}

    /// The main menu for the gamepad (`menupad`): None when no menu is up.
    fn menu(&self) -> Option<Menu> {
        None
    }

    /// The buttons pad `n` reports to the game (bit k: our button k, `dinput::CONTROLS`), from
    /// the ones held: a game's own layout (Motorhead: A confirms in the menus, where the game
    /// takes the first button).
    fn pad_buttons(&self, _n: u32, buttons: u32) -> u32 {
        buttons
    }

    /// The axes winmm joystick `n` (pad n) reports to joyGetPosEx: X Y Z R U V, -1...1, 0 the
    /// centre. Default `dinput::joystick_axes`: left stick X/Y, triggers on Z, right stick R/U
    /// (POD: the triggers as gas and brake on Y). `Pad::stick` is raw: a game's own axes take
    /// the dead zone off with `dinput::out_of_dead_zone`.
    fn joystick_axes(&self, _n: u32, pad: &crate::platform::dinput::Pad) -> [f32; 6] {
        crate::platform::dinput::joystick_axes(pad)
    }

    /// The first pad's buttons that are keys now (button number as in `dinput::CONTROLS`, key
    /// name as in --input; the left stick counts as the D-pad): a game's menus that work
    /// with the keyboard (POD: D-pad as arrows, A Enter, B Escape), empty while the pad plays.
    fn pad_keys(&self) -> &'static [(u32, &'static str)] {
        &[]
    }

    /// Every connected pad works the game's pads together, as one: for a game without a second
    /// player at one screen (no split screen, no coop). Then a second "gamepad" that is none (a
    /// Steam or HID device, the same pad seen twice) cannot take the real pad's place. A pad
    /// chosen for a player in the port's menu still is that player's only pad. Otherwise the
    /// game's pad i is the i-th connected pad.
    fn pads_as_one(&self) -> bool {
        false
    }

    /// What the pad's Start is now: Escape (a game's pause), Enter (its menus) or nothing
    /// (while it waits for a control to assign, so Start can be assigned too).
    fn pad_start(&self) -> PadStart {
        PadStart::Escape
    }

    /// A word of the kit's own dialogs (a message box's "Yes", "No", "Cancel"; the file
    /// dialogs' "Open", "Save As", "Save", "File name:", "This file already exists. Replace
    /// it?") in the game's language. The English word as it is unless the game translates it.
    fn text(&self, english: &'static str) -> &'static str {
        english
    }

    /// The colours of our overlays: the game's dialogs, the settings menu (F10), the menu bar.
    fn palette(&self) -> Palette {
        Palette::BLUE
    }

    /// Whether the window shows the menu bar the game sets on it (SetMenu): a game that pauses
    /// into a window with a menu bar (Pandemonium) needs it, the player has no other way on.
    fn menu_bar(&self) -> MenuBar {
        MenuBar::Hidden
    }

    /// Whether a video plays (the pad's A is Space then: skips it).
    fn video_playing(&self) -> bool {
        false
    }

    /// The key a WH_KEYBOARD hook procedure `hook` gets for window message (msg, wp, lp), if
    /// it gets one. Default: key messages only, their virtual key.
    fn keyboard_hook_key(&self, msg: u32, wp: u32, _lp: u32, _hook: u32) -> Option<u32> {
        matches!(msg, 0x100 | 0x101 | 0x104 | 0x105).then_some(wp)
    }

    /// The key that switches the frame rate display on and off (a name as in `--input`:
    /// "F12", "F10", "Pause"...; "" for none). The game does not see it: pick one it does not use.
    fn fps_key(&self) -> &'static str {
        "F12"
    }

    /// Where the game is now, for the log's speed lines ("perf:", every 10 s): "level",
    /// "menu"...; "" unknown. Asked at every picture: keep it cheap.
    fn place(&self) -> &'static str {
        ""
    }

    /// Pictures of the pad's controls for binding rows (`options::pad_names`): PNG atlases,
    /// Xbox then PlayStation, RGBA 512 x 640, 4 x 5 cells of 128 x 128 in rows: A/cross,
    /// B/circle, X/square, Y/triangle; LB, RB, LT, RT; D-pad up, down, left, right; left stick,
    /// right stick, L3, R3; Back/Create, Start/Options, two unused. None: the controls' names.
    fn pad_glyphs(&self) -> Option<[&'static [u8]; 2]> {
        None
    }

    /// The pages of the port's settings menu (`options`): none, no menu. The launcher
    /// (crates/launcher) shows them too, outside the game: rows that need the running game are
    /// `Row::run_only`.
    fn options(&self) -> Vec<crate::platform::options::Page> {
        Vec::new()
    }

    /// The key that opens and closes the settings menu (as `fps_key`). The game does not see it.
    fn options_key(&self) -> &'static str {
        "F10"
    }

    /// A Direct3D picture is finished and about to be shown (Flip): a port that paces its
    /// pictures waits here, as a Glide game in `GlideExt::before_shown`.
    fn before_flip(&self) {}

    /// Debug commands by name in `--input` ("30000:win") and on Shift+F<n>.
    fn cheats(&self) -> &'static [Cheat] {
        &[]
    }

    /// Dialog extensions: the game's dialogs changed or our own controls added.
    fn dialogs(&self) -> Option<&'static dyn DialogExt> {
        None
    }

    /// Glide extras (widescreen, texture recolouring, frame pacing).
    fn glide(&self) -> Option<&'static dyn GlideExt> {
        None
    }

    /// Whether a savestate may be made now (Future Cop: not in a network game).
    fn savestate_ok(&self) -> Result<(), &'static str> {
        Ok(())
    }

    /// A savestate was loaded (forget what was kept of earlier frames).
    fn on_savestate_load(&self) {}

    /// The host address for joining a network game (empty: the local network). Default: the
    /// REG_SZ `JoinAddress` in the game's key.
    fn join_address(&self) -> String {
        crate::platform::advapi32::value("", "JoinAddress")
            .map(|(_, d)| {
                d.iter()
                    .take_while(|&&b| b != 0)
                    .map(|&b| b as char)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A subcommand of the program (`fcop export ...`): Some(exit code) if it is one.
    fn command(&self, _args: &[String]) -> Option<i32> {
        None
    }
}

/// A debug command: its name and what it does (in the frame wait, on the game's thread).
pub struct Cheat {
    pub name: &'static str,
    /// Shift+F<n> runs it with `--cheats` (0: no key)
    pub key: u8,
    pub run: fn(&mut Cpu),
}

/// The menu shown, for the gamepad: what the mouse can click and where the mouse is (frame
/// pixels, 640x480).
pub struct Menu {
    pub items: Vec<(i32, i32, i32, i32)>,
    pub mouse: (i32, i32),
}

/// What the game adds to dialogs (Future Cop: its Preferences gets our settings).
pub trait DialogExt: Sync {
    /// Change a template before it is built.
    fn adjust(&self, _template: u32, _t: &mut Template) {}
    /// After the game's WM_INITDIALOG: fill our controls.
    fn init(&self, _d: &mut Dialog) {}
    /// One of our controls (ids from 0x7E00) was used; may name a dialog to open on top.
    fn command(&self, _d: &mut Dialog, _id: u32) -> Option<After> {
        None
    }
    /// OK: save our controls.
    fn ok(&self, _d: &mut Dialog) {}
    /// The gamepad's A on item k (a pad user cannot type).
    fn pad_click(&self, _d: &mut Dialog, _k: usize) {}
    /// A dialog of our own (not in the EXE), by its number.
    fn template(&self, _id: u32) -> Option<Template> {
        None
    }
    /// A game-defined action after a command (`After::Game`).
    fn after(&self, _c: &mut Cpu, _what: u32) {}
}

/// What follows a command in a dialog.
#[derive(Clone, Debug)]
pub enum After {
    /// open the game's dialog template with its procedure
    Open(u32, u32),
    /// call a game function with these arguments
    Call(u32, Vec<u32>),
    /// open our own dialog (`DialogExt::template`)
    Ours(u32),
    /// `DialogExt::after(what)`
    Game(u32),
}

/// What the game adds to the Glide renderer.
pub trait GlideExt: Sync {
    /// The window's aspect for the next frame (None: Glide closes); returns the aspect drawn
    /// (4/3 unless the game does widescreen).
    fn aspect(&self, _window: Option<f32>) -> f32 {
        4.0 / 3.0
    }
    /// A texture download (RGBA) with its hash (`hd::hash`), before it is stored; again when
    /// a palette or NCC texture is converted with a new table.
    fn recolour(&self, _key: u64, _rgba: &mut [u8]) {}
    /// Whether a texture (its hash) is drawn at most once on each pixel until the next
    /// grBufferClear: blended pieces that overlap (Test Drive 4's skid marks) then do not
    /// darken twice where they meet.
    fn once(&self, _key: u64) -> bool {
        false
    }

    /// The game never asks for filtered textures (no grTexFilterMode, or always point sampled):
    /// the settings menu's "Textures" filters all of them, except at "Original".
    fn filter_all(&self) -> bool {
        false
    }
    /// The gamma a frame is shown with, from the game's.
    fn gamma(&self, game: f32) -> f32 {
        game
    }
    /// A frame is finished and about to be shown (grBufferSwap): a port that paces its
    /// pictures waits here, so each is shown at the time it was drawn for (waiting after the
    /// showing, a picture that took longer to draw came late: Recoil's moving tank lagged
    /// behind on every logic frame's picture and jumped ahead on the next).
    fn before_shown(&self) {}
    /// The depth buffer may be read a picture late (`grLfbLock` of the depth buffer,
    /// `glide::depth_at`): the read goes into a pixel buffer and is taken a picture later,
    /// without waiting for the GPU (a fifth of a race in Motorhead, which reads it to see
    /// whether its lights are hidden). Only where a picture late is not seen: never for what
    /// the game's logic decides by it.
    fn late_depth(&self) -> bool {
        false
    }
    /// A vertex's place on the screen (its address, x, y as the game gave them, its oow): a better one, or
    /// None to keep it. A game that rounds its vertices to whole pixels gives them back with
    /// their fraction here (rust_pod_gold `subpixel.rs`), so its polygons no longer wobble.
    fn vertex(&self, _v: u32, _x: f32, _y: f32, _oow: f32) -> Option<(f32, f32)> {
        None
    }
}

static GAME: OnceLock<&'static dyn Game> = OnceLock::new();

/// The game that runs.
pub fn game() -> &'static dyn Game {
    *GAME.get().expect("no game set (win32::run)")
}

/// A word of the kit's own in the game's language (`Game::text`); as it is while no game is
/// set (tests).
pub fn text(english: &'static str) -> &'static str {
    GAME.get().map_or(english, |g| g.text(english))
}

/// The game's identity.
pub fn id() -> &'static Identity {
    game().identity()
}

/// Set the game (once, first thing).
pub fn set(g: &'static dyn Game) {
    let _ = GAME.set(g);
}
