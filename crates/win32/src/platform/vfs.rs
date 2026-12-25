//! Where a path of the game leads: to a file in the game folder (`host_path`), or, through the
//! game's mount points (`Game::mounts`), to another folder of the game's view or to a file
//! inside one of its CD images, read there without copying it out (`iso::IsoFile`). A game
//! on several CDs that can run from a hard disk gets its big files this way: the folders its
//! installer would have filled exist only as names.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use super::log;
use crate::iso::{Entry, Iso, IsoFile};

/// What a mount point shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// the game folder (a second folder of the installed game whose files lie there too)
    GameDir,
    /// a file or folder of the CD image `disc` (0: the first of `Identity::discs`)
    Disc(usize, &'static str),
}

/// A file or folder as the game names it, and what is there. A folder stands for everything
/// below it.
#[derive(Clone, Debug)]
pub struct Mount {
    /// the game's full path, e.g. `C:\Program Files\Game\DATA`
    pub guest: String,
    pub to: Target,
}

/// Where a path of the game is.
#[derive(Debug, PartialEq)]
pub enum Place {
    Host(PathBuf),
    /// in the CD image `disc`, at `path` (parts joined by `/`)
    Image { disc: usize, path: String },
}

/// A mount point hit: its target and the path's parts below it.
#[derive(Debug, PartialEq)]
struct Hit {
    to: Target,
    rest: Vec<String>,
}

/// A path's parts from its drive on (`C:`, `Program Files`, ...), `.` and `..` worked out; a
/// path without a drive starts in `cwd`, one with only a leading backslash on `cwd`'s drive.
fn parts(cwd: &str, path: &str) -> Vec<String> {
    let has_drive = path.as_bytes().get(1) == Some(&b':');
    let rooted = path.starts_with(['\\', '/']);
    let mut out: Vec<String> = Vec::new();
    if !has_drive {
        let base = parts("", cwd);
        out.extend(base.into_iter().take(if rooted { 1 } else { usize::MAX }));
    }
    for part in path.split(['\\', '/']).filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." {
            // never above the drive
            if out.len() > 1 {
                out.pop();
            }
        } else {
            out.push(part.to_string());
        }
    }
    out
}

/// The mount point `path` lies at or below: the longest one wins.
fn hit(mounts: &[Mount], cwd: &str, path: &str) -> Option<Hit> {
    let p = parts(cwd, path);
    mounts
        .iter()
        .filter_map(|m| {
            let g = parts(cwd, &m.guest);
            let below = p.len() >= g.len()
                && g.iter().zip(&p).all(|(a, b)| a.eq_ignore_ascii_case(b));
            below.then(|| (g.len(), m))
        })
        .max_by_key(|&(n, _)| n)
        .map(|(n, m)| Hit {
            to: m.to.clone(),
            rest: p[n..].to_vec(),
        })
}

fn mounts() -> &'static [Mount] {
    static MOUNTS: OnceLock<Vec<Mount>> = OnceLock::new();
    MOUNTS.get_or_init(|| crate::game::game().mounts())
}

/// Where the game's path `guest` is.
pub fn resolve(guest: &str) -> Place {
    let cwd = crate::game::id().install_dir;
    match hit(mounts(), cwd, guest) {
        None => Place::Host(super::host_path(guest)),
        Some(Hit { to: Target::GameDir, rest }) => Place::Host(super::host_path(&rest.join("\\"))),
        Some(Hit { to: Target::Disc(disc, at), rest }) => {
            let mut path = on_disc(at);
            for r in rest {
                path.push('/');
                path.push_str(&r);
            }
            Place::Image { disc, path }
        }
    }
}

/// A mount's path on a CD as it is in the image: below the edition's folder.
fn on_disc(at: &str) -> String {
    let dir = crate::setup::edition().cd_dir;
    format!("{dir}/{}", at.trim_matches('/'))
        .trim_matches('/')
        .to_string()
}

