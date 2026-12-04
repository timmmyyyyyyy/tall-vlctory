//! Conservative SSA and root-parameter foundations for native ray-query lifting.
//!
//! This module deliberately does not lower ray queries. It provides the
//! provenance index and root-table proof used by the later matching passes.

use std::collections::{HashMap, HashSet, VecDeque};

use super::RootRtAs;
use crate::gfx10::{Fields, Operand};
use crate::ir::{Program, Reg, Value, VCC};
use crate::native::{NativeProgram, ResourceType, RootType};
use crate::resource::Resources;
use crate::structure::{LaneExit, Structured};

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

/// An SSA operand or a literal bit pattern supplied directly to DXR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RayQueryOperand { Value(Value), ConstU32(u32) }

/// Explicit ray-query policy operands proven by the traversal matcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RayQueryPolicy {
    pub t_min: RayQueryOperand,
    pub instance_mask: RayQueryOperand,
    pub ray_flags: RayQueryOperand,
}

/// The native values that supply the ray-query operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RayQueryInputs {
    pub descriptor: Value,
    pub origin: [Value; 3],
    pub t_min: RayQueryOperand,
    pub direction: [Value; 3],
    pub t_max: Value,
    pub instance_mask: RayQueryOperand,
    pub ray_flags: RayQueryOperand,
}

/// The committed hit value recovered from the native BVH result path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommittedHitField {
    Status,
    RayT,
    InstanceIndex,
    GeometryIndex,
    PrimitiveIndex,
    BaryU,
    BaryV,
    MissSentinel(u32),
}

/// A native ray-query loop and the SSA values needed to lift it.
///
/// `blocks` is the complete traversal region to replace. `committed_fields`
/// maps each proven exit live-out to the corresponding DXR committed-hit
/// query result. Values absent from this map must never be synthesized by
/// the HWRT emitter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRayQueryRegion {
    /// The unique predecessor entering the traversal region.
    pub entry: BlockId,
    /// The natural-loop header.
    pub header: BlockId,
    /// The unique block reached after traversal.
    pub exit: BlockId,
    /// Every block whose software traversal is replaced by RayQuery.
    pub blocks: Vec<BlockId>,
    /// Proven exit live-outs and their committed-hit meanings.
    pub committed_fields: Vec<(Value, CommittedHitField)>,
    pub root_param: RootRtAs,
    pub inputs: RayQueryInputs,
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NaturalBvhLoop {
    pub entry: BlockId,
    pub header: BlockId,
    pub exit: BlockId,
    pub blocks: Vec<BlockId>,
    pub bvh_sites: Vec<(BlockId, usize)>,
}

fn cfg_successors(p: &Program, b: BlockId) -> Option<Vec<BlockId>> {
    let mut v = p.blocks.get(b)?.exit.successors();
    if v.iter().any(|&x| x >= p.blocks.len()) { return None; }
    v.sort_unstable(); v.dedup(); Some(v)
}
fn structured_successors(st: &Structured, b: BlockId) -> Option<Vec<BlockId>> {
    let mut v = match *st.exits.get(b)? {
        LaneExit::Jump(x) => vec![x],
        LaneExit::Branch { taken, not_taken, .. } => vec![taken, not_taken],
        LaneExit::End | LaneExit::Indirect => vec![],
    };
    v.sort_unstable(); v.dedup(); Some(v)
}

/// Finds reducible natural loops by dominators/back-edges. Only loops with
/// one outside predecessor of the header, no other outside entry, one
/// common exit target, and at least one supported BVH instruction survive.
pub fn find_natural_bvh_loops(p: &Program, st: &Structured, idx: &SsaDefUseIndex) -> Vec<NaturalBvhLoop> {
    let n = p.blocks.len();
    if n == 0 || st.exits.len() != n { return vec![]; }
    let mut succ = Vec::with_capacity(n);
    let mut pred = vec![Vec::new(); n];
    for b in 0..n {
        let Some(next) = cfg_successors(p, b) else { return vec![] };
        if structured_successors(st, b).as_ref() != Some(&next) { return vec![]; }
        for &to in &next { pred[to].push(b); }
        succ.push(next);
    }
    for (b, block) in p.blocks.iter().enumerate() {
        let mut declared = block.preds.clone();
        declared.sort_unstable(); declared.dedup();
        pred[b].sort_unstable(); pred[b].dedup();
        if declared != pred[b] { return vec![]; }
    }
    let mut reachable = HashSet::new();
    let mut queue = VecDeque::from([0usize]);
    while let Some(b) = queue.pop_front() {
        if reachable.insert(b) { queue.extend(succ[b].iter().copied()); }
    }
    if reachable.len() != n { return vec![]; }

    let all: HashSet<usize> = (0..n).collect();
    let mut dom = vec![all; n];
    dom[0] = HashSet::from([0]);
    loop {
        let mut changed = false;
        for b in 1..n {
            let Some((&first, rest)) = pred[b].split_first() else { return vec![] };
            let mut next = dom[first].clone();
            for &parent in rest { next.retain(|d| dom[parent].contains(d)); }
            next.insert(b);
            if next != dom[b] { dom[b] = next; changed = true; }
        }
        if !changed { break; }
    }
    let mut bodies: HashMap<usize, HashSet<usize>> = HashMap::new();
    for source in 0..n {
        for &header in &succ[source] {
            if !dom[source].contains(&header) { continue; }
            let body = bodies.entry(header).or_insert_with(|| HashSet::from([header]));
            let mut stack = Vec::new();
            if body.insert(source) { stack.push(source); }
            while let Some(node) = stack.pop() {
                for &parent in &pred[node] {
                    if parent != header && body.insert(parent) { stack.push(parent); }
                }
            }
        }
    }
    let mut result = Vec::new();
    for (header, body) in bodies {
        let entries: Vec<_> = pred[header].iter().copied().filter(|x| !body.contains(x)).collect();
        let latches = body.iter().filter(|&&source| succ[source].contains(&header)).count();
        if entries.len() != 1
            || latches != 1
            || (matches!(p.blocks[header].exit, crate::ir::Exit::Branch { .. })
                && succ[header].iter().any(|to| !body.contains(to)))
            || body.iter().any(|&b| b != header && pred[b].iter().any(|x| !body.contains(x)))
        {
            continue;
        }
        let mut exits = HashSet::new();
        let mut sites = Vec::new();
        for &b in &body {
            for &to in &succ[b] { if !body.contains(&to) { exits.insert(to); } }
            for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                if matches!(inst.name(), "image_bvh_intersect_ray" | "image_bvh64_intersect_ray") {
                    if inst.reads.iter().any(|(_, v)| idx.definition(*v).is_none())
                        || inst.writes.iter().any(|(_, v)| idx.definition(*v).is_none()) { sites.clear(); break; }
                    sites.push((b, i));
                }
            }
        }
        if exits.len() != 1 || sites.is_empty() { continue; }
        let mut blocks: Vec<_> = body.into_iter().collect(); blocks.sort_unstable(); sites.sort_unstable();
        result.push(NaturalBvhLoop { entry: entries[0], header, exit: *exits.iter().next().unwrap(), blocks, bvh_sites: sites });
    }
    result.sort_by_key(|x| x.header); result
}

fn loop_invariant(value: Value, blocks: &HashSet<BlockId>, idx: &SsaDefUseIndex) -> bool {
    idx.definition(value).is_some_and(|d| d.block.is_none_or(|b| !blocks.contains(&b)))
}

/// Extracts origin/direction/extent from Fields::Image. The caller supplies
/// semantically identified t_min, instance_mask, and ray_flags; all values
/// must have SSA definitions outside the loop. Descriptor root-table
/// provenance is independently checked by resolve_bvh_root_param.
pub fn reciprocal_of(
    p: &Program,
    idx: &SsaDefUseIndex,
    inverse: Value,
    direction: Value,
) -> bool {
    let Some(definition) = idx.definition(inverse) else { return false };
    let Some(block) = definition.block else { return false };
    let SsaDefSource::Inst { index } = definition.source else { return false };
    let Some(inst) = p.blocks.get(block).and_then(|body| body.insts.get(index)) else {
        return false;
    };
    let Fields::Valu(fields) = &inst.fields else { return false };
    inst.name() == "v_rcp_f32"
        && inst.reads.len() == 1
        && inst.reads[0].1 == direction
        && inst.writes.first().is_some_and(|write| {
            write.1 == inverse && matches!(write.0, Reg::V(_))
        })
        && fields.abs == 0
        && fields.neg == 0
        && fields.sdwa.is_none()
        && fields.dpp.is_none()
}

