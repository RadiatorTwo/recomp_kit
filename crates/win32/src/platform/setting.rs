//! Settings, each a REG_DWORD in the game's key, kept in memory after the first read: on or off
//! (`Setting`, a command-line switch over it: `--<env>=0` off, anything else on), one of a few
//! numbers (`Choice`).

use super::advapi32;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

/// One of a few numbers (percents mostly). Anything else in the registry is the default.
pub struct Choice {
    /// `u32::MAX`: not read yet
    now: AtomicU32,
    value: &'static str,
    pub choices: &'static [u32],
    default: u32,
}

impl Choice {
    /// `value`: the registry value's name.
    pub const fn new(value: &'static str, choices: &'static [u32], default: u32) -> Choice {
        Choice {
            now: AtomicU32::new(u32::MAX),
            value,
            choices,
            default,
        }
    }

    pub fn get(&self) -> u32 {
        let v = self.now.load(Ordering::Relaxed);
        if v != u32::MAX {
            return v;
        }
        if !super::has_game_dir() {
            return self.default;
        }
        let v = advapi32::value("", self.value)
            .and_then(|(_, d)| Some(u32::from_le_bytes(d.get(..4)?.try_into().ok()?)))
            .filter(|v| self.choices.contains(v))
            .unwrap_or(self.default);
        self.now.store(v, Ordering::Relaxed);
        v
    }

    /// Saved, and used from now on.
    pub fn set(&self, v: u32) {
        self.now.store(v, Ordering::Relaxed);
        advapi32::set_value("", self.value, 4, &v.to_le_bytes());
    }
}

/// 0 off, 1 on, 2 not read yet.
pub struct Setting {
    on: AtomicU8,
    value: &'static str,
    env: &'static str,
    default: bool,
}

impl Setting {
    /// `value`: the registry value's name; `env`: the switch's name as `config::env` takes it ("": none,
    /// new settings have no switch: they live in the port's menu).
    pub const fn new(value: &'static str, env: &'static str, default: bool) -> Setting {
        Setting {
            on: AtomicU8::new(2),
            value,
            env,
            default,
        }
    }

    pub fn get(&self) -> bool {
        let e = self.on.load(Ordering::Relaxed);
        if e != 2 {
            return e == 1;
        }
        // no game folder, no registry (the Linux start window draws with the game's GL code)
        let env = (!self.env.is_empty())
            .then(|| recomp::config::env(self.env))
            .flatten();
        if !super::has_game_dir() && env.is_none() {
            return self.default;
        }
        let on = match env {
            Some(v) => v != "0",
            None => advapi32::value("", self.value)
                .map_or(self.default, |(_, d)| d.first().is_some_and(|&b| b != 0)),
        };
        self.on.store(on as u8, Ordering::Relaxed);
        on
    }

    /// Saved, and used from now on.
    pub fn set(&self, on: bool) {
        self.on.store(on as u8, Ordering::Relaxed);
        advapi32::set_value("", self.value, 4, &(on as u32).to_le_bytes());
    }
}
