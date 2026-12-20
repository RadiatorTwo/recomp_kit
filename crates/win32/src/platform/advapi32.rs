//! ADVAPI32: the registry, kept in `registry.txt` in the game folder:
//!
//! ```text
//! [HKEY_LOCAL_MACHINE\Software\Electronic Arts\Future Cop\Settings]   (the game's key + "\Settings")
//! Resolution = dword:00000009
//! Group = sz:3Dfx
//! Other = hex(3):0a0b0c
//! ```

use super::{Import, arg, cstr, game_dir, log, mem, put_cstr};
use recomp::rt::Cpu;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

/// The registry's file in the game folder.
const FILE: &str = "registry.txt";

const OK: u32 = 0;
const NOT_FOUND: u32 = 2;
const MORE_DATA: u32 = 234;
const REG_SZ: u32 = 1;
const REG_DWORD: u32 = 4;

/// The game's key (`Identity::registry_key`).
fn game_key() -> &'static str {
    crate::game::id().registry_key
}

struct Registry {
    loaded: bool,
    /// key path (as written first) -> value name -> (type, data); looked up case-insensitively
    keys: BTreeMap<String, BTreeMap<String, (u32, Vec<u8>)>>,
    open: BTreeMap<u32, String>,
    next: u32,
    /// values set since the file was written
    changed: bool,
}

static REG: Mutex<Registry> = Mutex::new(Registry {
    loaded: false,
    keys: BTreeMap::new(),
    open: BTreeMap::new(),
    next: 0x1000,
    changed: false,
});

fn reg() -> std::sync::MutexGuard<'static, Registry> {
    let mut r = REG.lock().unwrap_or_else(|e| e.into_inner());
    if !r.loaded {
        r.loaded = true;
        r.load();
    }
    r
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|k| u8::from_str_radix(&s[2 * k..2 * k + 2], 16).ok())
        .collect()
}

/// A line's name and value, as written (`name = value`): spaces belonging to them are kept
/// (Pandemonium 2 saves its games as "Game1 ", with a space: cut off, they were not found again
/// after a restart). Written by hand without spaces around the `=` too.
fn name_and_value(line: &str) -> Option<(&str, &str)> {
    line.split_once(" = ").or_else(|| {
        line.split_once('=')
            .map(|(name, v)| (name.trim(), v.trim()))
    })
}

impl Registry {
    fn load(&mut self) {
        // what the installer wrote into the game's key (Future Cop: the renderer, Glide)
        let k = self.key_mut(game_key());
        for (name, v) in crate::game::id().registry_seed {
            k.insert(name.to_string(), (REG_SZ, format!("{v}\0").into_bytes()));
        }
        if let Ok(text) = std::fs::read_to_string(game_dir().join(FILE)) {
            self.read(&text);
        }
    }

    /// The keys and values written in `text` (`Registry::text`).
    fn read(&mut self, text: &str) {
        let mut cur = None;
        for line in text.lines() {
            if let Some(p) = line
                .trim()
                .strip_prefix('[')
                .and_then(|l| l.strip_suffix(']'))
            {
                self.key_mut(p);
                cur = Some(p.to_string());
            } else if let (Some(k), Some((name, v))) = (&cur, name_and_value(line)) {
                let val = if let Some(d) = v.strip_prefix("dword:") {
                    (
                        REG_DWORD,
                        u32::from_str_radix(d, 16)
                            .unwrap_or(0)
                            .to_le_bytes()
                            .to_vec(),
                    )
                } else if let Some(s) = v.strip_prefix("sz:") {
                    let mut b: Vec<u8> = s.chars().map(|c| c as u8).collect();
                    b.push(0);
                    (REG_SZ, b)
                } else if let Some((t, d)) = v
                    .split_once(":")
                    .and_then(|(t, d)| Some((t.strip_prefix("hex")?, d)))
                {
                    (t.trim_matches(['(', ')']).parse().unwrap_or(3), unhex(d))
                } else {
                    continue;
                };
                let k = k.clone();
                self.key_mut(&k).insert(name.to_string(), val);
            }
        }
    }

