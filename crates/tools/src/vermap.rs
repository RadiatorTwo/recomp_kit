//! Builds the address map from the reference EXE to another version of it (Future Cop's German
//! one is the same code linked again: functions and data moved by a few bytes):
//!   rtools vermap <reference exe> <other exe> <functions.json> > data/map-<name>.txt
//! Both .text sections are decoded from start to end and the instructions compared with the
//! addresses in them masked out; equal runs give the code's moves, the addresses that matched
//! instructions use give the data's. Only addresses are written, nothing of either EXE.
use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction};
use recomp::image::Image;
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) struct Ins {
    pub ip: u32,
    pub len: u32,
    pub key: u64,
    /// absolute addresses in the instruction (displacement, immediate) and a branch target
    pub addrs: Vec<u32>,
    /// a thunk: `jmp [slot]` of an import
    pub thunk: bool,
}

/// The image's address range (set from the reference EXE).
static RANGE: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();

/// Set the image's address range from the reference EXE.
pub(crate) fn set_range(us: &Image) {
    let end = us
        .sections
        .iter()
        .map(|s| s.va + s.vsize.max(s.rsize))
        .max()
        .unwrap_or(us.base);
    let _ = RANGE.set((us.base, end + 0x10000));
}

fn in_image(v: u32) -> bool {
    let (lo, hi) = *RANGE.get().unwrap();
    (lo..hi).contains(&v)
}

fn decode(img: &Image) -> Vec<Ins> {
    // the code section: .text, or Watcom's BEGTEXT / AUTO (the first executable one)
    let t = img
        .sections
        .iter()
        .find(|s| s.name == ".text")
        .or_else(|| img.sections.iter().find(|s| s.exec))
        .unwrap();
    decode_range(img, t.va, t.va + t.vsize)
}

/// The instructions from `lo` to `hi`, decoded straight on, with their keys (the bytes with
/// the addresses in them masked out).
pub(crate) fn decode_range(img: &Image, lo: u32, hi: u32) -> Vec<Ins> {
    let base = lo;
    let bytes = img.read(lo, (hi - lo) as usize).unwrap();
    // an import's slot stands for its name: the two versions' thunks (`jmp [slot]`) and calls
    // through their slots match only for the same function, whatever order their tables have
    let slots: std::collections::HashMap<u32, String> = img
        .imports()
        .into_iter()
        .map(|i| (i.iat, format!("{}!{}", i.dll.to_ascii_lowercase(), i.name)))
        .collect();
    let mut d = Decoder::with_ip(32, &bytes, lo as u64, DecoderOptions::NONE);
    let mut out = Vec::new();
    let mut i = Instruction::default();
    while d.can_decode() {
        d.decode_out(&mut i);
        let off = (i.ip() as u32 - base) as usize;
        let len = i.len();
        let mut b = bytes[off..off + len].to_vec();
        let c = d.get_constant_offsets(&i);
        let mut addrs = Vec::new();
        let mut import = None;
        let mask =
            |o: usize, n: usize, b: &mut Vec<u8>| b[o..o + n].iter_mut().for_each(|x| *x = 0);
        if c.has_displacement() && c.displacement_size() == 4 {
            let o = c.displacement_offset();
            let v = u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
            import = slots.get(&v);
            if in_image(v) {
                addrs.push(v);
                mask(o, 4, &mut b);
            }
        }
        if c.has_immediate() && c.immediate_size() == 4 {
            let o = c.immediate_offset();
            let v = u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
            let branch = matches!(
                i.flow_control(),
                FlowControl::UnconditionalBranch
                    | FlowControl::ConditionalBranch
                    | FlowControl::Call
            );
            if branch {
                addrs.push(i.near_branch32());
                mask(o, 4, &mut b);
            } else if in_image(v) {
                addrs.push(v);
                mask(o, 4, &mut b);
            }
        } else if c.has_immediate()
            && i.is_jcc_short_or_near()
                | i.is_jmp_short()
                | i.is_loop()
                | i.is_loopcc()
                | i.is_jcx_short()
        {
            addrs.push(i.near_branch32());
            mask(c.immediate_offset(), c.immediate_size(), &mut b);
        }
        let thunk = import.is_some() && i.flow_control() == FlowControl::IndirectBranch;
        // FNV-1a of the masked bytes (and the import's name)
        let mut h = 0xcbf29ce484222325u64;
        for x in b
            .into_iter()
            .chain(import.into_iter().flat_map(|n| n.bytes()))
        {
            h = (h ^ x as u64).wrapping_mul(0x100000001b3);
        }
        out.push(Ins {
            ip: i.ip() as u32,
            len: len as u32,
            key: h,
            addrs,
            thunk,
        });
    }
    out
}

