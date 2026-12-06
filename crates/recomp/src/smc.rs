//! Self-modifying code. Old renderers write immediates, displacements and branch offsets of
//! their own inner loops (`mov [code address], x`, also x87 stores such as Test Drive 4's
//! `fstp dword [code address]`), and some rewrite code from a patch table (Future Cop: one per
//! pixel format, 555/565). Fields that are exactly an operand are read from guest memory by
//! the generated code; instructions whose other bytes change get one version per encoding the
//! table can produce, chosen at run time by comparing the bytes in guest memory. What the game
//! has beyond these stores comes in `SmcSpec`.

use crate::discover::{Code, Program};
use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic, OpKind, Register};
use std::collections::{BTreeMap, HashMap};

/// A patch table in the game's data: entries of a size in bits (1 byte), a code address and
/// one value per variant (4 bytes each); a zero size ends it.
#[derive(Clone, Copy, Debug)]
pub struct PatchTable {
    /// where it is (in the version that runs)
    pub at: u32,
    /// values per entry (Future Cop: 2, the pixel formats)
    pub variants: usize,
}

/// What a game's self-modifying code has beyond `mov [code address], x` and x87 stores.
#[derive(Clone, Debug, Default)]
pub struct SmcSpec {
    pub patch_tables: Vec<PatchTable>,
    /// instructions whose 32-bit immediate the platform layer rewrites (read from guest memory)
    pub imm_fields: Vec<u32>,
}

/// A code field written at run time: its guest address and size in bytes.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub at: u32,
    pub size: u32,
}

#[derive(Default)]
pub struct Smc {
    /// instruction address -> its immediate (for branches: the offset), read at run time
    pub imm: HashMap<u32, Field>,
    /// instruction address -> its memory displacement, read at run time
    pub disp: HashMap<u32, Field>,
    /// instruction address -> the other encodings it can be rewritten to (same length)
    pub variants: HashMap<u32, Vec<(Vec<u8>, Instruction)>>,
}

