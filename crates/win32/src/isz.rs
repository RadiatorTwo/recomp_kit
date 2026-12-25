//! InstallShield 3 archives (`data.z`, beside `setup.ins`): a game's files as its installer
//! of 1996/97 keeps them, each packed with PKWARE's Data Compression Library ("implode").
//! `Archive::parse` reads the list of files, `Archive::unpack` gives one of them.
//!
//! The archive (little endian): the magic `13 5D 65 8C`, the number of files at 0x0c, the
//! place of the directory at 0x29, the number of folders at 0x31. The directory: an entry for
//! each folder (its number of files, the entry's length, the name's length, the name), then an
//! entry for each file, folder by folder (`file_entry`).

/// A file of the archive: its folder ("" for the top, "program"), name and sizes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub folder: String,
    pub name: String,
    /// unpacked
    pub size: u32,
    pub packed: u32,
    /// of its packed bytes in the archive
    pub offset: u32,
}

pub struct Archive {
    pub files: Vec<File>,
}

const MAGIC: [u8; 4] = [0x13, 0x5d, 0x65, 0x8c];

fn le16(b: &[u8], at: usize) -> Result<usize, String> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]) as usize)
        .ok_or_else(|| "the archive ends early".to_string())
}

fn le32(b: &[u8], at: usize) -> Result<u32, String> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| "the archive ends early".to_string())
}

fn name(b: &[u8], at: usize, len: usize) -> Result<String, String> {
    b.get(at..at + len)
        .map(|s| s.iter().map(|&c| c as char).collect())
        .ok_or_else(|| "the archive ends early".to_string())
}

impl Archive {
    pub fn parse(z: &[u8]) -> Result<Archive, String> {
        if z.get(..4) != Some(&MAGIC) {
            return Err("not an InstallShield 3 archive".into());
        }
        let count = le16(z, 0x0c)?;
        let mut at = le32(z, 0x29)? as usize;
        let folders = le16(z, 0x31)?;
        let mut dirs = Vec::new();
        for _ in 0..folders {
            let (files, len, n) = (le16(z, at)?, le16(z, at + 2)?, le16(z, at + 4)?);
            dirs.push((name(z, at + 6, n)?, files));
            if len == 0 {
                return Err("the archive's directory is damaged".into());
            }
            at += len;
        }
        let mut files = Vec::new();
        for (folder, n) in dirs {
            for _ in 0..n {
                let (f, len) = file_entry(z, at, &folder)?;
                if f.offset as u64 + f.packed as u64 > z.len() as u64 {
                    return Err(format!("{}: its data lie past the archive's end", f.name));
                }
                files.push(f);
                at += len;
            }
        }
        if files.len() != count {
            return Err("the archive's directory is damaged".into());
        }
        Ok(Archive { files })
    }

    /// `f`'s contents, checked against its size.
    pub fn unpack(&self, z: &[u8], f: &File) -> Result<Vec<u8>, String> {
        let packed = z
            .get(f.offset as usize..f.offset as usize + f.packed as usize)
            .ok_or_else(|| format!("{}: its data lie past the archive's end", f.name))?;
        let out = explode(packed, f.size as usize).map_err(|e| format!("{}: {e}", f.name))?;
        if out.len() != f.size as usize {
            return Err(format!(
                "{}: {} bytes unpacked, {} expected",
                f.name,
                out.len(),
                f.size
            ));
        }
        Ok(out)
    }
}

/// A file's entry at `at`: the sizes at 3 and 7, its data's place at 0x0b, the entry's length
/// at 0x17, the name's length at 0x1d and the name. With the entry's length.
fn file_entry(z: &[u8], at: usize, folder: &str) -> Result<(File, usize), String> {
    let len = le16(z, at + 0x17)?;
    let n = *z.get(at + 0x1d).ok_or("the archive ends early")? as usize;
    if len == 0 {
        return Err("the archive's directory is damaged".into());
    }
    // a name is a file's in one folder: nothing that leads out of it
    let name = name(z, at + 0x1e, n)?;
    if name.is_empty() || name == "." || name == ".." || name.contains(['\\', '/', ':']) {
        return Err(format!("the archive holds a file with the name {name:?}"));
    }
    Ok((
        File {
            folder: folder.to_string(),
            name,
            size: le32(z, at + 3)?,
            packed: le32(z, at + 7)?,
            offset: le32(z, at + 0x0b)?,
        },
        len,
    ))
}

