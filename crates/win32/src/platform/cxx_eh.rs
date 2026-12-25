//! C++ exceptions of a game built with Visual C++ (x86): `throw` is RaiseException with the
//! code 0xe06d7363, `try`/`catch` are tables the compiler left in the EXE. Windows would walk
//! the exception registrations (the list at fs:[0], one a function with `try` or with objects
//! to destroy) and call each one's handler, the C runtime's `__CxxFrameHandler`; that code is
//! not run here. We read the same tables: find the `catch`, run what the frames in between
//! have to clean up, call the catch block, and tell the recompiled code where the catching
//! function goes on (`recomp::rt::rt_catch`).
//!
//! The tables (all addresses 32 bits):
//! - a registration: next, handler, state; it lies at ebp-12 of its function, the stack
//!   pointer to go on with at ebp-16;
//! - the handler is a stub `mov eax, FuncInfo; jmp __CxxFrameHandler`;
//! - FuncInfo: magic 0x1993052x, states, unwind map, try blocks, try block map;
//! - unwind map entry: state to go to, cleanup code (or 0);
//! - try block: lowest and highest state inside the `try`, highest state of its catch
//!   blocks, catch blocks, their array;
//! - catch block: adjectives (8: by reference), type (0: `catch (...)`), where the object
//!   goes (an offset from ebp, 0: nowhere), its code, which returns where to go on;
//! - `throw`'s type information: attributes, the object's destructor, -, the types it can be
//!   caught as; each of those: properties (1: plain data), type, offset in the object, -, -,
//!   size, copy constructor.

use super::{cstr, guest_call, log, mem};
use recomp::rt::{Cpu, EBP, ECX, ESP, STOP_CATCH};
use std::cell::RefCell;

/// RaiseException's code for a C++ `throw`.
pub const CODE: u32 = 0xe06d_7363;

/// Reads guest memory: a dword at an address.
type Rd<'a> = &'a dyn Fn(u32) -> u32;

/// A `catch` that takes the exception.
#[derive(Debug, PartialEq)]
struct Catch {
    /// the states of its `try`, and the state while its code runs
    low: i32,
    high: i32,
    /// the catch block's code
    code: u32,
    /// where the object goes, from ebp (0: nowhere)
    at: i32,
    by_ref: bool,
    /// of the type it is caught as: offset in the object, size, copy constructor (0: plain)
    offset: u32,
    size: u32,
    copy: u32,
}

/// The FuncInfo of an exception handler stub; None when the handler is not a C++ frame's.
fn func_info(rd: Rd, handler: u32) -> Option<u32> {
    // b8 imm32: mov eax, FuncInfo
    let fi = (rd(handler) & 0xff == 0xb8).then(|| rd(handler + 1))?;
    (rd(fi) & 0xffff_fff0 == 0x1993_0520).then_some(fi)
}

/// A type descriptor's decorated name (at +8), up to 256 characters.
fn type_name(rd: Rd, td: u32) -> Vec<u8> {
    (0..256)
        .map(|k| rd(td + 8 + k) as u8)
        .take_while(|&b| b != 0)
        .collect()
}

/// The catch block of the function `fi` that takes an exception thrown with the type
/// information `info` while the function is in `state`: the first that fits of the innermost
/// `try` around that state.
fn find_catch(rd: Rd, fi: u32, state: i32, info: u32) -> Option<Catch> {
    let (tries, map) = (rd(fi + 12), rd(fi + 16));
    for t in (0..tries.min(1024)).map(|k| map + 20 * k) {
        let (low, high) = (rd(t) as i32, rd(t + 4) as i32);
        if state < low || state > high {
            continue;
        }
        for h in (0..rd(t + 12).min(64)).map(|k| rd(t + 16) + 16 * k) {
            let (adjectives, ty) = (rd(h), rd(h + 4));
            let found = |offset, size, copy| Catch {
                low,
                high,
                code: rd(h + 12),
                at: rd(h + 8) as i32,
                by_ref: adjectives & 8 != 0,
                offset,
                size,
                copy,
            };
            if ty == 0 {
                return Some(found(0, 0, 0));
            }
            if info == 0 {
                continue;
            }
            // the types the thrown object can be caught as
            let list = rd(info + 12);
            for ct in (0..rd(list).min(64)).map(|k| rd(list + 4 + 4 * k)) {
                let theirs = rd(ct + 4);
                if theirs == ty || type_name(rd, theirs) == type_name(rd, ty) {
                    let plain = rd(ct) & 1 != 0;
                    return Some(found(rd(ct + 8), rd(ct + 20), if plain { 0 } else { rd(ct + 24) }));
                }
            }
        }
    }
    None
}

