//! Finding functions without a disassembler's export: through calls, through addresses in
//! instruction operands and in data, and not in jump tables or data decoded as code. Needs no
//! game files.

use iced_x86::BlockEncoderOptions;
use iced_x86::code_asm::*;
use recomp::discover::{Code, Program, find_functions};
use recomp::image::{Image, Section};

const TEXT: u32 = 0x401000;
const DATA: u32 = 0x402000;

#[test]
fn finds_functions() {
    let (found, want) = callbacks(".text");
    assert_eq!(found, want[..4]);
}

/// Watcom's linker keeps library functions nothing calls; they are found from the end of the
/// code before them (so a word of data pointing into one does not make a function there).
#[test]
fn finds_unreferenced_functions_in_watcom_code() {
    let (found, want) = callbacks("AUTO");
    assert_eq!(found, want);
}

/// The functions found in a small program whose code section is named `text`, and the five
/// functions it has: the entry, one called, one passed as a callback, one stored in data and
/// one nothing refers to.
fn callbacks(text_name: &str) -> (Vec<u32>, Vec<u32>) {
    let mut a = CodeAssembler::new(32).unwrap();
    let (mut called, mut pushed, mut stored) =
        (a.create_label(), a.create_label(), a.create_label());
    // entry: calls one function, passes another's address (a callback)
    a.call(called).unwrap();
    a.push(0x7777_7777).unwrap(); // patched below: the callback's address
    a.ret().unwrap();
    a.int3().unwrap();
    a.set_label(&mut called).unwrap();
    a.mov(eax, 1).unwrap();
    a.ret().unwrap();
    a.int3().unwrap();
    a.set_label(&mut pushed).unwrap();
    a.mov(eax, 2).unwrap();
    a.ret().unwrap();
    a.int3().unwrap();
    a.set_label(&mut stored).unwrap();
    a.mov(eax, 3).unwrap();
    a.ret().unwrap();
    a.int3().unwrap();
    // never referenced
    let mut unused = a.create_label();
    a.set_label(&mut unused).unwrap();
    a.mov(eax, 4).unwrap();
    a.ret().unwrap();
    let r = a
        .assemble_options(
            TEXT as u64,
            BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS,
        )
        .unwrap();
    let at = |l: &CodeLabel| r.label_ip(l).unwrap() as u32;
    let mut text = r.inner.code_buffer.clone();
    // `push imm32` is 68 xx xx xx xx, right after the 5-byte call
    text[6..10].copy_from_slice(&at(&pushed).to_le_bytes());
    text.resize(0x1000, 0xcc);
    // data: a pointer to a function, and one into the middle of an instruction (`mov eax, 3`
    // is 5 bytes; data that merely looks like an address)
    let mut data = Vec::new();
    data.extend(at(&stored).to_le_bytes());
    data.extend((at(&stored) + 2).to_le_bytes());
    data.resize(0x100, 0);
    let n = data.len() as u32;
    let img = Image {
        relocs: None,
        data: [text, data].concat(),
        base: 0x400000,
        entry: TEXT,
        sections: vec![
            Section {
                name: text_name.into(),
                va: TEXT,
                vsize: 0x1000,
                raw: 0,
                rsize: 0x1000,
                exec: true,
            },
            Section {
                name: ".data".into(),
                va: DATA,
                vsize: n,
                raw: 0x1000,
                rsize: n,
                exec: false,
            },
        ],
    };
    let mut code = Code::new(&img);
    let found: Vec<u32> = find_functions(&mut code, &[(TEXT, "entry".into())])
        .iter()
        .map(|f| f.0)
        .collect();
    let want = vec![TEXT, at(&called), at(&pushed), at(&stored), at(&unused)];
    (found, want)
}

