//! Whole-wave sections (decision 0003): code between `s_or_saveexec -1`
//! (or `s_nand_saveexec 0`) and the restore of the saved mask runs in every lane of the console's
//! wave, the inactive ones included, which is how the compiler expands
//! HLSL wave reductions and prefix sums (an identity put into the inactive
//! lanes with `v_cndmask`, then DPP, `v_permlanex16` and `v_readlane`
//! steps). A host lane that is elsewhere cannot run that code, so each
//! section is simulated on the console's lanes with symbolic values, and a
//! value it leaves is lowered by what it turned out to be: the reduction or
//! prefix of one operation over the lanes' (masked) inputs, which DXIL's
//! wave operations compute over the host's active lanes. No instruction
//! sequence is matched; any step the simulation does not model leaves the
//! values it writes unknown.

use std::collections::{HashMap, HashSet};

use crate::gfx10::{Dpp, Fields, NULL, Operand};
use crate::ir::{EXEC, Inst, Program, Reg, Value};

/// An associative operation and its identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    AddU,
    AddF,
    /// A sum of 16-bit floats in the low halves (`v_add_f16`), each addition rounded to 16
    /// bits: not associative, so only the balanced tree over the lanes in their order is
    /// followed (see [`buddies`]), which is how the compiler sums a wave.
    AddH,
    MinU,
    MaxU,
    MinI,
    MaxI,
    MinF,
    MaxF,
    Or,
    And,
    Xor,
}

impl Op {
    fn of(name: &str) -> Option<Op> {
        Some(match name {
            // the low dword of a 64-bit sum (`v_add_co_ci_u32` carries into
            // the high one) is the 32-bit sum of the low dwords
            "v_add_nc_u32" | "v_add_co_u32" => Op::AddU,
            "v_add_f32" => Op::AddF,
            "v_add_f16" => Op::AddH,
            "v_min_u32" => Op::MinU,
            "v_max_u32" => Op::MaxU,
            "v_min_i32" => Op::MinI,
            "v_max_i32" => Op::MaxI,
            "v_min_f32" => Op::MinF,
            "v_max_f32" => Op::MaxF,
            "v_or_b32" => Op::Or,
            "v_and_b32" => Op::And,
            "v_xor_b32" => Op::Xor,
            _ => return None,
        })
    }

    /// Whether `k` leaves the other operand unchanged.
    fn identity(self, k: u32) -> bool {
        match self {
            Op::AddU | Op::AddH | Op::Or | Op::Xor | Op::MaxU => k == 0,
            Op::AddF => k == 0 || k == 0x8000_0000,
            Op::MinU | Op::And => k == u32::MAX,
            Op::MinI => k == 0x7FFF_FFFF,
            Op::MaxI => k == 0x8000_0000,
            Op::MinF => k == 0x7F80_0000,
            Op::MaxF => k == 0xFF80_0000,
        }
    }

    /// Counting a lane twice changes the result.
    fn counts(self) -> bool {
        matches!(self, Op::AddU | Op::AddF | Op::AddH | Op::Xor)
    }
}

/// Whether the lane sets `a` and `b` are the two halves of one aligned run of lanes: lanes
/// 2k and 2k+1, then two such pairs side by side, and so on up to the two halves of the
/// wave. Sums joined only that way form the balanced tree over the lanes in their order,
/// whichever of the two a lane adds to the other (the addition is commutative).
fn buddies(a: u64, b: u64) -> bool {
    let n = a.count_ones();
    if n != b.count_ones() || !n.is_power_of_two() || n == 64 {
        return false;
    }
    let run = |s: u64| {
        let first = s.trailing_zeros();
        (first.is_multiple_of(n) && s >> first == (1u64 << n) - 1).then_some(first)
    };
    match (run(a), run(b)) {
        (Some(x), Some(y)) => x.min(y) % (2 * n) == 0 && x.abs_diff(y) == n,
        _ => false,
    }
}

/// A lane's value inside a section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sym {
    Unknown,
    K(u32),
    /// Value `Value` from before the section, read from console lane `u32`.
    Own(Value, u32),
    /// A uniform value from before the section.
    Uni(Value),
    /// `op` over `lanes` of `mask ? src : ident` (`op` none: one lane).
    Red {
        op: Option<Op>,
        src: Value,
        mask: Value,
        ident: u32,
        lanes: u64,
    },
    /// Low (`!high`) or high (`high`) 32 bits of the 64-bit float sum over
    /// `lanes` of `mask ? f64(lo, hi) : 0.0`.
    Red64F {
        lo: Value,
        hi: Value,
        mask: Value,
        lanes: u64,
        high: bool,
    },
}

/// What a value a section leaves holds in every lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    K(u32),
    Value(Value),
    /// Console lane `u32`'s value of `Value` from before the section, in every lane.
    Lane(Value, u32),
    /// The lane's own `mask ? src : ident`.
    Masked(Value, Value, u32),
    /// `op` over every lane.
    Active(Op, Value, Value, u32),
    /// Low (`!high`) or high (`high`) 32 bits of the 64-bit float sum over every lane.
    ActiveF64(Value, Value, Value, bool),
    /// `op` over the lanes below (`inclusive`: and including) each lane.
    Prefix(Op, Value, Value, u32, bool),
}

/// The section starting at instruction `start` of a block: its restore
/// index and the shapes of the values it writes.
pub(crate) struct Section {
    pub end: usize,
    pub shapes: HashMap<Value, Shape>,
    /// What a `v_readlane_b32` of one lane takes, later in the block, from a
    /// VGPR the section leaves (by the scalar it writes): the last lanes of
    /// a reduction hold it before the first do.
    pub reads: HashMap<Value, Shape>,
}

/// Every whole-wave section of `block`, by start index.
pub(crate) fn sections(p: &Program, block: usize) -> HashMap<usize, Section> {
    let insts = &p.blocks[block].insts;
    let wave: u32 = if p.wave64 { 64 } else { 32 };
    let mut out = HashMap::new();
    let mut i = 0;
    while i < insts.len() {
        let inst = &insts[i];
        // EXEC becomes every lane: `s_or_saveexec -1` or `s_nand_saveexec 0`.
        let all = match inst.name() {
            "s_or_saveexec_b64" | "s_or_saveexec_b32" => Some(Operand::Const(193)),
            "s_nand_saveexec_b64" | "s_nand_saveexec_b32" => Some(Operand::Const(128)),
            _ => None,
        };
        let start = all.is_some_and(
            |k| matches!(&inst.fields, Fields::Sop { src, .. } if src.first() == Some(&k)),
        );
        let saved = match &inst.fields {
            Fields::Sop {
                dst: Some(Operand::Scalar { code, .. }),
                ..
            } if start => inst.write(Reg::S(*code)),
            _ => None,
        };
        let Some(saved) = saved else {
            i += 1;
            continue;
        };
        let end = (i + 1..insts.len()).find(|&j| {
            insts[j].write(Reg::S(EXEC)).is_some()
                && insts[j].read(Reg::S(saved_code(inst))) == Some(saved)
        });
        // A saveexec whose restore is not in the block (it lies in a later one) is no section; the
        // sections after it in the block are still looked for.
        let Some(end) = end else {
            i += 1;
            continue;
        };
        let (vec, uni) = simulate(&insts[i + 1..end], wave, saved);
        let mut reads = HashMap::new();
        for later in insts[end + 1..].iter().filter(|i| i.name() == "v_readlane_b32") {
            if let Fields::Valu(v) = &later.fields
                && let (Some(Operand::Scalar { code, .. }), [Operand::Vector { reg, .. }, lane]) =
                    (v.dst, &v.src[..])
                && let Some(left) = later.read(Reg::V(*reg)).and_then(|x| vec.get(&x))
                && let Some(w) = later.write(Reg::S(code))
                && let Some(l) = lane_number(lane)
                && let Some(&sym) = left.get(l as usize)
                // (a lane's own value stays a lane read)
                && !matches!(sym, Sym::Own(..))
                && let Some(shape) = single(sym, wave)
            {
                reads.insert(w, shape);
            }
        }
        let shapes = shapes(vec, uni, wave);
        out.insert(i, Section { end, shapes, reads });
        i = end + 1;
    }
    out
}

/// Whether a value written inside a whole-wave section is dead by the time code
/// reads it after that section. Reduction trees leave partial sums in scratch
/// VGPRs; the next tree overwrites those registers in every lane before it
/// reads them. A zero placeholder is therefore observationally irrelevant.
pub(crate) fn unseen_after(
    p: &Program,
    sections: &HashMap<usize, HashMap<usize, Section>>,
    (b, start, end): (usize, usize, usize),
    reg: Reg,
    value: Value,
) -> bool {
    let Reg::V(r) = reg else {
        return false;
    };
    if !p.wave64 {
        return false;
    }
    let overwrite = |block_index: usize, instruction_index: usize, old: Value| {
        let block = &p.blocks[block_index];
        let inst = &block.insts[instruction_index];
        let Fields::Valu(f) = &inst.fields else {
            return false;
        };
        let names_register = |op: &Operand| {
            matches!(*op, Operand::Vector { reg, dwords }
                if (u16::from(reg)..u16::from(reg) + u16::from(dwords))
                    .contains(&u16::from(r)))
        };
        matches!(
            inst.name(),
            "v_mov_b32" | "v_cndmask_b32" | "v_permlanex16_b32" | "v_permlane16_b32"
        ) && matches!(f.dst, Some(Operand::Vector { reg, dwords: 1 }) if reg == r)
            && f.dpp.is_none()
            && f.sdwa.is_none()
            && f.opsel == 0
            && !f.src.iter().any(names_register)
            && inst.reads.iter().all(|&(read_reg, read_value)| {
                read_value != old || read_reg == reg
            })
            && inst.write(reg).is_some()
            && sections.get(&block_index).is_some_and(|by_start| {
                by_start.iter().any(|(&section_start, section)| {
                    section_start < instruction_index
                        && instruction_index < section.end
                        && block.insts[section_start].name().ends_with("_b64")
                        && block.insts[section_start + 1..instruction_index]
                            .iter()
                            .all(|i| {
                                i.write(Reg::S(EXEC)).is_none()
                                    && i.write(Reg::S(EXEC + 1)).is_none()
                            })
                })
            })
    };

    let mut todo = vec![value];
    let mut seen = HashSet::new();
    while let Some(current) = todo.pop() {
        if !seen.insert(current) {
            continue;
        }
        for (block_index, block) in p.blocks.iter().enumerate() {
            for phi in &block.phis {
                if phi.args.contains(&current) {
                    if phi.reg != reg {
                        return false;
                    }
                    todo.push(phi.value);
                }
            }
            for (instruction_index, inst) in block.insts.iter().enumerate() {
                let inside = current == value
                    && block_index == b
                    && instruction_index > start
                    && instruction_index < end;
                if !inside
                    && inst.reads.iter().any(|&(_, read)| read == current)
                    && !overwrite(block_index, instruction_index, current)
                {
                    return false;
                }
            }
        }
    }
    true
}

fn saved_code(inst: &Inst) -> u8 {
    match &inst.fields {
        Fields::Sop {
            dst: Some(Operand::Scalar { code, .. }),
            ..
        } => *code,
        _ => NULL,
    }
}

/// The lane `l` reads with DPP, whether it reads 0 instead, and whether it
/// writes; `None` for patterns not modelled.
fn dpp_lane(d: Dpp, l: u32) -> Option<(u32, bool, bool)> {
    match d {
        Dpp::Lanes { sel, .. } => Some(((l & !7) | (sel >> (3 * (l & 7)) & 7), false, true)),
        Dpp::Row {
            ctrl,
            row_mask,
            bank_mask,
            bound_ctrl,
            ..
        } => {
            let (row, pos, n) = (l & !15, l & 15, u32::from(ctrl & 15));
            let enabled = row_mask >> (l >> 4 & 3) & 1 != 0 && bank_mask >> (l >> 2 & 3) & 1 != 0;
            let (src, inside) = match ctrl {
                0..=0xFF => ((l & !3) | (u32::from(ctrl) >> (2 * (l & 3)) & 3), true),
                0x101..=0x10F => (l + n, pos + n < 16),
                0x111..=0x11F => (l.wrapping_sub(n), pos >= n),
                0x121..=0x12F => (row | (pos.wrapping_sub(n) & 15), true),
                0x140 => (l ^ 15, true),
                0x141 => (l ^ 7, true),
                0x150..=0x15F => (row | n, true),
                0x160..=0x16F => (l ^ n, true),
                _ => return None,
            };
            match (inside, bound_ctrl) {
                (true, _) => Some((src, false, enabled)),
                (false, true) => Some((l, true, enabled)),
                (false, false) => Some((l, false, false)),
            }
        }
    }
}

fn combine(op: Op, a: Sym, b: Sym) -> Sym {
    match (a, b) {
        (Sym::K(k), x) | (x, Sym::K(k)) if op.identity(k) => x,
        (
            Sym::Red {
                op: oa,
                src,
                mask,
                ident,
                lanes: la,
            },
            Sym::Red {
                op: ob,
                src: sb,
                mask: mb,
                ident: ib,
                lanes: lb,
            },
        ) if (src, mask, ident) == (sb, mb, ib)
            && op.identity(ident)
            && oa.is_none_or(|o| o == op)
            && ob.is_none_or(|o| o == op)
            && (!op.counts() || la & lb == 0)
            && (op != Op::AddH || buddies(la, lb)) =>
        {
            Sym::Red {
                op: Some(op),
                src,
                mask,
                ident,
                lanes: la | lb,
            }
        }
        _ => Sym::Unknown,
    }
}

