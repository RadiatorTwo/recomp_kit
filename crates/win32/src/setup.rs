//! The player's game files: the folder `game_files` next to our program (in a checkout: in the
//! current folder). The player puts the CD into a drive, or an image of it into the folder or
//! next to the program (.cue with its .bin files, .iso, .img, .mdf), or copies the CD or an
//! installed game into it; at every start we find the game's EXE (`Identity::exe`), check it is
//! a version we know, and keep what the game needs in this layout (Future Cop's as the example):
//!
//! ```text
//! game_files/FCopLAPD/   FCopLAPD.exe, febmp.bin, missions/ (`Identity::required`), and
//!                        registry.txt, controls.txt, save.cfg... (`Identity::game_files`)
//! game_files/Video/      the videos (optional; the folder with `Identity::video_marker`)
//! game_files/Textures/   replacement textures (optional, `platform::hd`)
//! ```
//!
//! No EXE yet: it comes from a CD image or the CD in a drive (copied out of it) or, for a game
//! whose CD holds it only in InstallShield cabinets (`Identity::cab_left_out`), is installed
//! from the cabinets on the image or on a copied CD. The music comes from the image's audio
//! tracks or the drive's (`music`). Nothing is ever removed.

use crate::iso::Iso;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use crate::game::{Edition, id};

const VIDEO: &str = "Video";
/// The game folder's name in `game_files`.
fn folder() -> &'static str {
    id().folder
}

/// What is moved into the game folder from where the game was found: the game's files and ours.
fn kept() -> Vec<&'static str> {
    let i = id();
    let mut v = vec![i.exe, "registry.txt", COMPILED, SAVESTATE];
    v.extend(i.required);
    v.extend(i.game_files);
    v
}

/// `names` as the files of `dir` they stand for: a name as it is (there or not), one that
/// starts with `*` (`*.SAV`: a game's saves under names the player gives them) as every file
/// of `dir` that ends so, whatever the case, sorted.
pub fn matching(dir: &Path, names: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let Some(end) = name.strip_prefix('*') else {
            out.push(name.to_string());
            continue;
        };
        let mut found: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| {
                n.len() >= end.len()
                    && n.is_char_boundary(n.len() - end.len())
                    && n[n.len() - end.len()..].eq_ignore_ascii_case(end)
            })
            .collect();
        found.sort();
        out.extend(found);
    }
    out.dedup();
    out
}

/// Our program's file name, for messages.
fn program() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or("this program".into())
}
/// our savestate (`platform::savestate`)
pub const SAVESTATE: &str = "savestate.bin";
/// the game's compiled code, kept for the next start (`jit::compile_cached`)
pub const COMPILED: &str = "compiled.bin";

/// The folder with the game files: `game_files` next to our program, else in the current folder.
/// When there is neither, the one next to our program (made when a CD image is found there).
pub fn root() -> PathBuf {
    match home().map(|d| d.join("game_files")) {
        Some(d) if d.is_dir() || !Path::new("game_files").is_dir() => d,
        _ => PathBuf::from("game_files"),
    }
}

/// The folder our program is in.
fn home() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(Path::to_path_buf)
}

/// Set up the game files in `root` and return the EXE's path, or what the player must do.
pub fn game_exe(root: &Path) -> Result<PathBuf, String> {
    let (title, exe_name, me) = (id().title, id().exe, program());
    let copy_in = format!(
        "Put your {title} CD into a drive, or put an image of it (.cue with its .bin files, .iso, .img or .mdf) into this folder or next to {me}, or copy the CD (or your installed game folder) into this folder:\n\n{}\n\nThen start {me} again.",
        root.display()
    );
    let game = root.join(folder());
    // the launcher's image of CD 1 says which edition the player wants
    let cd1 = home().and_then(|h| saved(&h).1.into_iter().next().flatten());
    if let Some(cd1) = cd1 {
        change_edition(root, &cd1)?;
    }
    // the first EXE of a version we know: a CD can have others of the same name (Recoil's
    // Westwood launcher, Westwood\RECOIL\Recoil3Dfx.exe)
    let found: Vec<PathBuf> = find_all(&game, exe_name, 0)
        .into_iter()
        .chain(find_all(root, exe_name, 6))
        .collect();
    let mut exe = found.iter().find(|p| check(p).is_ok()).cloned();
    if exe.is_none() && install(root)? {
        exe = find(&game, exe_name, 0);
    }
    let Some(exe) = exe else {
        if let Some(other) = found.first() {
            check(other)?;
        }
        return Err(format!(
            "The game files of {title} were not found.\n\n{copy_in}"
        ));
    };
    let version = check(&exe)?;
    if let Some(e) = edition_of_version(version.name) {
        // of a change of editions that was interrupted before its end
        bring_back(&game, e)?;
    }
    let from = exe.parent().unwrap().to_path_buf();
    if !same(&from, &game) {
        std::fs::create_dir_all(&game).map_err(|e| format!("{}: {e}", game.display()))?;
        for name in matching(&from, &kept()) {
            move_in(&from, &name, &game.join(&name))?;
        }
    }
    let missing = || id().required.iter().find(|n| named(&game, n).is_none());
    // an installed game whose installer put some files elsewhere (the MFC DLLs into Windows'
    // folder): what is missing comes from the CD, when it is there too
    if missing().is_some() && id().cab_left_out.is_some() {
        install(root)?;
    }
    if let Some(need) = missing() {
        return Err(format!(
            "{need} is missing next to {exe_name} in {}.\n\n{copy_in}",
            from.display()
        ));
    }
    let video = root.join(VIDEO);
    if !video.is_dir() {
        match id()
            .video_marker
            .and_then(|m| find(root, m, 6))
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            Some(v) if !same(&v, &game) => move_into(&v, &video)?,
            _ if id().video_marker.is_some() => {
                eprintln!("setup: the game's videos were not found; the game runs without them")
            }
            _ => {}
        }
    }
    writable(&game);
    writable(&video);
    // Nothing is ever removed: the folder holds the player's files (the CD image, a copied game).
    // An earlier cleanup ("what the game does not need") put a game's files and its CD image
    // into the recycle bin when the game's own files were not all listed in `Identity`.
    Ok(game.join(named(&game, exe_name).unwrap()))
}

