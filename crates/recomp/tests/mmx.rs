//! MMX (and the integer instructions SSE/SSE2 added for MMX registers), checked against the
//! host CPU running the same instruction: every one in its register form, most in their
//! memory form, shifts with immediate and register counts (counts past the lane width
//! included), with random inputs mixed with the lane values that saturate and overflow.
//! Needs no game files.

#![cfg(target_arch = "x86_64")]

mod common;

use common::{Guest, Rng, SCRATCH, Snippet};
use iced_x86::IcedError;
use iced_x86::code_asm::*;
use std::arch::asm;

const A: u32 = SCRATCH;
const B: u32 = SCRATCH + 8;
const OUT: u32 = SCRATCH + 16;
const OUT32: u32 = SCRATCH + 24;

/// mm0 = [A], mm1 = [B] (edx = A)
fn load(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(edx, A)?;
    a.movq(mm0, qword_ptr(edx))?;
    a.movq(mm1, qword_ptr(edx + 8))
}

/// [OUT] = mm0, emms
fn store(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.movq(qword_ptr(edx + 16), mm0)?;
    a.emms()?;
    a.ret()
}

type Host = fn(u64, u64) -> u64;

/// Per instruction: the guest snippet with a register source, one with a memory source, and
/// the host running it.
macro_rules! binary {
    ($($op:ident),* $(,)?) => {
        fn binaries() -> Vec<(&'static str, Snippet, Snippet, Host)> {
            vec![$((
                stringify!($op),
                {
                    fn f(a: &mut CodeAssembler) -> Result<(), IcedError> {
                        load(a)?;
                        a.$op(mm0, mm1)?;
                        store(a)
                    }
                    f as Snippet
                },
                {
                    fn f(a: &mut CodeAssembler) -> Result<(), IcedError> {
                        load(a)?;
                        a.$op(mm0, qword_ptr(edx + 8))?;
                        store(a)
                    }
                    f as Snippet
                },
                {
                    fn h(a: u64, b: u64) -> u64 {
                        let r: u64;
                        unsafe {
                            asm!(
                                "movq mm0, {a}",
                                "movq mm1, {b}",
                                concat!(stringify!($op), " mm0, mm1"),
                                "movq {r}, mm0",
                                "emms",
                                a = in(reg) a,
                                b = in(reg) b,
                                r = lateout(reg) r,
                                out("mm0") _,
                                out("mm1") _,
                            );
                        }
                        r
                    }
                    h as Host
                },
            )),*]
        }
    };
}

binary!(
    paddb, paddw, paddd, paddq, psubb, psubw, psubd, psubq, paddsb, paddsw, paddusb, paddusw,
    psubsb, psubsw, psubusb, psubusw, pmullw, pmulhw, pmulhuw, pmuludq, pmaddwd, pand, pandn, por,
    pxor, pcmpeqb, pcmpeqw, pcmpeqd, pcmpgtb, pcmpgtw, pcmpgtd, packsswb, packssdw, packuswb,
    punpckhbw, punpckhwd, punpckhdq, pavgb, pavgw, pminub, pmaxub, pminsw, pmaxsw, psadbw, psllw,
    pslld, psllq, psrlw, psrld, psrlq, psraw, psrad,
);

/// The low unpacks read 32 bits of memory.
macro_rules! unpack_low {
    ($($op:ident),* $(,)?) => {
        fn unpacks() -> Vec<(&'static str, Snippet, Snippet, Host)> {
            vec![$((
                stringify!($op),
                {
                    fn f(a: &mut CodeAssembler) -> Result<(), IcedError> {
                        load(a)?;
                        a.$op(mm0, mm1)?;
                        store(a)
                    }
                    f as Snippet
                },
                {
                    fn f(a: &mut CodeAssembler) -> Result<(), IcedError> {
                        load(a)?;
                        a.$op(mm0, dword_ptr(edx + 8))?;
                        store(a)
                    }
                    f as Snippet
                },
                {
                    fn h(a: u64, b: u64) -> u64 {
                        let r: u64;
                        unsafe {
                            asm!(
                                "movq mm0, {a}",
                                "movq mm1, {b}",
                                concat!(stringify!($op), " mm0, mm1"),
                                "movq {r}, mm0",
                                "emms",
                                a = in(reg) a,
                                b = in(reg) b,
                                r = lateout(reg) r,
                                out("mm0") _,
                                out("mm1") _,
                            );
                        }
                        r
                    }
                    h as Host
                },
            )),*]
        }
    };
}

