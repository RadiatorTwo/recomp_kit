//! Reading files from a CD image: ISO 9660 with Joliet names when there are, or UDF (images
//! made without ISO 9660, as one of the German CD), in an `.iso` (2048 bytes a sector) or a raw
//! `.bin`, `.img` or `.mdf` (2352 bytes a sector, mode 1 or mode 2 form 1; 2448 with the
//! subchannel after each sector, as Alcohol and CloneCD can write).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// A file or folder on the image.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    /// ISO 9660: the first sector of its data; UDF: the sector of its file entry
    sector: u32,
    pub size: u32,
}

pub struct Iso {
    /// bytes copied so far, and who hears of them after each file
    pub copied: u64,
    pub progress: Option<Box<dyn FnMut(u64) + Send>>,
    file: File,
    /// where the image is (each `IsoFile` opens it again: a place of its own to read at)
    path: PathBuf,
    /// bytes a sector in the file, and where its 2048 data bytes start
    sector_size: u64,
    data_at: u64,
    joliet: bool,
    /// UDF: the sector its partition starts at
    udf: Option<u32>,
    root: Entry,
    /// the volume's label (ISO 9660)
    label: String,
}

/// The layouts an image can have: (sector size, data offset).
const LAYOUTS: [(u64, u64); 5] = [(2048, 0), (2352, 16), (2352, 24), (2448, 16), (2448, 24)];

impl Iso {
    /// Open a CD image; None when the file is none.
    pub fn open(path: &Path) -> Option<Iso> {
        let file = File::open(path).ok()?;
        for (sector_size, data_at) in LAYOUTS {
            let mut iso = Iso {
                copied: 0,
                progress: None,
                file: file.try_clone().ok()?,
                path: path.to_path_buf(),
                sector_size,
                data_at,
                joliet: false,
                udf: None,
                root: Entry::default(),
                label: String::new(),
            };
            if iso.descriptors().is_some() || iso.udf_descriptors().is_some() {
                return Some(iso);
            }
        }
        None
    }

    /// The volume descriptors from sector 16: the root folder of the primary one, or of the
    /// Joliet one (UCS-2 names) when there is one.
    fn descriptors(&mut self) -> Option<()> {
        let mut found = false;
        for s in 16..64 {
            let d = self.sector(s).ok()?;
            if &d[1..6] != b"CD001" {
                return None;
            }
            match d[0] {
                1 if !found => {
                    self.label = d[40..72]
                        .iter()
                        .map(|&b| b as char)
                        .collect::<String>()
                        .trim_end_matches([' ', '\0'])
                        .to_string();
                    self.root = record(&d[156..], false)?;
                    found = true;
                }
                // Joliet: a supplementary descriptor with the escape sequence %/@, %/C or %/E
                2 if d[88] == b'%' && d[89] == b'/' && b"@CE".contains(&d[90]) => {
                    self.root = record(&d[156..], true)?;
                    self.joliet = true;
                }
                0xff => break,
                _ => {}
            }
        }
        found.then_some(())
    }

    /// UDF (ECMA-167): the anchor at sector 256, the volume descriptors it points to (the
    /// partition's start, the file set's place), the file set's root folder.
    fn udf_descriptors(&mut self) -> Option<()> {
        let anchor = self.sector(256).ok()?;
        if tag(&anchor) != 2 {
            return None;
        }
        let (len, at) = (le32(&anchor, 16), le32(&anchor, 20));
        let (mut start, mut fileset) = (None, None);
        for s in at..at + len.div_ceil(2048) {
            let d = self.sector(s).ok()?;
            match tag(&d) {
                5 => start = Some(le32(&d, 188)),
                6 if le32(&d, 212) == 2048 => fileset = Some(le32(&d, 252)),
                8 => break,
                _ => {}
            }
        }
        let start = start?;
        let fsd = self.sector(start + fileset?).ok()?;
        if tag(&fsd) != 256 {
            return None;
        }
        self.udf = Some(start);
        let root = start + le32(&fsd, 404);
        let size = self.udf_entry(root).ok()?.0;
        self.root = Entry {
            name: String::new(),
            dir: true,
            sector: root,
            size,
        };
        Some(())
    }