/// The CD image `install` would take: in `root` or next to our program.
pub fn found_image(root: &Path) -> Option<PathBuf> {
    find_image(root, 6).or_else(|| home().and_then(|h| find_image(&h, 0)))
}

/// The launcher's install: the game from the CD image `image` (anywhere; it stays where it is)
/// into `root`'s layout, then set up as at a start. Returns the EXE's path.
pub fn install_image(image: &Path, root: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    from_image(&data_track(image), root)?;
    let exe = game_exe(root)?;
    music(root, Some(image));
    Ok(exe)
}

/// The image file that holds the file system: a .cue sheet's first file (its data track),
/// else the image itself.
pub(crate) fn data_track(image: &Path) -> PathBuf {
    if !image
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cue"))
    {
        return image.to_path_buf();
    }
    let dir = image.parent().unwrap_or(Path::new("."));
    std::fs::read_to_string(image)
        .ok()
        .and_then(|text| {
            text.lines().find_map(|l| {
                let l = l.trim();
                l.get(..5).filter(|k| k.eq_ignore_ascii_case("FILE "))?;
                let name = l[5..].trim();
                let name = match name.strip_prefix('"') {
                    Some(n) => n.split('"').next()?,
                    None => name.split_whitespace().next()?,
                };
                Some(dir.join(name))
            })
        })
        .unwrap_or_else(|| image.to_path_buf())
}

/// The label of the CD image `image` (a .cue: of its data track); an error names what is wrong.
pub fn image_label(image: &Path) -> Result<String, String> {
    let track = data_track(image);
    if !track.is_file() {
        return Err(if track == image {
            format!("{} is missing", image.display())
        } else {
            format!(
                "{}: named by {}, is missing",
                track.display(),
                image.display()
            )
        });
    }
    Iso::open(&track)
        .map(|iso| iso.label().to_string())
        .ok_or_else(|| format!("{} is not a CD image", image.display()))
}

fn has_ext(p: &Path, exts: &[&str]) -> bool {
    p.extension()
        .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// The CD images in the folder `dir` (not below it), in the order of their names: a .cue
/// stands for the file it names, which is not listed again.
fn images_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(d) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = d
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .collect();
    files.sort();
    let cues: Vec<&PathBuf> = files.iter().filter(|p| has_ext(p, &["cue"])).collect();
    let named: Vec<PathBuf> = cues.iter().map(|c| data_track(c)).collect();
    files
        .iter()
        .filter(|p| {
            has_ext(p, &["cue"])
                || (has_ext(p, &["iso", "bin", "img", "mdf"])
                    && !named.iter().any(|n| same(n, p)))
        })
        .cloned()
        .collect()
}

/// The .cue beside the image file `image` that names it, else `image` itself.
fn its_cue(image: &Path) -> PathBuf {
    if has_ext(image, &["cue"]) {
        return image.to_path_buf();
    }
    image
        .parent()
        .map(images_in)
        .unwrap_or_default()
        .into_iter()
        .find(|c| has_ext(c, &["cue"]) && same(&data_track(c), image))
        .unwrap_or_else(|| image.to_path_buf())
}

/// What stands for a game without editions: one CD, its files at the top.
static PLAIN: Edition = Edition {
    name: "",
    title: "",
    versions: &[],
    discs: &[],
    cd_dir: "",
};

/// The edition set by `set_edition`, or found once by `edition`.
static EDITION: std::sync::Mutex<Option<&'static Edition>> = std::sync::Mutex::new(None);

/// The edition that counts: the one the CD images the launcher saved are, else the installed
/// one, else the game's first. Found once (`set_edition` changes it).
pub fn edition() -> &'static Edition {
    let mut e = EDITION.lock().unwrap_or_else(|e| e.into_inner());
    *e.get_or_insert_with(|| {
        home()
            .and_then(|h| saved(&h).0)
            .or_else(|| installed_edition(&root()))
            .or(id().editions.first())
            .unwrap_or(&PLAIN)
    })
}

/// The game's name in the edition that counts.
pub fn title() -> &'static str {
    match edition().title {
        "" => id().title,
        t => t,
    }
}

/// The launcher's: the player chose images of this edition.
pub fn set_edition(e: &'static Edition) {
    *EDITION.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
}

/// The edition and the CD of it (from 0) with the volume label `label`.
pub fn disc_named(label: &str) -> Option<(&'static Edition, usize)> {
    id().editions.iter().find_map(|e| {
        let k = e.discs.iter().position(|l| l.eq_ignore_ascii_case(label))?;
        Some((e, k))
    })
}

/// Which of the game's CDs the image `image` is (None: another CD); an error names what is
/// wrong with the image.
pub fn disc_of(image: &Path) -> Result<Option<(&'static Edition, usize)>, String> {
    image_label(image).map(|l| disc_named(&l))
}

/// The edition whose EXE is the version called `version`.
fn edition_of_version(version: &str) -> Option<&'static Edition> {
    id().editions.iter().find(|e| e.versions.contains(&version))
}

/// The edition installed in `root` (by its EXE), if the game has editions and is installed.
pub fn installed_edition(root: &Path) -> Option<&'static Edition> {
    if id().editions.is_empty() {
        return None;
    }
    let game = root.join(folder());
    let exe = game.join(named(&game, id().exe)?);
    edition_of_version(check(&exe).ok()?.name)
}

