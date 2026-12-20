//! What the log says about the computer, for players' reports (a game slow on one computer and
//! fast on a like one, a crash): at the start the program, the system, the processor, memory
//! and the port's settings (`start`); OpenGL's driver once the window has its context (`gl`);
//! with the first speed report the displays' refresh rates and the programs hooked into ours
//! (`pictures_began`: overlays and recorders hook in once the window draws). Lines start with
//! "system:". The speed follows every 10 s ("perf:", `stats.rs`). From expendable_rust and
//! motorhead_rust.

use super::log;
use std::path::Path;

/// The program, the system, the processor, memory, the port's settings.
pub fn start(game_dir: &Path) {
    let id = crate::game::id();
    log!("system: {} {} ({})", id.title, id.version, std::env::consts::OS);
    log!("system: {}", os());
    let threads = std::thread::available_parallelism().map_or(0, |n| n.get());
    log!("system: {} ({threads} threads)", cpu());
    if let Some(mb) = memory_mb() {
        log!("system: {mb} MB memory");
    }
    log!("system: settings {}", settings(game_dir));
}

/// OpenGL's vendor, renderer and version (the driver).
pub fn gl(gl: &glow::Context) {
    use glow::HasContext;
    let s = |p| unsafe { gl.get_parameter_string(p) };
    log!(
        "system: OpenGL {} / {} / {}",
        s(glow::VENDOR),
        s(glow::RENDERER),
        s(glow::VERSION)
    );
}

/// Once, when the first speed report is written: the displays' refresh rates (the pace keeps
/// to the window's display; the compositor's beside it, another display's with two) and the
/// libraries hooked into the process.
pub fn pictures_began() {
    let hz = |v: Option<f64>| v.map_or("unknown".into(), |v| format!("{v:.1} Hz"));
    log!(
        "system: the window's display {}, the compositor {}",
        hz(super::window::refresh_hz()),
        hz(super::window::vblank().map(|(_, p)| 1.0 / p.as_secs_f64()))
    );
    let h = hooked();
    if h.is_empty() {
        log!("system: hooked: none");
    }
    for p in h {
        log!("system: hooked: {p}");
    }
}

/// Libraries in our process that are neither the system's nor ours: overlays and recorders
/// (RivaTuner, Discord, OBS, Steam, ReShade...) hook into the drawing this way.
#[cfg(windows)]
fn hooked() -> Vec<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    let windir = std::env::var("SystemRoot")
        .unwrap_or_else(|_| r"C:\Windows".into())
        .to_lowercase();
    let exe = std::env::current_exe().ok();
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut e: MODULEENTRY32W = std::mem::zeroed();
        e.dwSize = size_of::<MODULEENTRY32W>() as u32;
        let mut ok = Module32FirstW(snap, &mut e) != 0;
        while ok {
            let n = e.szExePath.iter().position(|&c| c == 0).unwrap_or(e.szExePath.len());
            let path = String::from_utf16_lossy(&e.szExePath[..n]);
            let system = path.to_lowercase().starts_with(&windir);
            let ours = exe.as_ref().is_some_and(|x| x.as_os_str() == path.as_str());
            if !system && !ours {
                out.push(path);
            }
            ok = Module32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
}

/// The libraries of known overlays and recorders mapped into the process, and LD_PRELOAD.
#[cfg(not(windows))]
fn hooked() -> Vec<String> {
    const KNOWN: [&str; 6] = [
        "mangohud",
        "gameoverlayrenderer",
        "obs",
        "vkcapture",
        "reshade",
        "vkbasalt",
    ];
    let mut out: Vec<String> = std::env::var("LD_PRELOAD")
        .map(|v| vec![format!("LD_PRELOAD={v}")])
        .unwrap_or_default();
    if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
        for path in maps.lines().filter_map(|l| l.split_whitespace().nth(5)) {
            let low = path.to_lowercase();
            if KNOWN.iter().any(|k| low.contains(k)) && !out.iter().any(|p| p == path) {
                out.push(path.to_string());
            }
        }
    }
    out
}

