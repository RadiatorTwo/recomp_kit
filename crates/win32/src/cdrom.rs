//! The game's CD in a drive: the drives with a disc, a disc's table of contents and its audio
//! sectors read raw (2352 bytes: 588 frames of 16-bit stereo), for the music (`music::from_disc`).
//! Its files are read through the drive's folder as any others (`setup::install_disc`).
//!
//! Windows: the volume `\\.\D:`, IOCTL_CDROM_READ_TOC and IOCTL_CDROM_RAW_READ. Linux: the
//! device the disc is mounted from (/proc/mounts), CDROMREADTOCENTRY and CDROMREADAUDIO.

use std::path::{Path, PathBuf};

/// A track of the table of contents.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    /// its first sector (INDEX 01), from the start of the disc's data (LBA)
    pub start: u32,
    pub audio: bool,
}

/// What the music needs of a disc: its tracks and their sectors.
pub trait Disc {
    /// The tracks in order (track 1 first) and the lead-out's sector, where the last one ends.
    fn toc(&mut self) -> Result<(Vec<Track>, u32), String>;
    /// `n` raw audio sectors from `lba` on into `buf` (`n` * 2352 bytes).
    fn read_audio(&mut self, lba: u32, n: u32, buf: &mut [u8]) -> Result<(), String>;
}

/// Raw bytes of an audio sector.
pub const RAW: usize = 2352;

/// The folders of the drives that hold a disc (`D:\`; on Linux where it is mounted).
pub fn drives() -> Vec<PathBuf> {
    sys::drives()
}

/// The drive whose folder is `root` (a drive's root: `D:\`, or a mount point), when it is one.
pub fn open(root: &Path) -> Option<Box<dyn Disc>> {
    sys::open(root)
}

/// A sector count's sectors read at a time: what drives take in one request (64 KB and less).
const AT_ONCE: u32 = 26;

/// `n` sectors from `lba` read in requests of at most `AT_ONCE`; a request that fails is read
/// again sector by sector (a scratched disc: some drives fail a long read and not a short one).
fn read_runs(
    mut read: impl FnMut(u32, u32, &mut [u8]) -> std::io::Result<()>,
    lba: u32,
    n: u32,
    buf: &mut [u8],
) -> Result<(), String> {
    let mut done = 0;
    while done < n {
        let k = (n - done).min(AT_ONCE);
        let out = &mut buf[done as usize * RAW..(done + k) as usize * RAW];
        if read(lba + done, k, out).is_err() {
            for s in 0..k {
                let one = &mut out[s as usize * RAW..(s as usize + 1) * RAW];
                let mut tries = 0;
                while let Err(e) = read(lba + done + s, 1, one) {
                    tries += 1;
                    if tries == 3 {
                        return Err(format!("the CD's sector {}: {e}", lba + done + s));
                    }
                }
            }
        }
        done += k;
    }
    Ok(())
}

#[cfg(windows)]
mod sys {
    use super::{Disc, Track, read_runs};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const DRIVE_CDROM: u32 = 5;
    const IOCTL_CDROM_READ_TOC: u32 = 0x0002_4000;
    const IOCTL_CDROM_RAW_READ: u32 = 0x0002_403e;
    /// TRACK_MODE_TYPE CDDA
    const CDDA: u32 = 2;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct TrackData {
        reserved: u8,
        /// Control in the low four bits, Adr in the high (MSVC's bit fields)
        control_adr: u8,
        number: u8,
        reserved1: u8,
        /// 0, minutes, seconds, frames
        address: [u8; 4],
    }

    #[repr(C)]
    struct CdromToc {
        length: [u8; 2],
        first: u8,
        last: u8,
        tracks: [TrackData; 100],
    }

    #[repr(C)]
    struct RawReadInfo {
        disk_offset: i64,
        sector_count: u32,
        track_mode: u32,
    }

