//! MMX: the 64-bit integer vector instructions on `Cpu::mm`, plus the integer instructions SSE
//! and SSE2 added for MMX registers (pavgb, pminub, pshufw, pmovmskb, psadbw, pmuludq...).
//! Games ask CPUID for MMX because these paths are faster than their plain ones, so they are
//! lifted to the host's SSE: an MMX register is the low half of a 128-bit vector (the high
//! half is zero and never read back), one host instruction for most guest ones.
//!
//! The MMX registers are kept apart from the x87 registers (on the CPU they are the same):
//! code switches between the two with emms, and nothing seen so far reads one as the other.

use super::{Lifter, mf};
use crate::rt::Cpu;
use cranelift_codegen::ir::{
    ConstantData, Endianness, InstBuilder, Type, Value, condcodes::IntCC, types::*,
};
use iced_x86::{Instruction, Mnemonic, OpKind, Register};
use std::mem::offset_of;

/// The MMX instructions lifted here (movd/movq/movntq and emms in `Lifter::mmx_move`).
pub fn is_mmx(m: Mnemonic) -> bool {
    use Mnemonic::*;
    matches!(
        m,
        Paddb
            | Paddw
            | Paddd
            | Paddq
            | Psubb
            | Psubw
            | Psubd
            | Psubq
            | Paddsb
            | Paddsw
            | Paddusb
            | Paddusw
            | Psubsb
            | Psubsw
            | Psubusb
            | Psubusw
            | Pmullw
            | Pmulhw
            | Pmulhuw
            | Pmuludq
            | Pmaddwd
            | Pand
            | Pandn
            | Por
            | Pxor
            | Pcmpeqb
            | Pcmpeqw
            | Pcmpeqd
            | Pcmpgtb
            | Pcmpgtw
            | Pcmpgtd
            | Packsswb
            | Packssdw
            | Packuswb
            | Punpcklbw
            | Punpcklwd
            | Punpckldq
            | Punpckhbw
            | Punpckhwd
            | Punpckhdq
            | Psllw
            | Pslld
            | Psllq
            | Psrlw
            | Psrld
            | Psrlq
            | Psraw
            | Psrad
            | Pavgb
            | Pavgw
            | Pminub
            | Pmaxub
            | Pminsw
            | Pmaxsw
            | Psadbw
            | Pshufw
            | Pextrw
            | Pinsrw
            | Pmovmskb
    )
}

/// The offset of an MMX register in `Cpu`.
fn mm_off(r: Register) -> i32 {
    (offset_of!(Cpu, mm) + 8 * (r.number() - Register::MM0.number())) as i32
}

/// The lane type an instruction works on.
fn lanes(m: Mnemonic) -> Type {
    use Mnemonic::*;
    match m {
        Paddb | Psubb | Paddsb | Paddusb | Psubsb | Psubusb | Pcmpeqb | Pcmpgtb | Pavgb
        | Pminub | Pmaxub => I8X16,
        Paddd | Psubd | Pcmpeqd | Pcmpgtd => I32X4,
        Paddq | Psubq | Pand | Pandn | Por | Pxor => I64X2,
        _ => I16X8,
    }
}

/// The byte shuffle of `[dst, src]` (dst bytes 0-7, src bytes 8-15) for an unpack.
fn unpack_mask(m: Mnemonic) -> [u8; 8] {
    use Mnemonic::*;
    match m {
        Punpcklbw => [0, 8, 1, 9, 2, 10, 3, 11],
        Punpckhbw => [4, 12, 5, 13, 6, 14, 7, 15],
        Punpcklwd => [0, 1, 8, 9, 2, 3, 10, 11],
        Punpckhwd => [4, 5, 12, 13, 6, 7, 14, 15],
        Punpckldq => [0, 1, 2, 3, 8, 9, 10, 11],
        _ => [4, 5, 6, 7, 12, 13, 14, 15],
    }
}

fn le() -> cranelift_codegen::ir::MemFlagsData {
    mf().with_endianness(Endianness::Little)
}

impl Lifter<'_, '_> {
    fn mm_get(&mut self, r: Register) -> Value {
        self.b.ins().load(I64, mf(), self.cpu, mm_off(r))
    }

    fn mm_set(&mut self, r: Register, v: Value) {
        self.b.ins().store(mf(), v, self.cpu, mm_off(r));
    }

    /// Operand `k`: an MMX register or 64 bits of memory.
    fn mm_src(&mut self, i: &Instruction, k: u32) -> Value {
        match i.op_kind(k) {
            OpKind::Register => self.mm_get(i.op_register(k)),
            _ => self.rd(i, k, 8),
        }
    }

    /// A 64-bit value as the low half of a vector of type `t`.
    fn vec(&mut self, v: Value, t: Type) -> Value {
        let x = self.b.ins().scalar_to_vector(I64X2, v);
        self.retype(x, t)
    }

    /// `lo` and `hi` as one vector of type `t`.
    fn pair(&mut self, lo: Value, hi: Value, t: Type) -> Value {
        let x = self.b.ins().scalar_to_vector(I64X2, lo);
        let x = self.b.ins().insertlane(x, hi, 1);
        self.retype(x, t)
    }

