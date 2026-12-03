//! Conservative SSA and root-parameter foundations for native ray-query lifting.
//!
//! This module deliberately does not lower ray queries. It provides the
//! provenance index and root-table proof used by the later matching passes.

use std::collections::HashMap;

use crate::ir::{Block, Program, Reg, Value};
use crate::native::{HwStage, NativeProgram, ResourceType, RootType};
use crate::resource::Resources;

/// A block number in the one-to-one native SSA program.
pub type BlockId = usize;

/// The source that defines an SSA value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsaDefSource {
    /// A value present on entry to the native program.
    Input,
    /// A block PHI, by its index in `Block::phis`.
    Phi { index: usize },
    /// An instruction, by its index in `Block::insts`.
    Inst { index: usize },
}

/// One SSA definition, including the block that owns it (entry inputs have
/// no defining block).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SsaDefinition {
    pub block: Option<BlockId>,
    pub source: SsaDefSource,
}

/// The source location of one SSA use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsaUseSource {
    /// A PHI argument, by PHI index and argument index.
    Phi { index: usize, argument: usize },
    /// An instruction read, by instruction index and read index.
    Inst { index: usize, read: usize },
}

/// One use of an SSA value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SsaUse {
    pub block: BlockId,
    pub source: SsaUseSource,
}

/// A complete definition/use index for a native SSA program.
#[derive(Debug, Clone, Default)]
pub struct SsaDefUseIndex {
    pub definitions: HashMap<Value, SsaDefinition>,
    pub uses: HashMap<Value, Vec<SsaUse>>,
}

impl SsaDefUseIndex {
    /// Indexes every entry value, PHI result, instruction result, and use.
    pub fn build(p: &Program) -> Self {
        let mut index = Self::default();

        for &(_, value) in &p.inputs {
            index.definitions.insert(
                value,
                SsaDefinition {
                    block: None,
                    source: SsaDefSource::Input,
                },
            );
        }

        for (block_id, block) in p.blocks.iter().enumerate() {
            for (phi_id, phi) in block.phis.iter().enumerate() {
                index.definitions.insert(
                    phi.value,
                    SsaDefinition {
                        block: Some(block_id),
                        source: SsaDefSource::Phi { index: phi_id },
                    },
                );
                for (argument, &value) in phi.args.iter().enumerate() {
                    index.uses.entry(value).or_default().push(SsaUse {
                        block: block_id,
                        source: SsaUseSource::Phi {
                            index: phi_id,
                            argument,
                        },
                    });
                }
            }

            for (inst_id, inst) in block.insts.iter().enumerate() {
                for &(_, value) in &inst.writes {
                    index.definitions.insert(
                        value,
                        SsaDefinition {
                            block: Some(block_id),
                            source: SsaDefSource::Inst { index: inst_id },
                        },
                    );
                }
                for (read, &(_, value)) in inst.reads.iter().enumerate() {
                    index.uses.entry(value).or_default().push(SsaUse {
                        block: block_id,
                        source: SsaUseSource::Inst {
                            index: inst_id,
                            read,
                        },
                    });
                }
            }
        }

        index
    }

    /// Returns the definition of `value`, if it is present in this program.
    pub fn definition(&self, value: Value) -> Option<SsaDefinition> {
        self.definitions.get(&value).copied()
    }

    /// Returns all uses of `value`; an unused value has an empty slice.
    pub fn uses_of(&self, value: Value) -> &[SsaUse] {
        self.uses.get(&value).map_or(&[], Vec::as_slice)
    }
}

/// The native values that supply the ray-query operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RayQueryInputs {
    pub descriptor: Value,
    pub origin: [Value; 3],
    pub t_min: Value,
    pub direction: [Value; 3],
    pub t_max: Value,
}

/// The committed hit value recovered from the native BVH result path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommittedHitField {
    Status,
    RayT,
    BaryU,
    BaryV,
    MissSentinel(u32),
}

/// A native ray-query loop and the SSA values needed to lift it.
///
/// This is only a description. Later commits add recognition and lowering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRayQueryRegion {
    pub header: BlockId,
    pub exit: BlockId,
    pub root_param_slot: u8,
    pub inputs: RayQueryInputs,
}

