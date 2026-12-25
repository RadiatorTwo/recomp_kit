//! Backups of the game folder's saves and settings, and the launcher's own settings file.
//! Backups go into a folder next to the launcher (not into `game_files`); a restore backs up
//! the files it replaces first, so it can be undone.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The launcher's settings, next to it.
pub const SETTINGS_FILE: &str = "launcher.cfg";
/// The backups' folder, next to the launcher.
pub const BACKUP_DIR: &str = "backups";

/// The files of the game folder a backup holds: the registry (the port's and the game's
/// settings), our savestate and the game's own files (`Identity::game_files`).
pub fn save_files() -> Vec<&'static str> {
    let mut v = vec!["registry.txt", win32::setup::SAVESTATE];
    v.extend(win32::game::id().game_files);
    v
}

/// The launcher's own settings: the CD image chosen, the game started with `--sample`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub image: String,
    /// the detailed performance log: where the game's time goes, every 2 s in its log
    pub perf_log: bool,
    /// the images of a game with several CDs, in `Identity::discs`' order ("" for none)
    pub discs: Vec<String>,
}

/// More lines `disc<n>=` than any game has CDs are not read.
const MOST_DISCS: usize = 99;

/// What keeps the game from starting: the first CD of `labels` without an image.
pub fn missing_disc(labels: &[&str], discs: &[String]) -> Option<usize> {
    (0..labels.len()).find(|&k| discs.get(k).is_none_or(|d| d.trim().is_empty()))
}

impl Settings {
    /// Unknown lines are left out.
    pub fn parse(s: &str) -> Settings {
        let mut r = Settings::default();
        for line in s.lines() {
            match line.split_once('=') {
                Some(("image", v)) => r.image = v.trim_end_matches('\r').to_string(),
                Some(("perf_log", v)) => r.perf_log = v.trim_end_matches('\r') == "1",
                Some((key, v)) => {
                    let n = key.strip_prefix("disc").and_then(|n| n.parse::<usize>().ok());
                    if let Some(n) = n.filter(|n| (1..=MOST_DISCS).contains(n)) {
                        if r.discs.len() < n {
                            r.discs.resize(n, String::new());
                        }
                        r.discs[n - 1] = v.trim_end_matches('\r').to_string();
                    }
                }
                _ => {}
            }
        }
        r
    }

    pub fn to_text(&self) -> String {
        // a value cannot hold a line break
        let one_line = |v: &str| v.replace(['\r', '\n'], " ");
        let mut text = format!(
            "image={}\nperf_log={}\n",
            one_line(&self.image),
            self.perf_log as u8
        );
        // as `win32::setup::saved_discs` reads them
        for (k, d) in self.discs.iter().enumerate() {
            text += &format!("disc{}={}\n", k + 1, one_line(d));
        }
        text
    }

    /// The settings in `dir` (the defaults when there are none).
    pub fn load(dir: &Path) -> Settings {
        std::fs::read_to_string(dir.join(SETTINGS_FILE))
            .map(|s| Settings::parse(&s))
            .unwrap_or_default()
    }

    /// Written through a temporary file: whole or unchanged.
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        let tmp = dir.join(format!("{SETTINGS_FILE}.tmp"));
        std::fs::write(&tmp, self.to_text())?;
        std::fs::rename(&tmp, dir.join(SETTINGS_FILE)).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }
}

fn err(kind: std::io::ErrorKind, text: &str) -> std::io::Error {
    std::io::Error::new(kind, text)
}

/// Copy `from` to `to` through a temporary file, so `to` is whole or unchanged.
fn copy_whole(from: &Path, to: &Path) -> std::io::Result<()> {
    let tmp = to.with_extension("launcher-tmp");
    std::fs::copy(from, &tmp)?;
    std::fs::rename(&tmp, to).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A backup's name as `backup` makes it: nothing that could leave the backups' folder.
pub fn valid_name(name: &str) -> bool {
    name.strip_prefix("backup-").is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '-')
    })
}