/// The cleanup code to run to bring the function `fi` from `state` down to `to`, in order,
/// and the state reached (`to`, or where a broken map ends).
fn cleanups(rd: Rd, fi: u32, mut state: i32, to: i32) -> (Vec<u32>, i32) {
    let (states, map) = (rd(fi + 4) as i32, rd(fi + 8));
    let mut code = Vec::new();
    while state != to && state >= 0 && state < states && code.len() < 4096 {
        let e = map + 8 * state as u32;
        let next = rd(e) as i32;
        if rd(e + 4) != 0 {
            code.push(rd(e + 4));
        }
        // a map never goes up
        if next >= state {
            break;
        }
        state = next;
    }
    (code, state)
}

thread_local! {
    /// The exceptions whose catch blocks run now on this thread, the innermost last: object
    /// and type information. `throw;` throws the last again.
    static CAUGHT: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
}

/// Run a frame's cleanup code down to state `to`.
fn unwind(c: &mut Cpu, node: u32, fi: u32, to: i32) {
    let m = mem();
    let rd = |a| m.rd32(a);
    let (code, state) = cleanups(&rd, fi, m.rd32(node + 8) as i32, to);
    for f in code {
        c.r[EBP] = node + 12;
        guest_call(c, f, &[]);
    }
    m.wr32(node + 8, state as u32);
}

/// A C++ `throw` of the object `object` with the type information `info` (both 0: `throw;`,
/// the exception being handled again). True: a catch block took it and has run; `c` says
/// where the game goes on (`Cpu::stop` is `STOP_CATCH`, or what an exception thrown out of the
/// catch block left). False: nobody catches it.
pub fn throw(c: &mut Cpu, object: u32, info: u32) -> bool {
    let (object, info) = if object == 0 && info == 0 {
        match CAUGHT.with_borrow(|v| v.last().copied()) {
            Some(e) => e,
            None => {
                log!("throw; without an exception being handled");
                return false;
            }
        }
    } else {
        (object, info)
    };
    let m = mem();
    let rd = |a| m.rd32(a);
    // the registrations from the innermost on, up to the one that catches
    let mut below = Vec::new();
    let mut node = m.rd32(c.fs_base);
    let (fi, catch) = loop {
        if node == 0 || node == u32::MAX || below.len() > 10_000 {
            return false;
        }
        let fi = func_info(&rd, m.rd32(node + 4));
        let state = m.rd32(node + 8) as i32;
        if let Some(found) = fi.and_then(|fi| Some((fi, find_catch(&rd, fi, state, info)?))) {
            break found;
        }
        below.push((node, fi));
        node = m.rd32(node);
    };
    if super::trace_api() {
        log!(
            "throw: caught by the frame at {:#x}, catch block {:#x}",
            node + 12,
            catch.code
        );
    }
    // what the frames below still hold is cleaned up, and they are gone
    for (n, fi) in below {
        match fi {
            Some(fi) => unwind(c, n, fi, -1),
            None => {
                static SEEN: std::sync::Once = std::sync::Once::new();
                SEEN.call_once(|| {
                    log!(
                        "warn: a throw passes an exception handler that is not C++'s ({:#x}): \
                         it is not run",
                        m.rd32(n + 4)
                    )
                });
            }
        }
    }
    m.wr32(c.fs_base, node);
    unwind(c, node, fi, catch.low);
    m.wr32(node + 8, (catch.high + 1) as u32);
    let ebp = node + 12;
    // the object for the catch block: its address, or a copy
    if catch.at != 0 {
        let (to, from) = (ebp.wrapping_add_signed(catch.at), object + catch.offset);
        if catch.by_ref {
            m.wr32(to, from);
        } else if catch.copy == 0 {
            let bytes = m.slice(from, catch.size as usize).to_vec();
            m.slice(to, bytes.len()).copy_from_slice(&bytes);
        } else {
            c.r[ECX] = to;
            guest_call(c, catch.copy, &[from]);
        }
    }
    // the catch block runs below everything on the stack (the object is still there); it
    // returns where its function goes on
    CAUGHT.with_borrow_mut(|v| v.push((object, info)));
    c.r[EBP] = ebp;
    let to = guest_call(c, catch.code, &[]);
    CAUGHT.with_borrow_mut(|v| v.pop());
    if c.stop != 0 {
        // thrown on, or again, out of the catch block: that throw says where it goes on
        return true;
    }
    let destroy = if info == 0 { 0 } else { m.rd32(info + 4) };
    if destroy != 0 {
        c.r[ECX] = object;
        guest_call(c, destroy, &[]);
    }
    c.catch_frame = node;
    c.catch_to = to;
    c.catch_esp = m.rd32(node - 4);
    c.catch_ebp = ebp;
    c.stop = STOP_CATCH;
    true
}