/// The images of the edition `first` is a CD of, in the CDs' order, looked for by label around
/// `first`: in its folder, in the folder above and in that one's folders. A .cue stands for its
/// .bin. `first` keeps its place; of two images of a CD the first found is taken; what is no CD
/// image, another CD's or another edition's is passed over. Nothing when `first` is none of
/// the game's CDs.
pub fn find_discs(first: &Path) -> Vec<Option<PathBuf>> {
    let Ok(Some((edition, _))) = disc_of(first) else {
        return vec![None; edition().discs.len()];
    };
    let mut found: Vec<Option<PathBuf>> = vec![None; edition.discs.len()];
    let mut places = vec![its_cue(first)];
    if let Some(dir) = first.parent() {
        places.extend(images_in(dir));
        if let Some(up) = dir.parent() {
            places.extend(images_in(up));
            let mut dirs: Vec<PathBuf> = std::fs::read_dir(up)
                .map(|d| {
                    d.flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| e.path())
                        .collect()
                })
                .unwrap_or_default();
            dirs.sort();
            for d in dirs.iter().filter(|d| !same(d, dir)) {
                places.extend(images_in(d));
            }
        }
    }
    for image in places {
        if let Ok(Some((e, k))) = disc_of(&image)
            && std::ptr::eq(e, edition)
            && found[k].is_none()
        {
            found[k] = Some(image);
        }
    }
    found
}

/// `image` is there and the CD with the label `label` (a .cue: with the file it names).
pub fn is_disc(image: &Path, label: &str) -> bool {
    image_label(image).is_ok_and(|l| l.eq_ignore_ascii_case(label))
}

/// The file the launcher keeps the images in, next to the program.
pub const DISCS_FILE: &str = "launcher.cfg";

/// The images the launcher saved in `dir` (its lines `disc1=`...) and the edition they are:
/// that of the first line whose image is the CD its number says. Only that edition's images
/// count, each in its CD's place; None for a CD without a line and for an image that is no
/// longer there or not that CD's.
fn saved(dir: &Path) -> (Option<&'static Edition>, Vec<Option<PathBuf>>) {
    let text = std::fs::read_to_string(dir.join(DISCS_FILE)).unwrap_or_default();
    let mut edition = None;
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Some(n) = key.strip_prefix("disc").and_then(|n| n.parse::<usize>().ok()) else {
            continue;
        };
        let path = Path::new(value.trim_end_matches('\r'));
        let Ok(Some((e, k))) = disc_of(path) else {
            continue;
        };
        let e0 = *edition.get_or_insert(e);
        if std::ptr::eq(e, e0) && n.wrapping_sub(1) == k {
            out.resize(e0.discs.len(), None);
            out[k] = Some(path.to_path_buf());
        } else if out.is_empty() {
            // the first line was a CD in a wrong place: it decides nothing
            edition = None;
        }
    }
    if out.is_empty() {
        let n = id().editions.first().map_or(0, |e| e.discs.len());
        return (None, vec![None; n]);
    }
    (edition, out)
}

/// The images the launcher saved in `dir`, in their CDs' order (`saved`).
pub fn saved_discs(dir: &Path) -> Vec<Option<PathBuf>> {
    saved(dir).1
}

/// The images the launcher saved next to our program (`saved_discs`).
pub fn saved_images() -> Vec<Option<PathBuf>> {
    home().map(|h| saved_discs(&h)).unwrap_or_default()
}

/// The CD's music into `root`'s Music folder once (`crate::music`): from the image the player
/// chose, else from one in `root` or next to our program. Without one the game has no music.
pub fn music(root: &Path, image: Option<&Path>) {
    let dir = root.join(crate::music::FOLDER);
    if crate::music::done(&dir) {
        return;
    }
    let chosen = image.and_then(|i| {
        let cue = i.extension().is_some_and(|e| e.eq_ignore_ascii_case("cue")) && i.is_file();
        if cue {
            Some(i.to_path_buf())
        } else {
            crate::music::find_cue(i.parent()?, 0)
        }
    });
    let Some(cue) = chosen
        .or_else(|| crate::music::find_cue(root, 6))
        .or_else(|| home().and_then(|h| crate::music::find_cue(&h, 0)))
    else {
        // the game's CD in a drive
        if let Some(drive) = found_disc() {
            music_from_disc(&drive, &dir);
            return;
        }
        eprintln!(
            "setup: no CD image with music (.cue) and no CD of the game in a drive found; the game runs without music"
        );
        return;
    };
    eprintln!("setup: taking the music from {}", cue.display());
    let progress = |n: u64| {
        crate::splash::progress(
            &format!("Taking the music from the CD image... {n}%"),
            n as f32 / 100.0,
        )
    };
    if let Err(e) = crate::music::extract(&cue, &dir, &progress) {
        eprintln!("setup: the music: {e}");
    }
}

/// The CD's music from the drive whose folder is `drive` into `dir`, when it is a drive (a
/// folder with a copied CD has no music: its audio tracks are not files).
fn music_from_disc(drive: &Path, dir: &Path) {
    let Some(mut disc) = crate::cdrom::open(drive) else {
        eprintln!(
            "setup: {} is no CD drive: the game runs without music (a copied CD has none; its audio tracks are not files)",
            drive.display()
        );
        return;
    };
    eprintln!("setup: taking the music from the CD in {}", drive.display());
    let progress = |n: u64| {
        crate::splash::progress(
            &format!("Taking the music from the CD... {n}%"),
            n as f32 / 100.0,
        )
    };
    if let Err(e) = crate::music::from_disc(&mut *disc, dir, &progress) {
        eprintln!("setup: the music: {e}");
    }
}

/// The first drive with the game's CD in it (the EXE of a version we know on it).
pub fn found_disc() -> Option<PathBuf> {
    crate::cdrom::drives()
        .into_iter()
        .find(|d| find_all(d, id().exe, 6).iter().any(|p| check(p).is_ok()))
}

/// The launcher's install from a folder: a CD drive (`D:\`), or a folder with a copied CD or an
/// installed game. The game into `root`'s layout, then set up as at a start, the music from the
/// drive. Returns the EXE's path.
pub fn install_disc(src: &Path, root: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    from_folder(src, root)?;
    let exe = game_exe(root)?;
    let music = root.join(crate::music::FOLDER);
    if !crate::music::done(&music) {
        if crate::cdrom::open(src).is_some() {
            music_from_disc(src, &music);
        } else {
            self::music(root, None);
        }
    }
    Ok(exe)
}