unpack_low!(punpcklbw, punpcklwd, punpckldq);

/// Instructions with an immediate: the guest snippet and the host, per (instruction, imm).
macro_rules! with_imm {
    ($name:ident: $($op:ident $imm:literal),* $(,)?) => {
        fn $name() -> Vec<(String, Snippet, Host)> {
            vec![$((
                format!("{} {}", stringify!($op), $imm),
                {
                    fn f(a: &mut CodeAssembler) -> Result<(), IcedError> {
                        load(a)?;
                        with_imm!(@guest a, $op, $imm);
                        store(a)
                    }
                    f as Snippet
                },
                {
                    fn h(a: u64, b: u64) -> u64 {
                        let r: u64;
                        unsafe {
                            asm!(
                                "movq mm0, {a}",
                                "movq mm1, {b}",
                                with_imm!(@host $op, $imm),
                                "movq {r}, mm0",
                                "emms",
                                a = in(reg) a,
                                b = in(reg) b,
                                r = lateout(reg) r,
                                out("mm0") _,
                                out("mm1") _,
                            );
                        }
                        r
                    }
                    h as Host
                },
            )),*]
        }
    };
    (@guest $a:ident, pshufw, $imm:literal) => { $a.pshufw(mm0, mm1, $imm)? };
    (@guest $a:ident, $op:ident, $imm:literal) => { $a.$op(mm0, $imm)? };
    (@host pshufw, $imm:literal) => { concat!("pshufw mm0, mm1, ", $imm) };
    (@host $op:ident, $imm:literal) => { concat!(stringify!($op), " mm0, ", $imm) };
}

with_imm!(immediates:
    psllw 0, psllw 1, psllw 15, psllw 16, psllw 200,
    pslld 0, pslld 7, pslld 31, pslld 32, pslld 255,
    psllq 0, psllq 13, psllq 63, psllq 64, psllq 100,
    psrlw 0, psrlw 3, psrlw 15, psrlw 16, psrlw 99,
    psrld 0, psrld 9, psrld 31, psrld 32, psrld 128,
    psrlq 0, psrlq 40, psrlq 63, psrlq 64, psrlq 255,
    psraw 0, psraw 5, psraw 15, psraw 16, psraw 255,
    psrad 0, psrad 17, psrad 31, psrad 32, psrad 255,
    pshufw 0x00, pshufw 0x1b, pshufw 0xe4, pshufw 0x4e, pshufw 0xb1, pshufw 0xff,
);

/// ecx = pextrw(mm1, imm) for imm 0-3, then pinsrw mm0 with ecx at imm (register) and
/// with [B + 2] at 3 - imm (memory); [OUT32] = pmovmskb(mm1)
fn words(a: &mut CodeAssembler, k: u32) -> Result<(), IcedError> {
    load(a)?;
    a.pextrw(ecx, mm1, k)?;
    a.pinsrw(mm0, ecx, k)?;
    a.pinsrw(mm0, word_ptr(edx + 10), 3 - k)?;
    a.pmovmskb(eax, mm1)?;
    a.mov(dword_ptr(edx + 24), eax)?;
    store(a)
}
fn words0(a: &mut CodeAssembler) -> Result<(), IcedError> {
    words(a, 0)
}
fn words1(a: &mut CodeAssembler) -> Result<(), IcedError> {
    words(a, 1)
}
fn words2(a: &mut CodeAssembler) -> Result<(), IcedError> {
    words(a, 2)
}
fn words3(a: &mut CodeAssembler) -> Result<(), IcedError> {
    words(a, 3)
}

