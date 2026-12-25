//! A guest exception caught: every recompiled frame between the throw and the catching
//! function returns, and the catching function's caller runs the rest of it (`rt::rt_catch`).
//! The host's exception dispatch is played by the trap handler here: `int3` throws, and the
//! function `mid` catches. Needs no game files.

mod common;

use common::{Guest, SCRATCH, Snippet, TEXT};
use iced_x86::IcedError;
use iced_x86::code_asm::*;
use recomp::rt::{self, Cpu, EAX, EBP, EBX, ESI, ESP, Event};

/// Where snippet `k` lies: each starts at the next multiple of 16 after the one before (their
/// sizes are 15, 34, 10, 8 and 7 bytes).
fn at(k: u64) -> u64 {
    TEXT as u64 + [0x00, 0x10, 0x40, 0x50, 0x60][k as usize]
}

/// 0: eax = mid() + 1, ebx = 7 afterwards: the code after the call runs once, with outer's
/// own registers
fn outer(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.mov(esi, 6)?;
    a.call(at(1))?;
    a.inc(eax)?;
    a.lea(ebx, dword_ptr(esi + 1))?;
    a.ret()
}

/// 1: a frame with 16 bytes of locals, the first the head of the exception registrations as
/// in a function with `try` (reading fs:[0] is what keeps it from being lifted into `outer`,
/// as it must be); calls `deep` (which throws) and would return 111
fn mid(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.push(ebp)?;
    a.mov(ebp, esp)?;
    a.sub(esp, 16)?;
    a.mov(eax, dword_ptr(0).fs())?;
    a.mov(dword_ptr(ebp - 12), eax)?;
    a.push(5)?;
    a.call(at(3))?;
    a.add(esp, 4)?;
    a.mov(eax, 111)?;
    a.mov(esp, ebp)?;
    a.pop(ebp)?;
    a.ret()
}

/// 2: where `mid` goes on after the catch: returns 222 + ecx (set by the handler)
fn mid_caught(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.lea(eax, dword_ptr(ecx + 222))?;
    a.mov(esp, ebp)?;
    a.pop(ebp)?;
    a.ret()
}

/// 3: a call deeper, so that two frames return
fn deep(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.push(esi)?;
    a.call(at(4))?;
    a.pop(esi)?;
    a.ret()
}

/// 4: the throw
fn throw(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.int3()?;
    a.mov(eax, 999)?;
    a.ret()
}

const SNIPPETS: [(&str, Snippet); 5] = [
    ("outer", outer),
    ("mid", mid),
    ("mid_caught", mid_caught),
    ("deep", deep),
    ("throw", throw),
];

/// The exception dispatch: `mid` catches (ebp is still its frame pointer in `deep` and
/// `throw`), and goes on at `mid_caught` with its stack as after its prologue.
fn handler(c: &mut Cpu, e: Event) {
    assert!(matches!(e, Event::Trap(_, 1)), "{e:?}");
    let frame = c.r[EBP];
    c.catch_frame = frame - 12;
    c.catch_to = at(2) as u32;
    c.catch_esp = frame - 16;
    c.catch_ebp = frame;
    c.r[recomp::rt::ECX] = 1000;
    c.stop = rt::STOP_CATCH;
}

#[test]
fn a_caught_exception_goes_on_in_the_catching_function() {
    rt::set_handler(handler);
    let g = Guest::new(&SNIPPETS);

    // caught two calls below `outer`: `mid`'s rest runs, then `outer`'s
    let top = common_top();
    let c = g.call_with(0, &[], |c| c.fs_base = SCRATCH);
    assert_eq!(c.stop, 0);
    assert_eq!(c.r[EAX], 1223);
    assert_eq!(c.r[EBX], 7);
    assert_eq!(c.r[ESI], 6);
    assert_eq!(c.r[ESP], top + 4, "the stack is as after outer's ret");

    // the host called the catching function itself
    let c = g.call_with(1, &[], |c| c.fs_base = SCRATCH);
    assert_eq!(c.stop, 0);
    assert_eq!(c.r[EAX], 1222);
    assert_eq!(c.r[ESP], top + 4);

    // not caught at all (the frame named lies above everything): every frame returns
    rt_out_of_reach(&g);
}

/// Where `Guest::call` puts the return address of a call without arguments.
fn common_top() -> u32 {
    0x0020_0000 - 0x100 - 4
}

fn rt_out_of_reach(g: &Guest) {
    // `deep` called by the host: `mid`'s frame pointer is not there, the handler names a frame
    // that is the host's (ebp is 0: frame -12 wraps above the stack)
    let c = g.call(3, &[]);
    assert_eq!(c.stop, rt::STOP_CATCH, "left to the host");
}