/// PKWARE DCL "implode" data unpacked; at most `limit` bytes (more is an error).
pub fn explode(packed: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    let (&coded, &dict) = match packed {
        [a, b, ..] => (a, b),
        _ => return Err("the packed data end early".into()),
    };
    if coded > 1 || !(4..=6).contains(&dict) {
        return Err("not PKWARE DCL data".into());
    }
    let (lit, len, dist) = (Code::new(&LITERALS), Code::new(&LENGTHS), Code::new(&DISTANCES));
    let mut bits = Bits {
        data: &packed[2..],
        at: 0,
        buf: 0,
        count: 0,
    };
    let mut out = Vec::new();
    loop {
        if bits.take(1)? == 0 {
            let b = if coded == 1 {
                lit.decode(&mut bits)? as u8
            } else {
                bits.take(8)? as u8
            };
            if out.len() >= limit {
                return Err("more data than expected".into());
            }
            out.push(b);
            continue;
        }
        let s = len.decode(&mut bits)? as usize;
        let n = BASE[s] as usize + bits.take(EXTRA[s])? as usize;
        if n == 519 {
            return Ok(out);
        }
        // two bytes are copied from near by: two low bits of the distance, else the
        // dictionary's
        let low = if n == 2 { 2 } else { dict as u32 };
        let d = ((dist.decode(&mut bits)? as usize) << low) + bits.take(low)? as usize + 1;
        if d > out.len() {
            return Err("a copy from before the data's start".into());
        }
        if out.len() + n > limit {
            return Err("more data than expected".into());
        }
        for _ in 0..n {
            out.push(out[out.len() - d]);
        }
    }
}

/// The packed bytes, read from each byte's low bit on.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    buf: u32,
    count: u32,
}

impl Bits<'_> {
    fn take(&mut self, n: u32) -> Result<u32, String> {
        while self.count < n {
            let b = *self.data.get(self.at).ok_or("the packed data end early")?;
            self.buf |= (b as u32) << self.count;
            self.at += 1;
            self.count += 8;
        }
        let v = self.buf & ((1 << n) - 1);
        self.buf >>= n;
        self.count -= n;
        Ok(v)
    }
}

/// A canonical Huffman code: how many codes each length has, and the symbols in the codes'
/// order. The data hold each code with its bits inverted.
struct Code {
    count: [u16; 16],
    symbol: Vec<u16>,
}

