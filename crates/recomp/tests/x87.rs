//! x87 lifting checked against Rust: small assembled snippets are recompiled like the game's
//! code and run on random inputs. Needs no game files.

mod common;

use common::{Guest, Rng, SCRATCH, Snippet, dbl};
use iced_x86::IcedError;
use iced_x86::code_asm::*;
use recomp::rt::{EAX, f64_to_f80};

/// ST0 = -sqrt(|(a - a*b) + b/a|), through fld st(i), fxch and the popping forms.
fn arith(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.fld(qword_ptr(esp + 4))?; // a
    a.fld(qword_ptr(esp + 12))?; // b a
    a.fld(st1)?; // a b a
    a.fmul_2(st0, st1)?; // ab b a
    a.fsubr(qword_ptr(esp + 4))?; // a-ab b a
    a.fxch(st0, st2)?; // a b t
    a.fdivp(st1, st0)?; // b/a t
    a.faddp(st1, st0)?; // t+b/a
    a.fabs()?;
    a.fsqrt()?;
    a.fchs()?;
    a.ret()
}

/// memcpy of a qword through the FPU: fild/fistp qword [src] -> [dst]
fn copy64(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 4))?;
    a.mov(ecx, dword_ptr(esp + 8))?;
    a.fild(qword_ptr(eax))?;
    a.fistp(qword_ptr(ecx))?;
    a.ret()
}

/// (x: f64, cw: u16, out): out = {i32, i16, _, i64} rounded with control word cw
fn round(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 16))?;
    a.fnstcw(word_ptr(eax + 16))?;
    a.fldcw(word_ptr(esp + 12))?;
    a.fld(qword_ptr(esp + 4))?;
    a.fist(dword_ptr(eax))?;
    a.fist(word_ptr(eax + 4))?;
    a.fistp(qword_ptr(eax + 8))?;
    a.fldcw(word_ptr(eax + 16))?;
    a.ret()
}

/// (a, b) -> eax = 0 equal, 1 greater, 2 less, 3 unordered, via fcompp/fnstsw/sahf/jcc;
/// ecx = the status word
fn compare(a: &mut CodeAssembler) -> Result<(), IcedError> {
    let (mut gt, mut lt, mut un) = (a.create_label(), a.create_label(), a.create_label());
    a.fld(qword_ptr(esp + 12))?;
    a.fld(qword_ptr(esp + 4))?;
    a.fcompp()?;
    a.fnstsw(ax)?;
    a.movzx(ecx, ax)?;
    a.sahf()?;
    a.jp(un)?;
    a.ja(gt)?;
    a.jb(lt)?;
    a.mov(eax, 0)?;
    a.ret()?;
    a.set_label(&mut gt)?;
    a.mov(eax, 1)?;
    a.ret()?;
    a.set_label(&mut lt)?;
    a.mov(eax, 2)?;
    a.ret()?;
    a.set_label(&mut un)?;
    a.mov(eax, 3)?;
    a.ret()
}

/// p -> {i16 at 0, i32 at 4, f32 at 8}: f32 at 12 and i16 at 16 = (i16 + i32) * f32
fn mixed(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 4))?;
    a.fild(word_ptr(eax))?;
    a.fiadd(dword_ptr(eax + 4))?;
    a.fmul(dword_ptr(eax + 8))?;
    a.fst(dword_ptr(eax + 12))?;
    a.fistp(word_ptr(eax + 16))?;
    a.ret()
}

/// (x: f64, p): tbyte at p, and back to a double at p + 16
fn f80(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 12))?;
    a.fld(qword_ptr(esp + 4))?;
    a.fstp(tword_ptr(eax))?;
    a.fld(tword_ptr(eax))?;
    a.fstp(qword_ptr(eax + 16))?;
    a.ret()
}

/// eight pushes (TOP wraps around) summed up: ST0 = 1+1+...+pi
fn stack8(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.fldpi()?;
    for _ in 0..7 {
        a.fld1()?;
    }
    for _ in 0..7 {
        a.faddp(st1, st0)?;
    }
    a.ret()
}

