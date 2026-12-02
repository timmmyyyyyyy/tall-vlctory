//! Opcode-use signatures, adapted from ReTerryDavis/ReVIctory's
//! `crates/victory-shader/src/gfx10/signature.rs` (GPL-3.0-or-later).
//!
//! A signature records the encoding form, operand kinds, and modifiers that
//! affect translation. Register numbers and literal payloads are omitted,
//! except inline constants whose value changes the operation.

use std::fmt::Write;

use super::{Dpp, Encoding, Fields, Instruction, NULL, Operand};

/// The signature of `i`: its name, then `key=value` fields separated by
/// spaces, the same for any two uses the translator handles alike.
pub fn signature(i: &Instruction, wave64: bool) -> String {
    let Some(name) = i.name() else {
        return format!("<{:?} {:#x}>", i.encoding, i.opcode);
    };
    let mut s = String::from(name);
    let f = i.fields(wave64);
    match &f {
        Fields::Valu(v) => {
            let form = match (i.encoding, v.sdwa.is_some(), v.dpp) {
                (_, true, _) => "sdwa",
                (_, _, Some(Dpp::Row { .. })) => "dpp16",
                (_, _, Some(Dpp::Lanes { .. })) => "dpp8",
                (Encoding::Vop3, ..) => "e64",
                (Encoding::Vop3p, ..) => "p",
                _ => "e32",
            };
            let _ = write!(s, " {form} src={}", kinds(&v.src));
            if v.abs != 0 {
                let _ = write!(s, " abs={}", v.abs);
            }
            if v.neg != 0 {
                let _ = write!(s, " neg={}", v.neg);
            }
            if v.neg_hi != 0 {
                let _ = write!(s, " neg_hi={}", v.neg_hi);
            }
            if i.encoding == Encoding::Vop3p {
                let _ = write!(s, " op_sel={} op_sel_hi={}", v.opsel, v.opsel_hi);
            } else if v.opsel != 0 {
                let _ = write!(s, " op_sel={}", v.opsel);
            }
            if v.clamp {
                s.push_str(" clamp");
            }
            if v.omod != 0 {
                let _ = write!(
                    s,
                    " omod={}",
                    ["", "mul2", "mul4", "div2"][usize::from(v.omod & 3)]
                );
            }
            if let Some(d) = v.sdwa {
                let _ = write!(
                    s,
                    " dst_sel={} dst_unused={} src0_sel={} src1_sel={} sext={}",
                    SEL[usize::from(d.dst_sel & 7)],
                    ["pad", "sext", "preserve", "?"][usize::from(d.dst_unused & 3)],
                    SEL[usize::from(d.src_sel[0] & 7)],
                    SEL[usize::from(d.src_sel[1] & 7)],
                    d.sext
                );
            }
            match v.dpp {
                Some(Dpp::Row {
                    ctrl,
                    row_mask,
                    bank_mask,
                    bound_ctrl,
                    fi,
                }) => {
                    let _ = write!(s, " ctrl={}", dpp_ctrl(ctrl));
                    if row_mask != 0xF || bank_mask != 0xF {
                        let _ = write!(s, " row_mask={row_mask:#x} bank_mask={bank_mask:#x}");
                    }
                    if bound_ctrl {
                        s.push_str(" bound_ctrl");
                    }
                    if fi {
                        s.push_str(" fi");
                    }
                }
                Some(Dpp::Lanes { sel, fi }) => {
                    let _ = write!(s, " sel={sel:#08x}");
                    if fi {
                        s.push_str(" fi");
                    }
                }
                None => {}
            }
        }
        Fields::Sop { src, .. } => {
            let _ = write!(s, " src={}", kinds(src));
        }
        Fields::Smem { cache, soffset, .. } => {
            let _ = write!(s, " soffset={}", kinds(std::slice::from_ref(soffset)));
            cache_bits(&mut s, cache.glc, cache.slc, cache.dlc);
        }
        Fields::Buffer {
            offen,
            idxen,
            format,
            lds,
            tfe,
            cache,
            soffset,
            ..
        } => {
            let _ = write!(s, " offen={} idxen={}", u8::from(*offen), u8::from(*idxen));
            let _ = write!(s, " soffset={}", kinds(std::slice::from_ref(soffset)));
            if let Some(fmt) = format {
                let _ = write!(s, " format={fmt}");
            }
            if *lds {
                s.push_str(" lds");
            }
            if *tfe {
                s.push_str(" tfe");
            }
            cache_bits(&mut s, cache.glc, cache.slc, cache.dlc);
        }
        Fields::Image {
            addr,
            dmask,
            dim,
            unorm,
            r128,
            a16,
            d16,
            tfe,
            lwe,
            cache,
            ..
        } => {
            let _ = write!(s, " dim={} dmask={dmask:#x}", DIM[usize::from(dim & 7)]);
            if addr.len() > 1 {
                s.push_str(" nsa");
            }
            for (on, what) in [
                (*unorm, "unorm"),
                (*r128, "r128"),
                (*a16, "a16"),
                (*d16, "d16"),
                (*tfe, "tfe"),
                (*lwe, "lwe"),
            ] {
                if on {
                    let _ = write!(s, " {what}");
                }
            }
            cache_bits(&mut s, cache.glc, cache.slc, cache.dlc);
        }
        Fields::Flat { saddr, cache, .. } => {
            if let Some(Operand::Scalar { code, .. }) = saddr {
                s.push_str(if *code == NULL {
                    " saddr=off"
                } else {
                    " saddr=s"
                });
            }
            cache_bits(&mut s, cache.glc, cache.slc, cache.dlc);
        }
        Fields::Ds { gds, .. } => {
            if *gds {
                s.push_str(" gds");
            }
        }
        Fields::Exp {
            target,
            compr,
            done,
            vm,
            ..
        } => {
            let t = match target {
                0..=7 => "mrt",
                8 => "mrtz",
                9 => "null",
                12..=15 => "pos",
                20 => "prim",
                32..=63 => "param",
                _ => "other",
            };
            let _ = write!(s, " target={t}");
            for (on, what) in [(*compr, "compr"), (*done, "done"), (*vm, "vm")] {
                if on {
                    let _ = write!(s, " {what}");
                }
            }
        }
        Fields::Sopp { .. } | Fields::Vintrp { .. } => {}
    }
    s
}