/// Take what the game needs from the folder `src` (a CD drive, a copied CD, an installed game)
/// into `root`'s layout, as `from_image` does from an image. `src` stays as it is.
fn from_folder(src: &Path, root: &Path) -> Result<(), String> {
    let (title, exe_name) = (id().title, id().exe);
    let found = find_all(src, exe_name, 6);
    let exe = found.iter().find(|p| check(p).is_ok());
    let cab = match (exe, id().cab_left_out) {
        (None, Some(_)) => find(src, "data1.cab", 6),
        _ => None,
    };
    let z = match (exe, id().z_archive) {
        (None, Some(_)) => z_paths()
            .iter()
            .find_map(|p| in_folder(src, p))
            .and_then(|f| std::fs::read(f).ok()),
        _ => None,
    };
    if exe.is_none() && cab.is_none() && z.is_none() {
        if let Some(other) = found.first() {
            check(other)?;
        }
        return Err(format!(
            "{} holds no {exe_name}: is it the {title} CD?",
            src.display()
        ));
    }
    eprintln!("setup: taking the game from {}", src.display());
    let video = root.join(VIDEO);
    if !video.is_dir()
        && let Some(v) = id()
            .video_marker
            .and_then(|m| find(src, m, 6))
            .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        let mut copy = Copy::new("Copying the videos", tree_size(&v));
        // under another name until it is whole: an interrupted start copies it again
        let part = root.join("Video.part");
        let _ = std::fs::remove_dir_all(&part);
        copy.tree(&v, &part)?;
        std::fs::rename(&part, &video).map_err(|e| format!("{}: {e}", video.display()))?;
    }
    let game = root.join(folder());
    std::fs::create_dir_all(&game).map_err(|e| format!("{}: {e}", game.display()))?;
    let Some(exe) = exe else {
        if let Some(z) = z {
            return from_z(&z, &src.display().to_string(), &game);
        }
        let dir = cab.as_deref().and_then(Path::parent).unwrap();
        let mut read = |name: &str| std::fs::read(in_folder(dir, name)?).ok();
        return from_cab(&mut read, &dir.display().to_string(), &game, "the CD");
    };
    let from = exe.parent().unwrap();
    let mut parts = Vec::new();
    for &name in id().required {
        let p = named(from, name).map(|n| from.join(n)).ok_or_else(|| {
            format!(
                "{name} is missing next to {exe_name} in {}.",
                from.display()
            )
        })?;
        parts.push((p, game.join(name)));
    }
    let total = parts.iter().map(|(p, _)| tree_size(p)).sum();
    let mut copy = Copy::new("Copying the game", total);
    for (p, to) in &parts {
        copy.tree(p, to)?;
    }
    // the EXE last: an interrupted start does it again
    copy.file(exe, &game.join(exe_name))
}

/// The bytes of the file `p`, or of every file in the folder `p` and below.
fn tree_size(p: &Path) -> u64 {
    match std::fs::read_dir(p) {
        Ok(d) => d.flatten().map(|e| tree_size(&e.path())).sum(),
        Err(_) => std::fs::metadata(p).map_or(0, |m| m.len()),
    }
}

/// Copying files with the progress shown (a CD reads slowly). A file is written under another
/// name until it is whole; one already there is kept (an interrupted install goes on).
struct Copy {
    what: &'static str,
    total: u64,
    done: u64,
}

impl Copy {
    fn new(what: &'static str, total: u64) -> Copy {
        Copy {
            what,
            total: total.max(1),
            done: 0,
        }
    }

    fn tree(&mut self, from: &Path, to: &Path) -> Result<(), String> {
        if !from.is_dir() {
            return self.file(from, to);
        }
        std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
        let d = std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))?;
        for e in d.flatten() {
            self.tree(&e.path(), &to.join(e.file_name()))?;
        }
        Ok(())
    }

    fn file(&mut self, from: &Path, to: &Path) -> Result<(), String> {
        use std::io::{Read, Write};
        if to.exists() {
            self.done += tree_size(from);
            return Ok(());
        }
        let fail = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
        let part = to.with_file_name(format!(
            "{}.part",
            to.file_name().unwrap().to_string_lossy()
        ));
        let mut src = std::fs::File::open(from).map_err(|e| fail(from, e))?;
        let mut out = std::fs::File::create(&part).map_err(|e| fail(&part, e))?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = src.read(&mut buf).map_err(|e| fail(from, e))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(|e| fail(&part, e))?;
            self.done += n as u64;
            crate::splash::progress(
                &format!("{}... {}%", self.what, self.done * 100 / self.total),
                self.done as f32 / self.total as f32,
            );
        }
        drop(out);
        std::fs::rename(&part, to).map_err(|e| fail(to, e))
    }
}

/// The game is set up in `root` (its EXE in the game folder): that EXE.
pub fn installed(root: &Path) -> Option<PathBuf> {
    let game = root.join(folder());
    let exe = game.join(named(&game, id().exe)?);
    check(&exe).ok()?;
    id().required
        .iter()
        .all(|n| named(&game, n).is_some())
        .then_some(exe)
}