/// A switch's jump table right after a call that does not return (`_exit`), as MSVC lays it
/// out: decoding must not run on into the table (whose bytes decode as `in`, which would make
/// the function, known only from a pointer in data, look like data). Gun Metal's 0x4d5a60.
#[test]
fn table_after_noreturn_call() {
    let f = TEXT + 0x10;
    let (case0, case1, exit) = (TEXT + 0xe5, TEXT + 0xf0, TEXT + 0x100);
    let mut text = vec![0xcc; 0x1000];
    text[0] = 0xc3; // the entry: ret
    let mut put = |at: u32, b: &[u8]| text[(at - TEXT) as usize..][..b.len()].copy_from_slice(b);
    put(f, &[0x83, 0xf8, 0x01, 0x77, 0x07]); // cmp eax,1; ja default
    put(f + 5, &[0xff, 0x24, 0x85]); // jmp [eax*4 + table]
    put(f + 8, &(TEXT + 0x24).to_le_bytes());
    put(f + 12, &[0x6a, 0x00, 0xe8]); // default: push 0; call exit
    put(f + 15, &(exit - (f + 19)).to_le_bytes());
    put(f + 19, &[0x90]);
    put(
        TEXT + 0x24,
        &[case0.to_le_bytes(), case1.to_le_bytes()].concat(),
    ); // e5 .. = in eax,..
    put(case0, &[0xb8, 1, 0, 0, 0, 0xc3]);
    put(case1, &[0xb8, 2, 0, 0, 0, 0xc3]);
    put(exit, &[0xeb, 0xfe]);
    let mut data = f.to_le_bytes().to_vec();
    data.resize(0x100, 0);
    let n = data.len() as u32;
    let img = Image {
        relocs: None,
        data: [text, data].concat(),
        base: 0x400000,
        entry: TEXT,
        sections: vec![
            Section {
                name: ".text".into(),
                va: TEXT,
                vsize: 0x1000,
                raw: 0,
                rsize: 0x1000,
                exec: true,
            },
            Section {
                name: ".data".into(),
                va: DATA,
                vsize: n,
                raw: 0x1000,
                rsize: n,
                exec: false,
            },
        ],
    };
    let mut code = Code::new(&img);
    let found: Vec<u32> = find_functions(&mut code, &[(TEXT, "entry".into())])
        .iter()
        .map(|f| f.0)
        .collect();
    assert_eq!(found, vec![TEXT, f, exit]);
}

/// A code address found as an operand of a candidate just decoded comes before the next
/// candidate from data: else a word of data pointing into that function's middle would come
/// first and split it.
#[test]
fn operands_before_data() {
    let (a, b) = (TEXT + 0x10, TEXT + 0x20);
    let mut text = vec![0xcc; 0x1000];
    text[0] = 0xc3; // the entry: ret
    let mut put = |at: u32, x: &[u8]| text[(at - TEXT) as usize..][..x.len()].copy_from_slice(x);
    put(a, &[0x68]); // push b; pop eax; ret
    put(a + 1, &b.to_le_bytes());
    put(a + 5, &[0x58, 0xc3]);
    put(b, &[0xb8, 1, 0, 0, 0, 0xb9, 2, 0, 0, 0, 0xc3]); // mov eax, 1; mov ecx, 2; ret
    // data: a pointer to a, and one to b's second instruction
    let mut data = [a.to_le_bytes(), (b + 5).to_le_bytes()].concat();
    data.resize(0x100, 0);
    let n = data.len() as u32;
    let img = Image {
        relocs: None,
        data: [text, data].concat(),
        base: 0x400000,
        entry: TEXT,
        sections: vec![
            Section {
                name: ".text".into(),
                va: TEXT,
                vsize: 0x1000,
                raw: 0,
                rsize: 0x1000,
                exec: true,
            },
            Section {
                name: ".data".into(),
                va: DATA,
                vsize: n,
                raw: 0x1000,
                rsize: n,
                exec: false,
            },
        ],
    };
    let mut code = Code::new(&img);
    let found: Vec<u32> = find_functions(&mut code, &[(TEXT, "entry".into())])
        .iter()
        .map(|f| f.0)
        .collect();
    assert_eq!(found, vec![TEXT, a, b]);
}

