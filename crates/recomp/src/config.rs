//! The switches (command-line options of the EXE: `--count=file`, `--trace-api`...; no
//! environment variable is read) and what CPUID reports.

use std::sync::atomic::{AtomicBool, Ordering};

/// The command-line option of a switch: `arg_name("TRACE_API")` = "--trace-api".
pub fn arg_name(name: &str) -> String {
    format!("--{}", name.to_ascii_lowercase().replace('_', "-"))
}

/// A switch's value, if given on the command line: `--name=value`, or `--name` alone for "1".
/// No environment variable is read.
pub fn env(name: &str) -> Option<String> {
    let want = arg_name(name);
    std::env::args()
        .skip(1)
        .find_map(|a| match a.split_once('=') {
            Some((k, v)) if k == want => Some(v.to_string()),
            None if a == want => Some("1".to_string()),
            _ => None,
        })
}

/// The first command-line argument that is not an option (`--...`): the EXE's path, if given.
pub fn positional() -> Option<String> {
    std::env::args().skip(1).find(|a| !a.starts_with("--"))
}

/// Is the switch set to something other than "" and "0"?
pub fn env_on(name: &str) -> bool {
    env(name).is_some_and(|v| !v.is_empty() && v != "0")
}

static CPUID_MMX: AtomicBool = AtomicBool::new(true);

/// Whether CPUID reports MMX (edx bit 23). On by default: all of MMX is lifted (`lift/mmx.rs`),
/// and games and their libraries take their faster MMX paths. Off only to measure the
/// difference (A/B), never to keep a game on its plain path.
pub fn set_cpuid_mmx(on: bool) {
    CPUID_MMX.store(on, Ordering::Relaxed);
}

/// Does CPUID report MMX? `--no-mmx` turns it off for an A/B measurement.
pub fn cpuid_mmx() -> bool {
    CPUID_MMX.load(Ordering::Relaxed) && env("NO_MMX").is_none()
}