    /// The whole registry as `registry.txt` has it.
    fn text(&self) -> String {
        let mut out = String::new();
        for (k, vals) in &self.keys {
            out += &format!("[{k}]\n");
            for (name, (t, d)) in vals {
                let v = match *t {
                    REG_DWORD if d.len() == 4 => format!(
                        "dword:{:08x}",
                        u32::from_le_bytes(d[..4].try_into().unwrap())
                    ),
                    REG_SZ
                        if d.last() == Some(&0)
                            && d[..d.len() - 1]
                                .iter()
                                .all(|&b| b >= 32 && b != b'\\' || b >= 128) =>
                    {
                        format!(
                            "sz:{}",
                            d[..d.len() - 1]
                                .iter()
                                .map(|&b| b as char)
                                .collect::<String>()
                        )
                    }
                    t => format!("hex({t}):{}", hex(d)),
                };
                out += &format!("{name} = {v}\n");
            }
            out += "\n";
        }
        out
    }

    fn save(&self) {
        if let Err(e) = self.save_in(&game_dir()) {
            log!("warn: cannot save {FILE}: {e}");
        }
    }

    /// Written as a whole into a file of its own first, then put in place: a process killed
    /// while writing leaves the last file whole.
    fn save_in(&self, dir: &Path) -> std::io::Result<()> {
        let tmp = dir.join(format!("{FILE}.new"));
        std::fs::write(&tmp, self.text())?;
        std::fs::rename(&tmp, dir.join(FILE))
    }

    fn find(&self, path: &str) -> Option<&String> {
        self.keys.keys().find(|k| k.eq_ignore_ascii_case(path))
    }

    fn key_mut(&mut self, path: &str) -> &mut BTreeMap<String, (u32, Vec<u8>)> {
        let k = self.find(path).cloned().unwrap_or_else(|| path.to_string());
        self.keys.entry(k).or_default()
    }

    fn exists(&self, path: &str) -> bool {
        let p = path.to_ascii_lowercase();
        !p.contains('\\')
            || p == "hkey_local_machine\\software"
            || p == "hkey_current_user\\software"
            || self.keys.keys().any(|k| {
                let k = k.to_ascii_lowercase();
                k == p || k.starts_with(&p) && k.as_bytes()[p.len()] == b'\\'
            })
    }

    /// The full path of `sub` below the open key or root key `h`.
    fn path(&self, h: u32, sub: u32) -> Option<String> {
        let base = match h {
            0x8000_0000 => "HKEY_CLASSES_ROOT".to_string(),
            0x8000_0001 => "HKEY_CURRENT_USER".to_string(),
            0x8000_0002 => "HKEY_LOCAL_MACHINE".to_string(),
            0x8000_0003 => "HKEY_USERS".to_string(),
            _ => self.open.get(&h)?.clone(),
        };
        let sub = if sub == 0 { String::new() } else { cstr(sub) };
        let sub = sub.trim_matches('\\');
        Some(if sub.is_empty() {
            base
        } else {
            format!("{base}\\{sub}")
        })
    }

    fn open_key(&mut self, path: String) -> u32 {
        self.next += 4;
        self.open.insert(self.next, path);
        self.next
    }
}

/// Write the registry file (the game saves its settings when it exits).
pub fn save() {
    reg().save();
}

/// A value of the game's key or one below it, e.g. ("Settings", "Resolution").
pub fn value(sub: &str, name: &str) -> Option<(u32, Vec<u8>)> {
    let r = reg();
    let path = if sub.is_empty() {
        game_key().to_string()
    } else {
        format!("{}\\{sub}", game_key())
    };
    let k = r.find(&path)?;
    r.keys[k]
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

/// Set a value of the game's key or one below it and save the registry file.
pub fn set_value(sub: &str, name: &str, t: u32, data: &[u8]) {
    let path = if sub.is_empty() {
        game_key().to_string()
    } else {
        format!("{}\\{sub}", game_key())
    };
    set_value_at(&path, name, t, data);
}

/// Set a value of any key (a full path: `HKEY_CURRENT_USER\\SOFTWARE\\...`) and save the
/// registry file: what the game keeps under another key than the port's.
pub fn set_value_at(path: &str, name: &str, t: u32, data: &[u8]) {
    let mut r = reg();
    let key = r.key_mut(path);
    let existing = key
        .keys()
        .find(|k| k.eq_ignore_ascii_case(name))
        .cloned()
        .unwrap_or_else(|| name.to_string());
    key.insert(existing, (t, data.to_vec()));
    r.save();
}

fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| recomp::config::env("TRACE_REG").is_some())
}

