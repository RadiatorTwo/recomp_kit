//! comdlg32's file dialogs (GetOpenFileNameA, GetSaveFileNameA) as a dialog of our own, drawn
//! like the game's: the files of the folder the game names that fit its filter, a field for the
//! name, a button to take it and one to give up. An adventure's "Load" and "Save" are these.
//!
//! The player stays in the folder the game starts in (no other folders, no drives): the game's
//! saves belong in the game folder. A name is a file's name there, never a path. The files show
//! without the default extension (`lpstrDefExt`), which a name typed without one gets, as
//! Windows gives it. The dialog's own procedure of the game (`lpfnHook`: Granny's centres the
//! window) is not called.

use super::template::{Class, Item, Template};
use super::{Dialog, Kind, WS_CAPTION, WS_VISIBLE, message, show_host, word};
use crate::platform::vfs::{self, Place};
use crate::platform::{Import, arg, cstr, kernel32, log, mem, put_cstr, user32};
use recomp::rt::Cpu;
use std::sync::Mutex;

const LIST: u32 = 100;
const NAME: u32 = 101;
/// The dialog's result when the file to save exists: ask before it is replaced.
const ASK: u32 = 0x100;
/// The longest name that can be typed.
const LONGEST: u32 = 40;

const OFN_OVERWRITEPROMPT: u32 = 0x2;
const OFN_FILEMUSTEXIST: u32 = 0x1000;

/// What the open file dialog works with (one at a time: it is modal).
struct State {
    save: bool,
    flags: u32,
    /// the default extension without its dot, or empty
    ext: String,
    /// the folder's files that fit the filter
    files: Vec<String>,
    /// the file taken
    chosen: String,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// A file's name as the list shows it: without the default extension.
fn shown(file: &str, ext: &str) -> String {
    let cut = file.len().saturating_sub(ext.len() + 1);
    if !ext.is_empty()
        && file.is_char_boundary(cut)
        && cut > 0
        && file[cut..].eq_ignore_ascii_case(&format!(".{ext}"))
    {
        file[..cut].to_string()
    } else {
        file.to_string()
    }
}

/// The file a typed or chosen name means: one of `files` by its name or by what the list
/// shows for it (as that file is spelled), else the name with the default extension unless it
/// has one. None for a name that is no file name (empty, a path, a wildcard).
fn file_of(name: &str, ext: &str, files: &[String]) -> Option<String> {
    let name = name.trim().trim_end_matches('.');
    if name.is_empty() || name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
        return None;
    }
    let same = |a: &str| a.to_lowercase() == name.to_lowercase();
    if let Some(f) = files.iter().find(|f| same(f)) {
        return Some(f.clone());
    }
    if let Some(f) = files.iter().find(|f| same(&shown(f, ext))) {
        return Some(f.clone());
    }
    Some(if ext.is_empty() || name.contains('.') {
        name.to_string()
    } else {
        format!("{name}.{ext}")
    })
}

/// The patterns of filter `index` (1 is the first; 0 too) of an OPENFILENAME's filter: pairs of
/// a description and its patterns ("*.sav;*.bak"), each ended by a NUL, the list by another.
fn patterns(filter: u32, index: u32) -> Vec<String> {
    if filter == 0 {
        return vec!["*.*".into()];
    }
    let mut at = filter;
    let mut next = || {
        let s = cstr(at);
        at += s.len() as u32 + 1;
        s
    };
    let mut found = Vec::new();
    for k in 1.. {
        let (name, pattern) = (next(), next());
        if name.is_empty() && pattern.is_empty() {
            break;
        }
        if found.is_empty() || k == index {
            found = pattern
                .split(';')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();
        }
        if k >= index.max(1) {
            break;
        }
    }
    if found.is_empty() {
        found.push("*.*".into());
    }
    found
}