/// (x: f64, y: f64, cw: u16, out): under cw, out = {x+y, x-y, x*y, x/y, sqrt|x|: f64, x: f32}
fn precision(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 24))?;
    a.fnstcw(word_ptr(eax + 64))?;
    a.fldcw(word_ptr(esp + 20))?;
    a.fld(qword_ptr(esp + 4))?;
    a.fadd(qword_ptr(esp + 12))?;
    a.fstp(qword_ptr(eax))?;
    a.fld(qword_ptr(esp + 4))?;
    a.fsub(qword_ptr(esp + 12))?;
    a.fstp(qword_ptr(eax + 8))?;
    a.fld(qword_ptr(esp + 4))?;
    a.fmul(qword_ptr(esp + 12))?;
    a.fstp(qword_ptr(eax + 16))?;
    a.fld(qword_ptr(esp + 4))?;
    a.fdiv(qword_ptr(esp + 12))?;
    a.fstp(qword_ptr(eax + 24))?;
    a.fld(qword_ptr(esp + 4))?;
    a.fabs()?;
    a.fsqrt()?;
    a.fstp(qword_ptr(eax + 32))?;
    a.fld(qword_ptr(esp + 4))?;
    a.fstp(dword_ptr(eax + 40))?;
    a.fldcw(word_ptr(eax + 64))?;
    a.ret()
}

/// (p, cw): under cw, the float at p loaded and stored at p + 4, the double at p + 8
/// stored as a float at p + 16
fn store32(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 4))?;
    a.fnstcw(word_ptr(eax + 20))?;
    a.fldcw(word_ptr(esp + 8))?;
    a.fld(dword_ptr(eax))?;
    a.fstp(dword_ptr(eax + 4))?;
    a.fld(qword_ptr(eax + 8))?;
    a.fstp(dword_ptr(eax + 16))?;
    a.fldcw(word_ptr(eax + 20))?;
    a.ret()
}

const SNIPPETS: [(&str, Snippet); 9] = [
    ("arith", arith),
    ("copy64", copy64),
    ("round", round),
    ("compare", compare),
    ("mixed", mixed),
    ("f80", f80),
    ("stack8", stack8),
    ("precision", precision),
    ("store32", store32),
];

fn same(x: f64, y: f64) -> bool {
    x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan())
}

/// x87 rounding of a double to an n-byte integer (indefinite = smallest integer)
fn round_ref(x: f64, rc: u16, bits: u32) -> i64 {
    let r = match rc {
        0 => x.round_ties_even(),
        1 => x.floor(),
        2 => x.ceil(),
        _ => x.trunc(),
    };
    let lim = 2f64.powi(bits as i32 - 1);
    if r >= -lim && r < lim {
        r as i64
    } else {
        i64::MIN >> (64 - bits)
    }
}

