//! Small functions lifted into their callers (`Lifter::inline_call`): flags and x87 values
//! out of the callee, the return address on the stack, `ret n`, loops in the callee, calls
//! from the callee, calls in a loop. Needs no game files.

mod common;

use common::{Guest, SCRATCH, TEXT};
use iced_x86::IcedError;
use iced_x86::code_asm::*;
use recomp::rt::{EAX, EBX, EDX, ESP};

/// The callees: each under 16 bytes, so callee k is at TEXT + 16 k.
fn at(k: u64) -> u64 {
    TEXT as u64 + 16 * k
}

/// 0: eax += ecx (the carry is the result too)
fn add_cf(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.add(eax, ecx)?;
    a.ret()
}

/// 1: ebx = its return address
fn ret_addr(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(ebx, dword_ptr(esp))?;
    a.ret()
}

/// 2: (n) eax = n + (n - 1) + ... + 1, stdcall
fn sum_to(a: &mut CodeAssembler) -> Result<(), IcedError> {
    let mut l = a.create_label();
    a.mov(ecx, dword_ptr(esp + 4))?;
    a.xor(eax, eax)?;
    a.set_label(&mut l)?;
    a.add(eax, ecx)?;
    a.dec(ecx)?;
    a.jnz(l)?;
    a.ret_1(4)
}

/// 3: st0 = [edx] + [edx + 4] (floats)
fn fsum(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.fld(dword_ptr(edx))?;
    a.fadd(dword_ptr(edx + 4))?;
    a.ret()
}

/// 4: eax = eax + ecx + 1, through a call of its own
fn add_one(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.call(at(0))?;
    a.inc(eax)?;
    a.ret()
}

/// 5 (at TEXT + 0x50): ebx = the return address of its call of `ret_addr`
fn c_ret_addr(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.call(at(1))?;
    a.ret()
}

/// (x, y): eax = x + y, edx = the carry
fn c_flags(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 4))?;
    a.mov(ecx, dword_ptr(esp + 8))?;
    a.call(at(0))?;
    a.mov(edx, 0)?;
    a.adc(edx, 0)?;
    a.ret()
}

/// eax = 15, the stack as before
fn c_ret_n(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.push(5)?;
    a.call(at(2))?;
    a.ret()
}

/// (p): [p + 8] = [p] + [p + 4]
fn c_x87(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(edx, dword_ptr(esp + 4))?;
    a.call(at(3))?;
    a.fstp(dword_ptr(edx + 8))?;
    a.ret()
}

/// (x, y): eax = x + y + 1
fn c_nested(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 4))?;
    a.mov(ecx, dword_ptr(esp + 8))?;
    a.call(at(4))?;
    a.ret()
}

/// eax = 1 + 2 + ... + 100, `add_cf` called in a loop
fn c_loop(a: &mut CodeAssembler) -> Result<(), IcedError> {
    let mut l = a.create_label();
    a.push(esi)?;
    a.xor(ebx, ebx)?;
    a.mov(esi, 100)?;
    a.set_label(&mut l)?;
    a.mov(eax, ebx)?;
    a.mov(ecx, esi)?;
    a.call(at(0))?;
    a.mov(ebx, eax)?;
    a.dec(esi)?;
    a.jnz(l)?;
    a.mov(eax, ebx)?;
    a.pop(esi)?;
    a.ret()
}

fn guest() -> Guest {
    Guest::new(&[
        ("add_cf", add_cf),
        ("ret_addr", ret_addr),
        ("sum_to", sum_to),
        ("fsum", fsum),
        ("add_one", add_one),
        ("c_ret_addr", c_ret_addr),
        ("c_flags", c_flags),
        ("c_ret_n", c_ret_n),
        ("c_x87", c_x87),
        ("c_nested", c_nested),
        ("c_loop", c_loop),
    ])
}

#[test]
fn inlined_calls() {
    let g = guest();
    let c = g.call(5, &[]);
    assert_eq!(c.r[EBX], TEXT + 0x55, "return address");

    for (x, y) in [
        (1u32, 2u32),
        (0xffff_ffff, 1),
        (0x8000_0000, 0x8000_0000),
        (7, 0),
    ] {
        let c = g.call(6, &[x, y]);
        let (s, carry) = x.overflowing_add(y);
        assert_eq!((c.r[EAX], c.r[EDX]), (s, carry as u32), "{x:#x} + {y:#x}");
    }

    let c = g.call(7, &[]);
    assert_eq!(c.r[EAX], 15);
    let top = 0x0020_0000 - 0x100 - 4;
    assert_eq!(c.r[ESP], top + 4, "stack after ret 4");

    g.mem.wr32(SCRATCH, 1.5f32.to_bits());
    g.mem.wr32(SCRATCH + 4, 2.25f32.to_bits());
    g.call(8, &[SCRATCH]);
    assert_eq!(f32::from_bits(g.mem.rd32(SCRATCH + 8)), 3.75);

    let c = g.call(9, &[40, 1]);
    assert_eq!(c.r[EAX], 42);

    let c = g.call(10, &[]);
    assert_eq!(c.r[EAX], 5050);
}