/// The names the mount points add to the game's folder `dir` (files in images and folders
/// that exist only as mount points), each with its size (None: a folder).
pub fn mounted_in(dir: &str) -> Vec<(String, Option<u64>)> {
    let cwd = crate::game::id().install_dir;
    let d = parts(cwd, dir);
    let mut out: Vec<(String, Option<u64>)> = Vec::new();
    for m in mounts() {
        let g = parts(cwd, &m.guest);
        if g.len() <= d.len() || !d.iter().zip(&g).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
            continue;
        }
        let name = &g[d.len()];
        if out.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            continue;
        }
        // the mount point itself, when it is a file in an image; else a folder on the way
        let size = match (&m.to, g.len() == d.len() + 1) {
            (Target::Disc(disc, at), true) => match entry(*disc, &on_disc(at)) {
                Some(e) if !e.dir => Some(e.size as u64),
                Some(_) => None,
                // the image is not there: neither is the file
                None => continue,
            },
            _ => None,
        };
        out.push((name.clone(), size));
    }
    out
}

// ---- the images ---------------------------------------------------------------------------------

/// The game's CD images, opened when first asked for (None: not saved by the launcher, or no
/// longer there).
fn discs() -> std::sync::MutexGuard<'static, Vec<Option<Iso>>> {
    static DISCS: OnceLock<Mutex<Vec<Option<Iso>>>> = OnceLock::new();
    DISCS
        .get_or_init(|| {
            let labels = crate::setup::edition().discs;
            let saved = crate::setup::saved_images();
            let list = labels
                .iter()
                .enumerate()
                .map(|(k, label)| {
                    let iso = saved
                        .get(k)
                        .and_then(|p| p.as_deref())
                        .and_then(|p| Iso::open(&crate::setup::data_track(p)));
                    if iso.is_none() {
                        log!(
                            "the image of CD {} ({label}) is not known: its files are missing \
                             (choose it in the launcher)",
                            k + 1
                        );
                    }
                    iso
                })
                .collect();
            Mutex::new(list)
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// `path` in an image, each part matched without case.
fn find(iso: &mut Iso, path: &str) -> Option<Entry> {
    let mut at = iso.root();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        if !at.dir {
            return None;
        }
        at = iso.get(&at, part)?;
    }
    Some(at)
}

/// The file or folder at `path` in the image of CD `disc`.
pub fn entry(disc: usize, path: &str) -> Option<Entry> {
    let mut g = discs();
    find(g.get_mut(disc)?.as_mut()?, path)
}

/// The entries of the folder `path` in the image of CD `disc`.
pub fn list(disc: usize, path: &str) -> Vec<Entry> {
    let mut g = discs();
    let Some(iso) = g.get_mut(disc).and_then(|i| i.as_mut()) else {
        return Vec::new();
    };
    match find(iso, path) {
        Some(dir) if dir.dir => iso.list(&dir).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// A file of an image opened for reading.
pub fn open(disc: usize, path: &str) -> Option<IsoFile> {
    let mut g = discs();
    let iso = g.get_mut(disc)?.as_mut()?;
    let e = find(iso, path).filter(|e| !e.dir)?;
    iso.open_file(&e).ok()
}

// ---- an open file -------------------------------------------------------------------------------

/// A file the game has open: one of the host's, or one inside a CD image (read only).
pub enum GuestFile {
    Host(File),
    Image(IsoFile),
}

fn read_only() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "a file in a CD image cannot be written",
    )
}

impl GuestFile {
    /// The file's length in bytes.
    pub fn len(&self) -> u64 {
        match self {
            GuestFile::Host(f) => f.metadata().map_or(0, |m| m.len()),
            GuestFile::Image(f) => f.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Make the file `n` bytes long.
    pub fn set_len(&self, n: u64) -> std::io::Result<()> {
        match self {
            GuestFile::Host(f) => f.set_len(n),
            GuestFile::Image(_) => Err(read_only()),
        }
    }

    /// When the file was last written (None: not known, as for a file in an image).
    pub fn modified(&self) -> Option<std::time::SystemTime> {
        match self {
            GuestFile::Host(f) => f.metadata().ok()?.modified().ok(),
            GuestFile::Image(_) => None,
        }
    }
}

impl Read for GuestFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            GuestFile::Host(f) => f.read(buf),
            GuestFile::Image(f) => f.read(buf),
        }
    }
}