/// The lane a `v_readlane_b32` names.
fn lane_number(op: &Operand) -> Option<u32> {
    match *op {
        Operand::Const(c) => crate::resource::inline(c),
        Operand::Literal(x) => Some(x),
        _ => None,
    }
}

/// A scalar operand as one dword while the section is simulated. Values
/// coming from before the section stay as references; values already made
/// inside it retain their symbolic reduction or prefix.
fn scalar_operand(
    inst: &Inst,
    op: &Operand,
    part: u8,
    wide: bool,
    uni: &HashMap<Value, Sym>,
) -> Sym {
    match *op {
        Operand::Scalar { code: NULL, .. } => Sym::K(0),
        Operand::Scalar { code, .. } => code
            .checked_add(part)
            .and_then(|reg| inst.read(Reg::S(reg)))
            .map(|v| uni.get(&v).copied().unwrap_or(Sym::Uni(v)))
            .unwrap_or(Sym::Unknown),
        Operand::Const(c) => match crate::resource::inline(c) {
            Some(k) if part == 0 => Sym::K(k),
            Some(k) if wide && (128..=208).contains(&c) && (k as i32) < 0 => {
                Sym::K(u32::MAX)
            }
            Some(_) => Sym::K(0),
            None => Sym::Unknown,
        },
        Operand::Literal(k) if part == 0 => Sym::K(k),
        Operand::Literal(k) if wide && inst.name().ends_with("_i64") && (k as i32) < 0 => {
            Sym::K(u32::MAX)
        }
        Operand::Literal(_) if wide => Sym::K(0),
        _ => Sym::Unknown,
    }
}

fn scalar_not(value: Sym) -> Sym {
    match value {
        Sym::K(k) => Sym::K(!k),
        _ => Sym::Unknown,
    }
}

fn scalar_binary(op: Op, a: Sym, b: Sym) -> Sym {
    match (a, b) {
        (Sym::K(x), Sym::K(y)) => Sym::K(match op {
            Op::AddU => x.wrapping_add(y),
            Op::Or => x | y,
            Op::And => x & y,
            Op::Xor => x ^ y,
            Op::MinU => x.min(y),
            Op::MaxU => x.max(y),
            Op::MinI => ((x as i32).min(y as i32)) as u32,
            Op::MaxI => ((x as i32).max(y as i32)) as u32,
            _ => return Sym::Unknown,
        }),
        _ => combine(op, a, b),
    }
}

/// Scalar ALU inside a whole-wave section. SGPR operations are uniform, but
/// values read from a lane in the section are not necessarily constants:
/// preserve the reductions they combine instead of replacing every SOP
/// result with Unknown.
fn scalar_result(inst: &Inst, part: u8, uni: &HashMap<Value, Sym>) -> Sym {
    let Fields::Sop { dst, src, imm } = &inst.fields else {
        return Sym::Unknown;
    };
    let name = inst.name();
    let wide = name.ends_with("_b64") || name.ends_with("_i64");
    let operand = |k: usize| src.get(k).map(|o| scalar_operand(inst, o, part, wide, uni)).unwrap_or(Sym::Unknown);
    let a = operand(0);
    let b = operand(1);
    match name {
        "s_mov_b32" | "s_mov_b64" => a,
        "s_not_b32" | "s_not_b64" => scalar_not(a),
        "s_and_b32" | "s_and_b64" => scalar_binary(Op::And, a, b),
        "s_or_b32" | "s_or_b64" => scalar_binary(Op::Or, a, b),
        "s_xor_b32" | "s_xor_b64" => scalar_binary(Op::Xor, a, b),
        "s_nand_b32" | "s_nand_b64" => scalar_not(scalar_binary(Op::And, a, b)),
        "s_nor_b32" | "s_nor_b64" => scalar_not(scalar_binary(Op::Or, a, b)),
        "s_xnor_b32" | "s_xnor_b64" => scalar_not(scalar_binary(Op::Xor, a, b)),
        "s_andn2_b32" | "s_andn2_b64" => {
            scalar_binary(Op::And, a, scalar_not(b))
        }
        "s_orn2_b32" | "s_orn2_b64" => {
            scalar_binary(Op::Or, a, scalar_not(b))
        }
        "s_add_u32" | "s_add_i32" => scalar_binary(Op::AddU, a, b),
        "s_addc_u32" | "s_subb_u32" => {
            let Some(scc) = inst.read(Reg::Scc) else { return Sym::Unknown };
            let Sym::K(carry) = uni.get(&scc).copied().unwrap_or(Sym::Unknown) else {
                return Sym::Unknown;
            };
            match (a, b) {
                (Sym::K(x), Sym::K(y)) => Sym::K(if name == "s_addc_u32" {
                    x.wrapping_add(y).wrapping_add(carry & 1)
                } else {
                    x.wrapping_sub(y).wrapping_sub(carry & 1)
                }),
                _ => Sym::Unknown,
            }
        }
        "s_addk_i32" => {
            let k = Sym::K(imm.unwrap_or(0) as i16 as i32 as u32);
            scalar_binary(Op::AddU, a, k)
        }
        "s_lshl1_add_u32" | "s_lshl2_add_u32" | "s_lshl3_add_u32" | "s_lshl4_add_u32" => {
            let shift = match name {
                "s_lshl1_add_u32" => 1,
                "s_lshl2_add_u32" => 2,
                "s_lshl3_add_u32" => 3,
                _ => 4,
            };
            match (a, b) {
                (Sym::K(x), Sym::K(y)) => Sym::K(x.wrapping_shl(shift).wrapping_add(y)),
                _ => Sym::Unknown,
            }
        }
        "s_sub_u32" | "s_sub_i32" => match (a, b) {
            (Sym::K(x), Sym::K(y)) => Sym::K(x.wrapping_sub(y)),
            (Sym::Red { op: _, src, mask, ident, lanes: left },
             Sym::Red { src: right_src, mask: right_mask, ident: right_ident, lanes: right, .. })
                if src == right_src && mask == right_mask && ident == right_ident
                    && left & right == right =>
            {
                let remain = left & !right;
                if remain == 0 {
                    Sym::K(0)
                } else {
                    Sym::Red { op: Some(Op::AddU), src, mask, ident, lanes: remain }
                }
            }
            _ => Sym::Unknown,
        },
        "s_min_u32" => scalar_binary(Op::MinU, a, b),
        "s_max_u32" => scalar_binary(Op::MaxU, a, b),
        "s_min_i32" => scalar_binary(Op::MinI, a, b),
        "s_max_i32" => scalar_binary(Op::MaxI, a, b),
        "s_absdiff_i32" => match (a, b) {
            (Sym::K(x), Sym::K(y)) => Sym::K((x.wrapping_sub(y) as i32).wrapping_abs() as u32),
            _ => Sym::Unknown,
        },
        "s_lshl_b32" | "s_lshr_b32" | "s_ashr_i32" => match (a, b) {
            (Sym::K(x), Sym::K(y)) => {
                let n = y & 31;
                Sym::K(match name {
                    "s_lshl_b32" => x.wrapping_shl(n),
                    "s_lshr_b32" => x.wrapping_shr(n),
                    _ => ((x as i32) >> n) as u32,
                })
            }
            (x, Sym::K(0)) => x,
            _ => Sym::Unknown,
        },
        "s_brev_b32" => match a {
            Sym::K(k) => Sym::K(k.reverse_bits()),
            _ => Sym::Unknown,
        },
        "s_bfm_b32" => match (a, b) {
            (Sym::K(width), Sym::K(offset)) => {
                let width = width & 31;
                let offset = offset & 31;
                Sym::K(((1u32 << width).wrapping_sub(1)).wrapping_shl(offset))
            }
            _ => Sym::Unknown,
        },
        "s_bitset1_b32" | "s_bitset0_b32" => {
            let old = dst.as_ref().map(|d| scalar_operand(inst, d, 0, false, uni)).unwrap_or(Sym::Unknown);
            match (old, a) {
                (Sym::K(old), Sym::K(bit)) => {
                    let bit = 1u32.wrapping_shl(bit & 31);
                    Sym::K(if name == "s_bitset1_b32" { old | bit } else { old & !bit })
                }
                _ => Sym::Unknown,
            }
        }
        "s_cselect_b32" | "s_cselect_b64" | "s_cmov_b32" | "s_cmov_b64" => {
            let Some(scc) = inst.read(Reg::Scc) else {
                return Sym::Unknown;
            };
            match uni.get(&scc).copied().unwrap_or(Sym::Unknown) {
                Sym::K(flag) => {
                    let set = a;
                    let clear = if name.starts_with("s_cmov") {
                        dst.as_ref().map(|d| scalar_operand(inst, d, part, wide, uni)).unwrap_or(Sym::Unknown)
                    } else {
                        b
                    };
                    if flag != 0 { set } else { clear }
                }
                _ => Sym::Unknown,
            }
        }
        "s_bcnt1_i32_b32" => match a {
            Sym::K(k) => Sym::K(k.count_ones()),
            _ => Sym::Unknown,
        },
        "s_bcnt0_i32_b32" => match a {
            Sym::K(k) => Sym::K((!k).count_ones()),
            _ => Sym::Unknown,
        },
        "s_bcnt0_i32_b64" => {
            let Some(source) = src.first() else { return Sym::Unknown };
            match (
                scalar_operand(inst, source, 0, true, uni),
                scalar_operand(inst, source, 1, true, uni),
            ) {
                (Sym::K(lo), Sym::K(hi)) => {
                    Sym::K((!lo).count_ones() + (!hi).count_ones())
                }
                _ => Sym::Unknown,
            }
        }
        "s_ff0_i32_b32" => match a {
            Sym::K(k) if k == u32::MAX => Sym::K(u32::MAX),
            Sym::K(k) => Sym::K((!k).trailing_zeros()),
            _ => Sym::Unknown,
        },
        "s_ff0_i32_b64" => {
            let Some(source) = src.first() else { return Sym::Unknown };
            let low = scalar_operand(inst, source, 0, true, uni);
            let high = scalar_operand(inst, source, 1, true, uni);
            match (low, high) {
                (Sym::K(u32::MAX), Sym::K(u32::MAX)) => Sym::K(u32::MAX),
                (Sym::K(l), _) if l != u32::MAX => Sym::K((!l).trailing_zeros()),
                (Sym::K(_), Sym::K(h)) => Sym::K(32 + (!h).trailing_zeros()),
                _ => Sym::Unknown,
            }
        },
        "s_ff1_i32_b32" => match a {
            Sym::K(0) => Sym::K(u32::MAX),
            Sym::K(k) => Sym::K(k.trailing_zeros()),
            _ => Sym::Unknown,
        },
        "s_bcnt1_i32_b64" => {
            let Some(source) = src.first() else { return Sym::Unknown };
            let low = scalar_operand(inst, source, 0, true, uni);
            let high = scalar_operand(inst, source, 1, true, uni);
            match (low, high) {
                (Sym::K(l), Sym::K(h)) => Sym::K(l.count_ones() + h.count_ones()),
                _ => Sym::Unknown,
            }
        }
        "s_ff1_i32_b64" => {
            let Some(source) = src.first() else { return Sym::Unknown };
            let low = scalar_operand(inst, source, 0, true, uni);
            let high = scalar_operand(inst, source, 1, true, uni);
            match (low, high) {
                (Sym::K(0), Sym::K(0)) => Sym::K(u32::MAX),
                (Sym::K(0), Sym::K(h)) => Sym::K(32 + h.trailing_zeros()),
                (Sym::K(l), _) if l != 0 => Sym::K(l.trailing_zeros()),
                _ => Sym::Unknown,
            }
        }
        "s_lshl_b64" | "s_lshr_b64" | "s_ashr_i64" => {
            let Some(value) = src.first() else { return Sym::Unknown };
            let Some(shift) = src.get(1) else { return Sym::Unknown };
            let lo = scalar_operand(inst, value, 0, true, uni);
            let hi = scalar_operand(inst, value, 1, true, uni);
            let count = scalar_operand(inst, shift, 0, false, uni);
            match (lo, hi, count) {
                (Sym::K(lo), Sym::K(hi), Sym::K(count)) => {
                    let value = u64::from(lo) | (u64::from(hi) << 32);
                    let n = count & 63;
                    let result = match name {
                        "s_lshl_b64" => value.wrapping_shl(n),
                        "s_lshr_b64" => value.wrapping_shr(n),
                        _ => ((value as i64) >> n) as u64,
                    };
                    Sym::K(if part == 0 { result as u32 } else { (result >> 32) as u32 })
                }
                (lo, hi, Sym::K(0)) if name != "s_lshl_b64" => {
                    if part == 0 { lo } else { hi }
                }
                _ => Sym::Unknown,
            }
        }
        "s_brev_b64" => {
            let Some(source) = src.first() else { return Sym::Unknown };
            match (
                scalar_operand(inst, source, 0, true, uni),
                scalar_operand(inst, source, 1, true, uni),
            ) {
                (Sym::K(lo), Sym::K(hi)) => {
                    let value = u64::from(lo) | (u64::from(hi) << 32);
                    let reversed = value.reverse_bits();
                    Sym::K(if part == 0 { reversed as u32 } else { (reversed >> 32) as u32 })
                }
                _ => Sym::Unknown,
            }
        }
        "s_bfm_b64" => {
            let (Some(width), Some(offset)) = (src.first(), src.get(1)) else {
                return Sym::Unknown;
            };
            match (
                scalar_operand(inst, width, 0, false, uni),
                scalar_operand(inst, offset, 0, false, uni),
            ) {
                (Sym::K(width), Sym::K(offset)) => {
                    let width = width & 63;
                    let offset = offset & 63;
                    let mask = if width == 0 { 0 } else { (1u64 << width) - 1 };
                    let result = mask.wrapping_shl(offset);
                    Sym::K(if part == 0 { result as u32 } else { (result >> 32) as u32 })
                }
                _ => Sym::Unknown,
            }
        }
        "s_abs_i32" => match a {
            Sym::K(value) => Sym::K((value as i32).wrapping_abs() as u32),
            _ => Sym::Unknown,
        },
        "s_bfe_u32" | "s_bfe_i32" => match (a, b) {
            (Sym::K(data), Sym::K(control)) => {
                let offset = control & 31;
                // RDNA2 stops a field at bit 31 when offset + width
                // exceeds 32; signed extraction extends from the last bit
                // that actually exists in the source dword.
                let width = ((control >> 16) & 0x7F).min(32 - offset);
                let result = if width == 0 {
                    0
                } else {
                    let field = (data >> offset) & if width == 32 { u32::MAX } else { (1u32 << width) - 1 };
                    if name == "s_bfe_i32" && width < 32 && field & (1u32 << (width - 1)) != 0 {
                        field | (!0u32 << width)
                    } else {
                        field
                    }
                };
                Sym::K(result)
            }
            _ => Sym::Unknown,
        },
        "s_bfe_u64" | "s_bfe_i64" => {
            let Some(source) = src.first() else { return Sym::Unknown };
            let Some(control) = src.get(1) else { return Sym::Unknown };
            let low = scalar_operand(inst, source, 0, true, uni);
            let high = scalar_operand(inst, source, 1, true, uni);
            match (low, high, scalar_operand(inst, control, 0, false, uni)) {
                (Sym::K(lo), Sym::K(hi), Sym::K(c)) => {
                    let offset = c & 63;
                    let width = ((c >> 16) & 0x7F).min(64 - offset);
                    let data = u64::from(lo) | (u64::from(hi) << 32);
                    let field = if width == 0 {
                        0
                    } else if width == 64 {
                        data >> offset
                    } else {
                        (data >> offset) & ((1u64 << width) - 1)
                    };
                    let extended = if name == "s_bfe_i64" && width > 0 && width < 64
                        && (field & (1u64 << (width - 1))) != 0
                    {
                        field | (!0u64 << width)
                    } else {
                        field
                    };
                    Sym::K(if part == 0 { extended as u32 } else { (extended >> 32) as u32 })
                }
                _ => Sym::Unknown,
            }
        }
        "s_wqm_b32" | "s_quadmask_b32" => match a {
            Sym::K(value) => {
                let mut result = 0u32;
                if name == "s_wqm_b32" {
                    for group in 0..8 {
                        if (value >> (group * 4)) & 0xF != 0 {
                            result |= 0xF << (group * 4);
                        }
                    }
                } else {
                    for group in 0..8 {
                        if (value >> (group * 4)) & 0xF != 0 {
                            result |= 1 << group;
                        }
                    }
                }
                Sym::K(result)
            }
            _ => Sym::Unknown,
        },
        "s_wqm_b64" | "s_quadmask_b64" => {
            let Some(source) = src.first() else { return Sym::Unknown };
            let lo = scalar_operand(inst, source, 0, true, uni);
            let hi = scalar_operand(inst, source, 1, true, uni);
            match (lo, hi) {
                (Sym::K(lo), Sym::K(hi)) => {
                    let mut value = u64::from(lo) | (u64::from(hi) << 32);
                    let mut result = 0u64;
                    let count = if name == "s_wqm_b64" { 16 } else { 16 };
                    for group in 0..count {
                        let nibble = (value >> (group * 4)) & 0xF;
                        if nibble != 0 {
                            result |= if name == "s_wqm_b64" { 0xFu64 } else { 1u64 } << if name == "s_wqm_b64" { group * 4 } else { group };
                        }
                    }
                    value = result;
                    Sym::K(if part == 0 { value as u32 } else { (value >> 32) as u32 })
                }
                _ => Sym::Unknown,
            }
        }
        "s_bitreplicate_b64_b32" => {
            let Some(source) = src.first() else { return Sym::Unknown };
            match scalar_operand(inst, source, 0, false, uni) {
                Sym::K(value) => {
                    let mut result = 0u64;
                    for bit in 0..32 {
                        if (value >> bit) & 1 != 0 {
                            result |= 3u64 << (bit * 2);
                        }
                    }
                    Sym::K(if part == 0 { result as u32 } else { (result >> 32) as u32 })
                }
                _ => Sym::Unknown,
            }
        }
        "s_mul_i32" => match (a, b) {
            (Sym::K(x), Sym::K(y)) => Sym::K(((x as i32).wrapping_mul(y as i32)) as u32),
            _ => Sym::Unknown,
        },
        "s_mul_hi_u32" => match (a, b) {
            (Sym::K(x), Sym::K(y)) => Sym::K(((u64::from(x) * u64::from(y)) >> 32) as u32),
            _ => Sym::Unknown,
        },
        "s_mul_hi_i32" => match (a, b) {
            (Sym::K(x), Sym::K(y)) => Sym::K((((x as i32 as i64) * (y as i32 as i64)) >> 32) as u32),
            _ => Sym::Unknown,
        },
        "s_pack_ll_b32_b16" => match (a, b) {
            (Sym::K(x), Sym::K(y)) => Sym::K(((y & 0xFFFF) << 16) | (x & 0xFFFF)),
            _ => Sym::Unknown,
        },
        "s_pack_lh_b32_b16" => match (a, b) {
            (Sym::K(x), Sym::K(y)) => Sym::K((y & 0xFFFF_0000) | (x & 0xFFFF)),
            _ => Sym::Unknown,
        },
        "s_pack_hh_b32_b16" => match (a, b) {
            (Sym::K(x), Sym::K(y)) => Sym::K((y & 0xFFFF_0000) | ((x >> 16) & 0xFFFF)),
            _ => Sym::Unknown,
        },
        "s_movk_i32" => imm.map(|k| Sym::K(i32::from(k as i16) as u32)).unwrap_or(Sym::Unknown),
        "s_mulk_i32" => match (dst.as_ref().map(|d| scalar_operand(inst, d, 0, false, uni)), imm) {
            (Some(Sym::K(x)), Some(k)) => Sym::K(((x as i32).wrapping_mul(i32::from(*k as i16))) as u32),
            _ => Sym::Unknown,
        },
        "s_cmovk_i32" => {
            let Some(scc) = inst.read(Reg::Scc) else { return Sym::Unknown };
            let Some(k) = imm else { return Sym::Unknown };
            match uni.get(&scc).copied().unwrap_or(Sym::Unknown) {
                Sym::K(flag) if flag != 0 => Sym::K(i32::from(*k as i16) as u32),
                Sym::K(_) => dst.as_ref().map(|d| scalar_operand(inst, d, 0, false, uni)).unwrap_or(Sym::Unknown),
                _ => Sym::Unknown,
            }
        }
        "s_sext_i32_i8" | "s_sext_i32_i16" => match a {
            Sym::K(value) => {
                let signed = if name == "s_sext_i32_i8" {
                    (value as u8 as i8) as i32
                } else {
                    (value as u16 as i16) as i32
                };
                Sym::K(signed as u32)
            }
            _ => Sym::Unknown,
        },
        "s_bitset0_b64" | "s_bitset1_b64" => {
            let (Some(dst), Some(source)) = (dst.as_ref(), src.first()) else {
                return Sym::Unknown;
            };
            let (lo, hi, bit) = (
                scalar_operand(inst, dst, 0, true, uni),
                scalar_operand(inst, dst, 1, true, uni),
                scalar_operand(inst, source, 0, false, uni),
            );
            match (lo, hi, bit) {
                (Sym::K(lo), Sym::K(hi), Sym::K(bit)) => {
                    let value = u64::from(lo) | (u64::from(hi) << 32);
                    let mask = 1u64 << (bit & 63);
                    let result = if name == "s_bitset1_b64" { value | mask } else { value & !mask };
                    Sym::K(if part == 0 { result as u32 } else { (result >> 32) as u32 })
                }
                _ => Sym::Unknown,
            }
        }
        "s_flbit_i32_b32" => match a {
            Sym::K(0) => Sym::K(u32::MAX),
            Sym::K(value) => Sym::K(value.leading_zeros()),
            _ => Sym::Unknown,
        },
        "s_flbit_i32" => match a {
            Sym::K(value) => {
                let sign = value >> 31;
                let bits = if sign != 0 { !value } else { value };
                Sym::K(if bits == 0 { u32::MAX } else { bits.leading_zeros() })
            }
            _ => Sym::Unknown,
        },
        "s_flbit_i32_b64" | "s_flbit_i32_i64" => {
            let Some(source) = src.first() else { return Sym::Unknown };
            match (
                scalar_operand(inst, source, 0, true, uni),
                scalar_operand(inst, source, 1, true, uni),
            ) {
                (Sym::K(lo), Sym::K(hi)) => {
                    let value = u64::from(lo) | (u64::from(hi) << 32);
                    let result = if name == "s_flbit_i32_i64" {
                        let sign = value >> 63;
                        let bits = if sign != 0 { !value } else { value };
                        if bits == 0 { u32::MAX } else { bits.leading_zeros() }
                    } else if value == 0 {
                        u32::MAX
                    } else {
                        value.leading_zeros()
                    };
                    Sym::K(result)
                }
                _ => Sym::Unknown,
            }
        }
        _ => Sym::Unknown,
    }
}