fn extract_ray_query_inputs(
    p: &Program, idx: &SsaDefUseIndex, native: &NativeProgram, resources: &Resources,
    candidate: &NaturalBvhLoop, policy: RayQueryPolicy,
) -> Option<(RayQueryInputs, RootRtAs)> {
    if candidate.bvh_sites.len() != 1 { return None; }
    let blocks: HashSet<_> = candidate.blocks.iter().copied().collect();
    let (b, i) = candidate.bvh_sites[0];
    if !blocks.contains(&b) { return None; }
    let inst = p.blocks.get(b)?.insts.get(i)?;
    let Fields::Image {
        addr, rsrc, dmask, dim, unorm, r128, a16, d16, tfe, lwe, sampler, ..
    } = &inst.fields else { return None };
    // AMD's BVH MIMG form has strict descriptor and modifier requirements.
    // In particular, it returns four dwords from a 128-bit BVH resource and
    // uses unnormalized 1D coordinates; reject all other encodings.
    if *dmask != 0xf || *dim != 0 || !*unorm || !*r128 || *a16 || *d16
        || *tfe || *lwe || sampler.is_some()
    {
        return None;
    }
    let wide = match inst.name() {
        "image_bvh_intersect_ray" => false,
        "image_bvh64_intersect_ray" => true,
        _ => return None,
    };
    let Operand::Scalar { code, dwords } = *rsrc else { return None };
    if dwords != 4 { return None; }
    let descriptor = inst.read(Reg::S(code))?;
    let mut regs = Vec::new();
    for operand in addr {
        if let Operand::Vector { reg, dwords } = *operand {
            regs.extend((0..dwords).map(|k| Reg::V(reg + k)));
        } else { return None; }
    }
    if regs.len() != if wide { 12 } else { 11 } { return None; }
    let base = 1 + usize::from(wide);
    let read = |n: usize| inst.read(regs[n]);
    // The first one/two VGPRs are the software BVH node pointer, not t_min.
    // This matcher supports only the root leaf (offset zero); multi-level
    // node traversal and non-root subtrees remain on the software path.
    if constant_u32(read(0)?, p, idx)? != 0
        || (wide && constant_u32(read(1)?, p, idx)? != 0)
    {
        return None;
    }
    let t_max = read(base)?;
    let origin = [read(base + 1)?, read(base + 2)?, read(base + 3)?];
    let direction = [read(base + 4)?, read(base + 5)?, read(base + 6)?];
    let inverse_direction = [read(base + 7)?, read(base + 8)?, read(base + 9)?];
    if !inverse_direction.iter().zip(direction).all(|(&inverse, dir)| {
        reciprocal_of(p, idx, inverse, dir)
    }) {
        return None;
    }
    let mut values = vec![descriptor, t_max];
    values.extend(origin);
    values.extend(direction);
    values.extend(inverse_direction);
    for operand in [policy.t_min, policy.instance_mask, policy.ray_flags] {
        if let RayQueryOperand::Value(value) = operand { values.push(value); }
    }
    if values.iter().any(|&v| !loop_invariant(v, &blocks, idx)) { return None; }
    let slot = resolve_bvh_root_param(descriptor, idx, p, native, resources)?;
    Some((RayQueryInputs { descriptor, origin, t_min: policy.t_min, direction, t_max, instance_mask: policy.instance_mask, ray_flags: policy.ray_flags }, slot))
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
) -> Option<RootRtAs> {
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
    matching.then_some(RootRtAs {
        slot: layout.slot,
        table_offset_dwords: layout.table_offset_dwords,
    })
}


/// The three scalar results of the canonical ray/triangle division.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BvhTriangleMath { t: Value, u: Value, v: Value }

/// Rejects traversal regions with memory, synchronization, control-state, or
/// unknown instructions. The first HWRT matcher intentionally supports only
/// register-local arithmetic around a single BVH query; LDS-backed stacks and
/// multi-level traversal remain on the software path.
fn supported_ray_query_math(name: &str) -> bool {
    matches!(
        name,
        "v_mov_b32"
            | "v_rcp_f32"
            | "v_mul_f32"
            | "v_fma_f32"
            | "v_fmac_f32"
            | "v_div_scale_f32"
            | "v_div_fmas_f32"
            | "v_div_fixup_f32"
            | "v_min_f32"
            | "v_cndmask_b32"
    ) || name.starts_with("v_cmp_")
}

fn loop_is_pure_register_math(p: &Program, candidate: &NaturalBvhLoop) -> bool {
    let mut saw_bvh = false;
    let mut conditional_blocks = Vec::new();
    for &block_index in &candidate.blocks {
        let Some(block) = p.blocks.get(block_index) else { return false };
        let has_branch_exit = matches!(block.exit, crate::ir::Exit::Branch { .. });
        if let crate::ir::Exit::Branch { taken, not_taken } = block.exit {
            conditional_blocks.push((block_index, taken, not_taken));
        }
        let mut saw_branch_instruction = false;
        for inst in &block.insts {
            let name = inst.name();
            if matches!(name, "image_bvh_intersect_ray" | "image_bvh64_intersect_ray") {
                saw_bvh = true;
                continue;
            }
            // Some decoded programs retain bookkeeping instructions after
            // the branch in the instruction vector. The CFG exit is the
            // authoritative terminator; accept one decoded conditional branch
            // only when that block actually has a conditional CFG exit.
            if matches!(name, "s_cbranch_vccnz" | "s_cbranch_vccz") {
                if !has_branch_exit || saw_branch_instruction {
                    #[cfg(test)]
                    eprintln!("RAYQUERY-PURITY-REJECT branch instruction block={block_index} cfg_branch={has_branch_exit} duplicate={saw_branch_instruction}");
                    return false;
                }
                saw_branch_instruction = true;
                continue;
            }
            if supported_ray_query_math(name) || matches!(name, "s_mov_b32" | "s_mov_b64") {
                continue;
            }
            #[cfg(test)]
            eprintln!("RAYQUERY-PURITY-REJECT block={block_index} inst={inst:?} name={name}");
            return false;
        }
        if has_branch_exit != saw_branch_instruction {
            #[cfg(test)]
            eprintln!("RAYQUERY-PURITY-REJECT branch mismatch block={block_index} cfg_branch={has_branch_exit} decoded_branch={saw_branch_instruction}");
            return false;
        }
    }
    // A single natural traversal loop may branch only at its latch:
    // either continue to the header or leave through its unique exit. Extra
    // conditional blocks can encode alpha tests, culling, or other candidate
    // rejection logic that RayQuery would otherwise commit unconditionally.
    let single_latch_exit = matches!(
        conditional_blocks.as_slice(),
        [(_, taken, not_taken)]
            if (*taken == candidate.header && *not_taken == candidate.exit)
                || (*taken == candidate.exit && *not_taken == candidate.header)
    );
    #[cfg(test)]
    if !single_latch_exit {
        eprintln!("RAYQUERY-PURITY-REJECT conditional blocks={conditional_blocks:?} header={} exit={}", candidate.header, candidate.exit);
    }
    saw_bvh && candidate.bvh_sites.len() == 1 && single_latch_exit
}


fn constant_u32(value: Value, p: &Program, idx: &SsaDefUseIndex) -> Option<u32> {
    let definition = idx.definition(value)?;
    let block = p.blocks.get(definition.block?)?;
    let SsaDefSource::Inst { index } = definition.source else { return None };
    let inst = block.insts.get(index)?;
    if inst.name() != "v_mov_b32" { return None; }
    let Fields::Valu(valu) = &inst.fields else { return None };
    match *valu.src.first()? {
        Operand::Const(128) => Some(0),
        Operand::Const(code @ 129..=192) => Some(u32::from(code - 128)),
        Operand::Literal(value) => Some(value),
        _ => None,
    }
}