/// Take the game from a CD image (in `root` or next to our program), from its CD in a drive or
/// from a copied CD's InstallShield cabinets (in `root`) into `root`'s layout. False when there
/// is none of them.
fn install(root: &Path) -> Result<bool, String> {
    if let Some(image) = found_image(root) {
        from_image(&image, root)?;
        return Ok(true);
    }
    // a game with several CDs: the first one's image, as the launcher keeps it
    let saved = home().and_then(|h| saved_discs(&h).into_iter().next().flatten());
    if let Some(image) = saved {
        from_image(&data_track(&image), root)?;
        return Ok(true);
    }
    if let Some(drive) = found_disc() {
        from_folder(&drive, root)?;
        return Ok(true);
    }
    let game = root.join(folder());
    // a copied CD in `root`: its InstallShield 3 archive
    let archive = id()
        .z_archive
        .and_then(|p| p.rsplit(['\\', '/']).next())
        .and_then(|name| find(root, name, 6));
    if let Some(file) = archive {
        eprintln!("setup: installing the game from {}", file.display());
        let z = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        from_z(&z, &file.display().to_string(), &game)?;
        return Ok(true);
    }
    if id().cab_left_out.is_none() {
        return Ok(false);
    }
    let cab = find(root, "data1.cab", 6);
    match cab.as_deref().and_then(Path::parent) {
        Some(dir) if !same(dir, &game) => {
            eprintln!("setup: installing the game from {}", dir.display());
            let mut read = |name: &str| std::fs::read(in_folder(dir, name)?).ok();
            from_cab(&mut read, &dir.display().to_string(), &game, "the CD")?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// `dir`'s file at `rel` ("video\x.avi"), each part in any case.
fn in_folder(dir: &Path, rel: &str) -> Option<PathBuf> {
    rel.split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .try_fold(dir.to_path_buf(), |p, s| {
            let n = named(&p, s)?;
            Some(p.join(n))
        })
}

/// The first CD image (.iso, .bin, .img, .mdf with an ISO 9660 or UDF file system) in `dir` or
/// below. A .cue's data track is its first .bin.
fn find_image(dir: &Path, depth: u32) -> Option<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let image = |p: &Path| {
        let ext = p
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase());
        matches!(ext.as_deref(), Some("iso" | "bin" | "img" | "mdf")) && Iso::open(p).is_some()
    };
    let mut files = entries
        .iter()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path());
    if let Some(p) = files.find(|p| image(p)) {
        return Some(p);
    }
    if depth == 0 {
        return None;
    }
    entries
        .iter()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .find_map(|e| find_image(&e.path(), depth - 1))
}

/// Take what the game needs from a CD image into `root`'s layout: the videos, then the game
/// folder's files (from the image, or installed from its cabinets), the EXE last (an
/// interrupted start does it again). The image stays where it is.
fn from_image(path: &Path, root: &Path) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("Cannot read the CD image {}: {e}", path.display());
    let mut iso = Iso::open(path).ok_or_else(|| format!("{} is not a CD image", path.display()))?;
    let top = iso.root();
    let (title, exe_name) = (id().title, id().exe);
    let mut unknown_exe = None;
    let mut on_image = None;
    for (dir, e) in iso_find_all(&mut iso, &top, exe_name, 6) {
        let mut bytes = Vec::new();
        iso.read(&e, &mut bytes).map_err(fail)?;
        let hash = hex(&Sha256::digest(&bytes));
        if recomp::ver::known(id().versions, &hash).is_some() {
            on_image = Some((dir, e));
            break;
        }
        unknown_exe.get_or_insert(hash);
    }
    let cab = match (&on_image, id().cab_left_out) {
        (None, Some(_)) => iso.find(&top, "data1.cab", 6).map(|(dir, _)| dir),
        _ => None,
    };
    let z = match (&on_image, id().z_archive) {
        (None, Some(_)) => z_paths().iter().find_map(|p| iso_file(&mut iso, &top, p)),
        _ => None,
    };
    if on_image.is_none() && cab.is_none() && z.is_none() {
        if let Some(hash) = unknown_exe {
            return Err(unknown(&format!("{exe_name} on {}", path.display()), &hash));
        }
        return Err(format!(
            "{} holds no {exe_name}: is it the {title} CD?",
            path.display()
        ));
    }
    eprintln!(
        "setup: taking the game from the CD image {}",
        path.display()
    );
    let video = root.join(VIDEO);
    if !video.is_dir() {
        if let Some((v, _)) = id().video_marker.and_then(|m| iso.find(&top, m, 6)) {
            let total = iso.size(&v).map_err(fail)?.max(1);
            iso.copied = 0;
            iso.progress = Some(Box::new(move |n| {
                crate::splash::progress(
                    &format!(
                        "Copying the videos from the CD image... {}%",
                        n * 100 / total
                    ),
                    n as f32 / total as f32,
                )
            }));
            // under another name until it is whole: an interrupted start copies it again
            let part = root.join("Video.part");
            let _ = std::fs::remove_dir_all(&part);
            iso.extract(&v, &part).map_err(fail)?;
            std::fs::rename(&part, &video).map_err(fail)?;
            iso.progress = None;
        }
    }
    let game = root.join(folder());
    if let (None, Some(z)) = (&on_image, &z) {
        return from_z(z, &path.display().to_string(), &game);
    }
    match (on_image, cab) {
        (Some((dir, exe)), _) => files_from_image(&mut iso, path, &dir, &exe, &game),
        (None, Some(dir)) => {
            let mut read = |name: &str| {
                let mut at = dir.clone();
                for part in name.split(['\\', '/']).filter(|s| !s.is_empty()) {
                    at = iso.get(&at, part)?;
                }
                let mut bytes = Vec::with_capacity(at.size as usize);
                iso.read(&at, &mut bytes).ok()?;
                Some(bytes)
            };
            from_cab(
                &mut read,
                &path.display().to_string(),
                &game,
                "the CD image",
            )
        }
        (None, None) => unreachable!(),
    }
}

/// Where `Identity::z_archive` can be on a CD: below each edition's folder.
fn z_paths() -> Vec<String> {
    let Some(z) = id().z_archive else {
        return Vec::new();
    };
    match id().editions {
        [] => vec![z.to_string()],
        all => all.iter().map(|e| format!("{}/{z}", e.cd_dir)).collect(),
    }
}

/// The folder in the game folder an edition's files wait in while another is installed.
fn aside(game: &Path, e: &Edition) -> PathBuf {
    game.join(format!("aside-{}", e.name))
}

