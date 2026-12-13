//! RDTSC reads the clock the runtime is given (`rt::set_rdtsc_clock`): the host's guest clock,
//! which stands still while the port's menu is open and goes back with a savestate. Its own
//! test binary: the clock is global. Needs no game files.

mod common;

use common::{Guest, Snippet};
use iced_x86::IcedError;
use iced_x86::code_asm::*;
use recomp::rt::{EAX, EDX};

/// edx:eax = the time stamp counter
fn tsc(a: &mut CodeAssembler) -> Result<(), IcedError> {
    a.rdtsc()?;
    a.ret()
}

const SNIPPETS: [(&str, Snippet); 1] = [("tsc", tsc)];

fn clock() -> u64 {
    0x1234_5678_9abc_def0
}

#[test]
fn follows_the_given_clock() {
    let g = Guest::new(&SNIPPETS);
    recomp::rt::set_rdtsc_clock(clock);
    let cpu = g.call(0, &[]);
    assert_eq!((cpu.r[EDX], cpu.r[EAX]), (0x1234_5678, 0x9abc_def0));
}