fn division_result(
    p: &Program,
    instructions: &[&crate::ir::Inst],
    numerator: Value,
    denominator: Value,
) -> Option<Value> {
    fn location(p: &Program, target: &crate::ir::Inst) -> Option<(usize, usize)> {
        p.blocks.iter().enumerate().find_map(|(block, body)| {
            body.insts.iter().position(|inst| std::ptr::eq(inst, target)).map(|index| (block, index))
        })
    }
    let scales: Vec<_> = instructions.iter().filter_map(|inst| {
        if inst.name() != "v_div_scale_f32" || inst.reads.len() < 3 {
            return None;
        }
        let scale_input = inst.reads[0].1;
        let output = inst.writes.iter()
            .find_map(|(reg, value)| matches!(reg, Reg::V(_)).then_some(*value))?;
        let carry = inst.write(Reg::S(VCC));
        let carry_hi = inst.write(Reg::S(VCC + 1));
        let location = location(p, inst)?;
        (inst.reads[1].1 == denominator && inst.reads[2].1 == numerator)
            .then_some((scale_input, output, carry, carry_hi, location))
    }).collect();
    let scaled_numerator: Vec<_> = scales.iter()
        .filter(|(input, _, carry, _, _)| *input == numerator && carry.is_some())
        .filter_map(|(_, output, carry, carry_hi, location)| Some((*output, (*carry)?, *carry_hi, *location))).collect();
    if scaled_numerator.len() != 1 { return None; }
    let (scaled_numerator, scale_flag, scale_flag_hi, scale_location) = scaled_numerator[0];

    // A triangle test shares the original denominator across three independent
    // DIV_SCALE sequences. Pair this numerator scale with the nearest preceding
    // denominator scale in the same block rather than requiring a single scale
    // operation for the entire loop.
    let scaled_denominator = scales.iter()
        .filter(|(input, _, _, _, location)| *input == denominator
            && location.0 == scale_location.0 && location.1 < scale_location.1)
        .max_by_key(|(_, _, _, _, location)| location.1)
        .map(|(_, output, _, _, _)| *output)?;

    let reciprocals: Vec<_> = instructions.iter().filter_map(|inst| {
        if inst.name() == "v_rcp_f32" && inst.writes.len() == 1 && inst.reads.len() == 1
            && inst.reads[0].1 == scaled_denominator {
            Some(inst.writes[0].1)
        } else {
            None
        }
    }).collect();
    if reciprocals.len() != 1 { return None; }
    let mut producers = HashMap::<Value, (&str, Vec<Value>)>::new();
    for inst in instructions {
        if inst.writes.len() == 1 {
            producers.insert(inst.writes[0].1, (inst.name(), inst.reads.iter().map(|x| x.1).collect()));
        }
    }
    fn depends_on(
        value: Value,
        target: Value,
        producers: &HashMap<Value, (&str, Vec<Value>)>,
        visiting: &mut HashSet<Value>,
        saw_fma: &mut bool,
    ) -> bool {
        if value == target { return true; }
        if !visiting.insert(value) { return false; }
        let Some((name, reads)) = producers.get(&value) else { return false; };
        if *name != "v_fma_f32" && *name != "v_fmac_f32" && *name != "v_mul_f32" { return false; }
        if *name == "v_fma_f32" || *name == "v_fmac_f32" { *saw_fma = true; }
        reads.iter().any(|&read| depends_on(read, target, producers, visiting, saw_fma))
    }

    // The refined reciprocal is the FMA-chain value actually consumed by
    // the numerator multiply (not the raw RCP result). This mirrors the
    // GFX10 Newton-Raphson macro: RCP -> FMA/FMAC reciprocal refinement ->
    // multiply scaled numerator -> quotient/residual refinements.
    let reciprocal_candidates: Vec<_> = instructions.iter().filter_map(|inst| {
        if !matches!(inst.name(), "v_fma_f32" | "v_fmac_f32") || inst.writes.len() != 1 {
            return None;
        }
        let mut saw_fma = false;
        (depends_on(inst.writes[0].1, reciprocals[0], &producers, &mut HashSet::new(), &mut saw_fma)
            && saw_fma)
            .then_some(inst.writes[0].1)
    }).collect();
    let mut corrected = Vec::new();
    for refined_reciprocal in reciprocal_candidates {
        let approximate: Vec<_> = instructions.iter().filter_map(|inst| {
            if inst.name() != "v_mul_f32" || inst.writes.len() != 1 || inst.reads.len() != 2 {
                return None;
            }
            let a = inst.reads[0].1;
            let b = inst.reads[1].1;
            ((a == refined_reciprocal && b == scaled_numerator)
                || (b == refined_reciprocal && a == scaled_numerator))
                .then_some(inst.writes[0].1)
        }).collect();
        if approximate.len() != 1 { continue; }

        for inst in instructions {
            if inst.name() != "v_div_fmas_f32" || inst.writes.is_empty() || inst.reads.len() < 3
                || inst.reads[1].1 != refined_reciprocal {
                continue;
            }
            let Some(fmas_location) = location(p, inst) else { continue };
            if fmas_location.0 != scale_location.0 || fmas_location.1 <= scale_location.1 {
                continue;
            }
            let explicit_vcc = inst.read(Reg::S(VCC));
            let explicit_vcc_hi = inst.read(Reg::S(VCC + 1));
            let vcc_matches = if let Some(flag) = explicit_vcc {
                flag == scale_flag && explicit_vcc_hi == scale_flag_hi
            } else {
                explicit_vcc_hi.is_none()
                    && p.blocks[scale_location.0].insts[scale_location.1 + 1..fmas_location.1]
                        .iter()
                        .all(|between| between.write(Reg::S(VCC)).is_none()
                            && between.write(Reg::S(VCC + 1)).is_none())
            };
            if !vcc_matches { continue; }
            // DIV_FMAS performs the final fused correction:
            // FMA(residual, refined reciprocal, refined quotient), with the
            // residual depending on both scaled inputs and that quotient.
            let (remainder, quotient) = (inst.reads[0].1, inst.reads[2].1);
            let mut quotient_fma = false;
            let mut remainder_num_fma = false;
            let mut remainder_den_fma = false;
            let mut remainder_quotient_fma = false;
            let valid = depends_on(quotient, approximate[0], &producers, &mut HashSet::new(), &mut quotient_fma)
                && depends_on(remainder, scaled_numerator, &producers, &mut HashSet::new(), &mut remainder_num_fma)
                && depends_on(remainder, scaled_denominator, &producers, &mut HashSet::new(), &mut remainder_den_fma)
                && depends_on(remainder, quotient, &producers, &mut HashSet::new(), &mut remainder_quotient_fma)
                && quotient_fma && remainder_num_fma && remainder_den_fma && remainder_quotient_fma;
            if valid { corrected.push(inst.writes[0].1); }
        }
    }
    corrected.sort_unstable_by_key(|value| value.0);
    corrected.dedup();
    if corrected.len() != 1 { return None; }

    // GCN's IEEE macro commonly follows DIV_FMAS with DIV_FIXUP for IEEE
    // exceptional values. Accept that final correction only when it consumes
    // the exact DIV_FMAS result and the original numerator/denominator.
    let fixups: Vec<_> = instructions
        .iter()
        .filter(|inst| {
            inst.name() == "v_div_fixup_f32"
                && inst.writes.len() == 1
                && inst.reads.len() >= 3
                && inst.reads[0].1 == corrected[0]
                && inst.reads[1].1 == denominator
                && inst.reads[2].1 == numerator
        })
        .map(|inst| inst.writes[0].1)
        .collect();
    if fixups.len() > 1 { return None; }
    Some(fixups.first().copied().unwrap_or(corrected[0]))
}

fn match_bvh_triangle_math(p: &Program, _idx: &SsaDefUseIndex, candidate: &NaturalBvhLoop) -> Option<BvhTriangleMath> {
    if candidate.bvh_sites.len() != 1 { return None; }
    let (block, site) = candidate.bvh_sites[0];
    let bvh = p.blocks.get(block)?.insts.get(site)?;
    if !matches!(bvh.name(), "image_bvh_intersect_ray" | "image_bvh64_intersect_ray") || bvh.writes.len() != 4 {
        return None;
    }
    let [(_, t_num), (_, t_denom), (_, u_num), (_, v_num)] = bvh.writes.as_slice() else { return None };
    let instructions: Vec<_> = candidate.blocks.iter()
        .flat_map(|&b| p.blocks[b].insts.iter())
        .collect();

    // Fast-math division: one reciprocal of the BVH denominator and explicit
    // numerator multiplies for all three quotient components.
    let reciprocals: Vec<_> = instructions.iter().filter_map(|inst| {
        if inst.name() == "v_rcp_f32" && inst.writes.len() == 1 && inst.reads.len() == 1 {
            Some((inst.writes[0].1, inst.reads[0].1))
        } else {
            None
        }
    }).collect();
    if reciprocals.len() == 1 && reciprocals[0].1 == *t_denom {
        let reciprocal = reciprocals[0].0;
        let mut products = HashMap::<Value, Value>::new();
        for inst in &instructions {
            if inst.name() != "v_mul_f32" || inst.writes.len() != 1 || inst.reads.len() != 2 { continue; }
            let a = inst.reads[0].1;
            let b = inst.reads[1].1;
            let numerator = if a == reciprocal { b } else if b == reciprocal { a } else { continue };
            if [*t_num, *u_num, *v_num].contains(&numerator)
                && products.insert(numerator, inst.writes[0].1).is_some() { return None; }
        }
        if let (Some(&t), Some(&u), Some(&v)) =
            (products.get(t_num), products.get(u_num), products.get(v_num)) {
            return Some(BvhTriangleMath { t, u, v });
        }
    }

    // IEEE division: validate the complete scale -> reciprocal -> multiply ->
    // FMA refinement -> DIV_FMAS chain separately for t, u and v.
    let Some(t) = division_result(p, &instructions, *t_num, *t_denom) else {
        #[cfg(test)]
        eprintln!("BVH-MATH-REJECT t division chain");
        return None;
    };
    let Some(u) = division_result(p, &instructions, *u_num, *t_denom) else {
        #[cfg(test)]
        eprintln!("BVH-MATH-REJECT u division chain");
        return None;
    };
    let Some(v) = division_result(p, &instructions, *v_num, *t_denom) else {
        #[cfg(test)]
        eprintln!("BVH-MATH-REJECT v division chain");
        return None;
    };
    Some(BvhTriangleMath { t, u, v })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HitSelection {
    live_outs: Vec<(Value, CommittedHitField)>,
    t_min: RayQueryOperand,
    instance_mask: RayQueryOperand,
    ray_flags: RayQueryOperand,
}


fn match_first_hit_selection(
    p: &Program,
    _st: &Structured,
    idx: &SsaDefUseIndex,
    candidate: &NaturalBvhLoop,
    math: BvhTriangleMath,
) -> Option<HitSelection> {
    let (bvh_block, bvh_inst) = *candidate.bvh_sites.first()?;
    let bvh = p.blocks.get(bvh_block)?.insts.get(bvh_inst)?;
    let Fields::Image { addr, .. } = &bvh.fields else { return None };
    let Operand::Vector { reg, dwords } = *addr.first()? else { return None };
    let wide = match bvh.name() {
        "image_bvh_intersect_ray" => false,
        "image_bvh64_intersect_ray" => true,
        _ => return None,
    };
    let base = 1 + u8::from(wide);
    if dwords < base + 1 { return None; }
    // The wide instruction has a two-dword node pointer; t_max follows it.
    let t_max = bvh.read(Reg::V(reg + base))?;

    // The structured branch predicate must imply the exact candidate-hit
    // comparison on the edge that exits the loop. Extra path conditions are
    // allowed, but alpha/any-hit conditions cannot replace the range proof.
    let mut hit_block = None;
    let mut hit_compare = None;
    for &block in &candidate.blocks {
        let crate::ir::Exit::Branch { taken, not_taken } = p.blocks.get(block)?.exit else { continue };
        if taken != candidate.exit || !candidate.blocks.contains(&not_taken) { continue; }
        let Some(branch) = p.blocks[block].insts.last() else { continue };
        // Only accept the direct VCCNZ terminator. Its taken edge is the
        // early-hit edge; inverted and compound scalar branches stay SWRT.
        if branch.name() != "s_cbranch_vccnz" { continue; }
        let branch_vcc = branch.read(Reg::S(VCC))?;
        let branch_vcc_hi = branch.read(Reg::S(VCC + 1));
        for cmp in &p.blocks[block].insts[..p.blocks[block].insts.len() - 1] {
            if cmp.reads.len() < 2 { continue; }
            // The exit edge must be guarded by the strict upper-bound
            // test. A non-negative-t test alone does not prove t < t_max,
            // and RayQuery applies the exact [t_min, t_max] interval itself.
            let valid_compare = cmp.name() == "v_cmp_lt_f32"
                && cmp.reads[0].1 == math.t && cmp.reads[1].1 == t_max;
            if !valid_compare || cmp.write(Reg::S(VCC)) != Some(branch_vcc)
                || cmp.write(Reg::S(VCC + 1)) != branch_vcc_hi {
                continue;
            }
            if hit_block.replace(block).is_some() { return None; }
            hit_compare = Some(cmp);
        }
    }
    let hit_block = hit_block?;
    if !only_recognized_comparisons(p, candidate, &[hit_compare?]) {
        return None;
    }

    // The exit PHI must be an explicit boolean live-out: one on the early
    // valid-hit edge and zero on every other edge leaving the loop. This
    // proves the native committed-status substitution preserves the caller's
    // miss/hit contract instead of guessing from a best-distance value.
    let exit = p.blocks.get(candidate.exit)?;
    // The only non-hit predecessor is the pre-loop miss path. A second
    // predecessor from inside the traversal could be an alpha/any-hit
    // rejection and cannot be replaced by unconditional DXR acceptance.
    let non_loop_preds = exit.preds.iter()
        .filter(|&&pred| !candidate.blocks.contains(&pred))
        .count();
    if exit.phis.len() != 1 || exit.preds.len() != 2 || non_loop_preds != 1
        || exit.insts.iter().flat_map(|inst| &inst.reads).any(|(_, value)| {
        idx.definitions.get(value).and_then(|definition| definition.block)
            .is_some_and(|block| candidate.blocks.contains(&block))
    }) {
        return None;
    }
    let hit_pred = exit.preds.iter().position(|&pred| pred == hit_block)?;
    let mut status = None;
    for phi in &exit.phis {
        if phi.args.len() != exit.preds.len() { return None; }
        if constant_u32(phi.args[hit_pred], p, idx) != Some(1) { continue; }
        if phi.args.iter().enumerate().any(|(i, &value)| {
            i != hit_pred && constant_u32(value, p, idx) != Some(0)
        }) { continue; }
        if status.replace(phi.value).is_some() { return None; }
    }
    Some(HitSelection {
        live_outs: vec![(status?, CommittedHitField::Status)],
        t_min: RayQueryOperand::ConstU32(0),
        instance_mask: RayQueryOperand::ConstU32(0xff),
        ray_flags: RayQueryOperand::ConstU32(0x4), // ACCEPT_FIRST_HIT_AND_END_SEARCH
    })
}

fn traversal_branch_condition<'a>(
    p: &'a Program,
    idx: &SsaDefUseIndex,
    candidate: &NaturalBvhLoop,
    latch: usize,
    best_condition: Value,
    math: BvhTriangleMath,
    t_max: Value,
) -> Option<&'a crate::ir::Inst> {
    let branch = p.blocks.get(latch)?.insts.last()?;
    if !matches!(branch.name(), "s_cbranch_vccnz" | "s_cbranch_vccz") {
        return None;
    }
    let branch_condition = branch.read(Reg::S(VCC))?;
    // The closest-hit compare only updates the best distance. It cannot also
    // terminate traversal: doing so would stop at the first non-improving
    // candidate and miss a later, closer hit.
    if branch_condition == best_condition {
        return None;
    }
    let definition = idx.definition(branch_condition)?;
    let def_block = definition.block?;
    if !candidate.blocks.contains(&def_block) {
        return None;
    }
    let SsaDefSource::Inst { index } = definition.source else { return None };
    let producer = p.blocks.get(def_block)?.insts.get(index)?;
    if producer.name().starts_with("image_bvh") {
        return Some(producer);
    }
    (producer.name().starts_with("v_cmp_")
        && !producer.reads.iter().any(|(_, value)| {
            [math.t, math.u, math.v, t_max].contains(value)
        }))
    .then_some(producer)
}