/// Scalar compare result in SCC. Only constant comparisons and identical
/// symbolic operands are decided; a guessed uniform condition would corrupt
/// the section's lane model.
fn scalar_compare(inst: &Inst, uni: &HashMap<Value, Sym>) -> Sym {
    let name = inst.name();
    let (signed, op, wide, immediate) = if let Some(rest) = name.strip_prefix("s_cmpk_") {
        let signed = rest.ends_with("_i32");
        let op = rest.split('_').next().unwrap_or("");
        (signed, op, false, true)
    } else if let Some(rest) = name.strip_prefix("s_cmp_") {
        let signed = rest.ends_with("_i32") || rest.ends_with("_i64");
        let wide = rest.ends_with("_u64") || rest.ends_with("_i64");
        let op = rest.split('_').next().unwrap_or("");
        (signed, op, wide, false)
    } else {
        return Sym::Unknown;
    };

    let Fields::Sop { src, imm, .. } = &inst.fields else {
        return Sym::Unknown;
    };
    let Some(lhs) = src.first() else { return Sym::Unknown };
    let Some(rhs) = (!immediate).then(|| src.get(1)).flatten() else {
        if !immediate { return Sym::Unknown; }
        return match (scalar_operand(inst, lhs, 0, false, uni), imm) {
            (Sym::K(a), Some(k)) => {
                let b = if signed { i32::from(*k as i16) as u32 } else { u32::from(*k) };
                let yes = match op {
                    "eq" => a == b, "lg" => a != b,
                    "gt" if signed => (a as i32) > (b as i32),
                    "ge" if signed => (a as i32) >= (b as i32),
                    "lt" if signed => (a as i32) < (b as i32),
                    "le" if signed => (a as i32) <= (b as i32),
                    "gt" => a > b, "ge" => a >= b, "lt" => a < b, "le" => a <= b,
                    _ => return Sym::Unknown,
                };
                Sym::K(u32::from(yes))
            }
            (Sym::Unknown, _) => Sym::Unknown,
            (a, _) => match op { "eq" | "ge" | "le" if a == Sym::K(0) => Sym::Unknown, _ => Sym::Unknown },
        };
    };
    let left = scalar_operand(inst, lhs, 0, wide, uni);
    let right = scalar_operand(inst, rhs, 0, wide, uni);
    let result = if wide {
        let left_hi = scalar_operand(inst, lhs, 1, true, uni);
        let right_hi = scalar_operand(inst, rhs, 1, true, uni);
        match (left, left_hi, right, right_hi) {
            (Sym::K(al), Sym::K(ah), Sym::K(bl), Sym::K(bh)) => {
                let a = u64::from(al) | (u64::from(ah) << 32);
                let b = u64::from(bl) | (u64::from(bh) << 32);
                let yes = match op {
                    "eq" => a == b, "lg" => a != b,
                    "gt" if signed => (a as i64) > (b as i64),
                    "ge" if signed => (a as i64) >= (b as i64),
                    "lt" if signed => (a as i64) < (b as i64),
                    "le" if signed => (a as i64) <= (b as i64),
                    "gt" => a > b, "ge" => a >= b, "lt" => a < b, "le" => a <= b,
                    _ => return Sym::Unknown,
                };
                Some(yes)
            }
            (a, ah, b, bh)
                if a != Sym::Unknown && ah != Sym::Unknown && a == b && ah == bh =>
            {
                match op {
                    "eq" | "ge" | "le" => Some(true),
                    "lg" | "gt" | "lt" => Some(false),
                    _ => None,
                }
            },
            _ => None,
        }
    } else {
        match (left, right) {
            (Sym::K(a), Sym::K(b)) => {
                let yes = match op {
                    "eq" => a == b, "lg" => a != b,
                    "gt" if signed => (a as i32) > (b as i32),
                    "ge" if signed => (a as i32) >= (b as i32),
                    "lt" if signed => (a as i32) < (b as i32),
                    "le" if signed => (a as i32) <= (b as i32),
                    "gt" => a > b, "ge" => a >= b, "lt" => a < b, "le" => a <= b,
                    _ => return Sym::Unknown,
                };
                Some(yes)
            }
            (a, b) if a != Sym::Unknown && a == b => match op {
                "eq" | "ge" | "le" => Some(true),
                "lg" | "gt" | "lt" => Some(false),
                _ => None,
            },
            _ => None,
        }
    };
    result.map_or(Sym::Unknown, |yes| Sym::K(u32::from(yes)))
}

