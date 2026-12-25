//! The address map to a version that is not the same code linked again (an earlier build:
//! functions in another order, some changed, some new):
//!   rtools vermatch <reference exe> <other exe> [--seeds <file>] [--pairs <file>] > data/map-<name>.txt
//! Functions are found in both EXEs (from the entry point; `--seeds`: more reference addresses,
//! one hexadecimal per line, e.g. the hooked ones, also reported as found or not). Functions
//! whose instructions (addresses masked out) are the same and unique on both sides are pairs;
//! from pairs the addresses their aligned instructions use pair up (called functions, data),
//! which gives more pairs, until nothing new comes. Changed functions are aligned instruction
//! by instruction (longest common subsequence). Only addresses are written.
use crate::vermap::{Ins, decode_range, set_range};
use recomp::discover::Code;
use recomp::image::Image;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

struct Fun {
    lo: u32,
    ins: Vec<Ins>,
    hash: u64,
}

fn funcs(img: &Image, extra: &[u32]) -> Vec<Fun> {
    let mut seeds = vec![(img.entry, "entry".to_string())];
    seeds.extend(extra.iter().map(|&a| (a, format!("seed_{a:x}"))));
    let mut code = Code::new(img);
    recomp::discover::find_functions(&mut code, &seeds)
        .into_iter()
        .map(|(lo, hi, _)| {
            let ins = decode_range(img, lo, hi);
            let mut hash = 0xcbf29ce484222325u64;
            for i in &ins {
                hash = (hash ^ i.key).wrapping_mul(0x100000001b3);
            }
            Fun { lo, ins, hash }
        })
        .collect()
}