fn only_recognized_comparisons(
    p: &Program,
    candidate: &NaturalBvhLoop,
    allowed: &[&crate::ir::Inst],
) -> bool {
    candidate.blocks.iter().all(|&block| {
        p.blocks[block].insts.iter().all(|inst| {
            !inst.name().starts_with("v_cmp_")
                || !inst.writes.iter().any(|(reg, _)| {
                    matches!(reg, Reg::S(r) if *r == VCC || *r == VCC + 1)
                })
                || allowed.iter().any(|known| std::ptr::eq(*known, inst))
        })
    })
}

fn match_hit_selection_phis(
    p: &Program, st: &Structured, idx: &SsaDefUseIndex, candidate: &NaturalBvhLoop, math: BvhTriangleMath,
) -> Option<HitSelection> {
    if let Some(first_hit) = match_first_hit_selection(p, st, idx, candidate, math) {
        return Some(first_hit);
    }
    let header = p.blocks.get(candidate.header)?;
    let latch = candidate.blocks.iter().copied()
        .find(|&b| p.blocks[b].exit.successors().contains(&candidate.header))?;
    // Closest-hit traversal continues while the latch says more traversal
    // work remains. The opposite branch direction is accepted only by the
    // separate, explicit first-hit matcher above.
    let crate::ir::Exit::Branch { taken, not_taken } = p.blocks[latch].exit else { return None };
    if taken != candidate.header || not_taken != candidate.exit {
        return None;
    }
    let pre_idx = header.preds.iter().position(|&b| b == candidate.entry)?;
    let latch_idx = header.preds.iter().position(|&b| b == latch)?;
    let bvh = &p.blocks[candidate.bvh_sites[0].0].insts[candidate.bvh_sites[0].1];
    let Fields::Image { addr, .. } = &bvh.fields else { return None };
    let Operand::Vector { reg, dwords } = *addr.first()? else { return None };
    let wide = match bvh.name() {
        "image_bvh_intersect_ray" => false,
        "image_bvh64_intersect_ray" => true,
        _ => return None,
    };
    let base = 1 + u8::from(wide);
    if dwords < base + 1 { return None; }
    let t_max = bvh.read(Reg::V(reg + base))?;

    let mut best = None;
    for phi in &header.phis {
        if phi.args.len() != header.preds.len() || phi.args[pre_idx] != t_max { continue; }
        let latch_value = phi.args[latch_idx];
        for &block in &candidate.blocks {
            for cmp in &p.blocks[block].insts {
                if cmp.name() != "v_cmp_lt_f32" || cmp.reads.len() < 2
                    || cmp.reads[0].1 != math.t || cmp.reads[1].1 != phi.value
                    || cmp.writes.len() != 1 { continue; }
                let condition = cmp.writes[0].1;
                for &sb in &candidate.blocks {
                    for select in &p.blocks[sb].insts {
                        if ((select.name() == "v_cndmask_b32" && select.reads.len() >= 3
                            && select.reads[0].1 == phi.value && select.reads[1].1 == math.t
                            && select.reads[2].1 == condition)
                            || (select.name() == "v_min_f32" && select.reads.len() == 2
                                && ((select.reads[0].1 == phi.value && select.reads[1].1 == math.t)
                                    || (select.reads[1].1 == phi.value && select.reads[0].1 == math.t))))
                            && select.writes.len() == 1 && select.writes[0].1 == latch_value {
                            let candidate = (phi.value, latch_value, condition);
                            if best.is_some_and(|previous| previous != candidate) {
                                return None;
                            }
                            best = Some(candidate);
                        }
                    }
                }
            }
        }
    }
    let (best_t, selected_t, condition) = best?;
    let branch_compare =
        traversal_branch_condition(p, idx, candidate, latch, condition, math, t_max)?;
    let condition_definition = idx.definition(condition)?;
    let condition_block = condition_definition.block?;
    let SsaDefSource::Inst { index: condition_index } = condition_definition.source else {
        return None;
    };
    let best_compare = p.blocks.get(condition_block)?.insts.get(condition_index)?;
    if !only_recognized_comparisons(p, candidate, &[best_compare, branch_compare]) {
        return None;
    }
    let mut selected = HashMap::from([(selected_t, CommittedHitField::RayT)]);
    for phi in &header.phis {
        if phi.value == best_t || phi.args.len() != header.preds.len() { continue; }
        let latch_value = phi.args[latch_idx];
        for &block in &candidate.blocks {
            for inst in &p.blocks[block].insts {
                if inst.name() != "v_cndmask_b32" || inst.reads.len() < 3
                    || inst.reads[0].1 != phi.value || inst.reads[2].1 != condition
                    || inst.writes.first().is_none_or(|w| w.1 != latch_value) { continue; }
                let field = if inst.reads[1].1 == math.u { Some(CommittedHitField::BaryU) }
                    else if inst.reads[1].1 == math.v { Some(CommittedHitField::BaryV) }
                    else { selected.get(&inst.reads[1].1).copied() };
                if let Some(field) = field
                    && selected.insert(phi.value, field).is_some_and(|previous| previous != field)
                {
                    return None;
                }
            }
        }
    }
    let exit = p.blocks.get(candidate.exit)?;
    // Closest-hit live-outs are carried only by the loop latch. Multiple
    // predecessors need a separately proven miss/early-exit contract (the
    // accept-first-hit matcher handles its explicit status-only form).
    if exit.preds.len() != 1 || exit.preds[0] != latch {
        return None;
    }
    let exit_pred = 0;
    let mut live_outs = Vec::new();
    for phi in &exit.phis {
        if phi.args.len() != exit.preds.len() { return None; }
        let field = *selected.get(&phi.args[exit_pred])?;
        if live_outs.iter().any(|(v, _)| *v == phi.value)
            || live_outs.iter().any(|(_, f)| *f == field) { return None; }
        live_outs.push((phi.value, field));
    }
    let ray_t = live_outs.iter()
        .find_map(|(value, field)| (*field == CommittedHitField::RayT).then_some(*value))?;
    // Some closest-hit shaders export a hit boolean only after traversal by
    // comparing the final best distance with the original t_max. Map that
    // exact comparison result to committed status; the lowerer suppresses
    // the source compare after binding the equivalent RayQuery status.
    let mut status = None;
    for inst in &exit.insts {
        if inst.name() != "v_cmp_lt_f32" || inst.reads.len() < 2
            || inst.reads[0].1 != ray_t || inst.reads[1].1 != t_max
            || inst.writes.len() != 1 || idx.uses_of(inst.writes[0].1).is_empty() {
            continue;
        }
        if status.replace(inst.writes[0].1).is_some() { return None; }
    }
    if let Some(status) = status {
        if live_outs.iter().any(|(value, _)| *value == status) { return None; }
        live_outs.push((status, CommittedHitField::Status));
    }
    if exit.insts.iter().flat_map(|inst| &inst.reads).any(|(_, value)| {
        idx.definitions.get(value).and_then(|definition| definition.block)
            .is_some_and(|block| candidate.blocks.contains(&block))
    }) {
        return None;
    }
    Some(HitSelection {
        live_outs,
        t_min: RayQueryOperand::ConstU32(0),
        instance_mask: RayQueryOperand::ConstU32(0xff),
        ray_flags: RayQueryOperand::ConstU32(0),
    })
}

