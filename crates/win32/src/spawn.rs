//! Starting a program that goes on without us (the launcher starts the game and closes).
//!
//! `std::process::Command` gives the new process every inheritable handle of ours
//! (`CreateProcessW` with `bInheritHandles`), also the ones a library or a driver opened: the
//! launcher's OpenGL driver has events and its shader cache's files open that way. The game
//! held them until its own end, long after the launcher's, and a player's computer stopped
//! with a blue screen whenever the game started by the launcher ended (POD Gold issue #14).
//! So nothing is handed down here.

use std::ffi::OsStr;
use std::io;
use std::path::Path;

/// Start `program` with `args` and let it run: none of our handles, our environment and
/// working directory. A bare name (`explorer.exe`) is looked for where Windows looks.
#[cfg(windows)]
pub fn start(program: &Path, args: &[&OsStr]) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Threading::{CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW};

    let mut line = Vec::new();
    quote(program.as_os_str(), &mut line)?;
    for a in args {
        line.push(u16::from(b' '));
        quote(a, &mut line)?;
    }
    line.push(0);
    unsafe {
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..std::mem::zeroed()
        };
        let mut process: PROCESS_INFORMATION = std::mem::zeroed();
        let started = CreateProcessW(
            std::ptr::null(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            FALSE,
            0,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut process,
        );
        if started == 0 {
            return Err(io::Error::last_os_error());
        }
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(())
}

/// One argument of a command line the way the C runtime takes it apart again: in quotes, the
/// backslashes before a quote and before the closing one doubled.
#[cfg(windows)]
fn quote(arg: &OsStr, line: &mut Vec<u16>) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    line.push(QUOTE);
    let mut backslashes = 0;
    for u in arg.encode_wide() {
        match u {
            0 => return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in an argument")),
            BACKSLASH => backslashes += 1,
            QUOTE => {
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        line.push(u);
    }
    line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
    line.push(QUOTE);
    Ok(())
}

/// Start `program` with `args` and let it run (the standard library opens its own files
/// close-on-exec, and so do the drivers).
#[cfg(not(windows))]
pub fn start(program: &Path, args: &[&OsStr]) -> io::Result<()> {
    std::process::Command::new(program).args(args).spawn().map(drop)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    fn quoted(arg: &str) -> String {
        let mut line = Vec::new();
        quote(OsStr::new(arg), &mut line).unwrap();
        String::from_utf16(&line).unwrap()
    }

    #[test]
    fn quotes_an_argument() {
        assert_eq!(quoted(r"C:\My Games\POD\game.exe"), r#""C:\My Games\POD\game.exe""#);
        assert_eq!(quoted(r"C:\dir\"), r#""C:\dir\\""#);
        assert_eq!(quoted(r#"a\"b"#), r#""a\\\"b""#);
        assert!(quote(OsStr::new("a\0b"), &mut Vec::new()).is_err());
    }

    /// How long the reading end of a pipe stays open after our writing end, which was
    /// inheritable, is closed: as long as a program started meanwhile, if it got the handle.
    fn pipe_outlives(start_sleeper: impl FnOnce(&Path, &[&OsStr])) -> Duration {
        let (mut reader, writer) = std::io::pipe().unwrap();
        unsafe {
            assert_ne!(
                SetHandleInformation(writer.as_raw_handle() as _, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT),
                0
            );
        }
        let args = ["-NoProfile", "-Command", "Start-Sleep -Seconds 3"].map(OsStr::new);
        start_sleeper(Path::new("powershell.exe"), &args);
        drop(writer);
        let from = Instant::now();
        assert_eq!(reader.read(&mut [0; 1]).unwrap(), 0);
        from.elapsed()
    }

    #[test]
    fn hands_no_handle_down() {
        // the standard library's way does (what this test can tell apart)
        let inherited = pipe_outlives(|program, args| {
            std::process::Command::new(program).args(args).spawn().unwrap();
        });
        assert!(inherited > Duration::from_secs(2), "{inherited:?}");
        let kept = pipe_outlives(|program, args| start(program, args).unwrap());
        assert!(kept < Duration::from_secs(1), "{kept:?}");
    }
}
