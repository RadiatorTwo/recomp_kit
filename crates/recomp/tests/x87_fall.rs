//! A function that runs on into the next one with a value it loaded on the x87 stack
//! (Expendable 0x44d690: a stack-argument entry that loads a float with `fld` and falls into
//! the register-argument function at 0x44d6a0, which takes it from ST(0)). The x87 cache
//! must be written back before leaving the function that way. Needs no game files.

mod common;

use common::{Guest, SCRATCH};
use iced_x86::IcedError;
use iced_x86::code_asm::*;

/// The entry: loads the float and falls through (padded to the next snippet's start).
fn entry(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 4))?; // 4 bytes
    a.fld(dword_ptr(eax))?; // 2 bytes
    for _ in 0..10 {
        a.nop()?;
    }
    Ok(())
}

/// The function it falls into: stores ST(0).
fn body(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(eax, dword_ptr(esp + 4))?;
    a.fstp(dword_ptr(eax + 4))?;
    a.ret()
}

#[test]
fn fld_then_fall_into_next_function() {
    for cached in [false, true] {
        recomp::lift::X87_CACHE.store(cached, std::sync::atomic::Ordering::Relaxed);
        let g = Guest::new(&[("entry", entry), ("body", body)]);
        g.mem.wr32(SCRATCH, 1.5f32.to_bits());
        g.mem.wr32(SCRATCH + 4, 0);
        g.call(0, &[SCRATCH]);
        assert_eq!(
            f32::from_bits(g.mem.rd32(SCRATCH + 4)),
            1.5,
            "cached {cached}"
        );
    }
}