/// What is known of a throw nobody catches, for the log: the thrown object's first words and
/// the text each points to (a game's own error class often holds its message), and who
/// called, by the frame pointers.
pub fn describe(c: &Cpu, object: u32) {
    let m = mem();
    if object != 0 {
        for k in 0..4 {
            let v = m.rd32(object + 4 * k);
            let text = (v >= 0x10000).then(|| cstr(v)).filter(|t| {
                !t.is_empty() && t.len() < 300 && t.bytes().all(|b| b >= 0x20 || b == b'\n' || b == b'\r')
            });
            match text {
                Some(t) => log!("  thrown object +{}: {v:#x} {t:?}", 4 * k),
                None => log!("  thrown object +{}: {v:#x}", 4 * k),
            }
        }
    }
    let mut frame = c.r[EBP];
    let mut callers = Vec::new();
    while callers.len() < 12 && frame >= 0x10000 && frame % 4 == 0 {
        callers.push(format!("{:#x}", m.rd32(frame + 4)));
        let up = m.rd32(frame);
        if up <= frame {
            break;
        }
        frame = up;
    }
    log!("  called from {} (esp {:#x})", callers.join(" "), c.r[ESP]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Guest memory for the tables: bytes by address (0 where nothing was put).
    struct Mem(BTreeMap<u32, u8>);

    impl Mem {
        fn put(&mut self, at: u32, words: &[u32]) {
            for (k, b) in words.iter().flat_map(|w| w.to_le_bytes()).enumerate() {
                self.0.insert(at + k as u32, b);
            }
        }
        fn name(&mut self, td: u32, name: &[u8]) {
            for (k, &b) in name.iter().enumerate() {
                self.0.insert(td + 8 + k as u32, b);
            }
        }
        fn rd(&self) -> impl Fn(u32) -> u32 + '_ {
            |a| u32::from_le_bytes([0, 1, 2, 3].map(|k| self.0.get(&(a + k)).copied().unwrap_or(0)))
        }
    }

    const FI: u32 = 0x1000;

    /// A function with states 0..4: an outer `try` (states 0 to 3) with `catch (...)`, and in
    /// it a `try` (states 1 to 2) that catches the type at 0x5000 by value at ebp-0x24 and the
    /// type named ".?AVother@@" by reference at ebp-0x30.
    fn tables() -> Mem {
        let mut m = Mem(BTreeMap::new());
        m.put(FI, &[0x1993_0520, 5, 0x1100, 2, 0x1200]);
        // unwind map: state -> (to, cleanup)
        m.put(0x1100, &[u32::MAX, 0, 0, 0xc1, 1, 0, 2, 0xc3, 0, 0xc4]);
        // the inner try first, as the compiler lists them
        m.put(0x1200, &[1, 2, 3, 2, 0x1300]);
        m.put(0x1214, &[0, 3, 4, 1, 0x1340]);
        m.put(0x1300, &[0, 0x5000, (-0x24i32) as u32, 0xaaa0]);
        m.put(0x1310, &[8, 0x5100, (-0x30i32) as u32, 0xaaa1]);
        m.put(0x1340, &[0, 0, 0, 0xaaa2]);
        m.name(0x5000, b".?AUerr@@");
        m.name(0x5100, b".?AVother@@");
        // thrown: an `err` (plain data, 12 bytes)
        m.put(0x6000, &[0, 0, 0, 0x6010]);
        m.put(0x6010, &[1, 0x6020]);
        m.put(0x6020, &[1, 0x5000, 0, u32::MAX, 0, 12, 0]);
        // thrown: an `other` from another module's descriptor (same name, another address),
        // with a copy constructor and a destructor
        m.put(0x7000, &[0, 0xddd0, 0, 0x7010]);
        m.put(0x7010, &[1, 0x7020]);
        m.put(0x7020, &[0, 0x7100, 4, u32::MAX, 0, 20, 0xccc0]);
        m.name(0x7100, b".?AVother@@");
        // thrown: an int
        m.put(0x8000, &[0, 0, 0, 0x8010]);
        m.put(0x8010, &[1, 0x8020]);
        m.put(0x8020, &[1, 0x8100, 0, u32::MAX, 0, 4, 0]);
        m.name(0x8100, b".H");
        m
    }

    #[test]
    fn the_handler_stub_names_the_tables() {
        let mut m = tables();
        // mov eax, 0x1000; jmp ...
        m.put(0x2000, &[0x0010_00b8, 0x0000_e900]);
        assert_eq!(func_info(&m.rd(), 0x2000), Some(FI));
        // another handler (the C runtime's for __try), and a stub whose tables are none
        m.put(0x2100, &[0x8b55_ec8b]);
        assert_eq!(func_info(&m.rd(), 0x2100), None);
        m.put(0x2200, &[0x0090_00b8, 0x0000_e900]);
        assert_eq!(func_info(&m.rd(), 0x2200), None);
    }

    #[test]
    fn the_innermost_try_around_the_state_catches_by_type() {
        let m = tables();
        let rd = m.rd();
        let c = find_catch(&rd, FI, 2, 0x6000).unwrap();
        assert_eq!((c.low, c.high, c.code, c.at), (1, 2, 0xaaa0, -0x24));
        assert_eq!((c.by_ref, c.offset, c.size, c.copy), (false, 0, 12, 0));
        // the same type by its name; by reference, at its offset in the object
        let c = find_catch(&rd, FI, 1, 0x7000).unwrap();
        assert_eq!((c.code, c.at, c.by_ref), (0xaaa1, -0x30, true));
        assert_eq!((c.offset, c.size, c.copy), (4, 20, 0xccc0));
        // a type the inner try does not catch: the outer one's catch (...)
        let c = find_catch(&rd, FI, 2, 0x8000).unwrap();
        assert_eq!((c.low, c.high, c.code, c.at), (0, 3, 0xaaa2, 0));
        // outside the inner try
        assert_eq!(find_catch(&rd, FI, 3, 0x6000).unwrap().code, 0xaaa2);
        assert_eq!(find_catch(&rd, FI, 0, 0x6000).unwrap().code, 0xaaa2);
        // in a catch block of the outer try (state 4), and before any try (-1): nobody
        assert_eq!(find_catch(&rd, FI, 4, 0x6000), None);
        assert_eq!(find_catch(&rd, FI, -1, 0x6000), None);
    }

    #[test]
    fn cleanup_code_runs_from_the_state_down() {
        let m = tables();
        let rd = m.rd();
        assert_eq!(cleanups(&rd, FI, 4, -1), (vec![0xc4], -1));
        assert_eq!(cleanups(&rd, FI, 3, 1), (vec![0xc3], 1));
        assert_eq!(cleanups(&rd, FI, 3, 2), (vec![0xc3], 2));
        assert_eq!(cleanups(&rd, FI, 2, 0), (vec![0xc1], 0));
        assert_eq!(cleanups(&rd, FI, 1, 1), (vec![], 1));
        assert_eq!(cleanups(&rd, FI, -1, -1), (vec![], -1));
        // a state the function does not have: nothing is run
        assert_eq!(cleanups(&rd, FI, 9, -1), (vec![], 9));
    }
}