    fn retype(&mut self, v: Value, t: Type) -> Value {
        if self.b.func.dfg.value_type(v) == t {
            v
        } else {
            self.b.ins().bitcast(t, le(), v)
        }
    }

    /// The low 64 bits of a vector.
    fn low64(&mut self, v: Value) -> Value {
        let x = self.retype(v, I64X2);
        self.b.ins().extractlane(x, 0)
    }

    /// The bytes of `v` (I8X16) picked by `mask` into the low 8 bytes.
    fn shuffle8(&mut self, v: Value, mask: [u8; 8]) -> Value {
        let mut bytes = mask.to_vec();
        bytes.extend(0..8u8);
        let imm = self.b.func.dfg.immediates.push(ConstantData::from(bytes));
        self.b.ins().shuffle(v, v, imm)
    }

    /// One MMX instruction (`is_mmx`).
    pub(super) fn mmx(&mut self, i: &Instruction) {
        use Mnemonic::*;
        let m = i.mnemonic();
        match m {
            Psllw | Pslld | Psllq | Psrlw | Psrld | Psrlq | Psraw | Psrad => {
                return self.mmx_shift(i);
            }
            Pextrw => {
                let a = self.mm_get(i.op1_register());
                let s = self.b.ins().ushr_imm_u(a, 16 * (i.immediate8() & 3) as i64);
                let w = self.b.ins().band_imm_u(s, 0xffff);
                let w = self.b.ins().ireduce(I32, w);
                return self.wr(i, 0, w);
            }
            Pmovmskb => {
                let a = self.mm_get(i.op1_register());
                let v = self.vec(a, I8X16);
                let bits = self.b.ins().vhigh_bits(I32, v);
                return self.wr(i, 0, bits);
            }
            _ => {}
        }
        let dst = i.op0_register();
        let a = self.mm_get(dst);
        let r = match m {
            Pinsrw => {
                let w = match i.op1_kind() {
                    OpKind::Register => {
                        let v = self.rd(i, 1, 4);
                        self.b.ins().ireduce(I16, v)
                    }
                    _ => self.rd(i, 1, 2),
                };
                let w = self.b.ins().uextend(I64, w);
                let at = 16 * (i.immediate8() & 3) as i64;
                let w = self.b.ins().ishl_imm_u(w, at);
                let keep = self.b.ins().band_imm_u(a, !(0xffffi64 << at));
                self.b.ins().bor(keep, w)
            }
            Pshufw => {
                let b = self.mm_src(i, 1);
                let v = self.vec(b, I8X16);
                let k = i.immediate8();
                let mut mask = [0u8; 8];
                for w in 0..4 {
                    let from = (k >> (2 * w)) & 3;
                    mask[2 * w] = 2 * from;
                    mask[2 * w + 1] = 2 * from + 1;
                }
                let r = self.shuffle8(v, mask);
                self.low64(r)
            }
            Pmuludq => {
                let b = self.mm_src(i, 1);
                let x = self.b.ins().band_imm_u(a, 0xffff_ffff);
                let y = self.b.ins().band_imm_u(b, 0xffff_ffff);
                self.b.ins().imul(x, y)
            }
            Psadbw => {
                let b = self.mm_src(i, 1);
                let (x, y) = (self.vec(a, I8X16), self.vec(b, I8X16));
                let hi = self.b.ins().umax(x, y);
                let lo = self.b.ins().umin(x, y);
                let d = self.b.ins().isub(hi, lo);
                let d = self.low64(d);
                // the eight byte differences summed: pairs, then quads, then halves
                let mut s = d;
                for (shift, mask) in [(8, 0x00ff_00ff_00ff_00ffi64), (16, 0x0000_ffff_0000_ffff)] {
                    let even = self.b.ins().band_imm_u(s, mask);
                    let odd = self.b.ins().ushr_imm_u(s, shift);
                    let odd = self.b.ins().band_imm_u(odd, mask);
                    s = self.b.ins().iadd(even, odd);
                }
                let hi = self.b.ins().ushr_imm_u(s, 32);
                let s = self.b.ins().iadd(s, hi);
                self.b.ins().band_imm_u(s, 0xffff)
            }
            Packsswb | Packssdw | Packuswb => {
                let b = self.mm_src(i, 1);
                let t = if m == Packssdw { I32X4 } else { I16X8 };
                let v = self.pair(a, b, t);
                let r = match m {
                    Packuswb => self.b.ins().unarrow(v, v),
                    _ => self.b.ins().snarrow(v, v),
                };
                self.low64(r)
            }
            Punpcklbw | Punpcklwd | Punpckldq | Punpckhbw | Punpckhwd | Punpckhdq => {
                // the low forms read only 32 bits of memory
                let b = match i.op1_kind() {
                    OpKind::Memory if matches!(m, Punpcklbw | Punpcklwd | Punpckldq) => {
                        let v = self.rd(i, 1, 4);
                        self.b.ins().uextend(I64, v)
                    }
                    _ => self.mm_src(i, 1),
                };
                let v = self.pair(a, b, I8X16);
                let r = self.shuffle8(v, unpack_mask(m));
                self.low64(r)
            }
            Pmulhw | Pmulhuw => {
                let b = self.mm_src(i, 1);
                let (x, y) = (self.vec(a, I16X8), self.vec(b, I16X8));
                let sixteen = self.iconst(I32, 16);
                let r = if m == Pmulhw {
                    let x = self.b.ins().swiden_low(x);
                    let y = self.b.ins().swiden_low(y);
                    let p = self.b.ins().imul(x, y);
                    let p = self.b.ins().sshr(p, sixteen);
                    self.b.ins().snarrow(p, p)
                } else {
                    let x = self.b.ins().uwiden_low(x);
                    let y = self.b.ins().uwiden_low(y);
                    let p = self.b.ins().imul(x, y);
                    let p = self.b.ins().ushr(p, sixteen);
                    self.b.ins().unarrow(p, p)
                };
                self.low64(r)
            }
            Pmaddwd => {
                let b = self.mm_src(i, 1);
                let (x, y) = (self.vec(a, I16X8), self.vec(b, I16X8));
                // the pattern Cranelift lowers to one pmaddwd
                let (xl, yl) = (self.b.ins().swiden_low(x), self.b.ins().swiden_low(y));
                let (xh, yh) = (self.b.ins().swiden_high(x), self.b.ins().swiden_high(y));
                let lo = self.b.ins().imul(xl, yl);
                let hi = self.b.ins().imul(xh, yh);
                let r = self.b.ins().iadd_pairwise(lo, hi);
                self.low64(r)
            }
            _ => {
                let b = self.mm_src(i, 1);
                let t = lanes(m);
                let (x, y) = (self.vec(a, t), self.vec(b, t));
                let ins = self.b.ins();
                let r = match m {
                    Paddb | Paddw | Paddd | Paddq => ins.iadd(x, y),
                    Psubb | Psubw | Psubd | Psubq => ins.isub(x, y),
                    Paddsb | Paddsw => ins.sadd_sat(x, y),
                    Paddusb | Paddusw => ins.uadd_sat(x, y),
                    Psubsb | Psubsw => ins.ssub_sat(x, y),
                    Psubusb | Psubusw => ins.usub_sat(x, y),
                    Pmullw => ins.imul(x, y),
                    Pand => ins.band(x, y),
                    Por => ins.bor(x, y),
                    Pxor => ins.bxor(x, y),
                    Pandn => ins.band_not(y, x),
                    Pcmpeqb | Pcmpeqw | Pcmpeqd => ins.icmp(IntCC::Equal, x, y),
                    Pcmpgtb | Pcmpgtw | Pcmpgtd => ins.icmp(IntCC::SignedGreaterThan, x, y),
                    Pavgb | Pavgw => ins.avg_round(x, y),
                    Pminub => ins.umin(x, y),
                    Pmaxub => ins.umax(x, y),
                    Pminsw => ins.smin(x, y),
                    Pmaxsw => ins.smax(x, y),
                    _ => panic!("{m:?} passed the support check but has no lifting"),
                };
                self.low64(r)
            }
        };
        self.mm_set(dst, r);
    }