/// The known constant dword an SOP instruction writes to a scalar register.
fn scalar_written(inst: &Inst, reg: u8, uni: &HashMap<Value, Sym>) -> Option<u32> {
    let Fields::Sop { dst: Some(Operand::Scalar { code, .. }), src, .. } = &inst.fields else {
        return None;
    };
    let part = reg.checked_sub(*code)?;
    if part > 1 {
        return None;
    }
    if inst.name().starts_with("s_mov_b") {
        return match scalar_operand(inst, src.first()?, part, inst.name().ends_with("_b64"), uni) {
            Sym::K(value) => Some(value),
            _ => None,
        };
    }
    match scalar_result(inst, part, uni) {
        Sym::K(value) => Some(value),
        _ => None,
    }
}

/// Scalar carry/condition output of an SOP instruction.
fn scalar_scc(inst: &Inst, uni: &HashMap<Value, Sym>) -> Sym {
    let name = inst.name();
    if name.starts_with("s_cmp_") || name.starts_with("s_cmpk_") {
        return scalar_compare(inst, uni);
    }

    let nonzero = |value: Sym| match value {
        Sym::K(value) => Sym::K(u32::from(value != 0)),
        _ => Sym::Unknown,
    };
    let nonzero64 = |lo: Sym, hi: Sym| match (lo, hi) {
        (Sym::K(lo), Sym::K(hi)) => Sym::K(u32::from((lo | hi) != 0)),
        _ => Sym::Unknown,
    };

    match name {
        "s_and_b32" | "s_or_b32" | "s_xor_b32" | "s_andn2_b32" | "s_orn2_b32"
        | "s_nand_b32" | "s_nor_b32" | "s_xnor_b32" | "s_not_b32"
        | "s_lshl_b32" | "s_lshr_b32" | "s_ashr_i32" | "s_bfe_u32" | "s_bfe_i32"
        | "s_absdiff_i32" | "s_abs_i32" | "s_wqm_b32" | "s_quadmask_b32" => {
            nonzero(scalar_result(inst, 0, uni))
        }
        "s_and_b64" | "s_or_b64" | "s_xor_b64" | "s_andn2_b64" | "s_orn2_b64"
        | "s_nand_b64" | "s_nor_b64" | "s_xnor_b64" | "s_not_b64"
        | "s_lshl_b64" | "s_lshr_b64" | "s_ashr_i64" | "s_bfe_u64" | "s_bfe_i64"
        | "s_wqm_b64" | "s_quadmask_b64" => {
            nonzero64(
                scalar_result(inst, 0, uni),
                scalar_result(inst, 1, uni),
            )
        }
        "s_bcnt0_i32_b32" | "s_bcnt1_i32_b32" => {
            nonzero(scalar_result(inst, 0, uni))
        }
        "s_bcnt0_i32_b64" | "s_bcnt1_i32_b64" => {
            nonzero(scalar_result(inst, 0, uni))
        }
        "s_min_i32" | "s_min_u32" | "s_max_i32" | "s_max_u32" => {
            let Fields::Sop { src, .. } = &inst.fields else {
                return Sym::Unknown;
            };
            let (Some(a), Some(b)) = (src.first(), src.get(1)) else {
                return Sym::Unknown;
            };
            let (Sym::K(a), Sym::K(b)) = (
                scalar_operand(inst, a, 0, false, uni),
                scalar_operand(inst, b, 0, false, uni),
            ) else {
                return Sym::Unknown;
            };
            let signed = name.ends_with("_i32");
            let set = match name {
                "s_min_i32" if signed => (a as i32) < (b as i32),
                "s_min_u32" => a < b,
                "s_max_i32" if signed => (a as i32) > (b as i32),
                "s_max_u32" => a > b,
                _ => return Sym::Unknown,
            };
            Sym::K(u32::from(set))
        }
        "s_add_u32" | "s_add_i32" | "s_sub_u32" | "s_sub_i32" => {
            let Fields::Sop { src, .. } = &inst.fields else {
                return Sym::Unknown;
            };
            let (Some(a), Some(b)) = (src.first(), src.get(1)) else {
                return Sym::Unknown;
            };
            let (Sym::K(a), Sym::K(b)) = (
                scalar_operand(inst, a, 0, false, uni),
                scalar_operand(inst, b, 0, false, uni),
            ) else {
                return Sym::Unknown;
            };
            let carry = match name {
                "s_add_u32" => u64::from(a) + u64::from(b) > u64::from(u32::MAX),
                "s_sub_u32" => a < b,
                "s_add_i32" => {
                    let r = a.wrapping_add(b);
                    ((a ^ r) & (b ^ r) & 0x8000_0000) != 0
                }
                "s_sub_i32" => {
                    let r = a.wrapping_sub(b);
                    ((a ^ b) & (a ^ r) & 0x8000_0000) != 0
                }
                _ => unreachable!(),
            };
            Sym::K(u32::from(carry))
        }
        "s_addc_u32" | "s_subb_u32" => {
            let Fields::Sop { src, .. } = &inst.fields else {
                return Sym::Unknown;
            };
            let (Some(a), Some(b), Some(scc)) = (src.first(), src.get(1), inst.read(Reg::Scc)) else {
                return Sym::Unknown;
            };
            let (Sym::K(a), Sym::K(b), Sym::K(carry)) = (
                scalar_operand(inst, a, 0, false, uni),
                scalar_operand(inst, b, 0, false, uni),
                uni.get(&scc).copied().unwrap_or(Sym::Unknown),
            ) else {
                return Sym::Unknown;
            };
            let overflow = if name == "s_addc_u32" {
                u64::from(a) + u64::from(b) + u64::from(carry & 1) > u64::from(u32::MAX)
            } else {
                u64::from(a) < u64::from(b) + u64::from(carry & 1)
            };
            Sym::K(u32::from(overflow))
        }
        "s_lshl1_add_u32" | "s_lshl2_add_u32" | "s_lshl3_add_u32" | "s_lshl4_add_u32" => {
            let Fields::Sop { src, .. } = &inst.fields else {
                return Sym::Unknown;
            };
            let (Some(a), Some(b)) = (src.first(), src.get(1)) else {
                return Sym::Unknown;
            };
            let shift = match name {
                "s_lshl1_add_u32" => 1,
                "s_lshl2_add_u32" => 2,
                "s_lshl3_add_u32" => 3,
                _ => 4,
            };
            match (
                scalar_operand(inst, a, 0, false, uni),
                scalar_operand(inst, b, 0, false, uni),
            ) {
                (Sym::K(a), Sym::K(b)) => {
                    Sym::K(u32::from((u64::from(a) << shift) + u64::from(b) > u64::from(u32::MAX)))
                }
                _ => Sym::Unknown,
            }
        }
        "s_bitcmp0_b32" | "s_bitcmp1_b32" | "s_bitcmp0_b64" | "s_bitcmp1_b64" => {
            let Fields::Sop { src, .. } = &inst.fields else {
                return Sym::Unknown;
            };
            let (Some(data), Some(index)) = (src.first(), src.get(1)) else {
                return Sym::Unknown;
            };
            let wide = name.ends_with("_b64");
            let bit = match scalar_operand(inst, index, 0, false, uni) {
                Sym::K(bit) => bit & if wide { 63 } else { 31 },
                _ => return Sym::Unknown,
            };
            let lo = scalar_operand(inst, data, 0, wide, uni);
            let hi = if wide {
                scalar_operand(inst, data, 1, true, uni)
            } else {
                Sym::K(0)
            };
            let word = if wide && bit >= 32 {
                match hi {
                    Sym::K(value) => value,
                    _ => return Sym::Unknown,
                }
            } else {
                match lo {
                    Sym::K(value) => value,
                    _ => return Sym::Unknown,
                }
            };
            let set = ((word >> (bit & 31)) & 1) != 0;
            Sym::K(u32::from(if name.contains("bitcmp0") { !set } else { set }))
        }
        "s_addk_i32" => {
            let Fields::Sop { src, imm, .. } = &inst.fields else {
                return Sym::Unknown;
            };
            let (Some(source), Some(imm)) = (src.first(), *imm) else {
                return Sym::Unknown;
            };
            let Sym::K(a) = scalar_operand(inst, source, 0, false, uni) else {
                return Sym::Unknown;
            };
            let b = i32::from(imm as i16) as u32;
            let result = a.wrapping_add(b);
            Sym::K(u32::from(((a ^ result) & (b ^ result) & 0x8000_0000) != 0))
        }
        "s_lshl1_add_u32" | "s_lshl2_add_u32" | "s_lshl3_add_u32" | "s_lshl4_add_u32" => {
            let Fields::Sop { src, .. } = &inst.fields else {
                return Sym::Unknown;
            };
            let (Some(a), Some(b)) = (src.first(), src.get(1)) else {
                return Sym::Unknown;
            };
            let shift = match name {
                "s_lshl1_add_u32" => 1,
                "s_lshl2_add_u32" => 2,
                "s_lshl3_add_u32" => 3,
                _ => 4,
            };
            match (
                scalar_operand(inst, a, 0, false, uni),
                scalar_operand(inst, b, 0, false, uni),
            ) {
                (Sym::K(a), Sym::K(b)) => {
                    Sym::K(u32::from((u64::from(a) << shift) + u64::from(b) > u64::from(u32::MAX)))
                }
                _ => Sym::Unknown,
            }
        }
        "s_bitcmp0_b32" | "s_bitcmp1_b32" | "s_bitcmp0_b64" | "s_bitcmp1_b64" => {
            let Fields::Sop { src, .. } = &inst.fields else {
                return Sym::Unknown;
            };
            let (Some(data), Some(index)) = (src.first(), src.get(1)) else {
                return Sym::Unknown;
            };
            let wide = name.ends_with("_b64");
            let bit = match scalar_operand(inst, index, 0, false, uni) {
                Sym::K(bit) => bit & if wide { 63 } else { 31 },
                _ => return Sym::Unknown,
            };
            let (Sym::K(lo), hi) = (
                scalar_operand(inst, data, 0, wide, uni),
                if wide { scalar_operand(inst, data, 1, true, uni) } else { Sym::K(0) },
            ) else {
                return Sym::Unknown;
            };
            let word = if wide && bit >= 32 {
                match hi { Sym::K(value) => value, _ => return Sym::Unknown }
            } else {
                lo
            };
            let set = ((word >> (bit & 31)) & 1) != 0;
            Sym::K(u32::from(if name.contains("bitcmp0") { !set } else { set }))
        }
        _ => Sym::Unknown,
    }
}
/// The lanes' values of the VGPRs the section writes, and its scalars.
type Left = (HashMap<Value, Vec<Sym>>, HashMap<Value, Sym>);

/// The SALU mask operation used by an EXEC save/replace instruction:
/// (source op old EXEC). Keeping the ISA operation separate from the opcode
/// suffix makes the save and non-save forms share exactly the same semantics.
fn exec_mask_result(op: &str, source: u64, old: u64) -> Option<u64> {
    Some(match op {
        "and" => source & old,
        "or" => source | old,
        "xor" => source ^ old,
        "andn2" => source & !old,
        "orn2" => source | !old,
        "nand" => !(source & old),
        "nor" => !(source | old),
        "xnor" => !(source ^ old),
        "andn1" => !source & old,
        "orn1" => !source | old,
        _ => return None,
    })
}

/// (operation, saves old EXEC, is wave64) for the GFX10 saveexec and wrexec
/// SOP1 forms. The operation prefix in names such as s_andn2_wrexec_b64
/// is semantically significant.
fn exec_mask_instruction(name: &str) -> Option<(&str, bool, bool)> {
    let name = name.strip_prefix("s_")?;
    for (suffix, save, wide) in [
        ("_saveexec_b64", true, true),
        ("_saveexec_b32", true, false),
        ("_wrexec_b64", false, true),
        ("_wrexec_b32", false, false),
    ] {
        if let Some(op) = name.strip_suffix(suffix)
            && !op.is_empty()
        {
            return Some((op, save, wide));
        }
    }
    None
}