/// Attempts to prove that a natural BVH traversal loop is equivalent to a
/// native inline RayQuery.
///
/// Recognition requires one reducible loop and one supported BVH site, a
/// proven triangle-intersection division chain, an exact closest-hit or
/// accept-first-hit update pattern, a root-table AS descriptor, and complete
/// mappings for every live-out replaced by committed-hit queries. Any
/// ambiguous control flow, unrecognized math, unsupported descriptor, or
/// unproven live-out returns `None` so the caller keeps the SWRT path.
/// This is shader eligibility only; the GPU layer separately requires DXR 1.1
/// support and a current native TLAS mapping before selecting the HWRT PSO.
pub fn analyze_native_ray_queries(
    p: &Program,
    st: &Structured,
    idx: &SsaDefUseIndex,
    native: &NativeProgram,
    resources: &Resources,
) -> Option<NativeRayQueryRegion> {
    let bvh_sites: Vec<_> = p
        .blocks
        .iter()
        .flat_map(|block| &block.insts)
        .filter(|inst| inst.name().contains("image_bvh"))
        .collect();
    if bvh_sites.len() != 1
        || !matches!(
            bvh_sites[0].name(),
            "image_bvh_intersect_ray" | "image_bvh64_intersect_ray"
        )
    {
        #[cfg(test)]
        eprintln!("RAYQUERY-REJECT bvh sites={}", bvh_sites.len());
        return None;
    }
    let candidates = find_natural_bvh_loops(p, st, idx);
    if candidates.len() != 1 {
        #[cfg(test)]
        eprintln!("RAYQUERY-REJECT candidates={}", candidates.len());
        return None;
    }
    if !loop_is_pure_register_math(p, &candidates[0]) {
        #[cfg(test)]
        eprintln!("RAYQUERY-REJECT loop purity");
        return None;
    }
    let Some(math) = match_bvh_triangle_math(p, idx, &candidates[0]) else {
        #[cfg(test)]
        eprintln!("RAYQUERY-REJECT triangle math");
        return None;
    };
    let candidate = &candidates[0];
    let Some(hit) = match_hit_selection_phis(p, st, idx, candidate, math) else {
        #[cfg(test)]
        eprintln!("RAYQUERY-REJECT hit selection");
        return None;
    };
    let Some((inputs, root_param)) = extract_ray_query_inputs(
        p, idx, native, resources, candidate, RayQueryPolicy { t_min: hit.t_min, instance_mask: hit.instance_mask, ray_flags: hit.ray_flags },
    ) else {
        #[cfg(test)]
        eprintln!("RAYQUERY-REJECT root inputs");
        return None;
    };
    Some(NativeRayQueryRegion {
        entry: candidate.entry, header: candidate.header, exit: candidate.exit,
        blocks: candidate.blocks.clone(), committed_fields: hit.live_outs,
        root_param, inputs,
    })
}