/// The files of the guest's folder `dir` that fit one of `masks`, sorted without case.
fn files_in(dir: &str, masks: &[String]) -> Vec<String> {
    let Place::Host(p) = vfs::resolve(dir) else {
        return Vec::new();
    };
    let mut v: Vec<String> = std::fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        // (names the game could not be given: its strings are Latin-1)
        .filter(|n| n.chars().all(|c| (c as u32) < 256))
        .filter(|n| masks.iter().any(|m| kernel32::wildcard(m, n)))
        .collect();
    v.sort_by_key(|n| n.to_lowercase());
    v
}

/// The dialog's procedure: a file of the list goes into the name; the first button takes the
/// name if it may be taken, the second gives up.
fn host(d: &mut Dialog, id: u32, code: u32) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = state.as_mut() else { return };
    let picked = |d: &Dialog| {
        d.find(LIST).and_then(|k| match &d.controls[k].kind {
            Kind::List { items, sel, .. } => items.get(*sel as usize).map(|i| i.0.clone()),
            _ => None,
        })
    };
    match (id, code) {
        (2, _) => d.result = Some(0),
        (LIST, 1 | 2) => {
            if let (Some(name), Some(c)) = (picked(d), d.control(NAME)) {
                c.text = name;
            }
        }
        _ => {}
    }
    if !matches!((id, code), (1, _) | (LIST, 2)) {
        return;
    }
    let typed = d.control(NAME).map(|c| c.text.clone()).unwrap_or_default();
    let Some(file) = file_of(&typed, &s.ext, &s.files) else {
        return;
    };
    let exists = s.files.contains(&file);
    if !s.save && s.flags & OFN_FILEMUSTEXIST != 0 && !exists {
        return;
    }
    d.result = Some(if s.save && s.flags & OFN_OVERWRITEPROMPT != 0 && exists {
        ASK
    } else {
        1
    });
    s.chosen = file;
}

fn template(title: String, take: &str) -> Template {
    let item = |class, id, text: &str, style, rect| Item {
        class,
        id,
        text: text.into(),
        style: WS_VISIBLE | style,
        ex_style: 0,
        rect,
    };
    Template {
        style: WS_CAPTION,
        title,
        rect: [0, 0, 200, 152],
        font: None,
        items: vec![
            item(Class::ListBox, LIST, "", 0, [8, 8, 184, 96]),
            item(Class::Static, u32::MAX, word("File name:"), 0, [8, 113, 46, 9]),
            item(Class::Edit, NAME, "", 0, [56, 111, 136, 12]),
            item(Class::Button, 1, take, 1, [84, 131, 50, 14]),
            item(Class::Button, 2, word("Cancel"), 0, [142, 131, 50, 14]),
        ],
    }
}

