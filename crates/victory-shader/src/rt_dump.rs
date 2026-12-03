//! A one-shot, text-only capture of the first native ray-traversal shader.
use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;

use crate::gfx10::{self, Fields, Operand};
use crate::ir::{self, Reg};
use crate::native::NativeProgram;

/// A compact report for a native shader that contains an image BVH ray query.
/// Returns no report for ordinary shaders.
pub fn report(native: &NativeProgram) -> Result<Option<String>, crate::ShaderError> {
    let decoded = gfx10::decode(&native.code)?;
    let targets: Vec<_> = decoded.iter().filter(|inst| {
        matches!(inst.name(), Some("image_bvh64_intersect_ray" | "image_bvh_intersect_ray"))
    }).collect();
    if targets.is_empty() {
        return Ok(None);
    }

    let mut out = String::new();
    writeln!(out, "VICTORY native RT shader sample").unwrap();
    writeln!(out, "stage={:?} wave64={} vgprs={}", native.stage, native.wave64, native.vgprs).unwrap();
    writeln!(out, "code_bytes={} decoded_instructions={}", native.code.len(), decoded.len()).unwrap();
    writeln!(out, "\nROOT SIGNATURE / USER-DATA SGPR MAPPING").unwrap();
    if native.layout.is_empty() {
        writeln!(out, "(no root parameters in NativeProgram.layout)").unwrap();
    }
    for (index, root) in native.layout.iter().enumerate() {
        let first = u32::from(native.stage.user_sgpr(root.user_data));
        let last = first.saturating_add(root.sgprs.saturating_sub(1));
        let range = if root.sgprs == 0 { "-".to_owned() } else if first == last { format!("s{first}") } else { format!("s[{first}:{last}]") };
        writeln!(out, "param[{index}] slot={} type={:?} user_data_dword={} sgpr={} base_register={} table_offset_dwords={} sgpr_count={}",
            root.slot, root.root, root.user_data, range, root.base_register, root.table_offset_dwords, root.sgprs).unwrap();
    }

    let ir = ir::build(&native.code, native.wave64, native.vgprs);
    let mut hit_blocks = BTreeSet::new();
    if let Ok(program) = &ir {
        for (block_id, block) in program.blocks.iter().enumerate() {
            if block.insts.iter().any(|inst| targets.iter().any(|target| target.offset == inst.machine.offset)) {
                hit_blocks.insert(block_id);
            }
        }
    }

    writeln!(out, "\nBVH INSTRUCTIONS AND rsrc SGPR PROVENANCE").unwrap();
    for target in &targets {
        writeln!(out, "@{:#06x}: {}", target.offset, target.text(native.wave64)).unwrap();
        let Fields::Image { rsrc, .. } = target.fields(native.wave64) else { continue };
        let Operand::Scalar { code, dwords } = rsrc else {
            writeln!(out, "  rsrc operand is not an SGPR range: {rsrc:?}").unwrap();
            continue;
        };
        writeln!(out, "  rsrc=s[{}:{}] ({} dwords)", code, code.saturating_add(dwords.saturating_sub(1)), dwords).unwrap();
        for root in &native.layout {
            let first = u32::from(native.stage.user_sgpr(root.user_data));
            let end = first.saturating_add(root.sgprs);
            if u32::from(code) < end && u32::from(code.saturating_add(dwords.saturating_sub(1))) >= first {
                writeln!(out, "  overlaps root param slot={} type={:?} user_data_dword={} sgpr_range={}..{}",
                    root.slot, root.root, root.user_data, first, end.saturating_sub(1)).unwrap();
            }
        }
        if let Ok(program) = &ir {
            let value = program.blocks.iter().flat_map(|b| &b.insts)
                .find(|inst| inst.machine.offset == target.offset)
                .and_then(|inst| inst.read(Reg::S(code)));
            if let Some(value) = value {
                writeln!(out, "  rsrc SSA value=v{}", value.0).unwrap();
                let mut pending = vec![value];
                let mut seen = HashSet::new();
                for _ in 0..12 {
                    let Some(value) = pending.pop() else { break };
                    if !seen.insert(value) { continue; }
                    let definition = program.blocks.iter().flat_map(|b| &b.insts)
                        .find(|inst| inst.writes.iter().any(|(_, written)| *written == value));
                    if let Some(definition) = definition {
                        writeln!(out, "    v{} defined @ {:#06x}: {}", value.0, definition.machine.offset, definition.machine.text(native.wave64)).unwrap();
                        for (reg, read) in &definition.reads {
                            if let Reg::S(s) = reg {
                                writeln!(out, "      reads s{s} = v{}", read.0).unwrap();
                                pending.push(*read);
                            }
                        }
                    } else if let Some((reg, _)) = program.inputs.iter().find(|(_, input)| *input == value) {
                        writeln!(out, "    v{} is entry input {reg:?}", value.0).unwrap();
                    } else {
                        writeln!(out, "    v{} has no local definition (entry/phi value)", value.0).unwrap();
                    }
                }
            } else {
                writeln!(out, "  rsrc SSA value unavailable in the IR").unwrap();
            }
        } else if let Err(error) = &ir {
            writeln!(out, "  IR provenance unavailable: {error}").unwrap();
        }
    }

    writeln!(out, "\nTRAVERSAL LOOP BLOCKS (GFX10 / SP3 DISASSEMBLY)").unwrap();
    if let Ok(program) = ir {
        let mut selected = BTreeSet::new();
        let mut exits = BTreeSet::new();
        let mut ranges = Vec::new();
        for (tail, block) in program.blocks.iter().enumerate() {
            for head in block.exit.successors().into_iter().filter(|head| *head <= tail) {
                if hit_blocks.iter().any(|hit| (*head..=tail).contains(hit)) {
                    ranges.push((head, tail));
                    selected.extend(head..=tail);
                }
            }
        }
        if ranges.is_empty() {
            for &hit in &hit_blocks {
                selected.insert(hit);
                selected.extend(program.blocks[hit].preds.iter().copied());
                selected.extend(program.blocks[hit].exit.successors());
            }
        }
        for &id in &selected {
            for successor in program.blocks[id].exit.successors() {
                if !selected.contains(&successor) { exits.insert(successor); }
            }
        }
        if ranges.is_empty() {
            writeln!(out, "No containing backward-edge loop was identified; showing BVH block(s), predecessor(s), and successor(s).").unwrap();
        } else {
            for (head, tail) in ranges {
                writeln!(out, "loop range: block {head} ..= {tail} (back-edge to header)").unwrap();
            }
        }
        selected.extend(exits.iter().copied());
        for id in selected {
            let block = &program.blocks[id];
            let role = if hit_blocks.contains(&id) { "BVH query" } else if exits.contains(&id) { "loop exit / successor" } else { "loop body / header" };
            writeln!(out, "\nblock {id} offset={:#06x} role={role} preds={:?} exit={:?}", block.offset, block.preds, block.exit).unwrap();
            for phi in &block.phis {
                writeln!(out, "  phi {:?}=v{} args={:?}", phi.reg, phi.value.0, phi.args.iter().map(|v| v.0).collect::<Vec<_>>()).unwrap();
            }
            for inst in &block.insts {
                writeln!(out, "  {:#06x}: {}", inst.machine.offset, inst.machine.text(native.wave64)).unwrap();
            }
        }
    } else {
        writeln!(out, "CFG unavailable; linear decoded instructions around the BVH operation:").unwrap();
        for target in &targets {
            let start = target.offset.saturating_sub(96);
            let end = target.offset.saturating_add(256);
            for inst in decoded.iter().filter(|i| (start..=end).contains(&i.offset)) {
                writeln!(out, "  {:#06x}: {}", inst.offset, inst.text(native.wave64)).unwrap();
            }
        }
    }
    Ok(Some(out))
}