fn simulate(insts: &[Inst], wave: u32, saved: Value) -> Left {
    let all = if wave == 64 {
        u64::MAX
    } else {
        u64::from(u32::MAX)
    };
    let mut exec = all;
    let mut vec: HashMap<Value, Vec<Sym>> = HashMap::new();
    let mut uni: HashMap<Value, Sym> = HashMap::new();
    // Masks the section derives from the saved EXEC (`s_and` with it).
    let mut masked = vec![saved];
    for inst in insts {
        let name = inst.name();

        // The current EXEC is an ordinary scalar source to SOP instructions.
        // Give its SSA values the exact mask before simulating this instruction.
        if let Some(v) = inst.read(Reg::S(EXEC)) {
            uni.insert(v, Sym::K(exec as u32));
        }
        if let Some(v) = inst.read(Reg::S(EXEC + 1)) {
            uni.insert(v, Sym::K((exec >> 32) as u32));
        }

        // GFX10 has both saveexec and wrexec forms for the scalar
        // mask operations. The latter also carry the operation name
        // (s_andn2_wrexec, s_or_wrexec, ...); treating them as a plain
        // move loses the active-lane set and leaves later section values
        // unknown.
        if let Some((op, save, wide)) = exec_mask_instruction(name) {
            let Fields::Sop { dst, src, .. } = &inst.fields else {
                return (vec, uni);
            };
            let Some(source) = src.first() else {
                return (vec, uni);
            };
            let old = exec;
            let src_lo = match scalar_operand(inst, source, 0, wide, &uni) {
                Sym::K(value) => value,
                _ => return (vec, uni),
            };
            let src_hi = if wide {
                match scalar_operand(inst, source, 1, true, &uni) {
                    Sym::K(value) => value,
                    _ => return (vec, uni),
                }
            } else {
                0
            };
            if save {
                let Some(Operand::Scalar { code, .. }) = *dst else {
                    return (vec, uni);
                };
                if let Some(w) = inst.write(Reg::S(code)) {
                    uni.insert(w, Sym::K(old as u32));
                    masked.push(w);
                }
                if wide
                    && let Some(w) = code.checked_add(1).and_then(|r| inst.write(Reg::S(r)))
                {
                    uni.insert(w, Sym::K((old >> 32) as u32));
                    masked.push(w);
                }
            }
            let source_mask = u64::from(src_lo) | (u64::from(src_hi) << 32);
            let Some(next) = exec_mask_result(op, source_mask, old) else {
                return (vec, uni);
            };
            exec = if wide {
                next & all
            } else {
                (old & !u64::from(u32::MAX)) | (next & u64::from(u32::MAX))
            };
            if let Some(scc) = inst.write(Reg::Scc) {
                uni.insert(scc, Sym::K(u32::from(next != 0)));
            }
            continue;
        }

        if inst.write(Reg::S(EXEC)).is_some() {
            // Constant masks may be written by a move, a scalar select or
            // any other SOP result the simulator proves. Unknown dynamic
            // EXEC changes still stop the model rather than inventing lanes.
            let Some(k) = scalar_written(inst, EXEC, &uni) else {
                return (vec, uni);
            };
            if name.ends_with("_b64") {
                let Some(high) = scalar_written(inst, EXEC + 1, &uni) else {
                    return (vec, uni);
                };
                exec = (u64::from(k) | (u64::from(high) << 32)) & all;
            } else {
                exec = (exec & !0xFFFF_FFFF) | u64::from(k);
            }
            continue;
        }
        if inst.write(Reg::S(EXEC + 1)).is_some() {
            let Some(k) = scalar_written(inst, EXEC + 1, &uni) else {
                return (vec, uni);
            };
            exec = (exec & 0xFFFF_FFFF) | (u64::from(k) << 32);
            continue;
        }
        if let Fields::Sop { src, .. } = &inst.fields {
            if name.starts_with("s_and_b")
                && src.iter().any(|o| {
                    matches!(*o, Operand::Scalar { code, .. }
                        if inst.read(Reg::S(code)).is_some_and(|v| masked.contains(&v)))
                })
                && let Some(&(_, w)) = inst.writes.iter().find(|w| matches!(w.0, Reg::S(_)))
            {
                masked.push(w);
            }
            // Scalar writes in a section are uniform. Preserve values copied
            // from before the section and symbolic reductions; other scalar
            // instructions remain Unknown until their operation is modelled.
            for &(reg, w) in &inst.writes {
                match reg {
                    Reg::S(code) => {
                        let base = match &inst.fields {
                            Fields::Sop { dst: Some(Operand::Scalar { code, .. }), .. } => *code,
                            _ => code,
                        };
                        let part = code.saturating_sub(base).min(1);
                        let sym = if matches!(name, "s_mov_b32" | "s_mov_b64") {
                            match src.first() {
                                Some(op) => scalar_operand(inst, op, part, name.ends_with("_b64"), &uni),
                                None => Sym::Unknown,
                            }
                        } else {
                            scalar_result(inst, part, &uni)
                        };
                        uni.insert(w, sym);
                    }
                    Reg::Scc => {
                        uni.insert(w, scalar_scc(inst, &uni));
                    }
                    _ => {
                        uni.entry(w).or_insert(Sym::Unknown);
                    }
                }
            }
            continue;
        }
        let Fields::Valu(v) = &inst.fields else {
            for &(_, w) in &inst.writes {
                vec.insert(w, vec![Sym::Unknown; wave as usize]);
            }
            continue;
        };
        let lanes = |op: &Operand,
                     vec: &HashMap<Value, Vec<Sym>>,
                     uni: &HashMap<Value, Sym>|
         -> Vec<Sym> {
            let one = |s: Sym| vec![s; wave as usize];
            match *op {
                Operand::Vector { reg, .. } => match inst.read(Reg::V(reg)) {
                    Some(x) => vec
                        .get(&x)
                        .cloned()
                        .unwrap_or_else(|| (0..wave).map(|l| Sym::Own(x, l)).collect()),
                    None => one(Sym::Unknown),
                },
                Operand::Scalar { code, .. } if code != NULL => match inst.read(Reg::S(code)) {
                    Some(x) => one(uni.get(&x).copied().unwrap_or(Sym::Uni(x))),
                    None => one(Sym::Unknown),
                },
                Operand::Const(c) => one(crate::resource::inline(c).map_or(Sym::Unknown, Sym::K)),
                Operand::Literal(x) => one(Sym::K(x)),
                _ => one(Sym::Unknown),
            }
        };
        // A v_add_f16 whose op_sel picks a high half (of a source, or the destination's) is not the
        // low-half sum the folds read, so it is not followed. (v_permlanex16's same bits are its
        // fetch-inactive and bound controls, and stay out of this.) After Bebrik229/
        // VIctory-NVIDIA-Hybrid 360f5979a0 and aa8cd0c02c (co-author prostozazozin; GPL-3.0, as this),
        // the two together.
        let high_half = name == "v_add_f16" && v.opsel != 0;
        let modifiers = v.abs != 0 || v.neg != 0 || high_half || v.clamp || v.omod != 0 || v.sdwa.is_some();

        // A vector compare (or a VOP3B carry-out) writes VCC as a
        // bit-per-lane mask, not an ordinary uniform scalar. Keep that SSA
        // value as a recognised mask so a following v_cndmask can preserve
        // its lane-wise source/identity pair. Do not classify readlane writes
        // to VCC as masks: those are scalar data.
        let writes_lane_mask = name.starts_with("v_cmp")
            || matches!(v.carry, Some(Operand::Scalar { code, .. }) if code == crate::ir::VCC);
        if writes_lane_mask {
            for &(reg, value) in &inst.writes {
                if matches!(reg, Reg::S(code) if code == crate::ir::VCC || code == crate::ir::VCC + 1) {
                    uni.insert(value, Sym::Unknown);
                    masked.push(value);
                }
            }
        }
        if name == "v_readlane_b32" || name == "v_readfirstlane_b32" {
            let (Some(Operand::Scalar { code, .. }), Some(src)) = (v.dst, v.src.first()) else {
                continue;
            };
            let lane = if name == "v_readfirstlane_b32" {
                Some(0)
            } else {
                v.src.get(1).and_then(lane_number)
            };
            let x = lanes(src, &vec, &uni);
            if let Some(w) = inst.write(Reg::S(code)) {
                let sym = lane.and_then(|l| x.get(l as usize).copied()).unwrap_or(Sym::Unknown);
                uni.insert(w, sym);
            }
            continue;
        }
        if name == "v_add_f64"
            && !modifiers
            && v.dpp.is_none()
            && let Some(Operand::Vector { reg: dreg, .. }) = v.dst
            && let (Some(dst_lo), Some(dst_hi)) =
                (inst.write(Reg::V(dreg)), inst.write(Reg::V(dreg + 1)))
        {
            let pair_lanes = |op: Option<&Operand>| -> Option<(Vec<Sym>, Vec<Sym>)> {
                match *op? {
                    Operand::Vector { reg, .. } => Some((
                        lanes(&Operand::Vector { reg, dwords: 1 }, &vec, &uni),
                        lanes(
                            &Operand::Vector {
                                reg: reg + 1,
                                dwords: 1,
                            },
                            &vec,
                            &uni,
                        ),
                    )),
                    Operand::Scalar { code, .. } if code != NULL => Some((
                        lanes(&Operand::Scalar { code, dwords: 1 }, &vec, &uni),
                        lanes(
                            &Operand::Scalar {
                                code: code + 1,
                                dwords: 1,
                            },
                            &vec,
                            &uni,
                        ),
                    )),
                    _ => None,
                }
            };
            let old_lo = lanes(
                &Operand::Vector {
                    reg: dreg,
                    dwords: 1,
                },
                &vec,
                &uni,
            );
            let old_hi = lanes(
                &Operand::Vector {
                    reg: dreg + 1,
                    dwords: 1,
                },
                &vec,
                &uni,
            );
            let f64_term = |lo_s: Sym, hi_s: Sym| -> Option<(Value, Value, Value, u64)> {
                match (lo_s, hi_s) {
                    (
                        Sym::Red {
                            op: None,
                            src: lo,
                            mask: ml,
                            ident: 0,
                            lanes: ll,
                        },
                        Sym::Red {
                            op: None,
                            src: hi,
                            mask: mh,
                            ident: 0,
                            lanes: lh,
                        },
                    ) if ml == mh && ll == lh => Some((lo, hi, ml, ll)),
                    (
                        Sym::Red64F {
                            lo: lo1,
                            hi: hi1,
                            mask: m1,
                            lanes: l1,
                            high: false,
                        },
                        Sym::Red64F {
                            lo: lo2,
                            hi: hi2,
                            mask: m2,
                            lanes: l2,
                            high: true,
                        },
                    ) if (lo1, hi1, m1, l1) == (lo2, hi2, m2, l2) => Some((lo1, hi1, m1, l1)),
                    _ => None,
                }
            };
            let mut out_lo = vec![Sym::Unknown; wave as usize];
            let mut out_hi = vec![Sym::Unknown; wave as usize];
            if let (Some((alo, ahi)), Some((blo, bhi))) =
                (pair_lanes(v.src.first()), pair_lanes(v.src.get(1)))
            {
                for l in 0..wave as usize {
                    let (rl, rh) = match (f64_term(alo[l], ahi[l]), f64_term(blo[l], bhi[l])) {
                        (Some((lo1, hi1, m1, la)), Some((lo2, hi2, m2, lb)))
                            if (lo1, hi1, m1) == (lo2, hi2, m2) && la & lb == 0 =>
                        {
                            (
                                Sym::Red64F {
                                    lo: lo1,
                                    hi: hi1,
                                    mask: m1,
                                    lanes: la | lb,
                                    high: false,
                                },
                                Sym::Red64F {
                                    lo: lo1,
                                    hi: hi1,
                                    mask: m1,
                                    lanes: la | lb,
                                    high: true,
                                },
                            )
                        }
                        _ => (Sym::Unknown, Sym::Unknown),
                    };
                    out_lo[l] = if exec >> l & 1 != 0 { rl } else { old_lo[l] };
                    out_hi[l] = if exec >> l & 1 != 0 { rh } else { old_hi[l] };
                }
            }
            vec.insert(dst_lo, out_lo);
            vec.insert(dst_hi, out_hi);
            continue;
        }
        let Some(Operand::Vector { reg: dreg, .. }) = v.dst else {
            for &(_, w) in &inst.writes {
                uni.insert(w, Sym::Unknown);
            }
            continue;
        };
        let Some(dst) = inst.write(Reg::V(dreg)) else {
            continue;
        };
        let old = lanes(
            &Operand::Vector {
                reg: dreg,
                dwords: 1,
            },
            &vec,
            &uni,
        );
        // src0 as each lane fetches it (DPP), with the lanes that write.
        let src0 = v.src.first().map(|o| lanes(o, &vec, &uni));
        let mut writes = exec;
        let fetched: Option<Vec<Sym>> = match (v.dpp, &src0) {
            (Some(d), Some(s)) => {
                if exec != all {
                    vec.insert(dst, vec![Sym::Unknown; wave as usize]);
                    continue;
                }
                let mut f = Vec::with_capacity(wave as usize);
                let mut ok = true;
                for l in 0..wave {
                    match dpp_lane(d, l) {
                        Some((src, zero, on)) if src < wave => {
                            f.push(if zero { Sym::K(0) } else { s[src as usize] });
                            if !on {
                                writes &= !(1u64 << l);
                            }
                        }
                        _ => ok = false,
                    }
                }
                ok.then_some(f)
            }
            (None, Some(s)) => Some(s.clone()),
            _ => None,
        };
        let src = |k: usize| v.src.get(k).map(|o| lanes(o, &vec, &uni));
        let result: Vec<Sym> = match (name, fetched) {
            _ if modifiers => vec![Sym::Unknown; wave as usize],
            ("v_mov_b32", Some(a)) => a,
            ("v_bfrev_b32", Some(a)) => a
                .into_iter()
                .map(|s| match s {
                    Sym::K(k) => Sym::K(k.reverse_bits()),
                    _ => Sym::Unknown,
                })
                .collect(),
            ("v_cndmask_b32", Some(a)) => {
                let mask = match v.src.get(2) {
                    Some(&Operand::Scalar { code, .. }) => inst.read(Reg::S(code)),
                    _ => None,
                };
                let b = src(1).unwrap_or_default();
                (0..wave as usize)
                    .map(|l| match (a[l], b.get(l).copied(), mask) {
                        (Sym::K(ident), Some(Sym::Own(x, sl)), Some(m))
                            if sl == l as u32 && masked.contains(&m) =>
                        {
                            Sym::Red {
                                op: None,
                                src: x,
                                mask: m,
                                ident,
                                lanes: 1 << l,
                            }
                        }
                        _ => Sym::Unknown,
                    })
                    .collect()
            }
            ("v_permlanex16_b32", Some(a)) => {
                // Lanes of each row read the other row of their half; lane
                // i's pick is nibble i of {src2, src1}.
                let sel = |k: usize| match v.src.get(k) {
                    Some(&Operand::Const(c)) => crate::resource::inline(c),
                    Some(&Operand::Literal(x)) => Some(x),
                    _ => None,
                };
                match (sel(1), sel(2)) {
                    (Some(s1), Some(s2)) => {
                        let s = u64::from(s1) | u64::from(s2) << 32;
                        (0..wave)
                            .map(|l| {
                                let other = (l & !31) | ((l & 16) ^ 16);
                                let pick = (s >> (4 * (l & 15)) & 15) as u32;
                                a[(other | pick) as usize]
                            })
                            .collect()
                    }
                    _ => vec![Sym::Unknown; wave as usize],
                }
            }
            ("v_sub_nc_u32", Some(a)) => {
                // A prefix sum less the lane's own term: the exclusive one.
                let b = src(1).unwrap_or_default();
                (0..wave as usize)
                    .map(|l| match (a[l], b.get(l).copied()) {
                        (
                            Sym::Red {
                                op: None | Some(Op::AddU),
                                src,
                                mask,
                                ident: 0,
                                lanes,
                            },
                            Some(Sym::Red {
                                op: None | Some(Op::AddU),
                                src: s2,
                                mask: m2,
                                ident: 0,
                                lanes: l2,
                            }),
                        ) if (src, mask) == (s2, m2) && lanes & l2 == l2 => {
                            let rest = lanes & !l2;
                            if rest == 0 {
                                Sym::K(0)
                            } else {
                                Sym::Red {
                                    op: Some(Op::AddU),
                                    src,
                                    mask,
                                    ident: 0,
                                    lanes: rest,
                                }
                            }
                        }
                        _ => Sym::Unknown,
                    })
                    .collect()
            }
            (n, Some(a)) => match (Op::of(n), src(1)) {
                (Some(op), Some(b)) => (0..wave as usize)
                    .map(|l| combine(op, a[l], b[l]))
                    .collect(),
                _ => vec![Sym::Unknown; wave as usize],
            },
            _ => vec![Sym::Unknown; wave as usize],
        };
        let merged = (0..wave as usize)
            .map(|l| {
                if writes >> l & 1 != 0 {
                    result[l]
                } else {
                    old[l]
                }
            })
            .collect();
        vec.insert(dst, merged);
    }
    (vec, uni)
}