impl Code {
    /// From the lengths as PKWARE's tables give them: a byte for a run of symbols, the length
    /// in its low four bits, the run's length less one above.
    fn new(runs: &[u8]) -> Code {
        let lengths: Vec<usize> = runs
            .iter()
            .flat_map(|&r| std::iter::repeat_n((r & 15) as usize, (r >> 4) as usize + 1))
            .collect();
        let mut count = [0u16; 16];
        for &l in &lengths {
            count[l] += 1;
        }
        let mut at = [0usize; 16];
        for l in 1..16 {
            at[l] = at[l - 1] + count[l - 1] as usize;
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (s, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbol[at[l]] = s as u16;
                at[l] += 1;
            }
        }
        Code { count, symbol }
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16, String> {
        let (mut code, mut first, mut index) = (0u32, 0u32, 0u32);
        for len in 1..16 {
            code |= bits.take(1)? ^ 1;
            let count = self.count[len] as u32;
            if code < first + count {
                return Ok(self.symbol[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("the packed data are damaged".into())
    }
}

/// The code lengths of the literals, of the lengths and of the distances (`Code::new`).
const LITERALS: [u8; 98] = [
    11, 124, 8, 7, 28, 7, 188, 13, 76, 4, 10, 8, 12, 10, 12, 10, 8, 23, 8, 9, 7, 6, 7, 8, 7, 6, 55,
    8, 23, 24, 12, 11, 7, 9, 11, 12, 6, 7, 22, 5, 7, 24, 6, 11, 9, 6, 7, 22, 7, 11, 38, 7, 9, 8,
    25, 11, 8, 11, 9, 12, 8, 12, 5, 38, 5, 38, 5, 11, 7, 5, 6, 21, 6, 10, 53, 8, 7, 24, 10, 27, 44,
    253, 253, 253, 252, 252, 252, 13, 12, 45, 12, 45, 12, 61, 12, 45, 44, 173,
];
const LENGTHS: [u8; 6] = [2, 35, 36, 53, 38, 23];
const DISTANCES: [u8; 7] = [2, 20, 53, 230, 247, 151, 248];
/// A length symbol's first length and how many more bits follow.
const BASE: [u16; 16] = [3, 2, 4, 5, 6, 7, 8, 9, 10, 12, 16, 24, 40, 72, 136, 264];
const EXTRA: [u32; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];

#[cfg(test)]
mod tests {
    use super::*;

    /// the example of zlib's contrib/blast: "AIAIAIAIAIAIA"
    const BLAST: [u8; 8] = [0x00, 0x04, 0x82, 0x24, 0x25, 0x8f, 0x80, 0x7f];

    #[test]
    fn explode_blast_example() {
        assert_eq!(explode(&BLAST, 100).unwrap(), b"AIAIAIAIAIAIA");
    }

    #[test]
    fn explode_rejects_bad_input() {
        assert!(explode(&[], 100).is_err());
        // dictionary bits
        assert!(explode(&[0x00, 0x09, 0xff], 100).is_err());
        // ends early
        assert!(explode(&BLAST[..5], 100).is_err());
        // over the limit
        assert!(explode(&BLAST, 5).is_err());
        // a copy from before the start of the output
        assert!(explode(&[0x00, 0x04, 0x03, 0x00, 0x00, 0x00], 100).is_err());
    }

    /// An archive of `folders`: (name, files as (name, unpacked size, packed bytes)).
    fn build(folders: &[(&str, &[(&str, u32, &[u8])])]) -> Vec<u8> {
        let mut z = vec![0u8; 255];
        z[..4].copy_from_slice(&MAGIC);
        let mut entries = Vec::new();
        let mut count = 0u16;
        for (folder, files) in folders {
            let mut e = Vec::new();
            e.extend((files.len() as u16).to_le_bytes());
            e.extend((6 + folder.len() as u16).to_le_bytes());
            e.extend((folder.len() as u16).to_le_bytes());
            e.extend(folder.bytes());
            entries.push(e);
        }
        for (_, files) in folders {
            for (name, size, packed) in *files {
                let mut e = vec![0u8; 0x1e];
                e[3..7].copy_from_slice(&size.to_le_bytes());
                e[7..11].copy_from_slice(&(packed.len() as u32).to_le_bytes());
                e[0x0b..0x0f].copy_from_slice(&(z.len() as u32).to_le_bytes());
                e[0x17..0x19].copy_from_slice(&(0x1e + name.len() as u16).to_le_bytes());
                e[0x1d] = name.len() as u8;
                e.extend(name.bytes());
                entries.push(e);
                z.extend(*packed);
                count += 1;
            }
        }
        let toc = z.len() as u32;
        z[0x0c..0x0e].copy_from_slice(&count.to_le_bytes());
        z[0x29..0x2d].copy_from_slice(&toc.to_le_bytes());
        z[0x31..0x33].copy_from_slice(&(folders.len() as u16).to_le_bytes());
        z.extend(entries.concat());
        z
    }

    #[test]
    fn parse_built_archive() {
        // "Hi" with raw literals: 0 'H' 0 'I'... as bits is not needed: the blast example twice
        let z = build(&[
            ("", &[("VERSION.INF", 13, &BLAST)]),
            ("program", &[("GAME.EXE", 13, &BLAST)]),
        ]);
        let a = Archive::parse(&z).unwrap();
        assert_eq!(a.files.len(), 2);
        assert_eq!((a.files[0].folder.as_str(), a.files[0].name.as_str()), ("", "VERSION.INF"));
        assert_eq!((a.files[1].folder.as_str(), a.files[1].name.as_str()), ("program", "GAME.EXE"));
        assert_eq!((a.files[1].size, a.files[1].packed, a.files[1].offset), (13, 8, 263));
        assert_eq!(a.unpack(&z, &a.files[1]).unwrap(), b"AIAIAIAIAIAIA");
    }

    #[test]
    fn parse_rejects_names_that_leave_the_folder() {
        for name in ["..\\..\\x.dll", "a/b", "C:x", "..", ""] {
            let z = build(&[("", &[(name, 13, &BLAST)])]);
            assert!(Archive::parse(&z).is_err(), "{name:?}");
        }
        // a dot in a name is fine
        let z = build(&[("", &[("DISK.1", 13, &BLAST)])]);
        assert!(Archive::parse(&z).is_ok());
    }

    #[test]
    fn unpack_checks_the_size() {
        let z = build(&[("", &[("A", 12, &BLAST)])]);
        let a = Archive::parse(&z).unwrap();
        assert!(a.unpack(&z, &a.files[0]).is_err());
    }

    #[test]
    fn parse_rejects_bad_archives() {
        assert!(Archive::parse(b"not an archive").is_err());
        let good = build(&[("", &[("A", 13, &BLAST)])]);
        // the directory past the end
        let mut z = good.clone();
        z[0x29..0x2d].copy_from_slice(&0x7fff_ffffu32.to_le_bytes());
        assert!(Archive::parse(&z).is_err());
        // a file's data past the end
        let mut z = good.clone();
        let entry = u32::from_le_bytes(z[0x29..0x2d].try_into().unwrap()) as usize + 6;
        z[entry + 7..entry + 11].copy_from_slice(&0x1000u32.to_le_bytes());
        assert!(Archive::parse(&z).is_err());
        // cut off inside the directory
        assert!(Archive::parse(&good[..good.len() - 1]).is_err());
    }
}
