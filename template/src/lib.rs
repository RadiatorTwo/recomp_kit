//! GAMETITLE recompiled to native code with recomp_kit: who the game is and where it goes beyond
//! plain Windows. The program (main.rs) runs it; the launcher (launcher/) shows its settings.

pub mod hooks;

use recomp::smc::SmcSpec;
use recomp::ver::Version;
use win32::{Game, Identity};

/// The versions of the game's EXE this port knows; the first is the reference version: every
/// address in this crate (hooks, symbols.txt) is one of its addresses (`Us(0x...)`).
static VERSIONS: [Version; 1] = [Version {
    // TODO: `certutil -hashfile GAME.EXE SHA256` (Linux: sha256sum), lower case
    sha256: "0000000000000000000000000000000000000000000000000000000000000000",
    name: "US",
    map: None,
}];

static ID: Identity = Identity {
    title: "GAMETITLE",
    version: env!("CARGO_PKG_VERSION"),
    exe: "GAME.EXE",
    versions: &VERSIONS,
    // where the original installer put the game (GetModuleFileName answers with it)
    install_dir: r"C:\Games\GAMEFOLDER",
    // the game folder's name in game_files (and on the CD, if the CD has one)
    folder: "GAMEFOLDER",
    cd_folder: None,
    // the CD's volume label and serial, if the game checks for its CD (GetVolumeInformationA)
    cd: None,
    // a game on several CDs, or with editions (languages) whose CDs differ: one
    // `win32::game::Edition` each, with its name, title, the names of its EXE's versions, its
    // CDs' volume labels in order (&["GAME1", "GAME2"]: the launcher then keeps an image of
    // each, and `mounts` can show the game their files) and the folder on its CDs ("": the
    // top). One edition is installed at a time (`setup::change_edition`). Empty: one CD
    editions: &[],
    computer_name: "PC",
    // TODO: the key the game's installer made (look for RegOpenKeyExA in `rtools imports` and
    // the strings in the EXE)
    registry_key: r"HKEY_LOCAL_MACHINE\Software\COMPANY\GAMETITLE",
    registry_seed: &[],
    // files and folders next to the EXE without which the game cannot start
    required: &[],
    // other files kept in the game folder (saves, the game's own settings)
    game_files: &[],
    // a file in the CD's video folder, if the game has videos there
    video_marker: None,
    // the game is on its CD only inside InstallShield cabinets (data1.cab): the file groups
    // not installed from them, e.g. Some(&["Uninstal Files", "AVI Files"]); None: the files
    // lie on the CD as they are
    cab_left_out: None,
    // the game is on its CD only inside an InstallShield 3 archive (`rtools isz` lists it):
    // its path on the CD, e.g. Some("SETUP/DATA.Z")
    z_archive: None,
    // network discovery (DirectPlay over UDP): 8 bytes of the game's own, question and answer
    net_magic: (b"GAMENET?", b"GAMENET!"),
    log_file: "mygame.log",
};

pub struct MyGame;

impl Game for MyGame {
    fn identity(&self) -> &'static Identity {
        &ID
    }

    fn functions(&self, img: &recomp::image::Image) -> Vec<(u32, u32, String)> {
        // a Ghidra export, when there is one (only function boundaries: fine to commit):
        // recomp::image::load_functions(include_str!("../data/functions.json"))
        // or read at run time from a command-line option (`config::env("FUNCTIONS")` is
        // `--functions=<file>`):
        // let path = recomp::config::env("FUNCTIONS").unwrap_or_else(|| "data/functions.json".into());
        // recomp::image::load_functions(&std::fs::read_to_string(&path).unwrap())
        let mut code = recomp::discover::Code::new(img);
        let mut seeds = vec![(img.entry, "entry".into())];
        // the DllMain and exports of the game's DLLs (`dlls`), else they are never compiled
        seeds.extend(win32::platform::module::seeds());
        // every hooked function (some are called only through a pointer)
        seeds.extend(hooks::all().into_iter().map(|(a, _)| (a, format!("hook_{a:x}"))));
        recomp::discover::find_functions(&mut code, &seeds)
    }

    fn smc(&self) -> SmcSpec {
        // self-modifying code beyond `mov [code], x` (see `rtools smc`). A game that copies
        // code variants from a table over its own code (a software renderer for the 555 and
        // 565 pixel formats) names the table, an address of the reference version:
        // SmcSpec {
        //     patch_tables: vec![recomp::smc::PatchTable { at: recomp::ver::Us(0x48ea20).at(), variants: 2 }],
        //     imm_fields: Vec::new(),
        // }
        SmcSpec::default()
    }

    fn hooks(&self) -> Vec<(u32, recomp::rt::Hook)> {
        hooks::all()
    }

    fn on_start(&self) {
        recomp::image::set_symbols(include_str!("../data/symbols.txt"));
    }
}

/// The game, for the program (main.rs) and the launcher (launcher/).
pub static GAME: MyGame = MyGame;
