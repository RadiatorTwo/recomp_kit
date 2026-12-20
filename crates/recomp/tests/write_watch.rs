//! The write watch over guest memory (`Memory::written`, `written_so_far`, `watch_again`): which
//! pages it tells, and when it starts again. Windows only. Needs no game files.
#![cfg(windows)]

mod common;

use common::{Guest, SCRATCH, Snippet};
use iced_x86::IcedError;
use iced_x86::code_asm::*;

fn ret(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.ret()
}

#[test]
fn pages_written() {
    let g = Guest::new(&[("ret", ret as Snippet)]);
    let m = &g.mem;
    let (lo, hi) = (SCRATCH, SCRATCH + 0x1000);
    let none: [u32; 0] = [];
    let write = || m.slice(lo, 4).copy_from_slice(&[1, 2, 3, 4]);

    write();
    m.written(lo, hi).expect("the system tells the pages written");
    assert_eq!(m.written(lo, hi).unwrap(), none, "started again by `written`");

    write();
    assert_eq!(m.written_so_far(lo, hi).unwrap(), [lo]);
    assert_eq!(m.written_so_far(lo, hi).unwrap(), [lo], "the watch goes on");
    m.watch_again(lo, hi);
    assert_eq!(m.written_so_far(lo, hi).unwrap(), none, "started again");

    write();
    assert_eq!(m.written(lo, hi).unwrap(), [lo], "watched after `watch_again`");
}