/// A file name is one of the player's own (`Identity::game_files`, our savestate).
fn players(name: &str) -> bool {
    name.eq_ignore_ascii_case(SAVESTATE)
        || id().game_files.iter().any(|pat| match pat.strip_prefix('*') {
            Some(end) => {
                name.len() >= end.len()
                    && name.is_char_boundary(name.len() - end.len())
                    && name[name.len() - end.len()..].eq_ignore_ascii_case(end)
            }
            None => name.eq_ignore_ascii_case(pat),
        })
}

/// The plain files of `dir`, by name.
fn files_of(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    v
}

/// `cd1`, the image of a CD 1, is another edition's than the game installed in `root` (the
/// player changed the language in the launcher): change over. Nothing is done when no game is
/// installed, or that edition's. The installed edition's files go into a folder of
/// their own in the game folder (the player's saves under their names, never over another
/// file; nothing is deleted but the compiled code), the other edition is installed from its
/// CD 1 and its saves come back. Nothing is touched before the new edition's archive was read
/// and holds an EXE we know.
pub fn change_edition(root: &Path, cd1: &Path) -> Result<(), String> {
    let game = &root.join(folder());
    let (Ok(Some((want, 0))), Some(have)) = (disc_of(cd1), installed_edition(root)) else {
        return Ok(());
    };
    if std::ptr::eq(have, want) {
        return Ok(());
    }
    let track = data_track(cd1);
    let source = track.display().to_string();
    let z = Iso::open(&track)
        .and_then(|mut iso| {
            let top = iso.root();
            z_paths().iter().find_map(|p| iso_file(&mut iso, &top, p))
        })
        .ok_or_else(|| format!("{source} holds no installer of {}.", id().title))?;
    let archive = crate::isz::Archive::parse(&z).map_err(|e| format!("{source}: {e}"))?;
    let known = archive
        .files
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(id().exe))
        .and_then(|f| archive.unpack(&z, f).ok())
        .and_then(|b| recomp::ver::known(id().versions, &hex(&Sha256::digest(&b))))
        .and_then(|v| edition_of_version(v.name));
    if !known.is_some_and(|e| std::ptr::eq(e, want)) {
        return Err(format!(
            "{source} holds no {} of the {} edition this port knows.",
            id().exe,
            want.name
        ));
    }
    eprintln!("setup: changing from the {} to the {} edition", have.name, want.name);
    let to = aside(game, have);
    std::fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
    let fail = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    // the EXE last: until it is gone, an interrupted change starts again here
    let mut names = files_of(game);
    names.sort_by_key(|n| n.eq_ignore_ascii_case(id().exe));
    for name in names {
        let from = game.join(&name);
        if name.eq_ignore_ascii_case("registry.txt") {
            // the port's settings: the same for every edition
        } else if name.eq_ignore_ascii_case(COMPILED) {
            std::fs::remove_file(&from).map_err(|e| fail(&from, e))?;
        } else if players(&name) {
            std::fs::rename(&from, free_name(&to, &name)).map_err(|e| fail(&from, e))?;
        } else {
            let dest = to.join(&name);
            let _ = std::fs::remove_file(&dest);
            std::fs::rename(&from, &dest).map_err(|e| fail(&from, e))?;
        }
    }
    from_z(&z, &source, game)?;
    bring_back(game, want)
}

/// `name` in `dir`, or with " (2)", " (3)"... before its extension when that is taken.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let (stem, ext) = name.rsplit_once('.').map_or((name, String::new()), |(s, e)| (s, format!(".{e}")));
    (1..)
        .map(|n| match n {
            1 => dir.join(name),
            n => dir.join(format!("{stem} ({n}){ext}")),
        })
        .find(|p| !p.exists())
        .unwrap()
}

/// The player's files of the edition `e` that were set aside come back into the game folder
/// (one that is there already stays, and so does the one set aside).
fn bring_back(game: &Path, e: &Edition) -> Result<(), String> {
    let from = aside(game, e);
    for name in files_of(&from).into_iter().filter(|n| players(n)) {
        let to = game.join(&name);
        if !to.exists() {
            std::fs::rename(from.join(&name), &to).map_err(|e| format!("{}: {e}", to.display()))?;
        }
    }
    Ok(())
}

/// The image's file at `rel` ("GERMAN/DATA.Z", each part in any case) below `dir`.
fn iso_file(iso: &mut Iso, dir: &crate::iso::Entry, rel: &str) -> Option<Vec<u8>> {
    let mut at = dir.clone();
    for part in rel.split(['\\', '/']).filter(|s| !s.is_empty()) {
        at = iso.get(&at, part)?;
    }
    let mut bytes = Vec::with_capacity(at.size as usize);
    iso.read(&at, &mut bytes).ok()?;
    Some(bytes)
}

/// Install the game into `game` from the InstallShield 3 archive `z` (`Identity::z_archive`):
/// every file of it, flat (the archive's folders, "program" and "data", are the installer's
/// groups). `source` names the archive in messages. Files already in `game` are kept (each is
/// written under another name until it is whole), the EXE comes last and only when it is a
/// version we know: an interrupted start goes on.
fn from_z(z: &[u8], source: &str, game: &Path) -> Result<(), String> {
    let archive = crate::isz::Archive::parse(z).map_err(|e| format!("{source}: {e}"))?;
    let (title, exe_name) = (id().title, id().exe);
    for (k, f) in archive.files.iter().enumerate() {
        if archive.files[..k]
            .iter()
            .any(|g| g.name.eq_ignore_ascii_case(&f.name))
        {
            return Err(format!("{source} holds two files called {}", f.name));
        }
    }
    let exe = archive
        .files
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(exe_name))
        .ok_or_else(|| format!("{source} holds no {exe_name}: is it the {title} CD?"))?;
    crate::splash::status(crate::game::text("Reading the installer on the CD..."));
    let unpack = |f: &crate::isz::File| {
        archive
            .unpack(z, f)
            .map_err(|e| format!("{source}: {e}"))
    };
    let exe_bytes = unpack(exe)?;
    let hash = hex(&Sha256::digest(&exe_bytes));
    if recomp::ver::known(id().versions, &hash).is_none() {
        return Err(unknown(&format!("{exe_name} in {source}"), &hash));
    }
    std::fs::create_dir_all(game).map_err(|e| format!("{}: {e}", game.display()))?;
    let write = |name: &str, bytes: &[u8]| {
        let to = game.join(name);
        if to.exists() {
            return Ok(());
        }
        let part = game.join(format!("{name}.part"));
        std::fs::write(&part, bytes)
            .and_then(|_| std::fs::rename(&part, &to))
            .map_err(|e| format!("{}: {e}", to.display()))
    };
    let total = archive.files.len() as f32;
    for (k, f) in archive.files.iter().enumerate() {
        if std::ptr::eq(f, exe) || game.join(&f.name).exists() {
            continue;
        }
        crate::splash::progress(crate::game::text("Installing the game..."), k as f32 / total);
        write(&f.name, &unpack(f)?)?;
    }
    write(exe_name, &exe_bytes)
}