#[test]
fn x87() {
    let g = Guest::new(&SNIPPETS);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let m = &g.mem;
    for _ in 0..3000 {
        let (x, y) = (rng.f64(), rng.f64());

        let cpu = g.call(0, &[dbl(x)[0], dbl(x)[1], dbl(y)[0], dbl(y)[1]]);
        let want = -((x - x * y) + y / x).abs().sqrt();
        assert!(
            same(cpu.st(0), want),
            "arith({x}, {y}) = {}, want {want}",
            cpu.st(0)
        );
        assert_eq!(cpu.top, 7, "arith leaves one value");

        let v = rng.next();
        m.slice(SCRATCH, 8).copy_from_slice(&v.to_le_bytes());
        let cpu = g.call(1, &[SCRATCH, SCRATCH + 8]);
        assert_eq!(m.slice(SCRATCH + 8, 8), &v.to_le_bytes(), "copy64({v:#x})");
        assert_eq!(cpu.top, 0);

        let rc = (rng.next() % 4) as u16;
        let cw = 0x27f | rc << 10;
        let cpu = g.call(2, &[dbl(x)[0], dbl(x)[1], cw as u32, SCRATCH]);
        let i32_ = m.rd32(SCRATCH) as i32 as i64;
        let i16_ = i16::from_le_bytes([m.rd8(SCRATCH + 4), m.rd8(SCRATCH + 5)]) as i64;
        let i64_ = i64::from_le_bytes(m.slice(SCRATCH + 8, 8).try_into().unwrap());
        let want = (
            round_ref(x, rc, 32),
            round_ref(x, rc, 16),
            round_ref(x, rc, 64),
        );
        assert_eq!((i32_, i16_, i64_), want, "round({x}, rc {rc})");
        assert_eq!(cpu.fcw, 0x37f, "control word restored");

        let cpu = g.call(3, &[dbl(x)[0], dbl(x)[1], dbl(y)[0], dbl(y)[1]]);
        let want = if x.is_nan() || y.is_nan() {
            3
        } else if x > y {
            1
        } else if x < y {
            2
        } else {
            0
        };
        assert_eq!(cpu.r[EAX], want, "compare({x}, {y})");
        let sw = cpu.r[1];
        assert_eq!(
            (sw >> 11) & 7,
            0,
            "fcompp pops both: TOP 0 in the status word"
        );

        let (i, j, f) = (
            rng.next() as i16,
            rng.next() as i32 >> (rng.next() % 32),
            rng.f64() as f32,
        );
        m.slice(SCRATCH, 2).copy_from_slice(&i.to_le_bytes());
        m.wr32(SCRATCH + 4, j as u32);
        m.wr32(SCRATCH + 8, f.to_bits());
        g.call(4, &[SCRATCH]);
        let p = (i as f64 + j as f64) * f as f64;
        let got_f = f32::from_bits(m.rd32(SCRATCH + 12));
        let got_i = i16::from_le_bytes([m.rd8(SCRATCH + 16), m.rd8(SCRATCH + 17)]) as i64;
        assert!(
            got_f.to_bits() == (p as f32).to_bits() || (p.is_nan() && got_f.is_nan()),
            "mixed f32 ({i}, {j}, {f})"
        );
        assert_eq!(got_i, round_ref(p, 0, 16), "mixed i16 ({i}, {j}, {f})");

        g.call(5, &[dbl(x)[0], dbl(x)[1], SCRATCH]);
        assert_eq!(m.slice(SCRATCH, 10), &f64_to_f80(x), "f80 bytes of {x}");
        let back = f64::from_bits(u64::from_le_bytes(
            m.slice(SCRATCH + 16, 8).try_into().unwrap(),
        ));
        assert!(same(back, x), "f80 round trip of {x} gave {back}");
    }
    assert_eq!(f64_to_f80(1.0), [0, 0, 0, 0, 0, 0, 0, 0x80, 0xff, 0x3f]);
    assert_eq!(f64_to_f80(-2.0), [0, 0, 0, 0, 0, 0, 0, 0x80, 0x00, 0xc0]);
    let cpu = g.call(6, &[]);
    assert_eq!(cpu.st(0), 7.0 + std::f64::consts::PI);
    assert_eq!(cpu.top, 7);
}

/// Arithmetic under the control words the game uses (24 bits truncating, as its renderer, and
/// the other precisions and modes): the generated code's own rounding matches `rt_fpu_round`.
#[test]
fn x87_precision() {
    use recomp::rt::{FpuOp, rt_fpu_round};
    let g = Guest::new(&SNIPPETS);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let m = &g.mem;
    // right on, just above and below 24-bit numbers and their middles
    let edges = [
        (1.0, 2f64.powi(-60)),
        (1.0, -2f64.powi(-60)),
        (-1.0, 2f64.powi(-60)),
        (1.0 + 2f64.powi(-24), 2f64.powi(-70)),
        (1.0 + 2f64.powi(-24), -2f64.powi(-70)),
        (3.0, 2f64.powi(-24)),
        (1.0, 3.0),
        (-1.0, 3.0),
        (5.0, -5.0),
        // floats (the way for 24-bit operands) at the ends of a float's range: the FPU's
        // wider exponent keeps what a float cannot
        (f32::MAX as f64, 2.0),
        (f32::MAX as f64, f32::MAX as f64),
        (f32::MIN_POSITIVE as f64, 0.75),
        (f32::MIN_POSITIVE as f64 * 1.5, 0.5),
        (f32::MIN_POSITIVE as f64, -f32::MIN_POSITIVE as f64 * 0.5),
        (1.0 + 2f64.powi(-23), 1.0 - 2f64.powi(-24)),
        (16777215.0, 3.0),
    ];
    const CWS: [u32; 8] = [0x07f, 0xc7f, 0x47f, 0x87f, 0x27f, 0xe7f, 0x37f, 0xe3f];
    for i in 0..200000 {
        // also floats and their sums: results right on 24-bit numbers
        let mut v = || {
            if rng.next() % 2 == 0 {
                rng.f64() as f32 as f64
            } else {
                rng.f64()
            }
        };
        let (x, y) = if i < edges.len() * CWS.len() {
            edges[i / CWS.len()]
        } else {
            (v(), v())
        };
        let cw = CWS[i % CWS.len()];
        g.call(
            7,
            &[dbl(x)[0], dbl(x)[1], dbl(y)[0], dbl(y)[1], cw, SCRATCH],
        );
        let got = |k: u32| {
            f64::from_bits(u64::from_le_bytes(
                m.slice(SCRATCH + 8 * k, 8).try_into().unwrap(),
            ))
        };
        let ops = [
            (FpuOp::Add, x, y),
            (FpuOp::Sub, x, y),
            (FpuOp::Mul, x, y),
            (FpuOp::Div, x, y),
            (FpuOp::Sqrt, x.abs(), 0.0),
        ];
        for (k, &(op, a, b)) in ops.iter().enumerate() {
            let want = if (cw & 0xe00) == 0x200 {
                match op {
                    FpuOp::Add => a + b,
                    FpuOp::Sub => a - b,
                    FpuOp::Mul => a * b,
                    FpuOp::Div => a / b,
                    _ => a.sqrt(),
                }
            } else {
                rt_fpu_round(op as u32, a, b, cw)
            };
            assert!(
                same(got(k as u32), want),
                "op {k} ({:#x}, {:#x}) cw {cw:#x}: {:#x} want {:#x}",
                x.to_bits(),
                y.to_bits(),
                got(k as u32).to_bits(),
                want.to_bits()
            );
        }
        // (below a float's normal range `rt_fpu_round` rounds twice: not checked)
        if x != 0.0 && x.abs() < f32::MIN_POSITIVE as f64 {
            continue;
        }
        let f = f32::from_bits(m.rd32(SCRATCH + 40));
        let want = if (cw & 0xc00) == 0 {
            x as f32
        } else {
            rt_fpu_round(FpuOp::Round as u32, x, 0.0, cw) as f32
        };
        assert!(
            same(f as f64, want as f64),
            "fst ({x}) cw {cw:#x}: {f} want {want}"
        );
    }
}