fn reg_open_key_ex(c: &mut Cpu) -> u32 {
    let (h, sub, out) = (arg(c, 0), arg(c, 1), arg(c, 4));
    let mut r = reg();
    let Some(p) = r.path(h, sub) else {
        return NOT_FOUND;
    };
    if trace() {
        log!("reg: open {p}");
    }
    if !r.exists(&p) {
        return NOT_FOUND;
    }
    let k = r.open_key(p);
    mem().wr32(out, k);
    OK
}

/// RegOpenKeyA(key, sub key, out): RegOpenKeyExA's.
fn reg_open_key(c: &mut Cpu) -> u32 {
    let (h, sub, out) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let mut r = reg();
    let Some(p) = r.path(h, sub) else {
        return NOT_FOUND;
    };
    if trace() {
        log!("reg: open {p}");
    }
    if !r.exists(&p) {
        return NOT_FOUND;
    }
    let k = r.open_key(p);
    mem().wr32(out, k);
    OK
}

fn reg_create_key_ex(c: &mut Cpu) -> u32 {
    let (h, sub, out, disp) = (arg(c, 0), arg(c, 1), arg(c, 7), arg(c, 8));
    let mut r = reg();
    let Some(p) = r.path(h, sub) else {
        return NOT_FOUND;
    };
    let existed = r.exists(&p);
    if trace() {
        log!("reg: create {p}");
    }
    r.key_mut(&p);
    let k = r.open_key(p);
    mem().wr32(out, k);
    if disp != 0 {
        mem().wr32(disp, if existed { 2 } else { 1 });
    }
    OK
}

/// RegCreateKeyA(key, sub key, out): opens the key, made first if it is not there.
fn reg_create_key(c: &mut Cpu) -> u32 {
    let (h, sub, out) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let mut r = reg();
    let Some(p) = r.path(h, sub) else {
        return NOT_FOUND;
    };
    if trace() {
        log!("reg: create {p}");
    }
    r.key_mut(&p);
    let k = r.open_key(p);
    mem().wr32(out, k);
    OK
}

/// RegDeleteKeyA(key, sub key): the key with its values and the keys below it (as Windows 98).
fn reg_delete_key(c: &mut Cpu) -> u32 {
    let (h, sub) = (arg(c, 0), arg(c, 1));
    let mut r = reg();
    let Some(p) = r.path(h, sub) else {
        return NOT_FOUND;
    };
    if trace() {
        log!("reg: delete {p}");
    }
    let lower = p.to_ascii_lowercase();
    let below = format!("{lower}\\");
    let gone: Vec<String> = r
        .keys
        .keys()
        .filter(|k| {
            let k = k.to_ascii_lowercase();
            k == lower || k.starts_with(&below)
        })
        .cloned()
        .collect();
    if gone.is_empty() {
        return NOT_FOUND;
    }
    for k in gone {
        r.keys.remove(&k);
    }
    r.save();
    r.changed = false;
    OK
}

fn reg_close_key(c: &mut Cpu) -> u32 {
    let mut r = reg();
    r.open.remove(&arg(c, 0));
    // written at once, not only when the game ends: a saved game outlives a crash
    if std::mem::take(&mut r.changed) {
        r.save();
    }
    OK
}