/// The processor's name (CPUID's brand string).
fn cpu() -> String {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::__cpuid;
        if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
            let mut b = Vec::with_capacity(48);
            for leaf in 0x8000_0002..=0x8000_0004u32 {
                let r = __cpuid(leaf);
                for v in [r.eax, r.ebx, r.ecx, r.edx] {
                    b.extend_from_slice(&v.to_le_bytes());
                }
            }
            let name = String::from_utf8_lossy(&b);
            return name
                .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                .to_string();
        }
    }
    "unknown processor".into()
}

/// The system's name and version.
fn os() -> String {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct Info {
            size: u32,
            major: u32,
            minor: u32,
            build: u32,
            platform: u32,
            sp: [u16; 128],
        }
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // RtlGetVersion tells the real version (GetVersionEx tells what the manifest allows)
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr() as _);
            if let Some(f) = GetProcAddress(ntdll, c"RtlGetVersion".as_ptr() as _) {
                let f: unsafe extern "system" fn(*mut Info) -> i32 = std::mem::transmute(f);
                let mut i: Info = std::mem::zeroed();
                i.size = size_of::<Info>() as u32;
                if f(&mut i) == 0 {
                    let name = match (i.major, i.build) {
                        (10, b) if b >= 22000 => "11".to_string(),
                        (10, _) => "10".to_string(),
                        (major, _) => format!("{major}.{}", i.minor),
                    };
                    return format!("Windows {name} (build {})", i.build);
                }
            }
        }
        "Windows (version unknown)".into()
    }
    #[cfg(not(windows))]
    {
        let pretty = std::fs::read_to_string("/etc/os-release").ok().and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_string())
        });
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
        format!(
            "{} (kernel {})",
            pretty.unwrap_or_else(|| std::env::consts::OS.into()),
            kernel.trim()
        )
    }
}

/// The computer's memory in MB.
fn memory_mb() -> Option<u64> {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::SystemInformation::{
            GlobalMemoryStatusEx, MEMORYSTATUSEX,
        };
        let mut m: MEMORYSTATUSEX = std::mem::zeroed();
        m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut m) != 0).then(|| m.ullTotalPhys >> 20)
    }
    #[cfg(not(windows))]
    {
        let t = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb: u64 = t
            .lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))?
            .trim()
            .trim_end_matches("kB")
            .trim()
            .parse()
            .ok()?;
        Some(kb >> 10)
    }
}

/// The port's settings: the values of the first key in `registry.txt` (the game's own, where
/// the port keeps its settings too), as `name=value` (dwords as numbers).
fn settings(game_dir: &Path) -> String {
    match std::fs::read_to_string(game_dir.join("registry.txt")) {
        Ok(text) => first_key(&text),
        Err(_) => "(none saved)".into(),
    }
}

fn first_key(text: &str) -> String {
    let values: Vec<String> = text
        .lines()
        .skip_while(|l| !l.starts_with('['))
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter_map(|l| {
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = match (v.strip_prefix("dword:"), v.strip_prefix("sz:")) {
                (Some(h), _) => u32::from_str_radix(h, 16).map_or(v.to_string(), |n| n.to_string()),
                (_, Some(s)) => s.to_string(),
                _ => v.to_string(),
            };
            Some(format!("{}={v}", k.trim()))
        })
        .collect();
    if values.is_empty() {
        "(none saved)".into()
    } else {
        values.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_of_the_first_key() {
        let text = "[HKEY_LOCAL_MACHINE\\Software\\Game]\r\nVSync = dword:00000001\r\n\
                    MaxFps=dword:00000090\r\nName = sz:x y\r\n[Other]\r\nA = dword:1\r\n";
        assert_eq!(first_key(text), "VSync=1 MaxFps=144 Name=x y");
        assert_eq!(first_key(""), "(none saved)");
    }

    /// This computer as the log tells it.
    #[test]
    fn this_computer() {
        let (os, cpu, mb) = (os(), cpu(), memory_mb());
        eprintln!("{os} / {cpu} / {mb:?} MB");
        assert!(!os.is_empty() && !os.contains("unknown"));
        #[cfg(target_arch = "x86_64")]
        assert_ne!(cpu, "unknown processor");
        assert!(mb.is_some_and(|mb| mb > 0));
        // the test program itself hooks nothing in
        let h = hooked();
        eprintln!("hooked: {h:?}");
        assert!(h.iter().all(|p| !p.to_lowercase().ends_with(".exe")));
    }
}