/// 53 bits truncating (0xe3f: Ultim@te Race Pro, all the time), and down and up (0x67f,
/// 0xa7f): the way from the double nearest the result and its error's sign (`chop53` in
/// lift/x87.rs) against the FPU's rounding (`rt_fpu_round`), also at the doubles' smallest
/// normal, near overflow, on powers of two and with exact results.
#[test]
fn x87_chop53() {
    use recomp::rt::{FpuOp, rt_fpu_round};
    let g = Guest::new(&SNIPPETS);
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let m = &g.mem;
    let tiny = f64::MIN_POSITIVE;
    let edges = [
        (1.0, 3.0),
        (-1.0, 3.0),
        (2.0, 2f64.powi(-60)),
        (2.0, -2f64.powi(-60)),
        (-2.0, 2f64.powi(-60)),
        (5.0, -5.0),
        (0.0, -0.0),
        (-0.0, -0.0),
        (tiny, 3.0),
        (tiny * 3.0, 0.75),
        (tiny, 0.0),
        (tiny * 1.5, -tiny),
        (tiny, 1.0 - 2f64.powi(-53)),
        (f64::MAX, 2.0),
        (f64::MAX, 1.0 + 2f64.powi(-52)),
        (f64::MAX, -f64::MAX),
        (1.0 + 2f64.powi(-52), 1.0 - 2f64.powi(-53)),
        (16777215.0, 3.0),
        (f64::INFINITY, 1.0),
        (2.0, 0.0),
    ];
    const CWS: [u32; 3] = [0xe3f, 0x67f, 0xa7f];
    for i in 0..300000 {
        let mut v = || {
            let b = rng.next();
            match b % 4 {
                // any double, one near 1, a float's value, a small integer
                0 => f64::from_bits(b >> 2 | (b & 2) << 62),
                1 => 1.0 + (b >> 12) as f64 * 2f64.powi(-52) * if b & 2 != 0 { -0.5 } else { 1.0 },
                2 => (rng.f64() as f32) as f64,
                _ => ((b >> 8) % 2000) as f64 - 1000.0,
            }
        };
        let (x, y) = if i < edges.len() * CWS.len() {
            edges[i / CWS.len()]
        } else {
            (v(), v())
        };
        if x.is_nan() || y.is_nan() {
            continue;
        }
        let cw = CWS[i % CWS.len()];
        g.call(
            7,
            &[dbl(x)[0], dbl(x)[1], dbl(y)[0], dbl(y)[1], cw, SCRATCH],
        );
        let got = |k: u32| {
            f64::from_bits(u64::from_le_bytes(
                m.slice(SCRATCH + 8 * k, 8).try_into().unwrap(),
            ))
        };
        let ops = [
            (FpuOp::Add, x, y),
            (FpuOp::Sub, x, y),
            (FpuOp::Mul, x, y),
            (FpuOp::Div, x, y),
            (FpuOp::Sqrt, x.abs(), 0.0),
        ];
        for (k, &(op, a, b)) in ops.iter().enumerate() {
            let want = rt_fpu_round(op as u32, a, b, cw);
            assert!(
                same(got(k as u32), want),
                "op {k} ({:#x}, {:#x}) cw {cw:#x}: {:#x} want {:#x}",
                x.to_bits(),
                y.to_bits(),
                got(k as u32).to_bits(),
                want.to_bits()
            );
        }
    }
}