/// Pairs of equal instructions (indices), longest common subsequence of the keys.
fn align(a: &[Ins], b: &[Ins]) -> Vec<(usize, usize)> {
    let (n, m) = (a.len(), b.len());
    if n * m > 40_000_000 {
        return Vec::new();
    }
    let mut t = vec![0u16; (n + 1) * (m + 1)];
    let w = m + 1;
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            t[i * w + j] = if a[i].key == b[j].key {
                t[(i + 1) * w + j + 1] + 1
            } else {
                t[(i + 1) * w + j].max(t[i * w + j + 1])
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < n && j < m {
        if a[i].key == b[j].key {
            out.push((i, j));
            i += 1;
            j += 1;
        } else if t[(i + 1) * w + j] >= t[i * w + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// The longest chain of pairs increasing on both sides (sorted by the first).
fn increasing(ps: &[(usize, usize)]) -> Vec<(usize, usize)> {
    // patience: tails[l] = index of the smallest end of a chain of length l + 1
    let mut tails: Vec<usize> = Vec::new();
    let mut prev = vec![usize::MAX; ps.len()];
    for (i, &(_, j)) in ps.iter().enumerate() {
        let l = tails.partition_point(|&t| ps[t].1 < j);
        if l > 0 {
            prev[i] = tails[l - 1];
        }
        if l == tails.len() {
            tails.push(i);
        } else {
            tails[l] = i;
        }
    }
    let mut out = Vec::new();
    let mut i = tails.last().copied().unwrap_or(usize::MAX);
    while i != usize::MAX {
        out.push(ps[i]);
        i = prev[i];
    }
    out.reverse();
    out
}

pub fn run(a: &[String]) {
    let plain: Vec<&String> = {
        let mut v = Vec::new();
        let mut k = 1;
        while k < a.len() {
            if a[k].starts_with("--") {
                k += 2;
            } else {
                v.push(&a[k]);
                k += 1;
            }
        }
        v
    };
    let &[us, ot] = plain.as_slice() else {
        eprintln!("usage: rtools vermatch <reference exe> <other exe> [--seeds <file>]");
        std::process::exit(2);
    };
    let us = Image::load(Path::new(us)).unwrap();
    let ot = Image::load(Path::new(ot)).unwrap();
    let seeds: Vec<u32> = a
        .windows(2)
        .find(|w| w[0] == "--seeds")
        .map(|w| {
            std::fs::read_to_string(&w[1])
                .expect("seeds")
                .lines()
                .filter_map(|l| u32::from_str_radix(l.trim().trim_start_matches("0x"), 16).ok())
                .collect()
        })
        .unwrap_or_default();
    // pairs checked by hand ("<reference> <other> [<length>]", hexadecimal): functions, else
    // addresses (with a length: that many bytes from there, an array)
    let hand: Vec<(u32, u32, u32)> = a
        .windows(2)
        .find(|w| w[0] == "--pairs")
        .map(|w| {
            std::fs::read_to_string(&w[1])
                .expect("pairs")
                .lines()
                .map(|l| l.split('#').next().unwrap().trim())
                .filter(|l| !l.is_empty())
                .map(|l| {
                    let w: Vec<u32> = l
                        .split_whitespace()
                        .map(|x| u32::from_str_radix(x, 16).expect("pairs"))
                        .collect();
                    (w[0], w[1], w.get(2).copied().unwrap_or(1))
                })
                .collect()
        })
        .unwrap_or_default();
    set_range(&us);
    // a pair of functions is looked for on both sides (one called only through a pointer is
    // not found from the entry point)
    let in_code = |img: &Image, a: u32| img.sections.iter().any(|s| s.exec && a >= s.va && a < s.va + s.vsize);
    let mut seeds_u = seeds.clone();
    seeds_u.extend(hand.iter().filter(|h| h.2 == 1 && in_code(&us, h.0)).map(|h| h.0));
    let seeds_o: Vec<u32> = hand
        .iter()
        .filter(|h| h.2 == 1 && in_code(&ot, h.1))
        .map(|h| h.1)
        .collect();
    let (fu, fo) = (funcs(&us, &seeds_u), funcs(&ot, &seeds_o));
    eprintln!("{} / {} functions", fu.len(), fo.len());
    let idx_u: HashMap<u32, usize> = fu.iter().enumerate().map(|(k, f)| (f.lo, k)).collect();
    let idx_o: HashMap<u32, usize> = fo.iter().enumerate().map(|(k, f)| (f.lo, k)).collect();
    let code_end = |img: &Image| {
        let s = img.sections.iter().find(|s| s.exec).unwrap();
        s.va + s.vsize
    };
    let us_end = code_end(&us);

    // unique equal functions
    let mut by_hash: HashMap<u64, (Vec<usize>, Vec<usize>)> = HashMap::new();
    for (k, f) in fu.iter().enumerate() {
        by_hash.entry(f.hash).or_default().0.push(k);
    }
    for (k, f) in fo.iter().enumerate() {
        by_hash.entry(f.hash).or_default().1.push(k);
    }
    let mut pair: Vec<Option<usize>> = vec![None; fu.len()];
    let mut taken = vec![false; fo.len()];
    let mut todo = Vec::new();
    for (x, y) in by_hash.values() {
        if x.len() == 1 && y.len() == 1 && fu[x[0]].ins.len() >= 3 {
            pair[x[0]] = Some(y[0]);
            taken[y[0]] = true;
            todo.push(x[0]);
        }
    }
    let exact = todo.len();
    for &(p, q, _) in &hand {
        if let (Some(&k), Some(&j)) = (idx_u.get(&p), idx_o.get(&q)) {
            if let Some(old) = pair[k] {
                taken[old] = false;
            }
            for x in pair.iter_mut().filter(|x| **x == Some(j)) {
                *x = None;
            }
            pair[k] = Some(j);
            taken[j] = true;
            todo.push(k);
        }
    }

    // propagate: what aligned instructions use; then the gaps between pairs in link order
    let mut code: BTreeMap<u32, i64> = BTreeMap::new();
    let mut data: BTreeMap<u32, BTreeMap<i64, u32>> = BTreeMap::new();
    let mut done = vec![false; fu.len()];
    loop {
        loop {
            let mut votes: HashMap<usize, HashMap<usize, u32>> = HashMap::new();
            while let Some(k) = todo.pop() {
                if std::mem::replace(&mut done[k], true) {
                    continue;
                }
                let j = pair[k].unwrap();
                let (f, g) = (&fu[k], &fo[j]);
                let pairs: Vec<(usize, usize)> = if f.hash == g.hash {
                    (0..f.ins.len()).map(|i| (i, i)).collect()
                } else {
                    align(&f.ins, &g.ins)
                };
                for (i, i2) in pairs {
                    let (x, y) = (&f.ins[i], &g.ins[i2]);
                    code.insert(x.ip, y.ip as i64 - x.ip as i64);
                    if x.addrs.len() != y.addrs.len() {
                        continue;
                    }
                    for (&p, &q) in x.addrs.iter().zip(&y.addrs) {
                        if p >= us_end {
                            *data
                                .entry(p)
                                .or_default()
                                .entry(q as i64 - p as i64)
                                .or_default() += 1;
                        } else if let (Some(&pu), Some(&qo)) = (idx_u.get(&p), idx_o.get(&q)) {
                            if pair[pu].is_none() && !taken[qo] {
                                *votes.entry(pu).or_default().entry(qo).or_default() += 1;
                            }
                        }
                    }
                }
            }
            let mut new = 0;
            for (pu, v) in votes {
                let (&qo, _) = v
                    .iter()
                    .max_by_key(|e| (*e.1, std::cmp::Reverse(*e.0)))
                    .unwrap();
                if pair[pu].is_none() && !taken[qo] {
                    pair[pu] = Some(qo);
                    taken[qo] = true;
                    todo.push(pu);
                    new += 1;
                }
            }
            if new == 0 {
                break;
            }
        }
        // anchors: the longest chain of pairs in the same order on both sides
        let ps: Vec<(usize, usize)> = (0..fu.len())
            .filter_map(|k| pair[k].map(|j| (k, j)))
            .collect();
        let chain = increasing(&ps);
        let mut new = 0;
        let mut bounds = vec![(0usize, 0usize)];
        bounds.extend(chain.iter().map(|&(k, j)| (k + 1, j + 1)));
        let ends: Vec<(usize, usize)> = chain
            .iter()
            .copied()
            .chain(std::iter::once((fu.len(), fo.len())))
            .collect();
        for (&(k0, j0), &(k1, j1)) in bounds.iter().zip(&ends) {
            let xs: Vec<usize> = (k0..k1).filter(|&k| pair[k].is_none()).collect();
            let ys: Vec<usize> = (j0..j1).filter(|&j| !taken[j]).collect();
            if xs.is_empty() || ys.is_empty() || xs.len() * ys.len() > 400 {
                continue;
            }
            // in order, the most similar
            let sim = |k: usize, j: usize| {
                let (f, g) = (&fu[k], &fo[j]);
                let n = f.ins.len() + g.ins.len();
                if n == 0 {
                    return 0.0;
                }
                2.0 * align(&f.ins, &g.ins).len() as f64 / n as f64
            };
            let (n, m) = (xs.len(), ys.len());
            let mut t = vec![0.0f64; (n + 1) * (m + 1)];
            let w = m + 1;
            let mut s = vec![0.0f64; n * m];
            for a in 0..n {
                for b in 0..m {
                    s[a * m + b] = sim(xs[a], ys[b]);
                }
            }
            for a in (0..n).rev() {
                for b in (0..m).rev() {
                    let take = if s[a * m + b] >= 0.5 {
                        t[(a + 1) * w + b + 1] + s[a * m + b]
                    } else {
                        0.0
                    };
                    t[a * w + b] = take.max(t[(a + 1) * w + b]).max(t[a * w + b + 1]);
                }
            }
            let (mut a, mut b) = (0, 0);
            while a < n && b < m {
                if s[a * m + b] >= 0.5 && t[a * w + b] == t[(a + 1) * w + b + 1] + s[a * m + b] {
                    pair[xs[a]] = Some(ys[b]);
                    taken[ys[b]] = true;
                    todo.push(xs[a]);
                    new += 1;
                    a += 1;
                    b += 1;
                } else if t[a * w + b] == t[(a + 1) * w + b] {
                    a += 1;
                } else {
                    b += 1;
                }
            }
        }
        eprintln!(
            "chain {} of {} pairs, {new} more from the gaps",
            chain.len(),
            ps.len()
        );
        if new == 0 {
            break;
        }
    }
    let paired = pair.iter().filter(|p| p.is_some()).count();
    eprintln!("{exact} equal and unique, {paired} paired in all");
    let same = (0..fu.len())
        .filter(|&k| pair[k].is_some_and(|j| fo[j].hash == fu[k].hash))
        .count();
    eprintln!(
        "{same} paired functions the same, {} changed",
        paired - same
    );

    // runs: per function its instructions' deltas, "-" for the unpaired; data by majority
    let mut runs: BTreeMap<u32, Option<i64>> = BTreeMap::new();
    for (k, f) in fu.iter().enumerate() {
        if pair[k].is_none() {
            runs.insert(f.lo, None);
            continue;
        }
        // a function's start is the other's start, whatever its first instructions align with
        let start = fo[pair[k].unwrap()].lo as i64 - f.lo as i64;
        runs.insert(f.lo, Some(start));
        let mut last = Some(start);
        for i in &f.ins {
            if i.ip == f.lo {
                continue;
            }
            if let Some(&d) = code.get(&i.ip) {
                if last != Some(d) {
                    runs.insert(i.ip, Some(d));
                    last = Some(d);
                }
            }
        }
    }
    let mut conflict = 0;
    for (&p, ds) in &data {
        if ds.len() > 1 {
            conflict += 1;
        }
        let (&d, _) = ds.iter().max_by_key(|e| e.1).unwrap();
        runs.insert(p, Some(d));
    }
    eprintln!(
        "{} data addresses ({conflict} with more than one delta)",
        data.len()
    );

    // the pairs by hand win (an address only: its own line, the run after it unchanged)
    for &(p, q, n) in &hand {
        if !idx_u.contains_key(&p) {
            let before = runs.range(..=p + n).next_back().map_or(None, |e| *e.1);
            runs.retain(|&x, _| !(p..p + n).contains(&x));
            runs.insert(p, Some(q as i64 - p as i64));
            runs.entry(p + n).or_insert(before);
        }
    }

    // the seeds (the port's addresses): where they are
    for &s in &seeds {
        let at = match runs.range(..=s).next_back() {
            Some((_, Some(d))) => format!("{:x}", (s as i64 + d) as u32),
            Some((_, None)) => "-".into(),
            None => "?".into(),
        };
        let kind = if s >= us_end {
            if data.contains_key(&s) {
                "data"
            } else {
                "data (near)"
            }
        } else if let Some(&k) = idx_u.get(&s) {
            match pair[k] {
                Some(j) if fo[j].hash == fu[k].hash => "function, same",
                Some(j) => {
                    let n = align(&fu[k].ins, &fo[j].ins).len();
                    Box::leak(
                        format!(
                            "function, changed: {n} of {} / {} instructions the same",
                            fu[k].ins.len(),
                            fo[j].ins.len()
                        )
                        .into_boxed_str(),
                    )
                }
                None => "function, not found",
            }
        } else if code.contains_key(&s) {
            "code"
        } else {
            "code (near)"
        };
        eprintln!("seed {s:x}: {at} {kind}");
    }

    println!("# address map (addresses only): <reference address> <delta to this version>,");
    println!("# from the address on until the next line ('-': not in this version). Made by");
    println!("# rtools vermatch.");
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