fn reg_query_value_ex(c: &mut Cpu) -> u32 {
    let (h, name, ty, data, len) = (arg(c, 0), arg(c, 1), arg(c, 3), arg(c, 4), arg(c, 5));
    let r = reg();
    let name = if name == 0 { String::new() } else { cstr(name) };
    let Some(p) = r.path(h, 0) else {
        return NOT_FOUND;
    };
    let v = r
        .find(&p)
        .and_then(|k| {
            r.keys[k]
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(&name))
        })
        .map(|(_, v)| v.clone());
    if trace() {
        log!("reg: query {p} {name} -> {v:?}");
    }
    let Some((t, d)) = v else { return NOT_FOUND };
    let m = mem();
    if ty != 0 {
        m.wr32(ty, t);
    }
    if len == 0 {
        return OK;
    }
    let room = m.rd32(len);
    m.wr32(len, d.len() as u32);
    if data == 0 {
        return OK;
    }
    if (room as usize) < d.len() {
        return MORE_DATA;
    }
    m.slice(data, d.len()).copy_from_slice(&d);
    OK
}

fn reg_set_value_ex(c: &mut Cpu) -> u32 {
    let (h, name, t, data, n) = (arg(c, 0), arg(c, 1), arg(c, 3), arg(c, 4), arg(c, 5));
    let mut r = reg();
    let name = if name == 0 { String::new() } else { cstr(name) };
    let Some(p) = r.path(h, 0) else {
        return NOT_FOUND;
    };
    let d = mem().slice(data, n as usize).to_vec();
    if trace() {
        log!("reg: set {p} {name} = {t} {d:?}");
    }
    let key = r.key_mut(&p);
    let existing = key
        .keys()
        .find(|k| k.eq_ignore_ascii_case(&name))
        .cloned()
        .unwrap_or(name);
    let old = key.insert(existing, (t, d.clone()));
    if old != Some((t, d)) {
        r.changed = true;
    }
    OK
}

fn reg_flush_key(_: &mut Cpu) -> u32 {
    reg().save();
    OK
}

fn get_user_name(c: &mut Cpu) -> u32 {
    let (buf, len) = (arg(c, 0), arg(c, 1));
    let k = put_cstr(buf, "Player", mem().rd32(len));
    mem().wr32(len, k + 1);
    1
}

pub const IMPORTS: &[Import] = &[
    ("RegOpenKeyA", 3, reg_open_key),
    ("RegOpenKeyExA", 5, reg_open_key_ex),
    ("RegCreateKeyExA", 9, reg_create_key_ex),
    ("RegCreateKeyA", 3, reg_create_key),
    ("RegDeleteKeyA", 2, reg_delete_key),
    ("RegCloseKey", 1, reg_close_key),
    ("RegQueryValueExA", 6, reg_query_value_ex),
    ("RegSetValueExA", 6, reg_set_value_ex),
    ("RegFlushKey", 1, reg_flush_key),
    ("GetUserNameA", 2, get_user_name),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn empty() -> Registry {
        Registry {
            loaded: true,
            keys: BTreeMap::new(),
            open: BTreeMap::new(),
            next: 0,
            changed: false,
        }
    }

    #[test]
    fn names_and_texts_keep_their_spaces() {
        let mut a = empty();
        let key = a.key_mut(r"HKEY_CURRENT_USER\Software\Game");
        key.insert("Game1 ".into(), (3, vec![1, 2, 0xff]));
        key.insert("Name".into(), (REG_SZ, b"a = b \0".to_vec()));
        key.insert("Empty".into(), (REG_SZ, vec![0]));
        key.insert("Volume".into(), (REG_DWORD, vec![7, 0, 0, 0]));
        let mut b = empty();
        b.read(&a.text());
        assert_eq!(a.keys, b.keys);
    }

    /// The file is replaced as a whole, nothing of the writing is left beside it.
    #[test]
    fn file_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("advapi32_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = empty();
        for v in [1, 2] {
            a.key_mut("K").insert("Volume".into(), (REG_DWORD, vec![v, 0, 0, 0]));
            a.save_in(&dir).unwrap();
            let mut b = empty();
            b.read(&std::fs::read_to_string(dir.join(FILE)).unwrap());
            assert_eq!(a.keys, b.keys);
            assert!(!dir.join(format!("{FILE}.new")).exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lines_by_hand() {
        let mut a = empty();
        a.read("[K]\r\nVolume=dword:00000010\r\n");
        assert_eq!(a.keys["K"]["Volume"], (REG_DWORD, vec![16, 0, 0, 0]));
    }
}