pub fn run(a: &[String]) {
    let us = Image::load(Path::new(&a[1])).unwrap();
    let ot = Image::load(Path::new(&a[2])).unwrap();
    let functions = std::fs::read_to_string(&a[3]).expect("functions.json");
    set_range(&us);
    let (u, g) = (decode(&us), decode(&ot));
    eprintln!("{} / {} instructions", u.len(), g.len());

    // align: equal runs, resynchronised on 6 equal instructions within a window (POD's MMX
    // build lost the way with 400: a changed stretch of ~300 instructions)
    const RUN: usize = 6;
    const WIN: usize = 4000;
    let same = |i: usize, j: usize| {
        (0..RUN).all(|k| i + k < u.len() && j + k < g.len() && u[i + k].key == g[j + k].key)
    };
    let mut pairs = Vec::new(); // (us index, other index)
    let (mut i, mut j) = (0, 0);
    let mut skipped = Vec::new();
    let mut subst = Vec::new();
    let show = a.iter().any(|s| s == "--show");
    while i < u.len() && j < g.len() {
        if u[i].key == g[j].key {
            pairs.push((i, j));
            i += 1;
            j += 1;
            continue;
        }
        // smallest total skip that resynchronises
        let mut best = None;
        'o: for s in 1..WIN {
            for di in 0..=s {
                let dj = s - di;
                if same(i + di, j + dj) {
                    best = Some((di, dj));
                    break 'o;
                }
            }
        }
        let Some((di, dj)) = best else {
            eprintln!("lost at {:x} / {:x}", u[i].ip, g[j].ip);
            break;
        };
        if di == dj && (0..di).all(|k| u[i + k].len == g[j + k].len) {
            // the same instructions with other constants: same places
            for k in 0..di {
                subst.push((i + k, j + k));
            }
        } else {
            skipped.push((u[i].ip, di, g[j].ip, dj));
            if show {
                let f = |v: &Vec<Ins>, s: usize, n: usize, img: &Image| {
                    for x in &v[s..s + n] {
                        let b = img.read(x.ip, x.len as usize).unwrap();
                        let mut d = Decoder::with_ip(32, &b, x.ip as u64, DecoderOptions::NONE);
                        eprintln!("    {:x}  {}", x.ip, d.decode());
                    }
                };
                eprintln!("  us:");
                f(&u, i, di, &us);
                eprintln!("  other:");
                f(&g, j, dj, &ot);
            }
        }
        i += di;
        j += dj;
    }

    // code: delta per matched instruction, grouped into runs
    let mut code: BTreeMap<u32, i64> = BTreeMap::new();
    let mut data: BTreeMap<u32, BTreeMap<i64, u32>> = BTreeMap::new();
    let mut bad = 0;
    for &(i, j) in &subst {
        code.insert(u[i].ip, g[j].ip as i64 - u[i].ip as i64);
    }
    for &(i, j) in &pairs {
        let (x, y) = (&u[i], &g[j]);
        code.insert(x.ip, y.ip as i64 - x.ip as i64);
        if x.addrs.len() != y.addrs.len() {
            bad += 1;
            continue;
        }
        for (&p, &q) in x.addrs.iter().zip(&y.addrs) {
            *data
                .entry(p)
                .or_default()
                .entry(q as i64 - p as i64)
                .or_default() += 1;
        }
    }
    // thunks by the import they jump to: their tables' order differs between builds (POD's
    // MMX build), and a run's delta would put a reference thunk on another function's
    let theirs: BTreeMap<u64, u32> = g
        .iter()
        .filter(|x| x.thunk)
        .map(|x| (x.key, x.ip))
        .collect();
    for x in u.iter().filter(|x| x.thunk) {
        match theirs.get(&x.key) {
            Some(&ip) => {
                code.insert(x.ip, ip as i64 - x.ip as i64);
            }
            None => eprintln!("thunk {:x}: its import is not in the other version", x.ip),
        }
    }
    // addresses used by code: each one's most frequent delta (code targets included, as a check)
    let text = us
        .sections
        .iter()
        .find(|s| s.name == ".text")
        .or_else(|| us.sections.iter().find(|s| s.exec))
        .unwrap();
    let (text_start, text_end) = (text.va, text.va + text.vsize);
    let mut conflict = 0;
    let mut refs: BTreeMap<u32, i64> = BTreeMap::new();
    for (&p, ds) in &data {
        let (&d, _) = ds.iter().max_by_key(|e| e.1).unwrap();
        if ds.len() > 1 {
            conflict += 1;
            eprintln!("conflict {p:x}: {ds:?}");
        }
        if p >= text_end {
            refs.insert(p, d);
        } else if let Some(&c) = code.get(&p) {
            if c != d {
                eprintln!("target {p:x}: code {c} ref {d}");
            }
        } else {
            // a target inside a changed stretch, if it is near the matched code around it (a
            // pointer to a function the other version has no more points anywhere)
            let near = code.range(..p).next_back().map(|e| *e.1);
            if near.is_some_and(|n| (n - d).abs() <= 0x100) {
                code.insert(p, d);
            } else {
                eprintln!("dropped target {p:x} {d}");
            }
        }
    }
    // data: a single address with a delta far from both neighbours' is no run
    let list: Vec<(u32, i64)> = refs.iter().map(|(&a, &d)| (a, d)).collect();
    for k in 1..list.len().saturating_sub(1) {
        let (a, d) = list[k];
        if (d - list[k - 1].1).abs() > 0x400 && (d - list[k + 1].1).abs() > 0x400 {
            eprintln!("dropped data {a:x} {d}");
            refs.remove(&a);
        }
    }
    eprintln!(
        "{} matched, {} substituted, {} skips, {bad} mismatched operands, {conflict} conflicts",
        pairs.len(),
        subst.len(),
        skipped.len()
    );
    for (ui, di, gi, dj) in &skipped {
        eprintln!("skip us {ui:x} +{di} / other {gi:x} +{dj}");
    }
    // --check <file>: how each address a port uses (hex numbers anywhere in the file, e.g. its
    // sources without comments) maps: code on a matched instruction, data its code uses with
    // one delta, or only by the run around it (to look at)
    if let Some(p) = a
        .iter()
        .position(|x| x == "--check")
        .and_then(|k| a.get(k + 1))
    {
        let src = std::fs::read_to_string(p).expect("--check file");
        let matched: std::collections::HashSet<u32> =
            pairs.iter().chain(&subst).map(|&(i, _)| u[i].ip).collect();
        let mut seen = std::collections::BTreeSet::new();
        for w in src.split(|c: char| !c.is_ascii_alphanumeric()) {
            let v = w
                .strip_prefix("0x")
                .and_then(|h| u32::from_str_radix(h, 16).ok());
            if let Some(v) = v.filter(|&v| in_image(v) && v >= us.base + 0x1000) {
                seen.insert(v);
            }
        }
        let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
        for &v in &seen {
            let table = if v < text_end { &code } else { &refs };
            let delta = table.range(..=v).next_back().map(|e| *e.1);
            let kind = if (text_start..text_end).contains(&v) {
                if matched.contains(&v) {
                    "code matched"
                } else {
                    "code UNMATCHED"
                }
            } else {
                match data.get(&v) {
                    Some(ds) if ds.len() == 1 => "data referenced",
                    Some(_) => "data CONFLICT",
                    None => "data by run",
                }
            };
            *counts.entry(kind).or_default() += 1;
            let at = delta.map_or("?".into(), |d| format!("{:x}", v as i64 + d));
            println!("check {v:x} -> {at}  {kind}");
        }
        eprintln!("check: {} addresses {counts:?}", seen.len());
        return;
    }

    // functions of the US version the other one has not: their start matched nothing
    let mut runs: BTreeMap<u32, Option<i64>> = code
        .iter()
        .chain(&refs)
        .map(|(&a, &d)| (a, Some(d)))
        .collect();
    #[derive(serde::Deserialize)]
    struct F {
        addr: String,
        size: u32,
    }
    let fs: Vec<F> = serde_json::from_str(&functions).unwrap();
    for f in fs {
        let a = u32::from_str_radix(f.addr.trim_start_matches("0x"), 16).unwrap();
        if code.contains_key(&a) {
            continue;
        }
        // a start in bytes the sweep took for something else: the same instructions at the
        // place the runs give it
        let d = code.range(..a).next_back().map_or(0, |e| *e.1);
        let ops = |img: &Image, at: u32| {
            let b = img.read(at, 32).unwrap_or_default();
            let mut dec = Decoder::with_ip(32, &b, at as u64, DecoderOptions::NONE);
            (0..3)
                .map(|_| {
                    let i = dec.decode();
                    (i.mnemonic(), i.len())
                })
                .collect::<Vec<_>>()
        };
        if ops(&us, a) == ops(&ot, (a as i64 + d) as u32) {
            continue;
        }
        eprintln!("gone: function {a:x} ({} bytes)", f.size);
        let after = code.range(a + f.size..).next().map(|e| *e.1);
        runs.retain(|&x, _| !(a..a + f.size).contains(&x));
        runs.insert(a, None);
        runs.entry(a + f.size).or_insert(after);
    }

    // runs: an address maps with the delta of the last known address at or below it; "-":
    // the other version has nothing there
    println!("# address map (addresses only): <reference address> <delta to this version>,");
    println!("# from the address on until the next line ('-': not in this version). Made by");
    println!("# rtools vermap.");
    let mut last = None;
    for (&a, &d) in &runs {
        if last != Some(d) {
            match d {
                Some(d) => println!("{a:x} {d}"),
                None => println!("{a:x} -"),
            }
            last = Some(d);
        }
    }
}