/// 24 bits to nearest (0x07f, Motorhead's renderer) with floats' values as operands: the way
/// that rounds the double result to a float (`floats` in lift/x87.rs) against the FPU's
/// rounding (`rt_fpu_round`), with floats of every size (also near a float's range's ends).
#[test]
fn x87_floats_to_nearest() {
    use recomp::rt::{FpuOp, rt_fpu_round};
    let g = Guest::new(&SNIPPETS);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let m = &g.mem;
    let cw = 0x07f;
    for _ in 0..300000 {
        let mut v = || {
            let bits = rng.next() as u32;
            // half any float, half near 1 (results within the range, rounding everywhere)
            let f = if bits & 1 == 0 {
                f32::from_bits(bits >> 1 | (bits & 2) << 30)
            } else {
                1.0 + (bits >> 8) as f32 / 16777216.0
            };
            f as f64
        };
        let (x, y) = (v(), v());
        g.call(
            7,
            &[dbl(x)[0], dbl(x)[1], dbl(y)[0], dbl(y)[1], cw, SCRATCH],
        );
        let got = |k: u32| {
            f64::from_bits(u64::from_le_bytes(
                m.slice(SCRATCH + 8 * k, 8).try_into().unwrap(),
            ))
        };
        let ops = [
            (FpuOp::Add, x, y),
            (FpuOp::Sub, x, y),
            (FpuOp::Mul, x, y),
            (FpuOp::Div, x, y),
            (FpuOp::Sqrt, x.abs(), 0.0),
        ];
        for (k, &(op, a, b)) in ops.iter().enumerate() {
            let want = rt_fpu_round(op as u32, a, b, cw);
            assert!(
                same(got(k as u32), want),
                "op {k} ({:#x}, {:#x}): {:#x} want {:#x}",
                x.to_bits(),
                y.to_bits(),
                got(k as u32).to_bits(),
                want.to_bits()
            );
        }
    }
}

/// Stores of floats' values under every control word: a float loaded and stored again is
/// itself (`promoted`), a double that is a float's value is stored as it is (`is_float`),
/// others are rounded as the FPU does (`rt_fpu_round`).
#[test]
fn x87_store_floats() {
    use recomp::rt::{FpuOp, rt_fpu_round};
    let g = Guest::new(&SNIPPETS);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let m = &g.mem;
    for _ in 0..100000 {
        let bits = rng.next() as u32;
        let f = f32::from_bits(bits);
        if f.is_nan() {
            continue;
        }
        // a float's value, or one with bits beyond a float's
        let x = if rng.next() & 1 == 0 {
            f as f64
        } else {
            f64::from_bits((f as f64).to_bits() ^ (rng.next() & 0x1fff_ffff))
        };
        let cw = [0x07f, 0x27f, 0x37f, 0xc7f, 0x47f, 0xe3f, 0xa7f][(rng.next() % 7) as usize];
        m.wr32(SCRATCH, bits);
        let xb = x.to_bits();
        m.wr32(SCRATCH + 8, xb as u32);
        m.wr32(SCRATCH + 12, (xb >> 32) as u32);
        g.call(8, &[SCRATCH, cw]);
        let back = m.rd32(SCRATCH + 4);
        assert_eq!(back, bits, "fld/fstp dword {f} cw {cw:#x}");
        // (below a float's normal range `rt_fpu_round` rounds twice: not checked)
        if x != 0.0 && x.abs() < f32::MIN_POSITIVE as f64 {
            continue;
        }
        let got = f32::from_bits(m.rd32(SCRATCH + 16));
        let want = if (cw & 0xc00) == 0 && (cw & 0x300) != 0 {
            x as f32
        } else {
            rt_fpu_round(FpuOp::Round as u32, x, 0.0, cw) as f32
        };
        assert!(
            same(got as f64, want as f64),
            "fstp dword ({x:e}, {xb:#x}) cw {cw:#x}: {got:e} want {want:e}"
        );
    }
}