    /// A UDF file entry: its length and where its data is: (sector, bytes) extents, or the
    /// data itself when it is in the entry.
    fn udf_entry(&mut self, n: u32) -> std::io::Result<(u32, Result<Vec<(u32, u32)>, Vec<u8>>)> {
        let d = self.sector(n)?;
        let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "bad UDF file entry");
        // (extended) file entry: lengths of the extended attributes and allocation descriptors
        let (ea, ad) = match tag(&d) {
            261 => (le32(&d, 168), 176),
            266 => (le32(&d, 208), 216),
            _ => return Err(bad()),
        };
        let lad = le32(&d, ad - 4) as usize;
        let size = le32(&d, 56);
        let from = ad + ea as usize;
        let ads = d.get(from..from + lad).ok_or_else(bad)?;
        let start = self.udf.unwrap_or(0);
        // short or long allocation descriptors (length, block in the partition), or the data
        let extents = match le16(&d, 34) & 7 {
            0 => ads
                .chunks_exact(8)
                .map(|a| (start + le32(a, 4), le32(a, 0) & 0x3fff_ffff))
                .collect(),
            1 => ads
                .chunks_exact(16)
                .map(|a| (start + le32(a, 4), le32(a, 0) & 0x3fff_ffff))
                .collect(),
            3 => return Ok((size, Err(ads.to_vec()))),
            _ => return Err(bad()),
        };
        Ok((size, Ok(extents)))
    }

    /// The entries of a UDF folder: its file identifier descriptors.
    fn udf_list(&mut self, dir: &Entry) -> std::io::Result<Vec<Entry>> {
        let mut data = Vec::new();
        self.copy(dir, &mut data)?;
        let mut out = Vec::new();
        let mut at = 0;
        while at + 38 <= data.len() && tag(&data[at..]) == 257 {
            let fid = &data[at..];
            let (kind, lfi, liu) = (fid[18], fid[19] as usize, le16(fid, 36) as usize);
            let name = fid
                .get(38 + liu..38 + liu + lfi)
                .map(dstring)
                .unwrap_or_default();
            at += (38 + liu + lfi + 3) & !3;
            // deleted, or the parent folder
            if kind & (4 | 8) != 0 || name.is_empty() {
                continue;
            }
            let sector = self.udf.unwrap_or(0) + le32(fid, 24);
            let size = self.udf_entry(sector)?.0;
            out.push(Entry {
                name,
                dir: kind & 2 != 0,
                sector,
                size,
            });
        }
        Ok(out)
    }

    fn sector(&mut self, n: u32) -> std::io::Result<[u8; 2048]> {
        let mut b = [0u8; 2048];
        self.file
            .seek(SeekFrom::Start(n as u64 * self.sector_size + self.data_at))?;
        self.file.read_exact(&mut b)?;
        Ok(b)
    }

    /// The volume's label (ISO 9660: the primary descriptor's, without the padding; UDF: "").
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn root(&self) -> Entry {
        self.root.clone()
    }

    /// The entries of a folder.
    pub fn list(&mut self, dir: &Entry) -> std::io::Result<Vec<Entry>> {
        if self.udf.is_some() {
            return self.udf_list(dir);
        }
        let mut out = Vec::new();
        for k in 0..dir.size.div_ceil(2048) {
            let d = self.sector(dir.sector + k)?;
            let mut at = 0;
            // records do not cross sectors; a length of 0 ends the sector's
            while at < 2048 && d[at] != 0 {
                let len = d[at] as usize;
                if let Some(e) =
                    record(&d[at..(at + len).min(2048)], self.joliet).filter(|e| !e.name.is_empty())
                {
                    out.push(e);
                }
                at += len;
            }
        }
        Ok(out)
    }

    /// The entry called `name` (any case) in `dir`.
    pub fn get(&mut self, dir: &Entry, name: &str) -> Option<Entry> {
        self.list(dir)
            .ok()?
            .into_iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
    }

    /// The first file called `name` in `dir` or below, with its folder.
    pub fn find(&mut self, dir: &Entry, name: &str, depth: u32) -> Option<(Entry, Entry)> {
        let list = self.list(dir).ok()?;
        if let Some(e) = list
            .iter()
            .find(|e| !e.dir && e.name.eq_ignore_ascii_case(name))
        {
            return Some((dir.clone(), e.clone()));
        }
        if depth == 0 {
            return None;
        }
        list.iter()
            .filter(|e| e.dir)
            .find_map(|d| self.find(d, name, depth - 1))
    }

    /// A file of the image opened for reading at any place.
    pub fn open_file(&mut self, f: &Entry) -> std::io::Result<IsoFile> {
        let (extents, inline) = if self.udf.is_none() {
            (vec![(f.sector, f.size)], Vec::new())
        } else {
            match self.udf_entry(f.sector)?.1 {
                Ok(e) => (e, Vec::new()),
                Err(data) => (Vec::new(), data),
            }
        };
        // the extents by their place in the file, cut at the file's size
        let mut runs = Vec::new();
        let mut at = 0u64;
        for (sector, len) in extents {
            let len = (len as u64).min(f.size as u64 - at.min(f.size as u64));
            if len != 0 {
                runs.push((at, sector, len));
                at += len;
            }
        }
        let size = if runs.is_empty() { inline.len().min(f.size as usize) as u64 } else { at };
        Ok(IsoFile {
            file: File::open(&self.path)?,
            sector_size: self.sector_size,
            data_at: self.data_at,
            runs,
            inline,
            size,
            pos: 0,
        })
    }

    /// Copy a file's contents to `out`.
    pub fn read(&mut self, f: &Entry, out: &mut impl Write) -> std::io::Result<()> {
        self.copy(f, out)?;
        self.copied += f.size as u64;
        let copied = self.copied;
        if let Some(p) = &mut self.progress {
            p(copied);
        }
        Ok(())
    }

    /// The bytes of the files in a folder and below.
    pub fn size(&mut self, dir: &Entry) -> std::io::Result<u64> {
        let mut n = 0;
        for e in self.list(dir)? {
            n += if e.dir { self.size(&e)? } else { e.size as u64 };
        }
        Ok(n)
    }

    fn copy(&mut self, f: &Entry, out: &mut impl Write) -> std::io::Result<()> {
        if self.udf.is_none() {
            return self.copy_run(f.sector, f.size, out);
        }
        let extents = match self.udf_entry(f.sector)?.1 {
            Ok(e) => e,
            Err(data) => return out.write_all(&data[..data.len().min(f.size as usize)]),
        };
        let mut left = f.size;
        for (sector, len) in extents {
            let n = len.min(left);
            self.copy_run(sector, n, out)?;
            left -= n;
        }
        Ok(())
    }

    /// `size` bytes from sector `first` on.
    fn copy_run(&mut self, first: u32, size: u32, out: &mut impl Write) -> std::io::Result<()> {
        if self.sector_size == 2048 {
            self.file.seek(SeekFrom::Start(first as u64 * 2048))?;
            std::io::copy(&mut (&mut self.file).take(size as u64), out)?;
            return Ok(());
        }
        let mut left = size as usize;
        for k in 0.. {
            if left == 0 {
                break;
            }
            let d = self.sector(first + k)?;
            let n = left.min(2048);
            out.write_all(&d[..n])?;
            left -= n;
        }
        Ok(())
    }

    /// Copy a folder with everything in it to `to`.
    pub fn extract(&mut self, dir: &Entry, to: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(to)?;
        for e in self.list(dir)? {
            let p = to.join(&e.name);
            if e.dir {
                self.extract(&e, &p)?;
            } else {
                self.read(&e, &mut std::io::BufWriter::new(File::create(&p)?))?;
            }
        }
        Ok(())
    }
}