    pub fn drives() -> Vec<PathBuf> {
        let mask = unsafe { GetLogicalDrives() };
        (0..26u8)
            .filter(|k| mask & (1 << k) != 0)
            .map(|k| PathBuf::from(format!("{}:\\", (b'A' + k) as char)))
            .filter(|root| {
                let w: Vec<u16> = root
                    .as_os_str()
                    .to_string_lossy()
                    .encode_utf16()
                    .chain([0])
                    .collect();
                // a drive without a disc cannot be listed
                let kind = unsafe { GetDriveTypeW(w.as_ptr()) };
                kind == DRIVE_CDROM && std::fs::read_dir(root).is_ok()
            })
            .collect()
    }

    pub fn open(root: &Path) -> Option<Box<dyn Disc>> {
        let s = root.as_os_str().to_string_lossy();
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
        let b = s.as_bytes();
        // only a drive's root: "D:", "D:\"
        if !(b.len() >= 2
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && s[2..].trim_matches(['\\', '/']).is_empty())
        {
            return None;
        }
        let w: Vec<u16> = format!("{}:\\", b[0] as char)
            .encode_utf16()
            .chain([0])
            .collect();
        if unsafe { GetDriveTypeW(w.as_ptr()) } != DRIVE_CDROM {
            return None;
        }
        let file = std::fs::File::open(format!(r"\\.\{}:", b[0] as char)).ok()?;
        Some(Box::new(Drive(file)))
    }

    struct Drive(std::fs::File);

    impl Drive {
        fn ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> std::io::Result<u32> {
            let mut got = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    self.0.as_raw_handle() as _,
                    code,
                    if input.is_empty() {
                        std::ptr::null()
                    } else {
                        input.as_ptr().cast()
                    },
                    input.len() as u32,
                    out.as_mut_ptr().cast(),
                    out.len() as u32,
                    &mut got,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(got)
        }
    }

    impl Disc for Drive {
        fn toc(&mut self) -> Result<(Vec<Track>, u32), String> {
            let mut toc = std::mem::MaybeUninit::<CdromToc>::zeroed();
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(toc.as_mut_ptr().cast::<u8>(), size_of::<CdromToc>())
            };
            self.ioctl(IOCTL_CDROM_READ_TOC, &[], bytes)
                .map_err(|e| format!("the CD's table of contents: {e}"))?;
            let toc = unsafe { toc.assume_init() };
            let count = toc.last.saturating_sub(toc.first) as usize + 1;
            let lba = |t: &TrackData| {
                let [_, m, s, f] = t.address;
                ((m as u32 * 60 + s as u32) * 75 + f as u32).saturating_sub(150)
            };
            let tracks: Vec<Track> = toc.tracks[..count.min(99)]
                .iter()
                .map(|t| Track {
                    start: lba(t),
                    audio: t.control_adr & 4 == 0,
                })
                .collect();
            // the lead-out follows the last track
            let end = lba(&toc.tracks[count.min(99)]);
            Ok((tracks, end))
        }

