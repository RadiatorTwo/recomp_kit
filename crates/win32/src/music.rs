//! The CD's music, taken once from the player's CD image (a `.cue` with its `.bin` files) into
//! `game_files/Music`: every audio track as Ogg Vorbis (`track02.ogg`, ...) and `tracks.txt`
//! with each track's type and length in sectors (data tracks too: MCI positions on the whole
//! disc count them). From then on the image is not needed for the music: `platform::cdaudio`
//! plays these files. `tracks.txt` is written last: an interrupted start converts again.

use std::io::{Read, Seek, SeekFrom, Write};
use std::num::{NonZeroU8, NonZeroU32};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The music's folder in `game_files`.
pub const FOLDER: &str = "Music";
const LIST: &str = "tracks.txt";
/// A raw CD sector: 588 frames of 16-bit stereo at 44.1 kHz.
pub const SECTOR: u64 = 2352;
/// Stereo frames per sector.
pub const FRAMES: usize = 588;
/// Vorbis quality (-0.2...1): 0.4 is about 128 kbit/s, the CD's 30 minutes in about 30 MB.
const QUALITY: f32 = 0.4;

/// A track as `tracks.txt` lists it.
pub struct Track {
    pub audio: bool,
    pub sectors: u32,
}

/// The converted tracks in `dir` (track 1 first), None when the music is not converted.
pub fn tracks(dir: &Path) -> Option<Vec<Track>> {
    let text = std::fs::read_to_string(dir.join(LIST)).ok()?;
    let t: Vec<Track> = text
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace().skip(1);
            let audio = w.next()? == "audio";
            Some(Track {
                audio,
                sectors: w.next()?.parse().ok()?,
            })
        })
        .collect();
    (!t.is_empty()).then_some(t)
}

/// Whether the music in `dir` is converted.
pub fn done(dir: &Path) -> bool {
    dir.join(LIST).is_file()
}

fn file(dir: &Path, track: u32) -> PathBuf {
    dir.join(format!("track{track:02}.ogg"))
}

/// Audio track `track` (1-based) of `dir` as 16-bit stereo samples, `sectors` long.
pub fn decode(dir: &Path, track: u32, sectors: u32) -> Result<Vec<i16>, String> {
    let path = file(dir, track);
    let fail = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let f = std::fs::File::open(&path).map_err(|e| fail(&e))?;
    let mut dec =
        vorbis_rs::VorbisDecoder::new(std::io::BufReader::new(f)).map_err(|e| fail(&e))?;
    let len = sectors as usize * FRAMES * 2;
    let mut out = Vec::with_capacity(len);
    while let Some(block) = dec.decode_audio_block().map_err(|e| fail(&e))? {
        let s = block.samples();
        let (l, r) = (s[0], s.get(1).copied().unwrap_or(s[0]));
        for (a, b) in l.iter().zip(r) {
            out.push((a * 32767.0).clamp(-32768.0, 32767.0) as i16);
            out.push((b * 32767.0).clamp(-32768.0, 32767.0) as i16);
        }
    }
    out.resize(len, 0);
    Ok(out)
}

/// The first cue sheet in `dir` or below it, at most `depth` folders down.
pub fn find_cue(dir: &Path, depth: u32) -> Option<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    paths.sort();
    let cue =
        |p: &&PathBuf| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cue"));
    if let Some(p) = paths.iter().find(cue) {
        return Some(p.clone());
    }
    if depth == 0 {
        return None;
    }
    paths
        .iter()
        .filter(|p| p.is_dir())
        .find_map(|p| find_cue(p, depth - 1))
}

/// A track of a cue sheet: where its sectors are.
struct CueTrack {
    file: PathBuf,
    /// where its sectors start in the file (INDEX 01), in bytes
    start: u64,
    sectors: u32,
    audio: bool,
}