/// The game folder's files as they lie on the image beside the EXE (`Identity::required`).
fn files_from_image(
    iso: &mut Iso,
    path: &Path,
    dir: &crate::iso::Entry,
    exe: &crate::iso::Entry,
    game: &Path,
) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("Cannot read the CD image {}: {e}", path.display());
    let exe_name = id().exe;
    let mut bytes = Vec::new();
    iso.read(exe, &mut bytes).map_err(fail)?;
    let hash = hex(&Sha256::digest(&bytes));
    if recomp::ver::known(id().versions, &hash).is_none() {
        return Err(unknown(&format!("{exe_name} on {}", path.display()), &hash));
    }
    // what is copied, for the progress shown
    let mut total = 0;
    let parts: Vec<_> = id().required.iter().map(|n| iso.get(dir, n)).collect();
    for e in parts.into_iter().flatten() {
        total += if e.dir {
            iso.size(&e).map_err(fail)?
        } else {
            e.size as u64
        };
    }
    let total = total.max(1);
    iso.copied = 0;
    iso.progress = Some(Box::new(move |n| {
        crate::splash::progress(
            &format!("Copying the game from the CD image... {}%", n * 100 / total),
            n as f32 / total as f32,
        )
    }));
    std::fs::create_dir_all(game).map_err(fail)?;
    for &name in id().required {
        match iso.get(dir, name) {
            Some(e) if e.dir => iso.extract(&e, &game.join(name)).map_err(fail)?,
            Some(e) => {
                let mut out =
                    std::io::BufWriter::new(std::fs::File::create(game.join(name)).map_err(fail)?);
                iso.read(&e, &mut out).map_err(fail)?;
            }
            None => {
                return Err(format!(
                    "{name} is missing next to {exe_name} on {}.",
                    path.display()
                ));
            }
        }
    }
    iso.progress = None;
    std::fs::write(game.join(exe_name), &bytes).map_err(fail)
}