/// `Program::build` with known boundaries: decoding stops at a jump table behind a call that
/// does not return, and the table's bytes are noted.
#[test]
fn build_stops_at_table() {
    let f = TEXT + 0x10;
    let (case0, case1, exit) = (TEXT + 0xe5, TEXT + 0xf0, TEXT + 0x100);
    let mut text = vec![0xcc; 0x1000];
    let mut put = |at: u32, b: &[u8]| text[(at - TEXT) as usize..][..b.len()].copy_from_slice(b);
    put(f, &[0x83, 0xf8, 0x01, 0x77, 0x07]); // cmp eax,1; ja default
    put(f + 5, &[0xff, 0x24, 0x85]); // jmp [eax*4 + table]
    put(f + 8, &(TEXT + 0x24).to_le_bytes());
    put(f + 12, &[0x6a, 0x00, 0xe8]); // default: push 0; call exit
    put(f + 15, &(exit - (f + 19)).to_le_bytes());
    put(f + 19, &[0x90]);
    put(
        TEXT + 0x24,
        &[case0.to_le_bytes(), case1.to_le_bytes()].concat(),
    );
    put(case0, &[0xb8, 1, 0, 0, 0, 0xc3]);
    put(case1, &[0xb8, 2, 0, 0, 0, 0xc3]);
    put(exit, &[0xeb, 0xfe]);
    let img = Image {
        relocs: None,
        data: text,
        base: 0x400000,
        entry: f,
        sections: vec![Section {
            name: ".text".into(),
            va: TEXT,
            vsize: 0x1000,
            raw: 0,
            rsize: 0x1000,
            exec: true,
        }],
    };
    let mut code = Code::new(&img);
    let prog = Program::build(
        &mut code,
        &[(f, exit, "f".into()), (exit, exit + 2, "exit".into())],
    );
    let func = &prog.fns[&f];
    assert_eq!(func.table_bytes, vec![(TEXT + 0x24, TEXT + 0x2c)]);
    assert!(
        func.ins.range(TEXT + 0x24..TEXT + 0x2c).next().is_none(),
        "decoded into the table"
    );
    assert!(func.ins.contains(&case0) && func.ins.contains(&case1) && func.ins.contains(&(f + 19)));
}

/// A switch with more cases than 512 (Granny's script interpreter has 709): the cases behind
/// the 512th are found too.
#[test]
fn a_big_table_is_read_whole() {
    const CASES: u32 = 709;
    let f = TEXT + 0x10;
    let table = TEXT + 0x24;
    let (common, last) = (TEXT + 0xc00, TEXT + 0xc10);
    let mut text = vec![0xcc; 0x1000];
    let mut put = |at: u32, b: &[u8]| text[(at - TEXT) as usize..][..b.len()].copy_from_slice(b);
    put(f, &[0x3d]); // cmp eax, CASES - 1
    put(f + 1, &(CASES - 1).to_le_bytes());
    put(f + 5, &[0x77, 0x07]); // ja default
    put(f + 7, &[0xff, 0x24, 0x85]); // jmp [eax*4 + table]
    put(f + 10, &table.to_le_bytes());
    put(f + 14, &[0xc3]); // default: ret
    for k in 0..CASES {
        let case = if k == CASES - 1 { last } else { common };
        put(table + 4 * k, &case.to_le_bytes());
    }
    put(common, &[0xb8, 1, 0, 0, 0, 0xc3]);
    put(last, &[0xb8, 2, 0, 0, 0, 0xc3]);
    let img = Image {
        relocs: None,
        data: text,
        base: 0x400000,
        entry: f,
        sections: vec![Section {
            name: ".text".into(),
            va: TEXT,
            vsize: 0x1000,
            raw: 0,
            rsize: 0x1000,
            exec: true,
        }],
    };
    let mut code = Code::new(&img);
    let prog = Program::build(&mut code, &[(f, last + 6, "f".into())]);
    let func = &prog.fns[&f];
    assert_eq!(func.table_bytes, vec![(table, table + 4 * CASES)]);
    assert!(func.ins.contains(&common));
    assert!(func.ins.contains(&last), "the last case was not found");
}

/// A word of data that points at the last byte of a backward `jne rel32` (ff) reads as
/// `call far [edi+5Eh]` (ff 5f 5e) with the `pop edi; pop esi` after it: compiled 32-bit code
/// has no far calls, so it is no function, and the real function around it (known only from
/// a later operand) is not pushed out. Recoil's 0x41f6f0 (a save game callback) and the
/// data word 0x41f886.
#[test]
fn far_call_is_no_function() {
    let (f, g) = (TEXT + 0x10, TEXT + 0x80);
    let mut text = vec![0xcc; 0x1000];
    text[0] = 0xc3; // the entry: ret
    let mut put = |at: u32, x: &[u8]| text[(at - TEXT) as usize..][..x.len()].copy_from_slice(x);
    // f: push ebx; push esi; push edi; sub esp, 80h; mov eax, 1
    put(
        f,
        &[
            0x53, 0x56, 0x57, 0x81, 0xec, 0x80, 0, 0, 0, 0xb8, 1, 0, 0, 0,
        ],
    );
    // loop: dec eax; jne loop (rel32 -7: f9 ff ff ff); pop edi; pop esi; pop ebx; add esp, 80h; ret
    let lp = f + 14;
    put(
        lp,
        &[
            0x48, 0x0f, 0x85, 0xf9, 0xff, 0xff, 0xff, 0x5f, 0x5e, 0x5b, 0x81, 0xc4, 0x80, 0, 0, 0,
            0xc3,
        ],
    );
    let tail = lp + 6; // the jne's last byte
    // g: mov edx, f; ret
    put(g, &[0xba]);
    put(g + 1, &f.to_le_bytes());
    put(g + 5, &[0xc3]);
    let mut data = [tail.to_le_bytes(), g.to_le_bytes()].concat();
    data.resize(0x100, 0);
    let n = data.len() as u32;
    let img = Image {
        relocs: None,
        data: [text, data].concat(),
        base: 0x400000,
        entry: TEXT,
        sections: vec![
            Section {
                name: ".text".into(),
                va: TEXT,
                vsize: 0x1000,
                raw: 0,
                rsize: 0x1000,
                exec: true,
            },
            Section {
                name: ".data".into(),
                va: DATA,
                vsize: n,
                raw: 0x1000,
                rsize: n,
                exec: false,
            },
        ],
    };
    let mut code = Code::new(&img);
    let found: Vec<u32> = find_functions(&mut code, &[(TEXT, "entry".into())])
        .iter()
        .map(|f| f.0)
        .collect();
    assert_eq!(found, vec![TEXT, f, g]);
}