impl Smc {
    pub fn find(prog: &Program, code: &mut Code, spec: &SmcSpec) -> Smc {
        let mut starts: Vec<u32> = prog
            .fns
            .values()
            .flat_map(|f| f.ins.iter().copied())
            .collect();
        starts.sort_unstable();
        starts.dedup();

        // fields: what `mov [code address], x` and the x87 stores write (Test Drive 4 stores
        // its near plane with `fstp dword [code]`), and the patch table's entries
        let mut fields: BTreeMap<u32, (u32, Option<Vec<u32>>)> = BTreeMap::new();
        for &a in &starts {
            let i = code.at(a).unwrap();
            if matches!(
                i.mnemonic(),
                Mnemonic::Mov | Mnemonic::Fst | Mnemonic::Fstp | Mnemonic::Fist | Mnemonic::Fistp
            )
                && i.op0_kind() == OpKind::Memory
                && i.memory_base() == Register::None
                && i.memory_index() == Register::None
                && code.img.is_code(i.memory_displacement32())
            {
                fields.insert(
                    i.memory_displacement32(),
                    (i.memory_size().size() as u32, None),
                );
            }
        }
        let table: Vec<(u32, u32, Vec<u32>)> = spec
            .patch_tables
            .iter()
            .flat_map(|t| patch_table(code, t))
            .collect();
        for (f, n, v) in &table {
            fields.insert(*f, (*n, Some(v.clone())));
        }

        let mut smc = Smc::default();
        let mut rewritten = Vec::new();
        for (&f, &(n, ref vals)) in &fields {
            let k = starts.partition_point(|&a| a <= f);
            let Some(&a) = k.checked_sub(1).map(|k| &starts[k]) else {
                continue;
            };
            let i = code.at(a).unwrap();
            if f >= a + i.len() as u32 {
                eprintln!("warning: code field {f:#x} is not inside a decoded instruction");
                continue;
            }
            let co = offsets(code, a);
            let off = (f - a) as usize;
            let field = Field { at: f, size: n };
            if co.has_immediate()
                && off == co.immediate_offset()
                && n as usize == co.immediate_size()
            {
                smc.imm.insert(a, field);
            } else if co.has_displacement()
                && off == co.displacement_offset()
                && n as usize == co.displacement_size()
            {
                smc.disp.insert(a, field);
            } else if vals.is_some() {
                // every instruction the field overlaps
                rewritten.extend(starts[k - 1..].iter().copied().take_while(|&s| s < f + n));
            } else {
                eprintln!("warning: code field {f:#x} is not an operand of `{i}` at {a:#x}");
            }
        }

        // immediates the platform layer rewrites (Future Cop: the Glide walker's colour clamps)
        for &a in &spec.imm_fields {
            if starts.binary_search(&a).is_err() {
                continue;
            }
            let co = offsets(code, a);
            assert!(co.immediate_size() == 4, "no 32-bit immediate at {a:#x}");
            smc.imm.insert(
                a,
                Field {
                    at: a + co.immediate_offset() as u32,
                    size: 4,
                },
            );
        }

        // the code as each variant's table values leave it
        let variants = spec
            .patch_tables
            .iter()
            .map(|t| t.variants)
            .max()
            .unwrap_or(0);
        let images: Vec<HashMap<u32, u8>> = (0..variants)
            .map(|k| {
                let mut img = HashMap::new();
                for (f, n, v) in &table {
                    let (f, n) = (*f, *n);
                    let Some(v) = v.get(k) else { continue };
                    for (j, b) in v.to_le_bytes().iter().take(n as usize).enumerate() {
                        img.insert(f + j as u32, *b);
                    }
                }
                img
            })
            .collect();
        rewritten.sort_unstable();
        rewritten.dedup();
        for a in rewritten {
            let i = code.at(a).unwrap();
            let orig = code.img.read(a, i.len()).unwrap();
            let mut vs: Vec<(Vec<u8>, Instruction)> = Vec::new();
            for img in &images {
                let b: Vec<u8> = orig
                    .iter()
                    .enumerate()
                    .map(|(j, &x)| *img.get(&(a + j as u32)).unwrap_or(&x))
                    .collect();
                if b == orig || vs.iter().any(|v| v.0 == b) {
                    continue;
                }
                let v = Decoder::with_ip(32, &b, a as u64, DecoderOptions::NONE).decode();
                assert!(
                    !v.is_invalid() && v.len() == i.len(),
                    "rewritten instruction at {a:#x} changes its length"
                );
                vs.push((b, v));
            }
            smc.variants.insert(a, vs);
        }
        smc
    }

    /// Targets of rewritten branches (discovery must decode them as code too).
    pub fn variant_targets(&self) -> impl Iterator<Item = u32> + '_ {
        self.variants.values().flatten().filter_map(|(_, v)| {
            (v.flow_control() != FlowControl::Next && v.op0_kind() == OpKind::NearBranch32)
                .then(|| v.near_branch32())
        })
    }
}

fn patch_table(code: &Code, t: &PatchTable) -> Vec<(u32, u32, Vec<u32>)> {
    let mut out = Vec::new();
    let mut at = t.at;
    loop {
        let bits = code.img.byte(at);
        if bits == 0 {
            break;
        }
        let f = code.img.u32(at + 1);
        assert!(
            code.img.is_code(f),
            "patch table entry {at:#x} points outside the code"
        );
        out.push((
            f,
            bits as u32 / 8,
            (0..t.variants as u32)
                .map(|k| code.img.u32(at + 5 + 4 * k))
                .collect(),
        ));
        at += 5 + 4 * t.variants as u32;
    }
    out
}

fn offsets(code: &Code, a: u32) -> iced_x86::ConstantOffsets {
    let bytes = code.img.read(a, 16).unwrap();
    let mut d = Decoder::with_ip(32, &bytes, a as u64, DecoderOptions::NONE);
    let i = d.decode();
    d.get_constant_offsets(&i)
}