    /// psll/psrl/psra: a count of the lane width or more clears the lanes (psra: fills them
    /// with the sign), where the host's shifts would take it modulo the width.
    fn mmx_shift(&mut self, i: &Instruction) {
        use Mnemonic::*;
        let m = i.mnemonic();
        let (bits, t) = match m {
            Psllw | Psrlw | Psraw => (16, I16X8),
            Pslld | Psrld | Psrad => (32, I32X4),
            _ => (64, I64X2),
        };
        let arith = matches!(m, Psraw | Psrad);
        let dst = i.op0_register();
        let a = self.mm_get(dst);
        let x = self.vec(a, t);
        let shift = |s: &mut Self, n: Value| match m {
            Psllw | Pslld | Psllq => s.b.ins().ishl(x, n),
            Psrlw | Psrld | Psrlq => s.b.ins().ushr(x, n),
            _ => s.b.ins().sshr(x, n),
        };
        let r = if i.op1_kind() == OpKind::Immediate8 {
            let n = i.immediate8() as i64;
            if n >= bits && !arith {
                self.iconst(I64, 0)
            } else {
                let n = self.iconst(I32, n.min(bits - 1));
                let r = shift(self, n);
                self.low64(r)
            }
        } else {
            let n = self.mm_src(i, 1);
            let big = self
                .b
                .ins()
                .icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, n, bits);
            let most = self.iconst(I64, bits - 1);
            let n = self.b.ins().select(big, most, n);
            let n = self.b.ins().ireduce(I32, n);
            let r = shift(self, n);
            let r = self.low64(r);
            if arith {
                r
            } else {
                let zero = self.iconst(I64, 0);
                self.b.ins().select(big, zero, r)
            }
        };
        self.mm_set(dst, r);
    }
}