const SEL: [&str; 8] = ["b0", "b1", "b2", "b3", "w0", "w1", "dw", "?"];
const DIM: [&str; 8] = [
    "1d",
    "2d",
    "3d",
    "cube",
    "1d_array",
    "2d_array",
    "2d_msaa",
    "2d_msaa_array",
];

fn cache_bits(s: &mut String, glc: bool, slc: bool, dlc: bool) {
    for (on, what) in [(glc, "glc"), (slc, "slc"), (dlc, "dlc")] {
        if on {
            let _ = write!(s, " {what}");
        }
    }
}

/// One letter per operand: `v` VGPR, `s` SGPR, `l` literal, `a` attribute;
/// inline constants retain their value because it changes interpretation.
fn kinds(src: &[Operand]) -> String {
    let mut out = String::new();
    for op in src {
        match *op {
            Operand::Vector { .. } => out.push('v'),
            Operand::Scalar { code: NULL, .. } => out.push('n'),
            Operand::Scalar {
                code: 106 | 107, ..
            } => out.push('c'),
            Operand::Scalar { code: 124, .. } => out.push('m'),
            Operand::Scalar {
                code: 126 | 127, ..
            } => out.push('e'),
            Operand::Scalar { .. } => out.push('s'),
            Operand::Literal(_) => out.push('l'),
            Operand::Attr { .. } => out.push('a'),
            Operand::Const(c) => {
                let text = match c {
                    128..=192 => (u32::from(c) - 128).to_string(),
                    193..=208 => format!("-{}", u32::from(c) - 192),
                    240 => "0.5".into(),
                    241 => "-0.5".into(),
                    242 => "1.0".into(),
                    243 => "-1.0".into(),
                    244 => "2.0".into(),
                    245 => "-2.0".into(),
                    246 => "4.0".into(),
                    247 => "-4.0".into(),
                    248 => "1/2pi".into(),
                    251 => "vccz".into(),
                    252 => "execz".into(),
                    253 => "scc".into(),
                    254 => "lds_direct".into(),
                    _ => format!("#{c}"),
                };
                let _ = write!(out, "[{text}]");
            }
        }
    }
    out
}

/// A DPP16 control by AMD's name.
fn dpp_ctrl(ctrl: u16) -> String {
    match ctrl {
        0..=0xFF => format!(
            "quad_perm:[{},{},{},{}]",
            ctrl & 3,
            ctrl >> 2 & 3,
            ctrl >> 4 & 3,
            ctrl >> 6 & 3
        ),
        0x101..=0x10F => format!("row_shl:{}", ctrl & 15),
        0x111..=0x11F => format!("row_shr:{}", ctrl & 15),
        0x121..=0x12F => format!("row_ror:{}", ctrl & 15),
        0x140 => "row_mirror".into(),
        0x141 => "row_half_mirror".into(),
        0x150..=0x15F => format!("row_share:{}", ctrl & 15),
        0x160..=0x16F => format!("row_xmask:{}", ctrl & 15),
        _ => format!("{ctrl:#x}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_name_the_form_operands_and_modifiers() {
        // v_add_f32_e64 v0, |v1|, -s2 clamp
        let w: [u32; 2] = [0xD503_8000 | 1 << 8, 0x4000_0000 | 2 << 9 | 257];
        let insts = super::super::decode(
            &[
                w[0].to_le_bytes(),
                w[1].to_le_bytes(),
                0xBF81_0000u32.to_le_bytes(),
            ]
            .concat(),
        )
        .expect("decode");
        let s = signature(&insts[0], false);
        assert_eq!(s, "v_add_f32 e64 src=vs abs=1 neg=2 clamp");
        // v_mov_b32 v0, 1.0
        let insts = super::super::decode(
            &[0x7E00_02F2u32.to_le_bytes(), 0xBF81_0000u32.to_le_bytes()].concat(),
        )
        .expect("decode");
        assert_eq!(signature(&insts[0], false), "v_mov_b32 e32 src=[1.0]");
    }
}