        fn read_audio(&mut self, lba: u32, n: u32, buf: &mut [u8]) -> Result<(), String> {
            read_runs(
                |at, k, out| {
                    let info = RawReadInfo {
                        disk_offset: at as i64 * 2048,
                        sector_count: k,
                        track_mode: CDDA,
                    };
                    let input = unsafe {
                        std::slice::from_raw_parts(
                            (&info as *const RawReadInfo).cast::<u8>(),
                            size_of::<RawReadInfo>(),
                        )
                    };
                    let got = self.ioctl(IOCTL_CDROM_RAW_READ, input, out)?;
                    if (got as usize) < out.len() {
                        return Err(std::io::Error::other("short read"));
                    }
                    Ok(())
                },
                lba,
                n,
                buf,
            )
        }
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use super::{Disc, Track, read_runs};
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};

    const CDROMREADTOCHDR: libc::c_ulong = 0x5305;
    const CDROMREADTOCENTRY: libc::c_ulong = 0x5306;
    const CDROMREADAUDIO: libc::c_ulong = 0x530e;
    const CDROM_LBA: u8 = 1;
    const CDROM_LEADOUT: u8 = 0xaa;
    const CDROM_DATA_TRACK: u8 = 4;

    #[repr(C)]
    struct TocHdr {
        first: u8,
        last: u8,
    }

    #[repr(C)]
    struct TocEntry {
        track: u8,
        /// adr in the low four bits, ctrl in the high (gcc's bit fields, little endian)
        adr_ctrl: u8,
        format: u8,
        /// union cdrom_addr: the LBA when `format` is CDROM_LBA
        lba: i32,
        datamode: u8,
    }

    #[repr(C)]
    struct ReadAudio {
        /// union cdrom_addr
        lba: i32,
        addr_format: u8,
        nframes: libc::c_int,
        buf: *mut u8,
    }

    /// (device, mount point) of the discs mounted from /proc/mounts (ISO 9660 or UDF).
    fn mounts() -> Vec<(String, PathBuf)> {
        let text = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
        // spaces and such are written as \040
        let unescape = |s: &str| {
            let mut out = String::new();
            let mut it = s.chars().peekable();
            while let Some(c) = it.next() {
                if c == '\\' {
                    let code: String = it.by_ref().take(3).collect();
                    match u8::from_str_radix(&code, 8) {
                        Ok(b) => out.push(b as char),
                        Err(_) => out.push_str(&code),
                    }
                } else {
                    out.push(c);
                }
            }
            out
        };
        text.lines()
            .filter_map(|l| {
                let w: Vec<&str> = l.split_whitespace().collect();
                matches!(w.get(2), Some(&"iso9660" | &"udf"))
                    .then(|| (unescape(w[0]), PathBuf::from(unescape(w[1]))))
            })
            .collect()
    }

    pub fn drives() -> Vec<PathBuf> {
        mounts().into_iter().map(|(_, at)| at).collect()
    }

    pub fn open(root: &Path) -> Option<Box<dyn Disc>> {
        let root = std::fs::canonicalize(root).ok()?;
        let (dev, _) = mounts()
            .into_iter()
            .find(|(_, at)| std::fs::canonicalize(at).is_ok_and(|a| a == root))?;
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(dev)
            .ok()?;
        Some(Box::new(Drive(file)))
    }

    struct Drive(std::fs::File);

    impl Drive {
        fn entry(&self, track: u8) -> Result<TocEntry, String> {
            let mut e = TocEntry {
                track,
                adr_ctrl: 0,
                format: CDROM_LBA,
                lba: 0,
                datamode: 0,
            };
            if unsafe { libc::ioctl(self.0.as_raw_fd(), CDROMREADTOCENTRY as _, &mut e) } < 0 {
                return Err(format!(
                    "the CD's table of contents: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(e)
        }
    }

    impl Disc for Drive {
        fn toc(&mut self) -> Result<(Vec<Track>, u32), String> {
            let mut h = TocHdr { first: 0, last: 0 };
            if unsafe { libc::ioctl(self.0.as_raw_fd(), CDROMREADTOCHDR as _, &mut h) } < 0 {
                return Err(format!(
                    "the CD's table of contents: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let mut tracks = Vec::new();
            for t in h.first..=h.last {
                let e = self.entry(t)?;
                tracks.push(Track {
                    start: e.lba.max(0) as u32,
                    audio: (e.adr_ctrl >> 4) & CDROM_DATA_TRACK == 0,
                });
            }
            let end = self.entry(CDROM_LEADOUT)?.lba.max(0) as u32;
            Ok((tracks, end))
        }

        fn read_audio(&mut self, lba: u32, n: u32, buf: &mut [u8]) -> Result<(), String> {
            let fd = self.0.as_raw_fd();
            read_runs(
                |at, k, out| {
                    let mut r = ReadAudio {
                        lba: at as i32,
                        addr_format: CDROM_LBA,
                        nframes: k as _,
                        buf: out.as_mut_ptr(),
                    };
                    if unsafe { libc::ioctl(fd, CDROMREADAUDIO as _, &mut r) } < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                },
                lba,
                n,
                buf,
            )
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod sys {
    use super::Disc;
    use std::path::{Path, PathBuf};

    pub fn drives() -> Vec<PathBuf> {
        Vec::new()
    }

    pub fn open(_root: &Path) -> Option<Box<dyn Disc>> {
        None
    }
}