/// Copy `files` of the game folder `game` into a new folder of `root` (`backup-<seconds>`).
/// A name with `*` is every file that ends so (`setup::matching`). Fails with `UnexpectedEof`
/// when there is none of them.
pub fn backup(game: &Path, root: &Path, files: &[&str]) -> std::io::Result<PathBuf> {
    let files = win32::setup::matching(game, files);
    std::fs::create_dir_all(root)?;
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut dir = None;
    for n in 0..1000u32 {
        let p = root.join(if n == 0 {
            format!("backup-{secs}")
        } else {
            format!("backup-{secs}-{n}")
        });
        match std::fs::create_dir(&p) {
            Ok(()) => {
                dir = Some(p);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let dir = dir.ok_or_else(|| err(std::io::ErrorKind::Other, "cannot make a backup folder"))?;
    let copy = || -> std::io::Result<usize> {
        let mut copied = 0;
        for name in &files {
            let from = game.join(name);
            if from.is_file() {
                copy_whole(&from, &dir.join(name))?;
                copied += 1;
            }
        }
        Ok(copied)
    };
    match copy() {
        Ok(0) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(err(
                std::io::ErrorKind::UnexpectedEof,
                "there are no saves or settings to back up",
            ))
        }
        Ok(_) => Ok(dir),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(e)
        }
    }
}

/// The backups in `root`, newest first.
pub fn list(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| valid_name(n))
        .collect();
    let key = |name: &str| {
        let mut parts = name.trim_start_matches("backup-").split('-');
        let secs = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let seq = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        (secs, seq)
    };
    names.sort_by_key(|n| std::cmp::Reverse(key(n)));
    names
}