impl Seek for GuestFile {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        match self {
            GuestFile::Host(f) => f.seek(to),
            GuestFile::Image(f) => f.seek(to),
        }
    }
}

impl Write for GuestFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            GuestFile::Host(f) => f.write(buf),
            GuestFile::Image(_) => Err(read_only()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            GuestFile::Host(f) => f.flush(),
            GuestFile::Image(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CWD: &str = r"C:\Program Files\Game\program";

    fn mounts() -> Vec<Mount> {
        vec![
            Mount {
                guest: r"C:\Program Files\Game\DATA".into(),
                to: Target::GameDir,
            },
            Mount {
                guest: r"C:\Program Files\Game\RES\BIG.cd2.RES".into(),
                to: Target::Disc(1, "GERMAN/BIG.RES"),
            },
            Mount {
                guest: r"D:\".into(),
                to: Target::Disc(0, ""),
            },
        ]
    }

    fn rest(h: Option<Hit>) -> Option<(Target, String)> {
        h.map(|h| (h.to, h.rest.join("/")))
    }

    #[test]
    fn a_path_is_split_from_its_drive_on() {
        assert_eq!(parts(CWD, r"C:\a\.\b\..\c"), ["C:", "a", "c"]);
        assert_eq!(parts(CWD, "x.txt"), ["C:", "Program Files", "Game", "program", "x.txt"]);
        assert_eq!(parts(CWD, r"..\DATA\DISK.1"), ["C:", "Program Files", "Game", "DATA", "DISK.1"]);
        assert_eq!(parts(CWD, r"\top\x"), ["C:", "top", "x"]);
        assert_eq!(parts(CWD, "D:/German/x"), ["D:", "German", "x"]);
        // never above the drive
        assert_eq!(parts(CWD, r"C:\..\..\x"), ["C:", "x"]);
    }

    #[test]
    fn mount_points_are_hit_whatever_the_spelling() {
        let m = mounts();
        assert_eq!(
            rest(hit(&m, CWD, r"c:\program files\GAME\data\Disk.1")),
            Some((Target::GameDir, "Disk.1".into()))
        );
        assert_eq!(
            rest(hit(&m, CWD, r"..\DATA\sub/x")),
            Some((Target::GameDir, "sub/x".into()))
        );
        assert_eq!(
            rest(hit(&m, CWD, r"C:\Program Files\Game\RES\big.CD2.res")),
            Some((Target::Disc(1, "GERMAN/BIG.RES"), String::new()))
        );
        assert_eq!(
            rest(hit(&m, CWD, r"d:\German\X.BIN")),
            Some((Target::Disc(0, ""), "German/X.BIN".into()))
        );
    }

    #[test]
    fn other_paths_hit_no_mount_point() {
        let m = mounts();
        assert_eq!(hit(&m, CWD, "x.txt"), None);
        assert_eq!(hit(&m, CWD, r"C:\Program Files\Game\DATA2\x"), None);
        assert_eq!(hit(&m, CWD, r"C:\Program Files\Game\RES\BIG.cd3.RES"), None);
        // a path that leaves the mount point again is not in it
        assert_eq!(hit(&m, CWD, r"C:\Program Files\Game\DATA\..\x"), None);
        assert_eq!(hit(&m, CWD, r"E:\German\x"), None);
    }

    #[test]
    fn a_file_in_an_image_is_never_written() {
        let data = vec![7u8; 100];
        let path = std::env::temp_dir().join(format!("vfs-test-{}.iso", std::process::id()));
        std::fs::write(&path, crate::iso::test_image(&data)).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut iso = Iso::open(&path).unwrap();
        let e = find(&mut iso, "a.bin").expect("found without case");
        assert!(find(&mut iso, "a.bin/x").is_none());
        let mut f = GuestFile::Image(iso.open_file(&e).unwrap());
        assert_eq!(f.len(), 100);
        assert!(f.write(b"x").is_err());
        assert!(f.set_len(10).is_err());
        assert!(f.set_len(1000).is_err());
        let mut got = Vec::new();
        f.read_to_end(&mut got).unwrap();
        assert_eq!(got, data);
        drop((f, iso));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let _ = std::fs::remove_file(&path);
    }
}