/// Traces a descriptor's SSA value to a root table parameter and proves
/// that the native metadata declares that parameter as a used SRV table.
///
/// The trace intentionally accepts only identity PHIs and scalar
/// `s_mov_b32` copies. Any other computation or disagreement is rejected.
pub fn resolve_bvh_root_param(
    descriptor: Value,
    ssa: &SsaDefUseIndex,
    p: &Program,
    native: &NativeProgram,
    resources: &Resources,
) -> Option<u8> {
    fn trace(
        value: Value,
        ssa: &SsaDefUseIndex,
        p: &Program,
        seen: &mut Vec<Value>,
    ) -> Option<Value> {
        if seen.contains(&value) {
            return None;
        }
        seen.push(value);
        let def = ssa.definition(value)?;
        let Some(block_id) = def.block else {
            return Some(value);
        };
        let block = p.blocks.get(block_id)?;
        match def.source {
            SsaDefSource::Input => Some(value),
            SsaDefSource::Phi { index } => {
                let phi = block.phis.get(index)?;
                let (&first, rest) = phi.args.split_first()?;
                if rest.iter().any(|&arg| arg != first) {
                    return None;
                }
                trace(first, ssa, p, seen)
            }
            SsaDefSource::Inst { index } => {
                let inst = block.insts.get(index)?;
                if inst.name() != "s_mov_b32" || inst.reads.len() != 1 {
                    return None;
                }
                trace(inst.reads[0].1, ssa, p, seen)
            }
        }
    }

    let mut seen = Vec::new();
    let entry_value = trace(descriptor, ssa, p, &mut seen)?;
    let (_, layout_index, dword) = resources
        .params
        .iter()
        .find(|(value, _, _)| *value == entry_value)?;
    let layout = native.layout.get(*layout_index)?;
    if layout.root != RootType::Table || *dword != 0 {
        return None;
    }

    // The native used-resource record must independently agree with the
    // root parameter slot, user-data base, table offset, and SRV class.
    let matching = native.used.iter().any(|used| {
        used.kind == ResourceType::Srv
            && used.root == RootType::Table
            && used.slot == layout.slot
            && used.user_data == layout.user_data
            && used.table_offset_dwords == layout.table_offset_dwords
    });
    matching.then_some(layout.slot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Block, Exit, Phi};
    use crate::native::{ComputeIo, RootParam, StageIo, UsedResource};

    fn program() -> Program {
        Program {
            wave64: false,
            vgprs: 0,
            blocks: vec![Block {
                offset: 0,
                preds: vec![],
                phis: vec![Phi {
                    reg: Reg::S(1),
                    value: Value(2),
                    args: vec![Value(1)],
                }],
                insts: vec![],
                exit: Exit::End,
            }],
            inputs: vec![(Reg::S(0), Value(1))],
        }
    }

    fn native() -> NativeProgram {
        NativeProgram {
            stage: HwStage::Cs,
            wave64: false,
            vgprs: 0,
            layout: vec![RootParam {
                root: RootType::Table,
                table_offset_dwords: 4,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 3,
            }],
            used: vec![UsedResource {
                kind: ResourceType::Srv,
                root: RootType::Table,
                table_offset_dwords: 4,
                lower_bound: 0,
                stride: 1,
                dwords: 4,
                user_data: 4,
                slot: 3,
            }],
            io: StageIo::Cs(ComputeIo {
                rsrc2: 0,
                threads: [1, 1, 1],
            }),
            code: vec![],
        }
    }

    #[test]
    fn ssa_index_records_input_phi_definition_and_phi_use() {
        let p = program();
        let index = SsaDefUseIndex::build(&p);
        assert_eq!(
            index.definition(Value(1)),
            Some(SsaDefinition {
                block: None,
                source: SsaDefSource::Input,
            })
        );
        assert_eq!(
            index.definition(Value(2)),
            Some(SsaDefinition {
                block: Some(0),
                source: SsaDefSource::Phi { index: 0 },
            })
        );
        assert_eq!(
            index.uses_of(Value(1)),
            &[SsaUse {
                block: 0,
                source: SsaUseSource::Phi {
                    index: 0,
                    argument: 0,
                },
            }]
        );
        assert!(index.uses_of(Value(2)).is_empty());
    }

    #[test]
    fn bvh_descriptor_resolves_only_to_a_declared_srv_table_parameter() {
        let p = program();
        let index = SsaDefUseIndex::build(&p);
        let native = native();
        let resources = Resources {
            params: vec![(Value(1), 0, 0)],
            ..Resources::default()
        };
        assert_eq!(
            resolve_bvh_root_param(Value(2), &index, &p, &native, &resources),
            Some(3)
        );

        let mut wrong_root = native.clone();
        wrong_root.layout[0].root = RootType::Constants;
        assert_eq!(
            resolve_bvh_root_param(Value(2), &index, &p, &wrong_root, &resources),
            None
        );

        let mut wrong_used = native;
        wrong_used.used[0].kind = ResourceType::Uav;
        assert_eq!(
            resolve_bvh_root_param(Value(2), &index, &p, &wrong_used, &resources),
            None
        );
    }
}