/// GetOpenFileNameA / GetSaveFileNameA(OPENFILENAMEA*): 1 with the file's path in `lpstrFile`,
/// 0 when the player gave up.
fn file_name(c: &mut Cpu, save: bool) -> u32 {
    let p = arg(c, 0);
    let m = mem();
    let (filter, index, file, max) = (m.rd32(p + 0x0c), m.rd32(p + 0x18), m.rd32(p + 0x1c), m.rd32(p + 0x20));
    let (dir, title, flags, ext) = (m.rd32(p + 0x2c), m.rd32(p + 0x30), m.rd32(p + 0x34), m.rd32(p + 0x3c));
    let what = if save { "GetSaveFileNameA" } else { "GetOpenFileNameA" };
    if file == 0 || user32::main_window() == 0 {
        log!("{what}: no buffer or no window, cancelled");
        return 0;
    }
    // the folder as the game names it, with its last backslash (none: the current one)
    let mut dir = if dir != 0 { cstr(dir) } else { String::new() };
    if !dir.is_empty() && !dir.ends_with(['\\', '/']) {
        dir.push('\\');
    }
    let ext = if ext != 0 { cstr(ext) } else { String::new() };
    let masks = patterns(filter, index);
    let files = files_in(if dir.is_empty() { "." } else { &dir }, &masks);
    let title = if title != 0 {
        cstr(title)
    } else {
        word(if save { "Save As" } else { "Open" }).to_string()
    };
    // the name the game proposes, without a folder
    let given = cstr(file);
    let mut name = shown(given.rsplit(['\\', '/']).next().unwrap_or(""), &ext);
    log!("{what}: {dir}{} ({} files)", masks.join(";"), files.len());
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(State {
        save,
        flags,
        ext: ext.clone(),
        files: files.clone(),
        chosen: String::new(),
    });
    let chosen = loop {
        let t = template(title.clone(), word(if save { "Save" } else { "Open" }));
        let r = show_host(c, t, host, |d| {
            let sel = files.iter().position(|f| shown(f, &ext).eq_ignore_ascii_case(&name));
            if let Some(k) = d.find(LIST) {
                d.controls[k].kind = Kind::List {
                    items: files.iter().map(|f| (shown(f, &ext), 0)).collect(),
                    sel: sel.map_or(-1, |s| s as i32),
                    top: 0,
                };
            }
            if let Some(k) = d.find(NAME) {
                d.controls[k].kind = Kind::Edit { limit: LONGEST };
                d.controls[k].text = name.clone();
                // the name is typed at once
                d.focus = Some(k);
            }
        });
        let chosen = STATE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.chosen.clone())
            .unwrap_or_default();
        match r {
            1 => break Some(chosen),
            ASK => {
                name = shown(&chosen, &ext);
                let text = format!("{name}\n{}", word("This file already exists. Replace it?"));
                if message(c, &text, title.clone(), 4) == 6 {
                    break Some(chosen);
                }
            }
            _ => break None,
        }
    };
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let Some(chosen) = chosen else {
        log!("{what}: cancelled");
        return 0;
    };
    let path = format!("{dir}{chosen}");
    if path.len() as u32 >= max {
        log!("warn: {what}: {path} is longer than the game's buffer ({max})");
        return 0;
    }
    put_cstr(file, &path, max);
    // nFileOffset, nFileExtension: where the name and its extension start (0: no extension)
    m.wr16(p + 0x38, dir.len() as u16);
    m.wr16(p + 0x3a, chosen.rfind('.').map_or(0, |k| dir.len() + k + 1) as u16);
    log!("{what}: {path}");
    1
}

fn get_open_file_name(c: &mut Cpu) -> u32 {
    file_name(c, false)
}

fn get_save_file_name(c: &mut Cpu) -> u32 {
    file_name(c, true)
}

/// CommDlgExtendedError: no error (a 0 from the dialogs is the player giving up).
fn no_error(_: &mut Cpu) -> u32 {
    0
}

pub const IMPORTS: &[Import] = &[
    ("GetOpenFileNameA", 1, get_open_file_name),
    ("GetSaveFileNameA", 1, get_save_file_name),
    ("CommDlgExtendedError", 0, no_error),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_becomes_a_file() {
        let files = vec!["Kueche.SAV".to_string(), "a.b.sav".to_string()];
        // without an extension: the default one
        assert_eq!(file_of("neu", "sav", &files).as_deref(), Some("neu.sav"));
        assert_eq!(file_of(" neu.dat ", "sav", &files).as_deref(), Some("neu.dat"));
        assert_eq!(file_of("neu", "", &files).as_deref(), Some("neu"));
        // a file that is there, as it is spelled: by its name or by what the list shows
        assert_eq!(file_of("kueche", "sav", &files).as_deref(), Some("Kueche.SAV"));
        assert_eq!(file_of("KUECHE.sav", "sav", &files).as_deref(), Some("Kueche.SAV"));
        assert_eq!(file_of("a.b", "sav", &files).as_deref(), Some("a.b.sav"));
        // no file names
        for bad in ["", "  ", "..", r"..\x", "a/b", "c:x", "*.sav", "a?"] {
            assert_eq!(file_of(bad, "sav", &files), None, "{bad}");
        }
    }

    #[test]
    fn the_list_shows_names_without_the_default_extension() {
        assert_eq!(shown("Kueche.SAV", "sav"), "Kueche");
        assert_eq!(shown("Kueche.dat", "sav"), "Kueche.dat");
        assert_eq!(shown(".sav", "sav"), ".sav");
        assert_eq!(shown("x", ""), "x");
    }
}