/// A file inside an image, read where it lies (`Iso::open_file`). It has the image open on
/// its own: two of them never move each other's place.
pub struct IsoFile {
    file: File,
    sector_size: u64,
    data_at: u64,
    /// its data: (place in the file, first sector, bytes), in the file's order
    runs: Vec<(u64, u32, u64)>,
    /// UDF: a small file's data kept in its file entry (then there are no runs)
    inline: Vec<u8>,
    size: u64,
    pos: u64,
}

impl IsoFile {
    /// The file's length in bytes.
    pub fn len(&self) -> u64 {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }
}

impl Read for IsoFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        if self.runs.is_empty() {
            let from = &self.inline[self.pos as usize..self.size as usize];
            let n = from.len().min(buf.len());
            buf[..n].copy_from_slice(&from[..n]);
            self.pos += n as u64;
            return Ok(n);
        }
        let Some(&(start, sector, len)) = self
            .runs
            .iter()
            .find(|&&(start, _, len)| self.pos < start + len)
        else {
            return Ok(0);
        };
        let off = self.pos - start;
        let left = (len - off).min(buf.len() as u64);
        let n = if self.sector_size == 2048 {
            // plain sectors: the run lies in the image in one piece
            self.file
                .seek(SeekFrom::Start(sector as u64 * 2048 + off))?;
            self.file.read(&mut buf[..left as usize])?
        } else {
            // raw sectors: as much as the sector at this place still holds
            let (s, o) = (sector as u64 + off / 2048, off % 2048);
            let n = left.min(2048 - o) as usize;
            self.file
                .seek(SeekFrom::Start(s * self.sector_size + self.data_at + o))?;
            self.file.read_exact(&mut buf[..n])?;
            n
        };
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for IsoFile {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
        };
        match pos {
            Some(p) => {
                self.pos = p;
                Ok(p)
            }
            None => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "a place before the file's start",
            )),
        }
    }
}