/// Put backup `name`'s files back into `game`, after backing up the ones there. Returns how
/// many were restored.
pub fn restore(root: &Path, name: &str, game: &Path, files: &[&str]) -> std::io::Result<usize> {
    if !valid_name(name) {
        return Err(err(std::io::ErrorKind::InvalidInput, "not a backup's name"));
    }
    let from = root.join(name);
    // the backup's own files: saves made since then stay (and are in the backup made now)
    let held = win32::setup::matching(&from, files);
    if !held.iter().any(|f| from.join(f).is_file()) {
        return Err(err(
            std::io::ErrorKind::NotFound,
            "the backup holds no files",
        ));
    }
    if !game.is_dir() {
        return Err(err(
            std::io::ErrorKind::NotFound,
            "the game is not installed",
        ));
    }
    match backup(game, root, files) {
        Err(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => return Err(e),
        _ => {}
    }
    let mut restored = 0;
    for f in &held {
        let src = from.join(f);
        if src.is_file() {
            copy_whole(&src, &game.join(f))?;
            restored += 1;
        }
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("launcher-{tag}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn discs_round_trip() {
        let s = Settings {
            image: "a".into(),
            perf_log: true,
            discs: vec![
                r"C:\My Games\CD 1\The Game (Germany) (Disc 1).cue".into(),
                String::new(),
                r"D:\Spiele\Übung\3.cue".into(),
                String::new(),
            ],
        };
        assert_eq!(Settings::parse(&s.to_text()), s);
        let dir = temp("discs");
        s.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discs_of_an_old_or_odd_file() {
        assert!(Settings::parse("image=x\nperf_log=0\n").discs.is_empty());
        // a line left out is an empty place; what is no number or 0 is passed over
        let s = Settings::parse("disc3=c\r\ndisc1=a\ndisc0=z\ndiscx=y\n");
        assert_eq!(s.discs, ["a", "", "c"]);
        // a file someone wrote by hand cannot make the list endless
        assert!(Settings::parse("disc4000000000=a\n").discs.is_empty());
    }

    #[test]
    fn missing_disc_names_the_first() {
        let l = ["A", "B", "C"];
        let d = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(missing_disc(&l, &d(&["x", "", ""])), Some(1));
        assert_eq!(missing_disc(&l, &d(&["x"])), Some(1));
        assert_eq!(missing_disc(&l, &d(&["x", " ", "z"])), Some(1));
        assert_eq!(missing_disc(&l, &d(&["x", "y", "z"])), None);
        assert_eq!(missing_disc(&[], &[]), None);
    }

    const FILES: [&str; 3] = ["registry.txt", "savestate.bin", "save.cfg"];

    #[test]
    fn settings_survive_a_save_and_load() {
        let dir = temp("settings");
        assert_eq!(Settings::load(&dir), Settings::default());
        let s = Settings {
            image: r"C:\Games\The Game.iso".into(),
            perf_log: true,
            ..Default::default()
        };
        s.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir), s);
        assert!(!dir.join(format!("{SETTINGS_FILE}.tmp")).exists());
        // a line break cannot add a line
        let s = Settings {
            image: "a\nimage=b".into(),
            perf_log: false,
            ..Default::default()
        };
        assert_eq!(Settings::parse(&s.to_text()).image, "a image=b");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn backup_and_restore_round_trip_and_keep_the_replaced_files() {
        let root = temp("saves");
        let (game, backups) = (root.join("game"), root.join("backups"));
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("save.cfg"), "old").unwrap();
        std::fs::write(game.join("savestate.bin"), "state").unwrap();
        let first = backup(&game, &backups, &FILES).unwrap();
        assert_eq!(
            std::fs::read_to_string(first.join("save.cfg")).unwrap(),
            "old"
        );
        std::fs::write(game.join("save.cfg"), "new").unwrap();
        let name = first.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(restore(&backups, &name, &game, &FILES).unwrap(), 2);
        assert_eq!(
            std::fs::read_to_string(game.join("save.cfg")).unwrap(),
            "old"
        );
        let all = list(&backups);
        assert_eq!(all.len(), 2);
        let kept = all.iter().find(|n| **n != name).unwrap();
        assert_eq!(
            std::fs::read_to_string(backups.join(kept).join("save.cfg")).unwrap(),
            "new"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saves_under_any_name_are_backed_up_and_restored() {
        let root = temp("named");
        let (game, backups) = (root.join("game"), root.join("backups"));
        std::fs::create_dir_all(&game).unwrap();
        for (name, text) in [("Oma.SAV", "1"), ("kueche.sav", "2"), ("VVK.$ST", "3")] {
            std::fs::write(game.join(name), text).unwrap();
        }
        std::fs::write(game.join("CRUX.EXE"), "game").unwrap();
        let files = ["registry.txt", "*.SAV", "*.$ST"];
        let first = backup(&game, &backups, &files).unwrap();
        let mut held: Vec<_> = std::fs::read_dir(&first)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        held.sort();
        assert_eq!(held, ["Oma.SAV", "VVK.$ST", "kueche.sav"]);
        // a save lost, one changed, one made later
        std::fs::remove_file(game.join("Oma.SAV")).unwrap();
        std::fs::write(game.join("kueche.sav"), "changed").unwrap();
        std::fs::write(game.join("neu.SAV"), "later").unwrap();
        let name = first.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(restore(&backups, &name, &game, &files).unwrap(), 3);
        let read = |n: &str| std::fs::read_to_string(game.join(n)).unwrap();
        assert_eq!((read("Oma.SAV"), read("kueche.sav")), ("1".into(), "2".into()));
        assert_eq!(read("neu.SAV"), "later");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nothing_to_back_up_and_bad_names_are_refused() {
        let root = temp("refuse");
        let game = root.join("game");
        std::fs::create_dir_all(&game).unwrap();
        assert!(backup(&game, &root.join("backups"), &FILES).is_err());
        assert!(list(&root.join("backups")).is_empty());
        for bad in [
            "",
            "backup-",
            "../backup-1",
            "backup-1/..",
            "backup-x",
            "other",
        ] {
            assert!(!valid_name(bad), "{bad:?}");
            assert!(restore(&root, bad, &game, &FILES).is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