/// An image with relocations: only the words .reloc names count as pointers. Two words in
/// .data point at code; only the relocated one makes a function (the other is text or a
/// number that happens to read like an address).
#[test]
fn relocations_name_the_pointers() {
    let found = |relocs: bool| -> Vec<u32> {
        let img = Image::parse(pe_with_pointers(relocs));
        let mut code = Code::new(&img);
        find_functions(&mut code, &[(img.entry, "entry".into())])
            .into_iter()
            .map(|f| f.0 - img.base)
            .collect()
    };
    assert_eq!(found(true), [0x1000, 0x1010]);
    assert_eq!(
        found(false),
        [0x1000, 0x1010, 0x1020],
        "without .reloc: every word"
    );
}

/// Headers, .text at rva 0x1000 (three functions: `ret`, `mov eax, 1; ret`, `mov eax, 2;
/// ret` at 0x1000, 0x1010, 0x1020), .data at 0x2000 (words pointing at the second and the
/// third), .reloc at 0x3000 naming only the first word (or no relocation directory).
fn pe_with_pointers(relocs: bool) -> Vec<u8> {
    const BASE: u32 = 0x40_0000;
    let mut d = vec![0u8; 0x800];
    let put = |d: &mut Vec<u8>, at: usize, b: &[u8]| d[at..at + b.len()].copy_from_slice(b);
    let w32 = |d: &mut Vec<u8>, at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_le_bytes());
    let w16 = |d: &mut Vec<u8>, at: usize, v: u16| d[at..at + 2].copy_from_slice(&v.to_le_bytes());
    put(&mut d, 0, b"MZ");
    let pe = 0x40;
    w32(&mut d, 0x3c, pe as u32);
    put(&mut d, pe, b"PE\0\0");
    w16(&mut d, pe + 4, 0x14c);
    w16(&mut d, pe + 6, 3);
    w16(&mut d, pe + 20, 0xe0);
    let opt = pe + 24;
    w16(&mut d, opt, 0x10b);
    w32(&mut d, opt + 16, 0x1000);
    w32(&mut d, opt + 28, BASE);
    if relocs {
        w32(&mut d, opt + 136, 0x3000);
        w32(&mut d, opt + 140, 12);
    }
    for (k, (name, rva, raw, flags)) in [
        (".text", 0x1000, 0x200, 0x6000_0020u32),
        (".data", 0x2000, 0x400, 0xc000_0040),
        (".reloc", 0x3000, 0x600, 0x4200_0040),
    ]
    .into_iter()
    .enumerate()
    {
        let o = opt + 0xe0 + 40 * k;
        put(&mut d, o, name.as_bytes());
        w32(&mut d, o + 8, 0x200);
        w32(&mut d, o + 12, rva);
        w32(&mut d, o + 16, 0x200);
        w32(&mut d, o + 20, raw);
        w32(&mut d, o + 36, flags);
    }
    put(&mut d, 0x200, &[0xc3]);
    put(&mut d, 0x210, &[0xb8, 1, 0, 0, 0, 0xc3]);
    put(&mut d, 0x220, &[0xb8, 2, 0, 0, 0, 0xc3]);
    w32(&mut d, 0x400, BASE + 0x1010);
    w32(&mut d, 0x404, BASE + 0x1020);
    w32(&mut d, 0x600, 0x2000);
    w32(&mut d, 0x604, 12);
    w16(&mut d, 0x608, 0x3000);
    d
}