/// Install the game into `game` from InstallShield cabinets, as the CD's setup would: every
/// file of every group but `Identity::cab_left_out`, at its folder below the game folder.
/// `read` gives a file beside the cabinets ("data1.hdr", "data2.cab"); `source` names them in
/// messages, `what` in the progress shown. Files already in `game` are kept (each is written
/// under another name until it is whole), the EXE comes last: an interrupted start goes on.
fn from_cab(
    read: &mut dyn FnMut(&str) -> Option<Vec<u8>>,
    source: &str,
    game: &Path,
    what: &str,
) -> Result<(), String> {
    use crate::iscab::{self, Header, INVALID};
    let (title, exe_name) = (id().title, id().exe);
    let left_out = id().cab_left_out.unwrap_or(&[]);
    crate::splash::status(&format!("Reading the installer on {what}..."));
    // the header: data1.hdr, or the start of data1.cab (InstallShield 5)
    let (hdr, in_cab) = match read("data1.hdr") {
        Some(h) => (h, false),
        None => (
            read("data1.cab").ok_or_else(|| format!("{source}: cannot read data1.cab"))?,
            true,
        ),
    };
    let head = Header::parse(&hdr).map_err(|e| format!("{source}: {e}"))?;
    let mut files: Vec<iscab::File> = Vec::new();
    for g in &head.groups {
        if left_out.iter().any(|l| l.eq_ignore_ascii_case(&g.name)) {
            continue;
        }
        for k in g.first..=g.last {
            let Some(f) = head.files.get(k as usize) else {
                continue;
            };
            let new = !files.iter().any(|o| o.name == f.name && o.dir == f.dir);
            if f.flags & INVALID == 0 && !f.name.is_empty() && new {
                files.push(f.clone());
            }
        }
    }
    let rel = |f: &iscab::File| {
        if f.dir.is_empty() {
            f.name.clone()
        } else {
            format!("{}\\{}", f.dir, f.name)
        }
    };
    let Some(at) = files
        .iter()
        .position(|f| f.dir.is_empty() && f.name.eq_ignore_ascii_case(exe_name))
    else {
        return Err(format!(
            "{source} holds no {exe_name}: is it the {title} CD?"
        ));
    };
    let exe = files.remove(at);
    // in the cabs' order: each volume is read once
    files.sort_by_key(|f| (f.volume, f.offset));
    // the volume read last (data1.cab: the header's bytes when it holds the header)
    let mut cab: (u16, Vec<u8>) = if in_cab { (1, hdr) } else { (0, Vec::new()) };
    let mut contents = |f: &iscab::File| -> Result<Vec<u8>, String> {
        if f.beside() {
            return read(&rel(f)).ok_or_else(|| format!("{source}: cannot read {}", rel(f)));
        }
        if cab.0 != f.volume {
            let name = format!("data{}.cab", f.volume);
            // the last one goes before the next is read
            cab = (0, Vec::new());
            let bytes = read(&name).ok_or_else(|| format!("{source}: cannot read {name}"))?;
            cab = (f.volume, bytes);
        }
        let packed = usize::try_from(f.offset)
            .ok()
            .zip(usize::try_from(f.offset + f.packed).ok())
            .and_then(|(a, b)| cab.1.get(a..b))
            .unwrap_or(&[]);
        iscab::unpack(f, packed).map_err(|e| format!("{source}: {e}"))
    };
    let bytes = contents(&exe)?;
    let hash = hex(&Sha256::digest(&bytes));
    if recomp::ver::known(id().versions, &hash).is_none() {
        return Err(unknown(&format!("{exe_name} in {source}"), &hash));
    }
    let fail = |p: &Path, e: std::io::Error| format!("Cannot write {}: {e}", p.display());
    let write = |rel: &str, data: &[u8]| -> Result<(), String> {
        let to = rel
            .split('\\')
            .filter(|s| !s.is_empty())
            .fold(game.to_path_buf(), |p, s| p.join(s));
        std::fs::create_dir_all(to.parent().unwrap()).map_err(|e| fail(&to, e))?;
        let part = to.with_file_name(format!(
            "{}.part",
            to.file_name().unwrap().to_string_lossy()
        ));
        std::fs::write(&part, data).map_err(|e| fail(&part, e))?;
        std::fs::rename(&part, &to).map_err(|e| fail(&to, e))
    };
    let total = files.iter().map(|f| f.size).sum::<u64>().max(1);
    let mut done = 0;
    for f in &files {
        let rel = rel(f);
        if in_folder(game, &rel).is_none() {
            write(&rel, &contents(f)?)?;
        }
        done += f.size;
        crate::splash::progress(
            &format!("Installing the game from {what}... {}%", done * 100 / total),
            done as f32 / total as f32,
        );
    }
    if in_folder(game, &exe.name).is_none() {
        write(&exe.name, &bytes)?;
    }
    eprintln!(
        "setup: installed {} files into {}",
        files.len() + 1,
        game.display()
    );
    Ok(())
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn unknown(what: &str, hash: &str) -> String {
    let known: Vec<String> = id()
        .versions
        .iter()
        .map(|v| format!("{}: {}", v.name, v.sha256))
        .collect();
    format!(
        "{what} is a version of {} this port does not know (the versions with these SHA-256 are \
         supported:\n{}).\n\nIts SHA-256: {hash}",
        id().title,
        known.join("\n")
    )
}

/// Which version of the game's EXE this is, if we know it.
pub fn check(exe: &Path) -> Result<&'static recomp::ver::Version, String> {
    let bytes = std::fs::read(exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    let hash = hex(&Sha256::digest(&bytes));
    recomp::ver::known(id().versions, &hash)
        .ok_or_else(|| unknown(&exe.display().to_string(), &hash))
}

/// Every file called `name` (any case) on the image in `dir` or below, at most `depth` folders
/// down, with its folder: `dir`'s first.
fn iso_find_all(
    iso: &mut Iso,
    dir: &crate::iso::Entry,
    name: &str,
    depth: u32,
) -> Vec<(crate::iso::Entry, crate::iso::Entry)> {
    let list = iso.list(dir).unwrap_or_default();
    let mut out: Vec<_> = list
        .iter()
        .filter(|e| !e.dir && e.name.eq_ignore_ascii_case(name))
        .map(|e| (dir.clone(), e.clone()))
        .collect();
    if depth > 0 {
        for d in list.iter().filter(|e| e.dir) {
            out.extend(iso_find_all(iso, d, name, depth - 1));
        }
    }
    out
}

/// Every file called `name` (any case) in `dir` or below it, at most `depth` folders down
/// (links are not followed): `dir`'s first, then its folders' in order.
fn find_all(dir: &Path, name: &str, depth: u32) -> Vec<PathBuf> {
    let Ok(d) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let (mut out, mut dirs) = (Vec::new(), Vec::new());
    for e in d.flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            dirs.push(e.path());
        } else if t.is_file() && e.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
            out.push(e.path());
        }
    }
    if depth > 0 {
        dirs.sort();
        for d in dirs {
            out.extend(find_all(&d, name, depth - 1));
        }
    }
    out
}

/// The entry of `dir` called `name`, in any case.
fn named(dir: &Path, name: &str) -> Option<std::ffi::OsString> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name())
        .find(|n| n.to_string_lossy().eq_ignore_ascii_case(name))
}

/// The first file called `name` in `dir` or below it, at most `depth` folders down (links are
/// not followed).
fn find(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            dirs.push(e.path());
        } else if t.is_file() && e.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
            return Some(e.path());
        }
    }
    if depth == 0 {
        return None;
    }
    dirs.sort();
    dirs.iter().find_map(|d| find(d, name, depth - 1))
}

fn same(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Move `from`/`name` (any case) to `to`, unless it is not there or `to` already is.
fn move_in(from: &Path, name: &str, to: &Path) -> Result<(), String> {
    match named(from, name) {
        Some(n) if !to.exists() => move_into(&from.join(n), to),
        _ => Ok(()),
    }
}

fn move_into(from: &Path, to: &Path) -> Result<(), String> {
    eprintln!("setup: {} -> {}", from.display(), to.display());
    std::fs::rename(from, to)
        .map_err(|e| format!("Cannot move {} to {}: {e}", from.display(), to.display()))
}

/// Files copied from a CD are read-only; the game writes into its folder.
fn writable(dir: &Path) {
    let Ok(d) = std::fs::read_dir(dir) else {
        return;
    };
    for e in d.flatten() {
        let p = e.path();
        if let Ok(m) = std::fs::symlink_metadata(&p) {
            let mut perm = m.permissions();
            if perm.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                let _ = std::fs::set_permissions(&p, perm);
            }
            if m.is_dir() {
                writable(&p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_z_leaves_nothing_of_a_bad_archive() {
        let dir = std::env::temp_dir().join(format!("setup-test-{}-z", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let e = from_z(b"not an archive", "data.z", &dir).unwrap_err();
        assert!(e.contains("data.z"), "{e}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