impl Default for Entry {
    fn default() -> Self {
        Entry {
            name: String::new(),
            dir: true,
            sector: 0,
            size: 0,
        }
    }
}

fn le16(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}

fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}

/// A UDF descriptor's tag identifier.
fn tag(d: &[u8]) -> u16 {
    if d.len() < 16 { 0 } else { le16(d, 0) }
}

/// A UDF name: 8 bits a character or UTF-16 (big-endian), after a byte that says which.
fn dstring(d: &[u8]) -> String {
    match d.split_first() {
        Some((8, rest)) => rest.iter().map(|&b| b as char).collect(),
        Some((16, rest)) => String::from_utf16_lossy(
            &rest
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        ),
        _ => String::new(),
    }
}

/// A directory record (no name: a folder's own and its parent's).
fn record(r: &[u8], joliet: bool) -> Option<Entry> {
    if r.len() < 34 {
        return None;
    }
    let n = r[32] as usize;
    let raw = r.get(33..33 + n)?;
    let dir = r[25] & 2 != 0;
    let entry = |name| Entry {
        name,
        dir,
        sector: u32::from_le_bytes(r[2..6].try_into().unwrap()),
        size: u32::from_le_bytes(r[10..14].try_into().unwrap()),
    };
    if n == 1 && raw[0] <= 1 {
        // a folder's records for itself and its parent (and the root's in a volume descriptor)
        return Some(entry(String::new()));
    }
    let mut name = if joliet {
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        raw.iter().map(|&b| b as char).collect()
    };
    // version numbers (";1") and the dot of names without an extension
    if let Some(k) = name.find(';') {
        name.truncate(k);
    }
    if !dir && name.ends_with('.') {
        name.pop();
    }
    Some(entry(name))
}