#[cfg(test)]
fn constant(inst: &Inst) -> Option<u64> {
    let Fields::Sop { src, .. } = &inst.fields else {
        return None;
    };
    let wide = inst.name() == "s_mov_b64";
    match *src.first()? {
        Operand::Scalar { code: NULL, .. } => Some(0),
        Operand::Const(c @ 128..=208) => {
            let x = crate::resource::inline(c)?;
            Some(if wide {
                i64::from(x as i32) as u64
            } else {
                u64::from(x)
            })
        }
        Operand::Const(c) if !wide => crate::resource::inline(c).map(u64::from),
        Operand::Literal(x) => Some(u64::from(x)),
        _ => None,
    }
}

/// The shape of a scalar.
fn single(s: Sym, wave: u32) -> Option<Shape> {
    let all = u64::MAX >> (64 - wave);
    match s {
        Sym::K(k) => Some(Shape::K(k)),
        Sym::Uni(x) => Some(Shape::Value(x)),
        Sym::Own(x, lane) if lane < wave => Some(Shape::Lane(x, lane)),
        Sym::Red {
            op: Some(op),
            src,
            mask,
            ident,
            lanes,
        } if lanes == all => Some(Shape::Active(op, src, mask, ident)),
        Sym::Red64F {
            lo,
            hi,
            mask,
            lanes,
            high,
        } if lanes == all => Some(Shape::ActiveF64(lo, hi, mask, high)),
        _ => None,
    }
}

/// The shape of each value, where every lane agrees on one.
fn shapes(
    vec: HashMap<Value, Vec<Sym>>,
    uni: HashMap<Value, Sym>,
    wave: u32,
) -> HashMap<Value, Shape> {
    let all = u64::MAX >> (64 - wave);
    let mut out = HashMap::new();
    for (v, s) in uni {
        if let Some(sh) = single(s, wave) {
            out.insert(v, sh);
        }
    }
    for (v, lanes) in vec {
        if let Some(sh) = per_lane(&lanes, all) {
            out.insert(v, sh);
        }
    }
    out
}

fn per_lane(lanes: &[Sym], all: u64) -> Option<Shape> {
    let first = lanes[0];
    if let Sym::Own(x, 0) = first
        && lanes
            .iter()
            .enumerate()
            .all(|(l, &s)| s == Sym::Own(x, l as u32))
    {
        return Some(Shape::Value(x));
    }
    let own = |l: usize, s: Sym| match s {
        Sym::Red {
            op: None,
            src,
            mask,
            ident,
            lanes,
        } if lanes == 1 << l => Some((src, mask, ident)),
        _ => None,
    };
    if let Some(m) = own(0, first)
        && lanes.iter().enumerate().all(|(l, &s)| own(l, s) == Some(m))
    {
        return Some(Shape::Masked(m.0, m.1, m.2));
    }
    if lanes.iter().all(|&s| s == first) {
        return match first {
            Sym::K(k) => Some(Shape::K(k)),
            Sym::Uni(x) => Some(Shape::Value(x)),
            Sym::Own(x, lane) if (lane as usize) < lanes.len() => Some(Shape::Lane(x, lane)),
            Sym::Red {
                op: Some(op),
                src,
                mask,
                ident,
                lanes,
            } if lanes == all => Some(Shape::Active(op, src, mask, ident)),
            Sym::Red64F {
                lo,
                hi,
                mask,
                lanes,
                high,
            } if lanes == all => Some(Shape::ActiveF64(lo, hi, mask, high)),
            _ => None,
        };
    }
    // Prefixes: lane l holds lanes 0..l (exclusive) or 0..=l (inclusive).
    let mut meta: Option<(Value, Value, u32, bool)> = None;
    let mut op_found: Option<Op> = None;
    for (l, &s) in lanes.iter().enumerate() {
        let below = (1u64 << l) - 1;
        let (op, src, mask, ident, set) = match s {
            Sym::Red {
                op,
                src,
                mask,
                ident,
                lanes,
            } => (op, src, mask, ident, lanes),
            // Lane 0 of an exclusive prefix holds the identity.
            Sym::K(_) if l == 0 => continue,
            _ => return None,
        };
        let inclusive = set == below | (1u64 << l);
        if !inclusive && set != below {
            return None;
        }
        if l == 0 && !inclusive {
            return None;
        }
        if op.is_none() && set.count_ones() != 1 {
            return None;
        }
        let lane_meta = (src, mask, ident, inclusive);
        match meta {
            None => meta = Some(lane_meta),
            Some(prev) if prev == lane_meta => {}
            _ => return None,
        }
        if let Some(o) = op {
            match op_found {
                None => op_found = Some(o),
                Some(prev) if prev == o => {}
                _ => return None,
            }
        }
    }
    let (src, mask, ident, inclusive) = meta?;
    let op = op_found?;
    if !op.identity(ident) {
        return None;
    }
    match lanes[0] {
        Sym::K(k) if !inclusive && k == ident => {}
        Sym::Red { .. } if inclusive => {}
        _ => return None,
    }
    Some(Shape::Prefix(op, src, mask, ident, inclusive))
}

/// `WaveActiveBitOr(v7)` into s7 as the console compiler expands it: every lane takes part,
/// those outside the saved EXEC (s[4:5]) with 0.
#[cfg(test)]
pub(super) const WAVE_OR_V7_TO_S7: [u32; 20] = [
    0xBE84_25C1, // s_or_saveexec_b64 s[4:5], -1
    0xD501_0001,
    0x0012_0E80, // v_cndmask_b32 v1, 0, v7, s[4:5]
    0x3802_02E9,
    0xDE54_C101, // v_or_b32 v1, v1, v1 dpp8:[1,0,3,2,5,4,7,6]
    0x3802_02E9,
    0x9360_1201, // v_or_b32 v1, v1, v1 dpp8:[2,2,0,0,6,6,4,4]
    0x3802_02E9,
    0x0009_2401, // v_or_b32 v1, v1, v1 dpp8:[4,4,4,4,0,0,0,0]
    0x3802_02FA,
    0xFF09_4001, // v_or_b32 v1, v1, v1 row_mirror bound_ctrl:1
    0xD778_0002,
    0x0201_0101, // v_permlanex16_b32 v2, v1, 0, 0
    0x3802_0302, // v_or_b32 v1, v2, v1
    0xD760_0007,
    0x0001_4101, // v_readlane_b32 s7, v1, 32
    0x3802_0207, // v_or_b32 v1, s7, v1
    0xD760_0007,
    0x0001_0101, // v_readlane_b32 s7, v1, 0
    0xBEFE_0404, // s_mov_b64 exec, s[4:5]
];

#[cfg(test)]
mod tests {
    use super::*;

    const S_ENDPGM: u32 = 0xBF81_0000;

    const fn sop1(sdst: u8, op: u8, ssrc0: u8) -> u32 {
        0xBE80_0000 | (sdst as u32) << 16 | (op as u32) << 8 | ssrc0 as u32
    }

    const fn sop2(sdst: u8, op: u8, ssrc0: u8, ssrc1: u8) -> u32 {
        0x8000_0000
            | (op as u32) << 23
            | (sdst as u32) << 16
            | (ssrc1 as u32) << 8
            | ssrc0 as u32
    }

    const fn vop1(vdst: u8, op: u8, src0: u16) -> u32 {
        (0x3F << 25) | (vdst as u32) << 17 | (op as u32) << 9 | (src0 as u32 & 0x1FF)
    }

    const fn vop2(vdst: u8, op: u8, src0: u16, vsrc1: u8) -> u32 {
        (op as u32) << 25 | (vdst as u32) << 17 | (vsrc1 as u32) << 9 | (src0 as u32 & 0x1FF)
    }

    const fn dpp16(vsrc0: u8, ctrl: u16, row_mask: u8, bank_mask: u8, bound_ctrl: bool) -> u32 {
        (row_mask as u32) << 28
            | (bank_mask as u32) << 24
            | (bound_ctrl as u32) << 19
            | (ctrl as u32) << 8
            | vsrc0 as u32
    }

    const fn vop3(vdst: u8, op: u16, src0: u16, src1: u16, src2: u16) -> [u32; 2] {
        [
            0xD400_0000 | (op as u32) << 16 | vdst as u32,
            (src0 as u32 & 0x1FF) | ((src1 as u32 & 0x1FF) << 9) | ((src2 as u32 & 0x1FF) << 18),
        ]
    }

    fn build(words: &[u32], wave64: bool) -> Program {
        let code: Vec<u8> = words
            .iter()
            .copied()
            .chain(std::iter::once(S_ENDPGM))
            .flat_map(u32::to_le_bytes)
            .collect();
        crate::ir::build(&code, wave64, 256).unwrap()
    }

    #[test]
    fn unknown_scalar_compare_operands_do_not_become_equal() {
        let unknown = build(&[0xBF06_0100], true); // s_cmp_eq_u32 s0, s1
        let insts = &unknown.blocks[0].insts;
        let scc = insts[0].write(Reg::Scc).unwrap();
        let (_, uni) = simulate(insts, 64, Value(u32::MAX));
        assert_eq!(uni.get(&scc), Some(&Sym::Unknown));

        let same = build(&[0xBF06_0000], true); // s_cmp_eq_u32 s0, s0
        let insts = &same.blocks[0].insts;
        let scc = insts[0].write(Reg::Scc).unwrap();
        let (_, uni) = simulate(insts, 64, Value(u32::MAX));
        assert_eq!(uni.get(&scc), Some(&Sym::K(1)));
    }

    #[test]
    fn scalar_bit_compare_and_shift_add_produce_scc() {
        let bit = build(
            &[
                sop1(1, 0x03, 135), // s_mov_b32 s1, 7
                0xBF0D_8201, // s_bitcmp1_b32 s1, 2
            ],
            false,
        );
        let insts = &bit.blocks[0].insts;
        let scc = insts[1].write(Reg::Scc).unwrap();
        let (_, uni) = simulate(insts, 32, Value(u32::MAX));
        assert_eq!(uni.get(&scc), Some(&Sym::K(1)));

        let shift_add = build(
            &[
                sop1(0, 0x03, 255), // s_mov_b32 s0, literal
                0x8000_0000, // 0x80000000
                sop1(1, 0x03, 128), // s_mov_b32 s1, 0
                sop2(2, 0x02E, 0, 1), // s_lshl1_add_u32 s2, s0, s1
            ],
            false,
        );
        let insts = &shift_add.blocks[0].insts;
        let scc = insts[3].write(Reg::Scc).unwrap();
        let (_, uni) = simulate(insts, 32, Value(u32::MAX));
        assert_eq!(uni.get(&scc), Some(&Sym::K(1)));
    }

    #[test]
    fn vector_compare_mask_is_recognised_by_the_whole_wave_cndmask() {
        // v_cmp_eq_u32 vcc, 0, v0; v_cndmask_b32 v1, 0, v2, vcc.
        // The compare's actual per-lane truth bits need not be constants:
        // the simulator must still preserve the select as mask ? v2 : 0.
        let p = build(&[0x7D84_0080, 0x0202_0480], false);
        let insts = &p.blocks[0].insts;
        let compare = insts[0].write(Reg::S(crate::ir::VCC)).unwrap();
        let dst = insts[1].write(Reg::V(1)).unwrap();
        let (vec, _) = simulate(insts, 32, Value(u32::MAX));
        assert_eq!(
            vec.get(&dst).and_then(|lanes| lanes.first()).copied(),
            Some(Sym::Red {
                op: None,
                src: p.inputs.iter().find(|(r, _)| *r == Reg::V(2)).unwrap().1,
                mask: compare,
                ident: 0,
                lanes: 1,
            })
        );
    }