/// The host's words(k): (mm0, ecx, pmovmskb)
fn host_words(a: u64, b: u64, k: u32) -> (u64, u32, u32) {
    let w = (b >> (16 * k)) & 0xffff;
    let mut r = a & !(0xffff << (16 * k)) | (w << (16 * k));
    let other = 3 - k;
    let w2 = (b >> 16) & 0xffff;
    r = r & !(0xffff << (16 * other)) | (w2 << (16 * other));
    let mask: u32;
    unsafe {
        asm!(
            "movq mm1, {b}",
            "pmovmskb {m:e}, mm1",
            "emms",
            b = in(reg) b,
            m = lateout(reg) mask,
            out("mm1") _,
        );
    }
    (r, w as u32, mask)
}

/// Inputs: random bits, with lanes often set to the values that saturate or overflow.
fn input(rng: &mut Rng) -> u64 {
    const SPECIAL: [u16; 8] = [0, 0xffff, 0x8000, 0x7fff, 0x0080, 0x007f, 0xff80, 0x0001];
    let mut v = rng.next();
    for w in 0..4 {
        if rng.next() % 3 == 0 {
            let s = SPECIAL[(rng.next() % 8) as usize] as u64;
            v = v & !(0xffff << (16 * w)) | (s << (16 * w));
        }
    }
    // small shift counts as well as huge ones
    if rng.next() % 4 == 0 {
        v = rng.next() % 70;
    }
    v
}

fn put(g: &Guest, a: u64, b: u64) {
    g.mem.wr32(A, a as u32);
    g.mem.wr32(A + 4, (a >> 32) as u32);
    g.mem.wr32(B, b as u32);
    g.mem.wr32(B + 4, (b >> 32) as u32);
}

fn out(g: &Guest) -> u64 {
    g.mem.rd32(OUT) as u64 | (g.mem.rd32(OUT + 4) as u64) << 32
}

const ROUNDS: usize = 4000;

#[test]
fn mmx() {
    let bin: Vec<_> = binaries().into_iter().chain(unpacks()).collect();
    let imm = immediates();
    let mut snippets: Vec<(&str, Snippet)> = Vec::new();
    for (n, reg, mem, _) in &bin {
        snippets.push((n, *reg));
        snippets.push((n, *mem));
    }
    for (n, f, _) in &imm {
        snippets.push((n, *f));
    }
    let words_at = snippets.len();
    for f in [words0, words1, words2, words3] {
        snippets.push(("words", f as Snippet));
    }
    let g = Guest::new(&snippets);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..ROUNDS {
        let (a, b) = (input(&mut rng), input(&mut rng));
        for (k, (n, _, _, h)) in bin.iter().enumerate() {
            let want = h(a, b);
            let low = n.starts_with("punpckl");
            for (form, at) in [("register", 2 * k), ("memory", 2 * k + 1)] {
                put(&g, a, b);
                g.call(at, &[]);
                // the low unpacks' memory form reads only B's low 32 bits
                let want = if low && form == "memory" {
                    h(a, b & 0xffff_ffff)
                } else {
                    want
                };
                assert_eq!(
                    out(&g),
                    want,
                    "{n} ({form}) {a:#018x}, {b:#018x}: {:#018x}, host {want:#018x}",
                    out(&g)
                );
            }
        }
        for (k, (n, _, h)) in imm.iter().enumerate() {
            put(&g, a, b);
            g.call(2 * bin.len() + k, &[]);
            let want = h(a, b);
            assert_eq!(out(&g), want, "{n} {a:#018x}, {b:#018x}: {:#018x}", out(&g));
        }
        for k in 0..4 {
            put(&g, a, b);
            let cpu = g.call(words_at + k, &[]);
            let (r, word, mask) = host_words(a, b, k as u32);
            assert_eq!(out(&g), r, "pextrw/pinsrw {k} {a:#018x}, {b:#018x}");
            assert_eq!(cpu.r[recomp::rt::ECX], word, "pextrw {k} {b:#018x}");
            assert_eq!(g.mem.rd32(OUT32), mask, "pmovmskb {b:#018x}");
        }
    }
}