/// For tests here and of the file layer: a plain image with one file, A.BIN.
#[cfg(test)]
pub(crate) fn test_image(data: &[u8]) -> Vec<u8> {
    tests::image(data, (2048, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory record: `name` at `sector` with `size` bytes.
    fn rec(name: &[u8], sector: u32, size: u32, dir: bool) -> Vec<u8> {
        let mut r = vec![0u8; 33 + name.len() + (name.len() + 1) % 2];
        r[0] = r.len() as u8;
        r[2..6].copy_from_slice(&sector.to_le_bytes());
        r[10..14].copy_from_slice(&size.to_le_bytes());
        r[25] = if dir { 2 } else { 0 };
        r[32] = name.len() as u8;
        r[33..33 + name.len()].copy_from_slice(name);
        r
    }

    /// An ISO 9660 image with one file, A.BIN, holding `data`, in the layout
    /// (bytes a sector, where the data bytes start); the file's sectors are 19 on.
    pub(super) fn image(data: &[u8], (sector_size, data_at): (u64, u64)) -> Vec<u8> {
        let mut sectors = vec![[0u8; 2048]; 19];
        let pvd = &mut sectors[16];
        pvd[0] = 1;
        pvd[1..6].copy_from_slice(b"CD001");
        pvd[40..44].copy_from_slice(b"TEST");
        let root = rec(&[0], 18, 2048, true);
        pvd[156..156 + root.len()].copy_from_slice(&root);
        sectors[17][0] = 0xff;
        sectors[17][1..6].copy_from_slice(b"CD001");
        let mut dir = rec(&[0], 18, 2048, true);
        dir.extend(rec(&[1], 18, 2048, true));
        dir.extend(rec(b"A.BIN;1", 19, data.len() as u32, false));
        sectors[18][..dir.len()].copy_from_slice(&dir);
        for chunk in data.chunks(2048) {
            let mut s = [0u8; 2048];
            s[..chunk.len()].copy_from_slice(chunk);
            sectors.push(s);
        }
        let mut out = Vec::new();
        for s in sectors {
            let mut raw = vec![0xeeu8; sector_size as usize];
            raw[data_at as usize..data_at as usize + 2048].copy_from_slice(&s);
            out.extend(raw);
        }
        out
    }

    #[test]
    fn a_file_in_an_image_is_read_at_any_place() {
        let data: Vec<u8> = (0..5000u32).map(|k| (k * 7 + k / 251) as u8).collect();
        for (n, layout) in [(2048, 0), (2352, 16), (2352, 24), (2448, 16)].into_iter().enumerate() {
            let path = std::env::temp_dir().join(format!("iso-test-{}-{n}.bin", std::process::id()));
            std::fs::write(&path, image(&data, layout)).unwrap();
            let mut iso = Iso::open(&path).expect("the image opens");
            assert_eq!(iso.label(), "TEST");
            let e = iso.get(&iso.root(), "a.bin").expect("the file is found");
            let mut whole = Vec::new();
            iso.read(&e, &mut whole).unwrap();
            assert_eq!(whole, data, "{layout:?}");

            let mut f = iso.open_file(&e).unwrap();
            assert_eq!(f.len(), 5000);
            let mut all = Vec::new();
            f.read_to_end(&mut all).unwrap();
            assert_eq!(all, data, "{layout:?}");
            // the start, across a sector's end, the last bytes, past the end
            for (at, len) in [(0u64, 10usize), (2040, 20), (2048, 2048), (4090, 100), (4999, 5), (5000, 3), (9000, 3)] {
                assert_eq!(f.seek(SeekFrom::Start(at)).unwrap(), at);
                let mut got = vec![0u8; len];
                let mut n = 0;
                while n < len {
                    match f.read(&mut got[n..]).unwrap() {
                        0 => break,
                        k => n += k,
                    }
                }
                let want = &data[(at as usize).min(5000)..(at as usize + len).min(5000).max((at as usize).min(5000))];
                assert_eq!(&got[..n], want, "{layout:?} at {at}");
            }
            assert_eq!(f.seek(SeekFrom::End(-4)).unwrap(), 4996);
            assert_eq!(f.seek(SeekFrom::Current(2)).unwrap(), 4998);
            assert!(f.seek(SeekFrom::Current(-6000)).is_err());

            // two files opened from one image keep their own places
            let mut g = iso.open_file(&e).unwrap();
            f.seek(SeekFrom::Start(100)).unwrap();
            g.seek(SeekFrom::Start(3000)).unwrap();
            let (mut a, mut b) = ([0u8; 4], [0u8; 4]);
            f.read_exact(&mut a).unwrap();
            g.read_exact(&mut b).unwrap();
            f.read_exact(&mut a).unwrap();
            assert_eq!((&a[..], &b[..]), (&data[104..108], &data[3000..3004]));
            drop((iso, f, g));
            let _ = std::fs::remove_file(&path);
        }
    }
}