    #[test]
    fn scalar_min_sets_scc_from_which_operand_was_the_minimum() {
        let p = build(
            &[
                sop1(0, 0x03, 129), // s_mov_b32 s0, 1
                sop1(1, 0x03, 130), // s_mov_b32 s1, 2
                sop2(2, 0x007, 0, 1), // s_min_u32 s2, s0, s1
            ],
            false,
        );
        let insts = &p.blocks[0].insts;
        let scc = insts[2].write(Reg::Scc).unwrap();
        let (_, uni) = simulate(insts, 32, Value(u32::MAX));
        assert_eq!(uni.get(&scc), Some(&Sym::K(1)));
        let result = insts[2].write(Reg::S(2)).unwrap();
        assert_eq!(uni.get(&result), Some(&Sym::K(1)));
    }

    #[test]
    fn scalar_shift_add_sets_scc_on_unsigned_overflow() {
        let p = build(
            &[
                sop1(0, 0x03, 0xFF), // s_mov_b32 s0, literal
                0x8000_0000, // 0x80000000
                sop1(1, 0x03, 128), // s_mov_b32 s1, 0
                sop2(2, 0x02E, 0, 1), // s_lshl1_add_u32 s2, s0, s1
            ],
            false,
        );
        let insts = &p.blocks[0].insts;
        let scc = insts[3].write(Reg::Scc).unwrap();
        let (_, uni) = simulate(insts, 32, Value(u32::MAX));
        assert_eq!(uni.get(&scc), Some(&Sym::K(1)));
    }

    #[test]
    fn nested_saveexec_preserves_old_masks_and_simulates_new_exec() {
        let p = build(
            &[
                sop1(4, 0x25, 193), // s_or_saveexec_b64 s[4:5], -1
                sop1(8, 0x24, 128), // s_and_saveexec_b64 s[8:9], 0
                sop1(10, 0x04, EXEC), // s_mov_b64 s[10:11], exec
                sop1(EXEC, 0x04, 4), // s_mov_b64 exec, s[4:5]
            ],
            true,
        );
        let insts = &p.blocks[0].insts;
        let saved_outer = insts[0].write(Reg::S(4)).unwrap();
        let saved_inner = insts[1].write(Reg::S(8)).unwrap();
        let observed_exec = insts[2].write(Reg::S(10)).unwrap();
        let (_, uni) = simulate(&insts[1..3], 64, saved_outer);
        assert_eq!(uni.get(&saved_inner), Some(&Sym::K(u32::MAX)));
        let saved_inner_hi = insts[1].write(Reg::S(9)).unwrap();
        assert_eq!(uni.get(&saved_inner_hi), Some(&Sym::K(u32::MAX)));
        assert_eq!(uni.get(&observed_exec), Some(&Sym::K(0)));
        let observed_exec_hi = insts[2].write(Reg::S(11)).unwrap();
        assert_eq!(uni.get(&observed_exec_hi), Some(&Sym::K(0)));
    }

    #[test]
    fn scalar_exec_restore_reads_the_saved_mask_register() {
        let p = build(
            &[
                sop1(4, 0x25, 193), // s_or_saveexec_b64 s[4:5], -1
                sop1(8, 0x24, 128), // s_and_saveexec_b64 s[8:9], 0
                sop1(EXEC, 0x04, 8), // s_mov_b64 exec, s[8:9]
                sop1(10, 0x04, EXEC), // s_mov_b64 s[10:11], exec
            ],
            true,
        );
        let insts = &p.blocks[0].insts;
        let outer_saved = insts[0].write(Reg::S(4)).unwrap();
        let (_, uni) = simulate(insts, 64, outer_saved);
        assert_eq!(uni.get(&insts[3].write(Reg::S(10)).unwrap()), Some(&Sym::K(u32::MAX)));
        assert_eq!(uni.get(&insts[3].write(Reg::S(11)).unwrap()), Some(&Sym::K(u32::MAX)));
    }

    #[test]
    fn wrexec_opcode_names_and_masks_follow_their_operation() {
        assert_eq!(exec_mask_instruction("s_andn2_wrexec_b64"), Some(("andn2", false, true)));
        assert_eq!(exec_mask_instruction("s_andn1_wrexec_b32"), Some(("andn1", false, false)));
        assert_eq!(exec_mask_instruction("s_or_saveexec_b32"), Some(("or", true, false)));
        assert_eq!(exec_mask_instruction("s_andn2_saveexec_b64"), Some(("andn2", true, true)));
        assert_eq!(exec_mask_instruction("s_mov_b64"), None);

        assert_eq!(exec_mask_result("andn2", 0b1010, 0b1100), Some(0b0010));
        assert_eq!(exec_mask_result("andn1", 0b1100, 0b1010), Some(0b0010));
        assert_eq!(exec_mask_result("or", 0b0101, 0b1010), Some(0b1111));
        assert_eq!(exec_mask_result("xor", 0b0101, 0b0011), Some(0b0110));
    }

    #[test]
    fn wrexec_simulation_updates_only_the_selected_exec_width() {
        // s_andn2_wrexec_b32 exec_lo, 0: clear only the low EXEC dword.
        // The high half stays live. s_andn2_wrexec_b64 then clears both.
        let p = build(
            &[
                sop1(EXEC, 0x47, 128),
                sop1(4, 0x04, EXEC), // s_mov_b64 s[4:5], exec
                sop1(EXEC, 0x3A, 128),
                sop1(6, 0x04, EXEC), // s_mov_b64 s[6:7], exec
            ],
            true,
        );
        let insts = &p.blocks[0].insts;
        let saved = p.inputs.iter().find_map(|&(reg, value)| {
            (reg == Reg::S(EXEC)).then_some(value)
        }).expect("wrexec reads the entry EXEC");
        let (_, uni) = simulate(insts, 64, saved);
        assert_eq!(uni.get(&insts[1].write(Reg::S(4)).unwrap()), Some(&Sym::K(0)));
        assert_eq!(uni.get(&insts[1].write(Reg::S(5)).unwrap()), Some(&Sym::K(u32::MAX)));
        assert_eq!(uni.get(&insts[3].write(Reg::S(6)).unwrap()), Some(&Sym::K(0)));
        assert_eq!(uni.get(&insts[3].write(Reg::S(7)).unwrap()), Some(&Sym::K(0)));
    }

    #[test]
    fn dpp_lanes_follow_the_isa() {
        // row_shr:1 with bound_ctrl: lane 16 reads 0, lane 17 lane 16.
        let shr = Dpp::Row {
            ctrl: 0x111,
            row_mask: 0xF,
            bank_mask: 0xF,
            bound_ctrl: true,
            fi: false,
        };
        assert_eq!(dpp_lane(shr, 16), Some((16, true, true)));
        assert_eq!(dpp_lane(shr, 17), Some((16, false, true)));
        // row_mirror: lane 3 reads lane 12.
        let mirror = Dpp::Row {
            ctrl: 0x140,
            row_mask: 0xF,
            bank_mask: 0xF,
            bound_ctrl: true,
            fi: false,
        };
        assert_eq!(dpp_lane(mirror, 3), Some((12, false, true)));
        // dpp8 [1,0,3,2,5,4,7,6] swaps neighbours.
        let swap = Dpp::Lanes {
            sel: 1 | 3 << 6 | 2 << 9 | 5 << 12 | 4 << 15 | 7 << 18 | 6 << 21,
            fi: false,
        };
        assert_eq!(dpp_lane(swap, 8), Some((9, false, true)));
    }

    #[test]
    fn prefixes_are_recognised() {
        let (x, m) = (Value(1), Value(2));
        let red = |lanes: u64| Sym::Red {
            op: Some(Op::AddU),
            src: x,
            mask: m,
            ident: 0,
            lanes,
        };
        let inclusive: Vec<Sym> = (0..64).map(|l| red(u64::MAX >> (63 - l))).collect();
        assert_eq!(
            per_lane(&inclusive, u64::MAX),
            Some(Shape::Prefix(Op::AddU, x, m, 0, true))
        );
        let mut exclusive: Vec<Sym> = (0..64).map(|l| red((1u64 << l) - 1)).collect();
        exclusive[0] = Sym::K(0);
        assert_eq!(
            per_lane(&exclusive, u64::MAX),
            Some(Shape::Prefix(Op::AddU, x, m, 0, false))
        );
        assert_eq!(
            per_lane(&vec![red(u64::MAX); 64], u64::MAX),
            Some(Shape::Active(Op::AddU, x, m, 0))
        );
    }

    #[test]
    fn constant_decodes_width_and_inline_kinds() {
        let b64 = 0x04;
        let b32 = 0x03;
        let check = |words: &[u32], wave64: bool| -> Option<u64> {
            let p = build(words, wave64);
            constant(&p.blocks[0].insts[0])
        };

        assert_eq!(
            check(&[sop1(EXEC, b64, 194)], true),
            Some(0xFFFF_FFFF_FFFF_FFFE)
        );
        assert_eq!(
            check(&[sop1(EXEC, b64, 196)], true),
            Some(0xFFFF_FFFF_FFFF_FFFC)
        );
        assert_eq!(
            check(&[sop1(EXEC, b64, 208)], true),
            Some(0xFFFF_FFFF_FFFF_FFF0)
        );
        assert_eq!(check(&[sop1(EXEC, b64, 193)], true), Some(u64::MAX));
        assert_eq!(check(&[sop1(EXEC, b64, NULL)], true), Some(0));
        assert_eq!(check(&[sop1(EXEC, b64, 243)], true), None);
        assert_eq!(
            check(&[sop1(EXEC, b64, 255), 0x1234_5678], true),
            Some(0x1234_5678)
        );

        assert_eq!(check(&[sop1(EXEC, b32, 194)], false), Some(0xFFFF_FFFE));
        assert_eq!(check(&[sop1(EXEC, b32, 243)], false), Some(0xBF80_0000));
        assert_eq!(check(&[sop1(EXEC, b32, NULL)], false), Some(0));
        assert_eq!(
            check(&[sop1(EXEC, b32, 255), 0x1234_5678], false),
            Some(0x1234_5678)
        );
        assert_eq!(check(&[sop1(EXEC, b32, 0)], false), None);
    }

    #[test]
    fn exec_minus_two_masks_lane_zero_and_enforces_dpp_guard() {
        for wave64 in [false, true] {
            let mut w = Vec::new();
            let save_op = if wave64 { 0x25 } else { 0x3D };
            let mov_exec = if wave64 { 0x04 } else { 0x03 };
            let push_exec = |w: &mut Vec<u32>, k: u8| w.push(sop1(EXEC, mov_exec, k));
            let push_exec_lit = |w: &mut Vec<u32>, lit: u32| {
                w.push(sop1(EXEC, mov_exec, 255));
                w.push(lit);
            };

            w.push(sop1(0, save_op, 193));
            w.extend(vop3(1, 0x101, 128, 256, 0));
            for shift in [1u16, 2, 4, 8] {
                w.push(vop2(1, 0x25, 0xFA, 1));
                w.push(dpp16(1, 0x110 + shift, 0xF, 0xF, false));
            }
            w.extend(vop3(2, 0x360, 257, 128 + 15, 0));
            push_exec_lit(&mut w, 0xFFFF_0000);
            w.push(vop2(1, 0x25, 2, 1));

            if wave64 {
                w.extend(vop3(2, 0x360, 257, 128 + 31, 0));
                w.push(sop1(EXEC, 0x03, 128));
                w.push(sop1(EXEC + 1, 0x03, 255));
                w.push(0x0000_FFFF);
                w.push(vop2(1, 0x25, 2, 1));

                w.extend(vop3(2, 0x360, 257, 128 + 47, 0));
                w.push(sop1(EXEC, 0x03, 128));
                w.push(sop1(EXEC + 1, 0x03, 255));
                w.push(0xFFFF_0000);
                w.push(vop2(1, 0x25, 2, 1));
            }

            push_exec(&mut w, 193);
            w.push(vop1(3, 0x01, 257));
            w.push(vop1(3, 0x01, 0xFA));
            w.push(dpp16(1, 0x111, 0xF, 0xF, false));

            w.extend(vop3(2, 0x360, 257, 128 + 15, 0));
            push_exec_lit(&mut w, 0x0001_0000);
            w.push(vop1(3, 0x01, 2));

            if wave64 {
                w.extend(vop3(2, 0x360, 257, 128 + 31, 0));
                w.push(sop1(EXEC, 0x03, 128));
                w.push(sop1(EXEC + 1, 0x03, 129));
                w.push(vop1(3, 0x01, 2));

                w.extend(vop3(2, 0x360, 257, 128 + 47, 0));
                w.push(sop1(EXEC, 0x03, 128));
                w.push(sop1(EXEC + 1, 0x03, 255));
                w.push(0x0001_0000);
                w.push(vop1(3, 0x01, 2));
            }

            push_exec(&mut w, 193);
            w.push(vop1(2, 0x01, 128));
            w.push(vop1(5, 0x01, 135));
            push_exec(&mut w, 194);
            w.push(vop1(2, 0x01, 259));
            w.push(vop1(4, 0x01, 0xFA));
            w.push(dpp16(5, 0xE4, 0xF, 0xF, false));
            w.push(sop1(EXEC, mov_exec, 0));

            let p = build(&w, wave64);
            let insts = &p.blocks[0].insts;
            let saved = insts[0].write(Reg::S(0)).unwrap();
            let v0_in = p
                .inputs
                .iter()
                .find_map(|&(r, v)| (r == Reg::V(0)).then_some(v))
                .unwrap();
            let v2_val = insts[insts.len() - 4].write(Reg::V(2)).unwrap();
            let v4_val = insts[insts.len() - 3].write(Reg::V(4)).unwrap();
            let sec = &sections(&p, 0)[&0];
            assert_eq!(
                sec.shapes.get(&v2_val),
                Some(&Shape::Prefix(Op::AddU, v0_in, saved, 0, false))
            );
            assert_eq!(sec.shapes.get(&v4_val), None);
        }
    }