/// Read a cue sheet: FILE "name" BINARY, TRACK nn AUDIO|MODE1/2352, INDEX 01 mm:ss:ff. A track
/// ends where the next one in the same file begins (its INDEX 00 or 01), or at the file's end.
fn parse_cue(cue: &Path) -> Vec<CueTrack> {
    let Ok(text) = std::fs::read_to_string(cue) else {
        return Vec::new();
    };
    let dir = cue.parent().unwrap_or(Path::new("."));
    let msf = |s: &str| -> Option<u64> {
        let v: Vec<u64> = s
            .split(':')
            .map(|x| x.parse().ok())
            .collect::<Option<_>>()?;
        (v.len() == 3).then(|| (v[0] * 60 + v[1]) * 75 + v[2])
    };
    // (file, audio, first sector of INDEX 00 or 01, sector of INDEX 01)
    let mut raw: Vec<(PathBuf, bool, Option<u64>, Option<u64>)> = Vec::new();
    let mut file = PathBuf::new();
    for line in text.lines() {
        let line = line.trim();
        let word = line
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        match word.as_str() {
            "FILE" => {
                let name = line
                    .split('"')
                    .nth(1)
                    .map(str::to_string)
                    .or_else(|| line.split_whitespace().nth(1).map(str::to_string));
                file = dir.join(name.unwrap_or_default());
            }
            "TRACK" => raw.push((
                file.clone(),
                line.to_ascii_uppercase().contains("AUDIO"),
                None,
                None,
            )),
            "INDEX" => {
                let mut it = line.split_whitespace().skip(1);
                let (Some(n), Some(at)) = (it.next(), it.next().and_then(msf)) else {
                    continue;
                };
                if let Some(t) = raw.last_mut() {
                    t.2.get_or_insert(at);
                    if n == "01" {
                        t.3 = Some(at);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (k, (file, audio, first, start)) in raw.iter().enumerate() {
        let start = start.or(*first).unwrap_or(0);
        let end = match raw.get(k + 1) {
            Some((f, _, Some(next), _)) if f == file => *next,
            _ => std::fs::metadata(file).map_or(start, |m| m.len() / SECTOR),
        };
        out.push(CueTrack {
            file: file.clone(),
            start: start * SECTOR,
            sectors: end.saturating_sub(start) as u32,
            audio: *audio,
        });
    }
    out
}

/// Convert the audio tracks of the image `cue` into `dir`, all tracks at once. `progress` is
/// called on this thread with the percentage done.
pub fn extract(cue: &Path, dir: &Path, progress: &dyn Fn(u64)) -> Result<(), String> {
    let tracks = parse_cue(cue);
    if !tracks.iter().any(|t| t.audio) {
        return Err(format!("{} has no audio tracks", cue.display()));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let total = tracks
        .iter()
        .filter(|t| t.audio)
        .map(|t| t.sectors as u64)
        .sum::<u64>()
        .max(1);
    let done = AtomicU64::new(0);
    std::thread::scope(|s| {
        let work: Vec<_> = tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.audio)
            .map(|(k, t)| {
                let done = &done;
                s.spawn(move || {
                    let fail = |e: std::io::Error| format!("{}: {e}", t.file.display());
                    let mut src = std::fs::File::open(&t.file).map_err(fail)?;
                    src.seek(SeekFrom::Start(t.start)).map_err(fail)?;
                    let mut read = |b: &mut [u8]| src.read_exact(b).map_err(fail);
                    encode(t.sectors, &mut read, &file(dir, k as u32 + 1), done)
                })
            })
            .collect();
        while !work.iter().all(|w| w.is_finished()) {
            progress(done.load(Ordering::Relaxed) * 100 / total);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        work.into_iter().try_for_each(|w| w.join().unwrap())
    })?;
    let list: Vec<(bool, u32)> = tracks.iter().map(|t| (t.audio, t.sectors)).collect();
    write_list(dir, &list)
}

/// `tracks.txt`: each track's number, type and length in sectors.
fn write_list(dir: &Path, tracks: &[(bool, u32)]) -> Result<(), String> {
    let list: String = tracks
        .iter()
        .enumerate()
        .map(|(k, (audio, sectors))| {
            format!(
                "{} {} {sectors}\n",
                k + 1,
                if *audio { "audio" } else { "data" },
            )
        })
        .collect();
    std::fs::write(dir.join(LIST), list).map_err(|e| format!("{}: {e}", dir.display()))
}

/// Convert the audio tracks of the CD in a drive into `dir`. The drive reads one track after the
/// other (it reads fastest in order); each track is encoded on a thread of its own while the
/// next is read. A track runs to the next one's start (with its pause before it, as a CD player
/// plays it). `progress` is called on this thread with the percentage done.
pub fn from_disc(
    disc: &mut dyn crate::cdrom::Disc,
    dir: &Path,
    progress: &dyn Fn(u64),
) -> Result<(), String> {
    let (toc, end) = disc.toc()?;
    let tracks: Vec<(bool, u32, u32)> = toc
        .iter()
        .enumerate()
        .map(|(k, t)| {
            let next = toc.get(k + 1).map_or(end, |n| n.start);
            (t.audio, t.start, next.saturating_sub(t.start))
        })
        .collect();
    if !tracks.iter().any(|t| t.0) {
        return Err("the CD in the drive has no audio tracks".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let total = tracks
        .iter()
        .filter(|t| t.0)
        .map(|t| t.2 as u64)
        .sum::<u64>()
        .max(1);
    let done = AtomicU64::new(0);
    // a second of sound a message
    const STEP: u32 = 75;
    std::thread::scope(|s| -> Result<(), String> {
        let mut work = Vec::new();
        let result = (|| {
            for (k, &(audio, start, sectors)) in tracks.iter().enumerate() {
                if !audio {
                    continue;
                }
                let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(STEP as usize);
                let done = &done;
                work.push(s.spawn(move || {
                    let mut read = |b: &mut [u8]| {
                        let got = rx
                            .recv()
                            .map_err(|_| "the CD could not be read".to_string())?;
                        b.copy_from_slice(&got);
                        Ok(())
                    };
                    encode(sectors, &mut read, &file(dir, k as u32 + 1), done)
                }));
                let mut at = 0;
                while at < sectors {
                    let n = (sectors - at).min(STEP);
                    let mut buf = vec![0u8; n as usize * SECTOR as usize];
                    disc.read_audio(start + at, n, &mut buf)?;
                    // the encoder gone: its error is the one told
                    if tx.send(buf).is_err() {
                        break;
                    }
                    at += n;
                    progress(done.load(Ordering::Relaxed) * 100 / total);
                }
            }
            Ok(())
        })();
        // the encoders end when their channels close (on an error: with what they had)
        let encoded = work.into_iter().try_for_each(|w| w.join().unwrap());
        result.and(encoded)
    })?;
    let list: Vec<(bool, u32)> = tracks.iter().map(|t| (t.0, t.2)).collect();
    write_list(dir, &list)
}

/// One audio track of `sectors` sectors, given by `read` a second at a time, into the Ogg Vorbis
/// file `out` (under another name until it is whole), counting the sectors done in `done`.
fn encode(
    sectors: u32,
    read: &mut dyn FnMut(&mut [u8]) -> Result<(), String>,
    out: &Path,
    done: &AtomicU64,
) -> Result<(), String> {
    let fail = |p: &Path, e: &dyn std::fmt::Display| format!("{}: {e}", p.display());
    let part = out.with_extension("part");
    let sink = std::io::BufWriter::new(std::fs::File::create(&part).map_err(|e| fail(&part, &e))?);
    let mut enc = vorbis_rs::VorbisEncoderBuilder::new_with_serial(
        NonZeroU32::new(44100).unwrap(),
        NonZeroU8::new(2).unwrap(),
        sink,
        1,
    )
    .bitrate_management_strategy(vorbis_rs::VorbisBitrateManagementStrategy::QualityVbr {
        target_quality: QUALITY,
    })
    .build()
    .map_err(|e| fail(out, &e))?;
    // a second at a time
    const STEP: u32 = 75;
    let mut buf = vec![0u8; STEP as usize * SECTOR as usize];
    let (mut l, mut r) = (Vec::new(), Vec::new());
    let mut left = sectors;
    while left > 0 {
        let n = left.min(STEP);
        let bytes = &mut buf[..n as usize * SECTOR as usize];
        read(bytes)?;
        l.clear();
        r.clear();
        for f in bytes.chunks_exact(4) {
            l.push(i16::from_le_bytes([f[0], f[1]]) as f32 / 32768.0);
            r.push(i16::from_le_bytes([f[2], f[3]]) as f32 / 32768.0);
        }
        enc.encode_audio_block([&l, &r])
            .map_err(|e| fail(out, &e))?;
        left -= n;
        done.fetch_add(n as u64, Ordering::Relaxed);
    }
    enc.finish()
        .map_err(|e| fail(out, &e))?
        .flush()
        .map_err(|e| fail(out, &e))?;
    std::fs::rename(&part, out).map_err(|e| fail(out, &e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The converted track 2 against the image's (needs the player's files in game_files).
    #[test]
    #[ignore]
    fn track_matches_image() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../game_files");
        let cue = &parse_cue(&find_cue(&root, 0).unwrap())[1];
        let t = &tracks(&root.join(FOLDER)).unwrap()[1];
        assert_eq!(t.sectors, cue.sectors);
        let ogg = decode(&root.join(FOLDER), 2, t.sectors).unwrap();
        let mut raw = vec![0u8; cue.sectors as usize * SECTOR as usize];
        let mut f = std::fs::File::open(&cue.file).unwrap();
        f.seek(SeekFrom::Start(cue.start)).unwrap();
        f.read_exact(&mut raw).unwrap();
        let pcm: Vec<i16> = raw
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        let (mut sig, mut err) = (0f64, 0f64);
        for (a, b) in pcm.iter().zip(&ogg) {
            sig += (*a as f64).powi(2);
            err += (*a as f64 - *b as f64).powi(2);
        }
        let snr = 10.0 * (sig / err).log10();
        println!("track 2: SNR {snr:.1} dB");
        assert!(snr > 15.0);
    }

    /// A drive's disc made of a cue sheet's tracks, one after the other (each track's sectors
    /// from its INDEX 01 on): what `from_disc` reads from a real drive.
    struct CueDisc(Vec<CueTrack>, Vec<u32>);

    impl crate::cdrom::Disc for CueDisc {
        fn toc(&mut self) -> Result<(Vec<crate::cdrom::Track>, u32), String> {
            let t = self
                .0
                .iter()
                .zip(&self.1)
                .map(|(t, &start)| crate::cdrom::Track {
                    start,
                    audio: t.audio,
                })
                .collect();
            Ok((t, self.1.last().unwrap() + self.0.last().unwrap().sectors))
        }

        fn read_audio(&mut self, lba: u32, n: u32, buf: &mut [u8]) -> Result<(), String> {
            let k = self.1.iter().rposition(|&s| s <= lba).unwrap();
            let t = &self.0[k];
            assert!(lba + n <= self.1[k] + t.sectors, "a read across tracks");
            let mut f = std::fs::File::open(&t.file).map_err(|e| e.to_string())?;
            f.seek(SeekFrom::Start(t.start + (lba - self.1[k]) as u64 * SECTOR))
                .map_err(|e| e.to_string())?;
            f.read_exact(buf).map_err(|e| e.to_string())
        }
    }

    /// The music from a drive (here a disc made of the image's tracks) as from the image: the
    /// same tracks.txt, every track's sound the image's (needs the player's files in game_files).
    #[test]
    #[ignore]
    fn disc_as_image() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../game_files");
        let cue = find_cue(&root, 0).unwrap();
        let tracks = parse_cue(&cue);
        let starts = tracks
            .iter()
            .scan(0, |at, t| {
                let s = *at;
                *at += t.sectors;
                Some(s)
            })
            .collect();
        let out = std::env::temp_dir().join("recomp_disc_as_image");
        let _ = std::fs::remove_dir_all(&out);
        let mut disc = CueDisc(parse_cue(&cue), starts);
        from_disc(&mut disc, &out, &|_| {}).unwrap();
        let image = std::env::temp_dir().join("recomp_disc_as_image_cue");
        if !done(&image) {
            extract(&cue, &image, &|_| {}).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(out.join(LIST)).unwrap(),
            std::fs::read_to_string(image.join(LIST)).unwrap()
        );
        for (k, t) in tracks.iter().enumerate().filter(|(_, t)| t.audio) {
            let n = k as u32 + 1;
            assert_eq!(
                decode(&out, n, t.sectors).unwrap(),
                decode(&image, n, t.sectors).unwrap(),
                "track {n}"
            );
        }
        let _ = std::fs::remove_dir_all(&out);
        let _ = std::fs::remove_dir_all(&image);
    }
}