#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::gfx10::{Encoding, Instruction, Valu};
    use crate::ir::{Block, Exit, Inst, Phi};
    use crate::native::{ComputeIo, HwStage, RootParam, StageIo, UsedResource};

    pub(crate) fn native() -> NativeProgram {
        NativeProgram {
            stage: HwStage::Cs, wave64: false, vgprs: 32,
            layout: vec![RootParam { root: RootType::Table, table_offset_dwords: 4, sgprs: 4, base_register: 10, user_data: 10, slot: 3 }],
            used: vec![UsedResource { kind: ResourceType::Srv, root: RootType::Table, table_offset_dwords: 4, lower_bound: 0, stride: 1, dwords: 4, user_data: 10, slot: 3 }],
            io: StageIo::Cs(ComputeIo { rsrc2: 0, threads: [1, 1, 1] }), code: vec![],
        }
    }
    fn bvh_inst() -> Inst {
        let mut reads: Vec<_> = (10..14).map(|r| (Reg::S(r), Value(u32::from(r)))).collect();
        for r in 0..11u8 { reads.push((Reg::V(r), Value(20 + u32::from(r)))); }
        Inst {
            machine: Instruction::new(0, Encoding::Mimg, 0x0e6, vec![]),
            fields: Fields::Image {
                data: Operand::Vector { reg: 30, dwords: 4 },
                addr: vec![Operand::Vector { reg: 0, dwords: 11 }],
                rsrc: Operand::Scalar { code: 10, dwords: 4 }, sampler: None,
                dmask: 0xf, dim: 0, unorm: true, r128: true, a16: false, d16: false,
                tfe: false, lwe: false, cache: Default::default(),
            },
            reads, writes: (0..4).map(|k| (Reg::V(30+k), Value(100+u32::from(k)))).collect(),
        }
    }

    fn valu_inst(encoding: Encoding, opcode: u16, reads: &[(Reg, Value)], write: (Reg, Value)) -> Inst {
        Inst {
            machine: Instruction::new(0, encoding, opcode, vec![]),
            fields: Fields::Valu(Valu {
                dst: Some(match write.0 {
                    Reg::V(reg) => Operand::Vector { reg, dwords: 1 },
                    Reg::S(code) => Operand::Scalar { code, dwords: 1 },
                    _ => unreachable!("fixture destination must be scalar or vector"),
                }),
                carry: None,
                src: reads.iter().map(|(reg, _)| match *reg {
                    Reg::V(reg) => Operand::Vector { reg, dwords: 1 },
                    Reg::S(code) => Operand::Scalar { code, dwords: 1 },
                    _ => unreachable!("fixture source must be a scalar or vector register"),
                }).collect(),
                neg: 0,
                abs: 0,
                neg_hi: 0,
                opsel: 0,
                opsel_hi: 0,
                clamp: false,
                omod: 0,
                sdwa: None,
                dpp: None,
            }),
            reads: reads.to_vec(), writes: vec![write],
        }
    }

    fn scalar_move(reg: u8, value: Value) -> Inst {
        // Decode a real SOP1 move so the fixture exercises the same operand
        // and destination metadata as the production decoder.
        let words = [
            0xBE80_0380 | (u32::from(reg) << 16), // s_mov_b32 s[reg], 0
            crate::gfx10::S_ENDPGM,
        ];
        let code: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let mut inst = crate::ir::build(&code, false, 32).unwrap().blocks[0].insts[0].clone();
        inst.writes[0].1 = value;
        inst
    }


    pub(crate) fn closest_hit_program(broken: bool) -> Program {
        closest_hit_program_with_min(broken, false)
    }

    fn closest_hit_program_with_min(broken: bool, use_min: bool) -> Program {
        let mut blocks = vec![
            Block { offset: 0, preds: vec![], phis: vec![], insts: vec![], exit: Exit::Jump(1) },
            Block { offset: 4, preds: vec![0,2], phis: vec![
                Phi { reg: Reg::V(40), value: Value(200), args: vec![Value(21), Value(206)] },
                Phi { reg: Reg::V(41), value: Value(201), args: vec![Value(130), Value(207)] },
                Phi { reg: Reg::V(42), value: Value(202), args: vec![Value(131), Value(208)] },
            ], insts: vec![], exit: Exit::Jump(2) },
            Block { offset: 8, preds: vec![1], phis: vec![], insts: vec![bvh_inst()], exit: Exit::Branch { taken: 1, not_taken: 3 } },
            Block { offset: 12, preds: vec![2], phis: vec![
                Phi { reg: Reg::V(50), value: Value(301), args: vec![Value(206)] },
                Phi { reg: Reg::V(51), value: Value(302), args: vec![Value(201)] },
                Phi { reg: Reg::V(52), value: Value(303), args: vec![Value(202)] },
            ], insts: vec![], exit: Exit::End },
        ];
        blocks[0].insts.push(Inst {
            machine: Instruction::new(0, Encoding::Vop1, 0x001, vec![]),
            fields: Fields::Valu(Valu { dst: Some(Operand::Vector { reg: 0, dwords: 1 }), carry: None, src: vec![Operand::Const(128)], neg: 0,
                abs: 0, neg_hi: 0, opsel: 0, opsel_hi: 0, clamp: false, omod: 0, sdwa: None, dpp: None }),
            reads: vec![], writes: vec![(Reg::V(0), Value(20))],
        });
        blocks[0].insts.extend((11..14u8).map(|reg| scalar_move(reg, Value(u32::from(reg)))));
        blocks[0].insts.extend([
            valu_inst(Encoding::Vop1, 0x02a, &[(Reg::V(5), Value(25))], (Reg::V(8), Value(180))),
            valu_inst(Encoding::Vop1, 0x02a, &[(Reg::V(6), Value(26))], (Reg::V(9), Value(181))),
            valu_inst(Encoding::Vop1, 0x02a, &[(Reg::V(7), Value(27))], (Reg::V(10), Value(182))),
        ]);
        for (reg, value) in [(8, 180), (9, 181), (10, 182)] {
            let read = blocks[2].insts[0].reads.iter_mut()
                .find(|(register, _)| *register == Reg::V(reg)).unwrap();
            read.1 = Value(value);
        }
        blocks[2].insts.extend([
            valu_inst(Encoding::Vop1, 0x02a, &[(Reg::V(31), Value(101))], (Reg::V(60), Value(110))),
            valu_inst(Encoding::Vop2, 0x008, &[(Reg::V(60), Value(110)), (Reg::V(30), Value(100))], (Reg::V(61), Value(111))),
            valu_inst(Encoding::Vop2, 0x008, &[(Reg::V(60), Value(110)), (Reg::V(32), Value(102))], (Reg::V(62), Value(112))),
            valu_inst(Encoding::Vop2, 0x008, &[(Reg::V(60), Value(110)), (Reg::V(33), Value(103))], (Reg::V(63), Value(113))),
            valu_inst(Encoding::Vopc, 0x001, &[(Reg::V(61), Value(111)), (Reg::V(40), if broken { Value(999) } else { Value(200) })], (Reg::S(106), Value(120))),
            if use_min {
                valu_inst(Encoding::Vop2, 0x00f, &[(Reg::V(40), Value(200)), (Reg::V(61), Value(111))], (Reg::V(65), Value(206)))
            } else {
                valu_inst(Encoding::Vop2, 0x001, &[(Reg::V(40), Value(200)), (Reg::V(61), Value(111)), (Reg::S(106), Value(120))], (Reg::V(65), Value(206)))
            },
            valu_inst(Encoding::Vop2, 0x001, &[(Reg::V(41), Value(201)), (Reg::V(62), Value(112)), (Reg::S(106), Value(120))], (Reg::V(66), Value(207))),
            valu_inst(Encoding::Vop2, 0x001, &[(Reg::V(42), Value(202)), (Reg::V(63), Value(113)), (Reg::S(106), Value(120))], (Reg::V(67), Value(208))),
        ]);
        blocks[2].insts.push(valu_inst(
            Encoding::Vopc, 0x001,
            &[(Reg::V(70), Value(170)), (Reg::V(71), Value(171))],
            (Reg::S(106), Value(140)),
        ));
        blocks[2].insts.push(Inst {
            machine: Instruction::new(0, Encoding::Sopp, 0x007, vec![]),
            fields: Fields::Sopp { imm: 0 },
            reads: vec![(Reg::S(106), Value(140))],
            writes: vec![],
        });
        let mut inputs: Vec<_> = vec![(Reg::S(10), Value(10))];
        for reg in 1..8u8 { inputs.push((Reg::V(reg), Value(20 + u32::from(reg)))); }
        inputs.extend([(Reg::V(40), Value(130)), (Reg::V(41), Value(130)), (Reg::V(42), Value(131))]);
        inputs.extend([(Reg::V(70), Value(170)), (Reg::V(71), Value(171))]);
        Program { wave64: false, vgprs: 80, blocks, inputs }
    }

    fn program(varying: bool) -> Program {
        let mut blocks = vec![
            Block { offset: 0, preds: vec![], phis: vec![], insts: vec![], exit: Exit::Jump(1) },
            Block { offset: 4, preds: vec![0,2], phis: vec![], insts: vec![], exit: Exit::Jump(2) },
            Block { offset: 8, preds: vec![1], phis: vec![], insts: vec![bvh_inst()], exit: Exit::Branch { taken: 1, not_taken: 3 } },
            Block { offset: 12, preds: vec![2], phis: vec![], insts: vec![], exit: Exit::End },
        ];
        if varying { blocks[2].phis.push(Phi { reg: Reg::V(2), value: Value(22), args: vec![Value(99)] }); }
        blocks[0].insts.push(Inst {
            machine: Instruction::new(0, Encoding::Vop1, 0x001, vec![]),
            fields: Fields::Valu(Valu { dst: Some(Operand::Vector { reg: 0, dwords: 1 }), carry: None, src: vec![Operand::Const(128)], neg: 0,
                abs: 0, neg_hi: 0, opsel: 0, opsel_hi: 0, clamp: false, omod: 0, sdwa: None, dpp: None }),
            reads: vec![], writes: vec![(Reg::V(0), Value(20))],
        });
        blocks[0].insts.extend([
            valu_inst(Encoding::Vop1, 0x02a, &[(Reg::V(5), Value(25))], (Reg::V(8), Value(180))),
            valu_inst(Encoding::Vop1, 0x02a, &[(Reg::V(6), Value(26))], (Reg::V(9), Value(181))),
            valu_inst(Encoding::Vop1, 0x02a, &[(Reg::V(7), Value(27))], (Reg::V(10), Value(182))),
        ]);
        for (reg, value) in [(8, 180), (9, 181), (10, 182)] {
            let read = blocks[2].insts[0].reads.iter_mut()
                .find(|(register, _)| *register == Reg::V(reg)).unwrap();
            read.1 = Value(value);
        }
        let mut inputs: Vec<_> = (10..14).map(|r| (Reg::S(r), Value(u32::from(r)))).collect();
        for r in 1..8u8 { if !varying || r != 2 { inputs.push((Reg::V(r), Value(20+u32::from(r)))); } }
        if varying { inputs.push((Reg::V(31), Value(99))); }
        inputs.extend([(Reg::S(20), Value(40)), (Reg::S(21), Value(41)), (Reg::S(22), Value(42))]);
        Program { wave64: false, vgprs: 32, blocks, inputs }
    }

    fn first_hit_shadow_program() -> Program {
        let mut p = closest_hit_program(false);
        p.blocks[0].exit = Exit::Branch { taken: 1, not_taken: 4 };
        p.blocks[0].insts.push(valu_inst(
            Encoding::Vopc, 0x001,
            &[(Reg::V(0), Value(20)), (Reg::V(1), Value(21))],
            (Reg::S(106), Value(140)),
        ));
        p.blocks[0].insts.push(Inst {
            machine: Instruction::new(0, Encoding::Sopp, 0x007, vec![]),
            fields: Fields::Sopp { imm: 0 },
            reads: vec![(Reg::S(106), Value(140))],
            writes: vec![],
        });
        // Block 2 starts with the BVH instruction; the best-distance
        // comparison is therefore instruction 5, after RCP and three products.
        p.blocks[2].insts[5] = valu_inst(
            Encoding::Vopc, 0x001,
            &[(Reg::V(61), Value(111)), (Reg::V(1), Value(21))],
            (Reg::S(106), Value(120)),
        );
        p.blocks[2].exit = Exit::Branch { taken: 3, not_taken: 1 };
        // Replace the synthetic traversal predicate with the first-hit
        // distance predicate before appending the committed-hit status.
        p.blocks[2].insts.pop();
        p.blocks[2].insts.pop();
        p.blocks[2].insts.push(Inst {
            machine: Instruction::new(0, Encoding::Vop1, 0x001, vec![]),
            fields: Fields::Valu(Valu {
                dst: Some(Operand::Vector { reg: 70, dwords: 1 }), carry: None, src: vec![Operand::Const(129)], neg: 0,
                abs: 0, neg_hi: 0, opsel: 0, opsel_hi: 0, clamp: false,
                omod: 0, sdwa: None, dpp: None,
            }),
            reads: vec![],
            writes: vec![(Reg::V(70), Value(132))],
        });
        p.blocks[2].insts.push(Inst {
            machine: Instruction::new(0, Encoding::Sopp, 0x007, vec![]),
            fields: Fields::Sopp { imm: 0 },
            reads: vec![(Reg::S(106), Value(120))],
            writes: vec![],
        });
        p.blocks[3].preds = vec![2, 4];
        p.blocks[3].phis = vec![Phi {
            reg: Reg::V(71),
            value: Value(304),
            args: vec![Value(132), Value(20)],
        }];
        p.blocks.push(Block {
            offset: 16, preds: vec![0], phis: vec![], insts: vec![], exit: Exit::Jump(3),
        });
        p
    }

    #[test]
    fn first_hit_shadow_ray_exports_status_and_accept_first_hit_flag() {
        let p = first_hit_shadow_program();
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        let region = analyze_native_ray_queries(&p, &st, &idx, &native(), &resources).unwrap();
        assert_eq!(region.committed_fields, vec![(Value(304), CommittedHitField::Status)]);
        assert_eq!(region.inputs.ray_flags, RayQueryOperand::ConstU32(0x4));
    }

    #[test]
    fn first_hit_ray_query_rejects_non_root_node_pointer() {
        let mut p = first_hit_shadow_program();
        let Fields::Valu(valu) = &mut p.blocks[0].insts[0].fields else {
            panic!("fixture node pointer must be a VALU move");
        };
        valu.src[0] = Operand::Const(129);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        assert!(analyze_native_ray_queries(&p, &st, &idx, &native(), &resources).is_none());
    }

    #[test]
    fn first_hit_ray_query_rejects_unproven_lower_bound() {
        let mut lower_bound_only = first_hit_shadow_program();
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        lower_bound_only.blocks[2].insts[5].machine =
            Instruction::new(0, Encoding::Vopc, 0x006, vec![]);
        let st = crate::structure::structure(&lower_bound_only).unwrap();
        let idx = SsaDefUseIndex::build(&lower_bound_only);
        assert!(analyze_native_ray_queries(&lower_bound_only, &st, &idx, &native(), &resources).is_none());
    }

    #[test]
    fn canonical_closest_hit_loop_produces_native_ray_query_region() {
        let p = closest_hit_program(false);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        let region = analyze_native_ray_queries(&p, &st, &idx, &native(), &resources).unwrap();
        assert_eq!((region.entry, region.header, region.exit), (0, 1, 3));
        assert_eq!(region.root_param, RootRtAs { slot: 3, table_offset_dwords: 4 });
        assert_eq!(region.inputs.t_min, RayQueryOperand::ConstU32(0));
        assert_eq!(region.inputs.instance_mask, RayQueryOperand::ConstU32(0xff));
        assert_eq!(region.inputs.ray_flags, RayQueryOperand::ConstU32(0));
        assert_eq!(region.committed_fields, vec![
            (Value(301), CommittedHitField::RayT),
            (Value(302), CommittedHitField::BaryU),
            (Value(303), CommittedHitField::BaryV),
        ]);
    }

    fn closest_hit_ieee_division_program() -> Program {
        let mut p = closest_hit_program(false);
        let mut division = Vec::new();
        for (n, numerator, scaled_d, scaled_n, scale_flag, reciprocal, residual_recip, refined_recip, approximate, residual, quotient, final_residual, corrected, result) in [
            (0u8, Value(100), Value(114), Value(115), Value(150), Value(116), Value(117), Value(118), Value(119), Value(120), Value(121), Value(122), Value(123), Value(124)),
            (1u8, Value(102), Value(126), Value(127), Value(151), Value(128), Value(129), Value(130), Value(131), Value(132), Value(133), Value(134), Value(135), Value(136)),
            (2u8, Value(103), Value(138), Value(139), Value(152), Value(140), Value(141), Value(142), Value(143), Value(144), Value(145), Value(146), Value(147), Value(148)),
        ] {
            division.push(valu_inst(
                Encoding::Vop3, 0x16d,
                &[(Reg::V(31), Value(101)), (Reg::V(31), Value(101)), (Reg::V(30 + n), numerator)],
                (Reg::V(70 + n), scaled_d),
            ));
            let mut numerator_scale = valu_inst(
                Encoding::Vop3, 0x16d,
                &[(Reg::V(30 + n), numerator), (Reg::V(31), Value(101)), (Reg::V(30 + n), numerator)],
                (Reg::V(73 + n), scaled_n),
            );
            numerator_scale.writes.push((Reg::S(106), scale_flag));
            division.push(numerator_scale);
            division.push(valu_inst(Encoding::Vop1, 0x02a, &[(Reg::V(70 + n), scaled_d)], (Reg::V(76 + n), reciprocal)));
            division.push(valu_inst(
                Encoding::Vop3, 0x14b,
                &[(Reg::V(70 + n), scaled_d), (Reg::V(76 + n), reciprocal), (Reg::V(40), Value(130))],
                (Reg::V(79 + n), residual_recip),
            ));
            division.push(valu_inst(
                Encoding::Vop2, 0x02b,
                &[(Reg::V(79 + n), residual_recip), (Reg::V(76 + n), reciprocal), (Reg::V(76 + n), reciprocal)],
                (Reg::V(82 + n), refined_recip),
            ));
            division.push(valu_inst(
                Encoding::Vop2, 0x008,
                &[(Reg::V(73 + n), scaled_n), (Reg::V(82 + n), refined_recip)],
                (Reg::V(85 + n), approximate),
            ));
            division.push(valu_inst(
                Encoding::Vop3, 0x14b,
                &[(Reg::V(70 + n), scaled_d), (Reg::V(85 + n), approximate), (Reg::V(73 + n), scaled_n)],
                (Reg::V(88 + n), residual),
            ));
            division.push(valu_inst(
                Encoding::Vop2, 0x02b,
                &[(Reg::V(88 + n), residual), (Reg::V(82 + n), refined_recip), (Reg::V(85 + n), approximate)],
                (Reg::V(91 + n), quotient),
            ));
            division.push(valu_inst(
                Encoding::Vop3, 0x14b,
                &[(Reg::V(70 + n), scaled_d), (Reg::V(91 + n), quotient), (Reg::V(73 + n), scaled_n)],
                (Reg::V(94 + n), final_residual),
            ));
            division.push(valu_inst(
                Encoding::Vop3, 0x16f,
                &[(Reg::V(94 + n), final_residual), (Reg::V(82 + n), refined_recip), (Reg::V(91 + n), quotient), (Reg::S(106), scale_flag)],
                (Reg::V(97 + n), corrected),
            ));
            division.push(valu_inst(
                Encoding::Vop3, 0x15f,
                &[(Reg::V(97 + n), corrected), (Reg::V(31), Value(101)), (Reg::V(30 + n), numerator)],
                (Reg::V(100 + n), result),
            ));
        }
        p.vgprs = 104;
        // Keep the BVH instruction at index zero; replace only the four
        // fast-math division instructions that follow it.
        p.blocks[2].insts.splice(1..5, division);
        // The splice preserves the fixture's original branch instruction.
        // Remove it before appending the updated traversal predicate below,
        // otherwise this synthetic block contains two terminators.
        p.blocks[2].insts.retain(|inst| {
            !matches!(inst.name(), "s_cbranch_vccnz" | "s_cbranch_vccz")
        });
        p.blocks[2].insts[34] = valu_inst(
            Encoding::Vopc, 0x001,
            &[(Reg::V(100), Value(124)), (Reg::V(40), Value(200))],
            (Reg::S(106), Value(1200)),
        );
        p.blocks[2].insts[35] = valu_inst(
            Encoding::Vop2, 0x001,
            &[(Reg::V(40), Value(200)), (Reg::V(100), Value(124)), (Reg::S(106), Value(1200))],
            (Reg::V(65), Value(206)),
        );
        p.blocks[2].insts[36] = valu_inst(
            Encoding::Vop2, 0x001,
            &[(Reg::V(41), Value(201)), (Reg::V(101), Value(136)), (Reg::S(106), Value(1200))],
            (Reg::V(66), Value(207)),
        );
        p.blocks[2].insts[37] = valu_inst(
            Encoding::Vop2, 0x001,
            &[(Reg::V(42), Value(202)), (Reg::V(102), Value(148)), (Reg::S(106), Value(1200))],
            (Reg::V(67), Value(208)),
        );
        // The splice above replaces the fixture's original tail, so restore
        // the independent traversal-continuation predicate and terminator.
        p.blocks[2].insts.push(valu_inst(
            Encoding::Vopc, 0x001,
            &[(Reg::V(70), Value(170)), (Reg::V(71), Value(171))],
            (Reg::S(106), Value(140)),
        ));
        p.blocks[2].insts.push(Inst {
            machine: Instruction::new(0, Encoding::Sopp, 0x007, vec![]),
            fields: Fields::Sopp { imm: 0 },
            reads: vec![(Reg::S(106), Value(140))],
            writes: vec![],
        });
        p
    }

    #[test]
    fn closest_hit_loop_accepts_ieee_div_scale_fmas_sequence() {
        let p = closest_hit_ieee_division_program();
        #[cfg(test)]
        {
            eprintln!("RAYQUERY-IEEE header phis={:?}", p.blocks[1].phis);
            for (index, inst) in p.blocks[2].insts.iter().enumerate() {
                eprintln!("RAYQUERY-IEEE inst={index} name={} reads={:?} writes={:?}", inst.name(), inst.reads, inst.writes);
            }
        }
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        let region = analyze_native_ray_queries(&p, &st, &idx, &native(), &resources).unwrap();
        assert!(region.committed_fields.contains(&(Value(301), CommittedHitField::RayT)));
    }

    #[test]
    fn closest_hit_loop_accepts_v_min_f32_best_distance_update() {
        let p = closest_hit_program_with_min(false, true);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        let region = analyze_native_ray_queries(&p, &st, &idx, &native(), &resources).unwrap();
        assert!(region.committed_fields.contains(&(Value(301), CommittedHitField::RayT)));
    }

    #[test]
    fn closest_hit_loop_maps_post_loop_best_t_status_comparison() {
        let mut p = closest_hit_program(false);
        p.blocks[3].insts.push(valu_inst(
            Encoding::Vopc, 0x001,
            &[(Reg::V(50), Value(301)), (Reg::V(1), Value(21))],
            (Reg::S(106), Value(304)),
        ));
        p.blocks[3].insts.push(valu_inst(
            Encoding::Vop2, 0x001,
            &[(Reg::V(0), Value(130)), (Reg::V(0), Value(130)), (Reg::S(106), Value(304))],
            (Reg::V(75), Value(305)),
        ));
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        let region = analyze_native_ray_queries(&p, &st, &idx, &native(), &resources).unwrap();
        assert!(region.committed_fields.contains(&(Value(304), CommittedHitField::Status)));
    }

    #[test]
    fn closest_hit_loop_rejects_best_distance_as_its_termination_condition() {
        let mut p = closest_hit_program(false);
        let branch = p.blocks[2].insts.last_mut().unwrap();
        branch.reads[0].1 = Value(120);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        assert!(analyze_native_ray_queries(&p, &st, &idx, &native(), &resources).is_none());
    }

    #[test]
    fn ray_query_loop_rejects_multiple_conditional_blocks() {
        let p = closest_hit_program(false);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).pop().unwrap();
        let mut extra_branch = p.clone();
        extra_branch.blocks[1].exit = Exit::Branch { taken: 2, not_taken: 3 };
        assert!(!loop_is_pure_register_math(&extra_branch, &candidate));
    }

    #[test]
    fn closest_hit_loop_rejects_a_broken_best_t_compare() {
        let p = closest_hit_program(true);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        assert!(analyze_native_ray_queries(&p, &st, &idx, &native(), &resources).is_none());
    }

    #[test]
    fn native_ray_query_analysis_fails_closed_without_hit_selection_proof() {
        let p = Program {
            wave64: false,
            vgprs: 0,
            blocks: vec![Block {
                offset: 0,
                preds: vec![],
                phis: vec![],
                insts: vec![],
                exit: Exit::End,
            }],
            inputs: vec![],
        };
        let st = crate::structure::structure(&p).unwrap();
        let native = native();
        let resources = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        assert!(analyze_native_ray_queries(&p, &st, &idx, &native, &resources).is_none());
    }

    #[test]
    fn hwrt_region_rejects_multiple_bvh_sites_and_memory_side_effects() {
        let mut p = program(false);
        let mut second_bvh = bvh_inst();
        for (index, (_, value)) in second_bvh.writes.iter_mut().enumerate() {
            *value = Value(104 + index as u32);
        }
        p.blocks[2].insts.push(second_bvh);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        // The public matcher rejects multiple BVH sites before attempting
        // natural-loop lifting; no candidate should be selected.
        assert!(analyze_native_ray_queries(&p, &st, &idx, &native(), &Resources::default()).is_none());

        let mut p = program(false);
        // An LDS operation inside the traversal invalidates the register-only
        // proof even if the single BVH instruction and CFG remain canonical.
        p.blocks[2].insts.push(Inst {
            machine: Instruction::new(0, Encoding::Ds, 0, vec![]),
            fields: Fields::Ds {
                dst: None, addr: None, data: vec![],
                offset0: 0, offset1: 0, gds: false,
            },
            reads: vec![],
            writes: vec![],
        });
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        assert!(!loop_is_pure_register_math(&p, &candidate));
        assert!(analyze_native_ray_queries(&p, &st, &idx, &native(), &Resources::default()).is_none());
    }

    #[test]
    fn ray_query_lift_rejects_extra_loop_comparisons_that_could_filter_candidates() {
        let mut p = closest_hit_program(false);
        p.blocks[2].insts.insert(
            0,
            valu_inst(
                Encoding::Vopc,
                0x001,
                &[(Reg::V(30), Value(100)), (Reg::V(31), Value(101))],
                (Reg::S(107), Value(121)),
            ),
        );
        let st = crate::structure::structure(&p).unwrap();
        let native = native();
        let resources = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        assert!(analyze_native_ray_queries(&p, &st, &idx, &native, &resources).is_none());
    }

    #[test]
    fn ray_query_lift_rejects_bvh_sites_outside_the_proven_loop() {
        let mut p = closest_hit_program(false);
        let mut extra = bvh_inst();
        for (index, (reg, value)) in extra.writes.iter_mut().enumerate() {
            *reg = Reg::V(34 + index as u8);
            *value = Value(300 + index as u32);
        }
        p.blocks[0].insts.push(extra);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        assert!(analyze_native_ray_queries(&p, &st, &idx, &native(), &Resources::default()).is_none());
    }

    #[test]
    fn ray_query_loop_rejects_unmodeled_lane_read_operations() {
        let mut p = closest_hit_program(false);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).pop().unwrap();
        p.blocks[2].insts.insert(
            1,
            valu_inst(
                Encoding::Vop1,
                0x002,
                &[(Reg::V(1), Value(21))],
                (Reg::S(106), Value(150)),
            ),
        );
        assert!(!loop_is_pure_register_math(&p, &candidate));
    }

    #[test]
    fn natural_loop_detection_validates_entry_dominance_and_exit() {
        let p = program(false); let st = crate::structure::structure(&p).unwrap(); let idx = SsaDefUseIndex::build(&p);
        let loops = find_natural_bvh_loops(&p, &st, &idx);
        assert_eq!(loops.len(), 1);
        assert_eq!((loops[0].entry, loops[0].header, loops[0].exit), (0,1,3));
        assert_eq!(loops[0].blocks, vec![1,2]);
        let mut bad = p.clone(); bad.blocks[1].exit = Exit::Branch { taken: 2, not_taken: 3 }; bad.blocks[3].preds = vec![1,2];
        let st = crate::structure::structure(&bad).unwrap();
        assert!(find_natural_bvh_loops(&bad, &st, &SsaDefUseIndex::build(&bad)).is_empty());
    }
    #[test]
    fn extraction_rejects_noncanonical_bvh_mimg_modifiers() {
        let mut p = program(false);
        let Fields::Image { unorm, .. } = &mut p.blocks[2].insts[0].fields else {
            panic!("fixture must be a BVH image instruction");
        };
        *unorm = false;
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        assert!(extract_ray_query_inputs(
            &p, &idx, &native(), &resources, &candidate,
            RayQueryPolicy {
                t_min: RayQueryOperand::ConstU32(0),
                instance_mask: RayQueryOperand::ConstU32(0xff),
                ray_flags: RayQueryOperand::ConstU32(0),
            },
        ).is_none());
    }

    #[test]
    fn extraction_rejects_inverse_direction_not_derived_from_direction() {
        let mut p = program(false);
        let rcp = p.blocks[0].insts.iter_mut()
            .find(|inst| inst.write(Reg::V(8)).is_some()).unwrap();
        rcp.reads[0].1 = Value(26);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        let resources = Resources { params: vec![(Value(10), 0, 0)], ..Resources::default() };
        assert!(extract_ray_query_inputs(
            &p, &idx, &native(), &resources, &candidate,
            RayQueryPolicy {
                t_min: RayQueryOperand::ConstU32(0),
                instance_mask: RayQueryOperand::ConstU32(0xff),
                ray_flags: RayQueryOperand::ConstU32(0),
            },
        ).is_none());
    }

    #[test]
    fn extraction_accepts_invariant_inputs_and_rejects_loop_local_origin() {
        let p = program(false); let st = crate::structure::structure(&p).unwrap(); let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        let resources = Resources { params: vec![(Value(10),0,0)], ..Resources::default() };
        let (inputs, slot) = extract_ray_query_inputs(&p,&idx,&native(),&resources,&candidate, RayQueryPolicy { t_min: RayQueryOperand::Value(Value(40)), instance_mask: RayQueryOperand::Value(Value(41)), ray_flags: RayQueryOperand::Value(Value(42)) }).unwrap();
        assert_eq!(inputs.origin,[Value(22),Value(23),Value(24)]);
        assert_eq!(inputs.direction,[Value(25),Value(26),Value(27)]);
        assert_eq!(inputs.t_max,Value(21)); assert_eq!(slot.slot,3);
        let p = program(true); let st = crate::structure::structure(&p).unwrap(); let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p,&st,&idx).remove(0);
        assert!(extract_ray_query_inputs(&p,&idx,&native(),&resources,&candidate, RayQueryPolicy { t_min: RayQueryOperand::Value(Value(40)), instance_mask: RayQueryOperand::Value(Value(41)), ray_flags: RayQueryOperand::Value(Value(42)) }).is_none());
    }
    #[test]
    fn extraction_rejects_explicit_values_without_ssa_provenance() {
        let p = program(false); let st = crate::structure::structure(&p).unwrap(); let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p,&st,&idx).remove(0);
        let resources = Resources { params: vec![(Value(10),0,0)], ..Resources::default() };
        assert!(extract_ray_query_inputs(&p,&idx,&native(),&resources,&candidate, RayQueryPolicy { t_min: RayQueryOperand::Value(Value(999)), instance_mask: RayQueryOperand::Value(Value(41)), ray_flags: RayQueryOperand::Value(Value(42)) }).is_none());
        assert!(extract_ray_query_inputs(&p,&idx,&native(),&resources,&candidate, RayQueryPolicy { t_min: RayQueryOperand::Value(Value(40)), instance_mask: RayQueryOperand::Value(Value(100)), ray_flags: RayQueryOperand::Value(Value(42)) }).is_none());
    }
    #[test]
    fn ssa_index_records_input_phi_definition_and_phi_use() {
        let p = Program { wave64:false, vgprs:0, blocks:vec![Block {
            offset:0,preds:vec![],phis:vec![Phi { reg:Reg::S(1),value:Value(2),args:vec![Value(1)] }],
            insts:vec![],exit:Exit::End,
        }], inputs:vec![(Reg::S(0),Value(1))] };
        let idx = SsaDefUseIndex::build(&p);
        assert_eq!(idx.definition(Value(1)).unwrap().source,SsaDefSource::Input);
        assert_eq!(idx.definition(Value(2)).unwrap().source,SsaDefSource::Phi { index:0 });
        assert_eq!(idx.uses_of(Value(1)).len(),1);
    }
    #[test]
    fn root_parameter_requires_a_declared_srv_table() {
        let p = Program { wave64:false,vgprs:0,blocks:vec![Block { offset:0,preds:vec![],phis:vec![],insts:vec![],exit:Exit::End }],inputs:vec![(Reg::S(0),Value(1))] };
        let mut native = native(); let resources = Resources { params:vec![(Value(1),0,0)],..Resources::default() };
        let idx = SsaDefUseIndex::build(&p);
        assert_eq!(resolve_bvh_root_param(Value(1),&idx,&p,&native,&resources),Some(RootRtAs { slot: 3, table_offset_dwords: 4 }));
        native.layout[0].root = RootType::Constants;
        assert_eq!(resolve_bvh_root_param(Value(1),&idx,&p,&native,&resources),None);
    }
}