    /// A wave OR whose last step stays in the section's VGPR: the lower
    /// lanes add the first half's to themselves, so only the upper ones
    /// hold the whole, and the last lane is read after the section (an
    /// upscaler's programs).
    #[test]
    fn one_lane_of_what_a_section_leaves_is_read_after_it() {
        let words = |lane: u32| {
            let mut w = WAVE_OR_V7_TO_S7[..14].to_vec(); // .. v_or_b32 v1, v2, v1
            w.extend([
                0xD760_0007,
                0x0001_0101, // v_readlane_b32 s7, v1, 0
                0x3802_0207, // v_or_b32 v1, s7, v1
                0xBEFE_0404, // s_mov_b64 exec, s[4:5]
                0xD760_0006,
                0x0001_0101 | lane << 9, // v_readlane_b32 s6, v1, lane
                S_ENDPGM,
            ]);
            w
        };
        let read = |lane: u32| {
            let p = build(&words(lane), true);
            let insts = &p.blocks[0].insts;
            let saved = insts[0].write(Reg::S(4)).unwrap();
            let v7 = p.inputs.iter().find_map(|&(r, v)| (r == Reg::V(7)).then_some(v)).unwrap();
            let got = insts[insts.len() - 2].write(Reg::S(6)).unwrap();
            let sec = &sections(&p, 0)[&0];
            (sec.reads.get(&got).copied(), Shape::Active(Op::Or, v7, saved, 0))
        };
        let (found, whole) = read(63);
        assert_eq!(found, Some(whole));
        // Lane 0 has the first half's alone: still a lane read.
        assert_eq!(read(0).0, None);
    }

    /// `WaveActiveSum` of 16-bit floats, as compiled in
    /// `compute_graph_ops:CS_TransposeVecMatMulAlignedOperation` (0x19c on): the tree the
    /// lowering reproduces. A tree in another order is not followed.
    #[test]
    fn a_sum_of_halves_over_the_wave_is_followed_in_the_order_of_its_tree() {
        let words = |first: [u32; 2], second: [u32; 2]| {
            [
                0xBE84_25C1, // s_or_saveexec_b64 s[4:5], -1
                0xD501_0001,
                0x0012_0E80, // v_cndmask_b32 v1, 0, v7, s[4:5]
                first[0],
                first[1],
                second[0],
                second[1],
                0x6402_02E9,
                0x0009_2401, // v_add_f16 v1, v1, v1 dpp8:[4,4,4,4,0,0,0,0]
                0x6402_02FA,
                0xFF09_4001, // v_add_f16 v1, v1, v1 row_mirror bound_ctrl:1
                0xD778_0002,
                0x0201_0101, // v_permlanex16_b32 v2, v1, 0, 0
                0x6402_0302, // v_add_f16 v1, v2, v1
                0xD760_0007,
                0x0001_4101, // v_readlane_b32 s7, v1, 32
                0x6402_0207, // v_add_f16 v1, s7, v1
                0xD760_0007,
                0x0001_0101, // v_readlane_b32 s7, v1, 0
                0xBEFE_0404, // s_mov_b64 exec, s[4:5]
            ]
        };
        let pairs = [0x6402_02E9, 0xDE54_C101]; // v_add_f16 v1, v1, v1 dpp8:[1,0,3,2,5,4,7,6]
        let quads = [0x6402_02E9, 0x9360_1201]; // v_add_f16 v1, v1, v1 dpp8:[2,2,0,0,6,6,4,4]
        let shape = |w: &[u32]| {
            let p = build(w, true);
            let insts = &p.blocks[0].insts;
            let saved = insts[0].write(Reg::S(4)).unwrap();
            let v7 = p.inputs.iter().find_map(|&(r, v)| (r == Reg::V(7)).then_some(v)).unwrap();
            // ..., v_readlane_b32 s7, v1, 0; s_mov_b64 exec, s[4:5]; s_endpgm
            let total = insts[insts.len() - 3].write(Reg::S(7)).unwrap();
            (sections(&p, 0)[&0].shapes.get(&total).copied(), Shape::Active(Op::AddH, v7, saved, 0))
        };
        let (found, want) = shape(&words(pairs, quads));
        assert_eq!(found, Some(want));
        // lanes two apart first, neighbours second: every lane counted once, but
        // (x0 + x2) + (x1 + x3) rounds differently from (x0 + x1) + (x2 + x3)
        let (found, _) = shape(&words(quads, pairs));
        assert_eq!(found, None);
    }

    /// The same tree with its add across the two rows in the VOP3 form: followed with op_sel 0,
    /// and not when op_sel picks the sources' high halves (not the low-half sum the folds read).
    #[test]
    fn a_sum_of_high_halves_is_not_followed() {
        let words = |add: [u32; 2]| {
            [
                0xBE84_25C1, // s_or_saveexec_b64 s[4:5], -1
                0xD501_0001,
                0x0012_0E80, // v_cndmask_b32 v1, 0, v7, s[4:5]
                0x6402_02E9,
                0xDE54_C101, // v_add_f16 v1, v1, v1 dpp8:[1,0,3,2,5,4,7,6]
                0x6402_02E9,
                0x9360_1201, // v_add_f16 v1, v1, v1 dpp8:[2,2,0,0,6,6,4,4]
                0x6402_02E9,
                0x0009_2401, // v_add_f16 v1, v1, v1 dpp8:[4,4,4,4,0,0,0,0]
                0x6402_02FA,
                0xFF09_4001, // v_add_f16 v1, v1, v1 row_mirror bound_ctrl:1
                0xD778_0002,
                0x0201_0101, // v_permlanex16_b32 v2, v1, 0, 0
                add[0],
                add[1], // v_add_f16 v1, v2, v1 (VOP3)
                0xD760_0007,
                0x0001_4101, // v_readlane_b32 s7, v1, 32
                0x6402_0207, // v_add_f16 v1, s7, v1
                0xD760_0007,
                0x0001_0101, // v_readlane_b32 s7, v1, 0
                0xBEFE_0404, // s_mov_b64 exec, s[4:5]
            ]
        };
        let shape = |w: &[u32]| {
            let p = build(w, true);
            let insts = &p.blocks[0].insts;
            let saved = insts[0].write(Reg::S(4)).unwrap();
            let v7 = p.inputs.iter().find_map(|&(r, v)| (r == Reg::V(7)).then_some(v)).unwrap();
            let total = insts[insts.len() - 3].write(Reg::S(7)).unwrap();
            (sections(&p, 0)[&0].shapes.get(&total).copied(), Shape::Active(Op::AddH, v7, saved, 0))
        };
        let low = vop3(1, 0x132, 258, 257, 0); // v_add_f16 v1, v2, v1
        let (found, want) = shape(&words(low));
        assert_eq!(found, Some(want));
        let high = [low[0] | 3 << 11, low[1]]; // op_sel:[1,1,0]
        let (found, _) = shape(&words(high));
        assert_eq!(found, None);
    }

    #[test]
    fn buddies_are_the_two_halves_of_an_aligned_run() {
        assert!(buddies(0b01, 0b10));
        assert!(buddies(0b1100, 0b0011));
        assert!(buddies(0xF0, 0x0F));
        assert!(buddies(u64::from(u32::MAX), u64::from(u32::MAX) << 32));
        assert!(!buddies(0b010, 0b100)); // lanes 1 and 2: not one pair
        assert!(!buddies(0b0011, 0b110000)); // pairs 0 and 2
        assert!(!buddies(0b0101, 0b1010)); // not runs
        assert!(!buddies(0b01, 0b1100)); // unequal
        assert!(!buddies(0b11, 0b11));
    }

    #[test]
    fn wave32_mov_b64_all_lanes_keeps_exec_masked_for_dpp() {
        let w = [
            sop1(0, 0x3D, 193),
            vop1(1, 0x01, 135),
            sop1(EXEC, 0x04, 193),
            vop1(2, 0x01, 0xFA),
            dpp16(1, 0xE4, 0xF, 0xF, false),
            sop1(EXEC + 1, 0x03, 193),
            vop1(3, 0x01, 0xFA),
            dpp16(1, 0xE4, 0xF, 0xF, false),
            sop1(EXEC, 0x03, 0),
        ];
        let p = build(&w, false);
        let insts = &p.blocks[0].insts;
        let v2_val = insts[3].write(Reg::V(2)).unwrap();
        let v3_val = insts[5].write(Reg::V(3)).unwrap();
        let sec = &sections(&p, 0)[&0];
        assert_eq!(sec.shapes.get(&v2_val), Some(&Shape::K(7)));
        assert_eq!(sec.shapes.get(&v3_val), Some(&Shape::K(7)));
    }

    #[test]
    fn per_lane_prefix_soundness() {
        let (v0, v_other, m0, m_other) = (Value(1), Value(2), Value(3), Value(4));
        let red = |op: Option<Op>, src: Value, mask: Value, ident: u32, lanes: u64| Sym::Red {
            op,
            src,
            mask,
            ident,
            lanes,
        };

        for (wave, all) in [(32usize, u64::from(u32::MAX)), (64usize, u64::MAX)] {
            let below_mask = |l: usize| if l == 0 { 0 } else { (1u64 << l) - 1 };

            let mut valid_inc: Vec<Sym> = (0..wave)
                .map(|l| red(Some(Op::AddU), v0, m0, 0, below_mask(l) | (1u64 << l)))
                .collect();
            valid_inc[0] = red(None, v0, m0, 0, 1);
            assert_eq!(
                per_lane(&valid_inc, all),
                Some(Shape::Prefix(Op::AddU, v0, m0, 0, true))
            );

            let mut valid_exc: Vec<Sym> = (0..wave)
                .map(|l| red(Some(Op::AddU), v0, m0, 0, below_mask(l)))
                .collect();
            valid_exc[0] = Sym::K(0);
            valid_exc[1] = red(None, v0, m0, 0, 1);
            assert_eq!(
                per_lane(&valid_exc, all),
                Some(Shape::Prefix(Op::AddU, v0, m0, 0, false))
            );

            let mut mixed_other_src = valid_exc.clone();
            mixed_other_src[0] = red(None, v_other, m0, 0, 1);
            assert_eq!(per_lane(&mixed_other_src, all), None);

            let mut mixed_same_src = valid_exc.clone();
            mixed_same_src[0] = red(None, v0, m0, 0, 1);
            assert_eq!(per_lane(&mixed_same_src, all), None);

            let mut exc_bad_lane1_src = valid_exc.clone();
            exc_bad_lane1_src[1] = red(None, v_other, m0, 0, 1);
            assert_eq!(per_lane(&exc_bad_lane1_src, all), None);

            let mut exc_bad_lane1_set = valid_exc.clone();
            exc_bad_lane1_set[1] = red(None, v0, m0, 0, 0b11);
            assert_eq!(per_lane(&exc_bad_lane1_set, all), None);

            for bad0 in [
                red(None, v0, m0, 1, 1),
                red(None, v_other, m0, 0, 1),
                red(None, v0, m_other, 0, 1),
                red(None, v0, m0, 0, 0),
                Sym::K(0),
            ] {
                let mut bad_inc = valid_inc.clone();
                bad_inc[0] = bad0;
                assert_eq!(per_lane(&bad_inc, all), None);
            }

            let mut bad_ident: Vec<Sym> = (0..wave)
                .map(|l| red(Some(Op::AddU), v0, m0, 1, below_mask(l) | (1u64 << l)))
                .collect();
            bad_ident[0] = red(None, v0, m0, 1, 1);
            assert_eq!(per_lane(&bad_ident, all), None);
        }
    }

    /// A saveexec of every lane whose restore is not in the block (it lies in a later one) is no
    /// section, and the sections after it in the block are still found: the scan used to stop at the
    /// first unmatched one. (shh, ported from the sibling VIctory tree, TaynanGT/Vice-Tay 17e3e2c.)
    #[test]
    fn an_unmatched_saveexec_leaves_the_later_sections_of_its_block() {
        let total = |w: &[u32], start: usize| {
            let p = build(w, true);
            let insts = &p.blocks[0].insts;
            let saved = insts[start].write(Reg::S(4)).unwrap();
            let v7 = p.inputs.iter().find_map(|&(r, v)| (r == Reg::V(7)).then_some(v)).unwrap();
            // ..., v_readlane_b32 s7, v1, 0; s_mov_b64 exec, s[4:5]; s_endpgm
            let s7 = insts[insts.len() - 3].write(Reg::S(7)).unwrap();
            let secs = sections(&p, 0);
            assert!(start == 0 || !secs.contains_key(&0), "the unmatched saveexec is no section");
            let shape = secs.get(&start).and_then(|sec| sec.shapes.get(&s7).copied());
            (shape, Shape::Active(Op::Or, v7, saved, 0))
        };
        let (alone, want) = total(&WAVE_OR_V7_TO_S7, 0);
        assert_eq!(alone, Some(want));
        // s_or_saveexec_b64 s[2:3], -1, restored nowhere in the block
        let mut w = vec![sop1(2, 0x25, 193)];
        w.extend(WAVE_OR_V7_TO_S7);
        let (after, want) = total(&w, 1);
        assert_eq!(after, Some(want), "the section after an unmatched saveexec");
    }
}
