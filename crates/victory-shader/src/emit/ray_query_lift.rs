//! Conservative SSA and root-parameter foundations for native ray-query lifting.
//!
//! This module deliberately does not lower ray queries. It provides the
//! provenance index and root-table proof used by the later matching passes.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::gfx10::{Fields, Operand};
use crate::ir::{Program, Reg, Value};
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

/// The native values that supply the ray-query operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RayQueryInputs {
    pub descriptor: Value,
    pub origin: [Value; 3],
    pub t_min: Value,
    pub direction: [Value; 3],
    pub t_max: Value,
    pub instance_mask: Value,
    pub ray_flags: Value,
}

/// The committed hit value recovered from the native BVH result path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommittedHitField {
    Status,
    RayT,
    InstanceIndex,
    GeometryIndex,
    PrimitiveIndex,
    /// Both barycentric components as returned by the DXIL RayQuery intrinsic.
    TriangleBarycentrics,
    /// Scalar component aliases retained for the software BVH's two dwords.
    BaryU,
    BaryV,
    MissSentinel(u32),
}

/// A fully proven software traversal region and its native RayQuery interface.
///
/// The committed-field map is populated only after the exit-PHI backward
/// slicer has proved each value. An empty map is not evidence that a region
/// is safe to lift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRayQueryRegion {
    pub entry: BlockId,
    pub header: BlockId,
    pub exit: BlockId,
    pub blocks: Vec<BlockId>,
    pub bvh_sites: Vec<(BlockId, usize)>,
    pub root_param_slot: u8,
    pub inputs: RayQueryInputs,
    pub committed_fields: Vec<(Value, CommittedHitField)>,
}


/// Values and definitions reached by walking backwards from values observed
/// at the loop exit. PHI arguments are followed on every incoming edge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackwardSsaSlice {
    pub values: HashSet<Value>,
    pub definitions: Vec<(BlockId, SsaDefSource)>,
    pub external_inputs: HashSet<Value>,
}

/// Backward-slices SSA dependencies. Missing definitions and malformed PHIs
/// are rejected rather than being treated as external inputs.
pub fn backward_slice(
    roots: impl IntoIterator<Item = Value>,
    p: &Program,
    idx: &SsaDefUseIndex,
) -> Option<BackwardSsaSlice> {
    let mut result = BackwardSsaSlice::default();
    let mut pending = roots.into_iter().collect::<Vec<_>>();
    while let Some(value) = pending.pop() {
        if !result.values.insert(value) { continue; }
        let def = idx.definition(value)?;
        let Some(block) = def.block else {
            if !matches!(def.source, SsaDefSource::Input) { return None; }
            result.external_inputs.insert(value);
            continue;
        };
        let owner = p.blocks.get(block)?;
        result.definitions.push((block, def.source));
        match def.source {
            SsaDefSource::Input => return None,
            SsaDefSource::Phi { index } => {
                let phi = owner.phis.get(index)?;
                if phi.args.is_empty() || phi.args.len() != owner.preds.len() { return None; }
                pending.extend(phi.args.iter().copied());
            }
            SsaDefSource::Inst { index } => {
                let inst = owner.insts.get(index)?;
                if inst.writes.iter().all(|(_, written)| *written != value) { return None; }
                pending.extend(inst.reads.iter().map(|(_, read)| *read));
            }
        }
    }
    result.definitions.sort_unstable_by_key(|(block, source)| {
        (*block, match source {
            SsaDefSource::Input => (0, 0),
            SsaDefSource::Phi { index } => (1, *index),
            SsaDefSource::Inst { index } => (2, *index),
        })
    });
    Some(result)
}

/// Finds loop-defined values consumed at the exit, including edge-specific
/// exit-PHI operands and ordinary exit-block instruction reads.
pub fn loop_exit_liveins(
    p: &Program,
    idx: &SsaDefUseIndex,
    candidate: &NaturalBvhLoop,
) -> Option<Vec<Value>> {
    let loop_blocks = candidate.blocks.iter().copied().collect::<HashSet<_>>();
    let exit = p.blocks.get(candidate.exit)?;
    let mut roots = Vec::new();
    for phi in &exit.phis {
        if phi.args.len() != exit.preds.len() { return None; }
        for (&pred, &arg) in exit.preds.iter().zip(&phi.args) {
            if loop_blocks.contains(&pred) {
                let def = idx.definition(arg)?;
                if def.block.is_some_and(|block| loop_blocks.contains(&block)) {
                    roots.push(arg);
                }
            }
        }
    }
    for inst in &exit.insts {
        for &(_, value) in &inst.reads {
            let def = idx.definition(value)?;
            if def.block.is_some_and(|block| loop_blocks.contains(&block)) {
                roots.push(value);
            }
        }
    }
    roots.sort_unstable();
    roots.dedup();
    Some(roots)
}

/// A narrow purity gate. Known externally observable memory, atomic, export,
/// synchronization and control-transfer operations are rejected. Unknown
/// instruction families are not accepted as proof of purity.
pub fn loop_has_only_proven_pure_instructions(
    p: &Program,
    candidate: &NaturalBvhLoop,
) -> bool {
    candidate.blocks.iter().all(|&block| {
        let Some(block) = p.blocks.get(block) else { return false };
        block.insts.iter().all(|inst| {
            let name = inst.name();
            if name == "image_bvh_intersect_ray" || name == "image_bvh64_intersect_ray" {
                return true;
            }
            let forbidden = [
                "buffer", "image_", "global_", "flat_", "scratch_", "ds_",
                "atomic", "store", "export", "sendmsg", "swappc", "setpc",
                "call", "barrier", "fence", "memtime", "realtime",
            ];
            !forbidden.iter().any(|needle| name.contains(needle))
                && (name.starts_with("s_") || name.starts_with("v_"))
        })
    })
}


/// Verifies that all loop-defined SSA values remain inside the candidate or
/// leave it only through the unique exit block. Every exit use must be part of
/// the backward slice rooted at loop-defined exit live-ins. This is a
/// containment proof, not a semantic hit-field classifier.
pub fn validate_loop_state_containment(
    p: &Program,
    idx: &SsaDefUseIndex,
    candidate: &NaturalBvhLoop,
    slice: &BackwardSsaSlice,
) -> bool {
    let loop_blocks = candidate.blocks.iter().copied().collect::<HashSet<_>>();
    if loop_blocks.is_empty()
        || !loop_blocks.contains(&candidate.header)
        || loop_blocks.contains(&candidate.exit)
        || !loop_has_only_proven_pure_instructions(p, candidate)
    {
        return false;
    }
    let Some(liveins) = loop_exit_liveins(p, idx, candidate) else {
        return false;
    };
    let liveins = liveins.into_iter().collect::<HashSet<_>>();
    if !liveins.iter().all(|value| slice.values.contains(value)) {
        return false;
    }

    // Validate every loop-carried PHI against the CFG's predecessor order.
    for &block_id in &candidate.blocks {
        let Some(block) = p.blocks.get(block_id) else { return false };
        for phi in &block.phis {
            if phi.args.len() != block.preds.len() || phi.args.is_empty() {
                return false;
            }
            for (&pred, &arg) in block.preds.iter().zip(&phi.args) {
                if idx.definition(arg).is_none() {
                    return false;
                }
                if !loop_blocks.contains(&pred)
                    && (block_id != candidate.header
                        || pred != candidate.entry
                        || !dominates_loop_header(arg, candidate, p, idx))
                {
                    return false;
                }
            }
        }

        // No value defined in the loop may escape through an arbitrary block.
        let mut defined = block.phis.iter().map(|phi| phi.value).collect::<Vec<_>>();
        defined.extend(block.insts.iter().flat_map(|inst| {
            inst.writes.iter().map(|(_, value)| *value)
        }));
        for value in defined {
            for usage in idx.uses_of(value) {
                if loop_blocks.contains(&usage.block) {
                    continue;
                }
                if usage.block != candidate.exit {
                    return false;
                }
                let valid_exit_use = match usage.source {
                    SsaUseSource::Phi { index, argument } => {
                        let Some(exit) = p.blocks.get(candidate.exit) else { return false };
                        let Some(phi) = exit.phis.get(index) else { return false };
                        let Some(&pred) = exit.preds.get(argument) else { return false };
                        phi.args.get(argument) == Some(&value)
                            && loop_blocks.contains(&pred)
                            && liveins.contains(&value)
                    }
                    SsaUseSource::Inst { index, read } => {
                        let Some(inst) = p.blocks.get(candidate.exit).and_then(|b| b.insts.get(index)) else { return false };
                        inst.reads.get(read).is_some_and(|(_, used)| *used == value)
                            && liveins.contains(&value)
                    }
                };
                if !valid_exit_use {
                    return false;
                }
            }
        }
    }

    // The slice may depend on definitions outside the loop only when those
    // definitions are invariant and dominate the loop header.
    slice.values.iter().all(|&value| {
        let Some(definition) = idx.definition(value) else { return false };
        match definition.block {
            None => matches!(definition.source, SsaDefSource::Input),
            Some(block) if loop_blocks.contains(&block) => true,
            Some(_) => dominates_loop_header(value, candidate, p, idx),
        }
    })
}

pub struct NaturalBvhLoop {
    pub entry: BlockId,
    pub header: BlockId,
    pub exit: BlockId,
    pub blocks: Vec<BlockId>,
    pub bvh_sites: Vec<(BlockId, usize)>,
    /// Blocks that dominate the loop header, in ascending block order.
    /// Kept with the candidate so input extraction can prove dominance
    /// without recomputing the CFG.
    pub dominators: Vec<BlockId>,
}

fn structured_successors(st: &Structured, b: BlockId) -> Option<Vec<BlockId>> {
    let mut successors = match *st.exits.get(b)? {
        LaneExit::Jump(next) => vec![next],
        LaneExit::Branch { taken, not_taken, .. } => vec![taken, not_taken],
        LaneExit::End | LaneExit::Indirect => vec![],
    };
    successors.sort_unstable();
    successors.dedup();
    Some(successors)
}

/// Finds reducible natural loops containing at least one supported BVH
/// instruction. Unreachable blocks are excluded from the analysis; malformed
/// metadata in reachable blocks fails closed.
pub fn find_natural_bvh_loops(
    p: &Program,
    st: &Structured,
    idx: &SsaDefUseIndex,
) -> Vec<NaturalBvhLoop> {
    let count = p.blocks.len();
    if count == 0 || st.exits.len() != count {
        return vec![];
    }

    let mut successors = vec![Vec::new(); count];
    for (block, next) in successors.iter_mut().enumerate() {
        *next = p.blocks[block].exit.successors();
        next.sort_unstable();
        next.dedup();
    }

    // Reachability starts at the one native-program entry block. Validate
    // successor indices only when their source is reachable, so dead
    // disassembly tails do not invalidate an otherwise sound candidate.
    let mut reachable = HashSet::new();
    let mut queue = VecDeque::from([0usize]);
    while let Some(block) = queue.pop_front() {
        if !reachable.insert(block) {
            continue;
        }
        for &next in &successors[block] {
            if next >= count {
                return vec![];
            }
            queue.push_back(next);
        }
    }

    let mut predecessors = vec![Vec::new(); count];
    for &block in &reachable {
        if structured_successors(st, block).as_ref() != Some(&successors[block]) {
            return vec![];
        }
        for &next in &successors[block] {
            if reachable.contains(&next) {
                predecessors[next].push(block);
            }
        }
    }
    for &block in &reachable {
        let mut declared = p.blocks[block]
            .preds
            .iter()
            .copied()
            .filter(|pred| reachable.contains(pred))
            .collect::<Vec<_>>();
        if p.blocks[block].preds.iter().any(|&pred| pred >= count) {
            return vec![];
        }
        declared.sort_unstable();
        declared.dedup();
        predecessors[block].sort_unstable();
        predecessors[block].dedup();
        if declared != predecessors[block] {
            return vec![];
        }
    }

    let mut dominators = vec![HashSet::new(); count];
    for &block in &reachable {
        dominators[block] = if block == 0 {
            HashSet::from([0])
        } else {
            reachable.clone()
        };
    }
    loop {
        let mut changed = false;
        for &block in reachable.iter().filter(|&&block| block != 0) {
            let Some((&first, rest)) = predecessors[block].split_first() else {
                return vec![];
            };
            let mut next = dominators[first].clone();
            for &pred in rest {
                next.retain(|dom| dominators[pred].contains(dom));
            }
            next.insert(block);
            if next != dominators[block] {
                dominators[block] = next;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // Group all back-edges with the same header into one natural loop. This
    // correctly handles loops with multiple latches.
    let mut bodies: HashMap<BlockId, HashSet<BlockId>> = HashMap::new();
    for &source in &reachable {
        for &header in &successors[source] {
            if !reachable.contains(&header) || !dominators[source].contains(&header) {
                continue;
            }
            let body = bodies
                .entry(header)
                .or_insert_with(|| HashSet::from([header]));
            let mut stack = Vec::new();
            if body.insert(source) {
                stack.push(source);
            }
            while let Some(node) = stack.pop() {
                for &pred in &predecessors[node] {
                    if pred != header && body.insert(pred) {
                        stack.push(pred);
                    }
                }
            }
        }
    }

    let mut result = Vec::new();
    for (header, body) in bodies {
        // A natural loop must have exactly one external predecessor entering
        // its header and no external edges into any other body block.
        let entries = predecessors[header]
            .iter()
            .copied()
            .filter(|pred| !body.contains(pred))
            .collect::<Vec<_>>();
        if entries.len() != 1
            || body.iter().any(|&block| {
                block != header
                    && predecessors[block]
                        .iter()
                        .any(|pred| !body.contains(pred))
            })
            || body.iter().any(|&block| !dominators[block].contains(&header))
        {
            continue;
        }

        let mut exit_targets = HashSet::new();
        let mut sites = Vec::new();
        let mut invalid_bvh_site = false;
        let mut has_indirect_exit = false;
        for &block in &body {
            if matches!(p.blocks[block].exit, crate::ir::Exit::Indirect) {
                has_indirect_exit = true;
            }
            for &to in &successors[block] {
                if !body.contains(&to) {
                    exit_targets.insert(to);
                }
            }
            for (instruction, inst) in p.blocks[block].insts.iter().enumerate() {
                if !matches!(
                    inst.name(),
                    "image_bvh_intersect_ray" | "image_bvh64_intersect_ray"
                ) {
                    continue;
                }
                // Poison the whole candidate on the first malformed BVH site.
                // A later valid site must never make it eligible again.
                if inst
                    .reads
                    .iter()
                    .any(|(_, value)| idx.definition(*value).is_none())
                    || inst
                        .writes
                        .iter()
                        .any(|(_, value)| idx.definition(*value).is_none())
                {
                    invalid_bvh_site = true;
                } else {
                    sites.push((block, instruction));
                }
            }
        }

        if invalid_bvh_site || has_indirect_exit || exit_targets.len() != 1 || sites.is_empty() {
            continue;
        }

        let exit = *exit_targets.iter().next().expect("one exit target");
        if !reachable.contains(&exit) || body.contains(&exit) {
            continue;
        }
        // Multiple loop edges may converge on one exit block. Reject an exit
        // block whose predecessor metadata is inconsistent, but do not
        // require a single source edge.
        if predecessors[exit].is_empty()
            || !predecessors[exit].iter().any(|pred| body.contains(pred))
        {
            continue;
        }

        let mut blocks = body.into_iter().collect::<Vec<_>>();
        blocks.sort_unstable();
        sites.sort_unstable();
        let mut header_dominators = dominators[header].iter().copied().collect::<Vec<_>>();
        header_dominators.sort_unstable();
        result.push(NaturalBvhLoop {
            entry: entries[0],
            header,
            exit,
            blocks,
            bvh_sites: sites,
            dominators: header_dominators,
        });
    }

    result.sort_by_key(|candidate| candidate.header);
    result
}

/// Proves that an SSA value is defined outside the loop and that its
/// definition dominates the loop header. PHIs are inspected recursively so
/// an apparently external PHI cannot hide a loop-carried input.
fn outside_loop_provenance(
    value: Value,
    loop_blocks: &HashSet<BlockId>,
    p: &Program,
    idx: &SsaDefUseIndex,
    visiting: &mut HashSet<Value>,
) -> bool {
    if !visiting.insert(value) {
        return false;
    }
    let Some(definition) = idx.definition(value) else {
        return false;
    };
    let valid = match definition.block {
        None => matches!(definition.source, SsaDefSource::Input),
        Some(block) if loop_blocks.contains(&block) => false,
        Some(block) => match definition.source {
            SsaDefSource::Input => false,
            SsaDefSource::Phi { index } => {
                let Some(phi) = p.blocks.get(block).and_then(|b| b.phis.get(index)) else {
                    return false;
                };
                !phi.args.is_empty()
                    && phi.args.len() == p.blocks[block].preds.len()
                    && phi.args.iter().all(|&arg| {
                        outside_loop_provenance(arg, loop_blocks, p, idx, visiting)
                    })
            }
            SsaDefSource::Inst { index } => {
                p.blocks.get(block).and_then(|b| b.insts.get(index)).is_some()
            }
        },
    };
    visiting.remove(&value);
    valid
}

fn dominates_loop_header(
    value: Value,
    candidate: &NaturalBvhLoop,
    p: &Program,
    idx: &SsaDefUseIndex,
) -> bool {
    let Some(definition) = idx.definition(value) else {
        return false;
    };
    let Some(block) = definition.block else {
        return matches!(definition.source, SsaDefSource::Input);
    };
    let loop_blocks = candidate.blocks.iter().copied().collect::<HashSet<_>>();
    !loop_blocks.contains(&block)
        && candidate.dominators.binary_search(&block).is_ok()
        && outside_loop_provenance(value, &loop_blocks, p, idx, &mut HashSet::new())
}

/// Extracts origin/direction/extent from Fields::Image. The caller supplies
/// semantically identified t_min, instance_mask, and ray_flags; every input
/// must be defined outside the loop and dominate its header.
#[allow(clippy::too_many_arguments)]
pub fn extract_ray_query_inputs(
    p: &Program,
    idx: &SsaDefUseIndex,
    native: &NativeProgram,
    resources: &Resources,
    candidate: &NaturalBvhLoop,
    t_min: Value,
    instance_mask: Value,
    ray_flags: Value,
) -> Option<(RayQueryInputs, u8)> {
    if candidate.bvh_sites.len() != 1 {
        return None;
    }
    let loop_blocks = candidate.blocks.iter().copied().collect::<HashSet<_>>();
    let (block, instruction) = candidate.bvh_sites[0];
    if !loop_blocks.contains(&block) {
        return None;
    }
    let inst = p.blocks.get(block)?.insts.get(instruction)?;
    let Fields::Image { addr, rsrc, .. } = &inst.fields else {
        return None;
    };
    let wide = match inst.name() {
        "image_bvh_intersect_ray" => false,
        "image_bvh64_intersect_ray" => true,
        _ => return None,
    };
    let Operand::Scalar { code, dwords } = *rsrc else {
        return None;
    };
    // An image BVH resource descriptor is the full four-dword SRV
    // descriptor. A partial SGPR range is not a valid acceleration structure.
    if dwords < 4 {
        return None;
    }
    let descriptor = inst.read(Reg::S(code))?;
    let mut regs = Vec::new();
    for operand in addr {
        if let Operand::Vector { reg, dwords } = *operand {
            regs.extend((0..dwords).map(|offset| Reg::V(reg + offset)));
        } else {
            return None;
        }
    }
    if regs.len() != if wide { 12 } else { 11 } {
        return None;
    }
    let base = 1 + usize::from(wide);
    let read = |index: usize| inst.read(regs[index]);
    let t_max = read(base)?;
    let origin = [read(base + 1)?, read(base + 2)?, read(base + 3)?];
    let direction = [read(base + 4)?, read(base + 5)?, read(base + 6)?];
    let inputs = [
        descriptor,
        origin[0],
        origin[1],
        origin[2],
        direction[0],
        direction[1],
        direction[2],
        t_min,
        t_max,
        instance_mask,
        ray_flags,
    ];
    if inputs.iter().any(|&value| {
        !dominates_loop_header(value, candidate, p, idx)
    }) {
        return None;
    }
    let root_param_slot = resolve_bvh_root_param(descriptor, idx, p, native, resources)?;
    Some((
        RayQueryInputs {
            descriptor,
            origin,
            t_min,
            direction,
            t_max,
            instance_mask,
            ray_flags,
        },
        root_param_slot,
    ))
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
    use crate::gfx10::{Encoding, Instruction};
    use crate::ir::{Block, Exit, Inst, Phi};
    use crate::native::{ComputeIo, HwStage, RootParam, StageIo, UsedResource};

    fn native() -> NativeProgram {
        NativeProgram {
            stage: HwStage::Cs, wave64: false, vgprs: 32,
            layout: vec![RootParam { root: RootType::Table, table_offset_dwords: 4, sgprs: 1, base_register: 0, user_data: 4, slot: 3 }],
            used: vec![UsedResource { kind: ResourceType::Srv, root: RootType::Table, table_offset_dwords: 4, lower_bound: 0, stride: 1, dwords: 4, user_data: 4, slot: 3 }],
            io: StageIo::Cs(ComputeIo { rsrc2: 0, threads: [1, 1, 1] }), code: vec![],
        }
    }
    fn bvh_inst() -> Inst {
        let mut reads = vec![(Reg::S(10), Value(10))];
        for r in 0..11u8 { reads.push((Reg::V(r), Value(20 + u32::from(r)))); }
        Inst {
            machine: Instruction::new(0, Encoding::Mimg, 0x0e6, vec![]),
            fields: Fields::Image {
                data: Operand::Vector { reg: 30, dwords: 4 },
                addr: vec![Operand::Vector { reg: 0, dwords: 11 }],
                rsrc: Operand::Scalar { code: 10, dwords: 4 }, sampler: None,
                dmask: 0xf, dim: 0, unorm: false, r128: false, a16: false, d16: false,
                tfe: false, lwe: false, cache: Default::default(),
            },
            reads, writes: (0..4).map(|k| (Reg::V(30+k), Value(100+u32::from(k)))).collect(),
        }
    }
    fn program(varying: bool) -> Program {
        let mut blocks = vec![
            Block { offset: 0, preds: vec![], phis: vec![], insts: vec![], exit: Exit::Jump(1) },
            Block { offset: 4, preds: vec![0,2], phis: vec![], insts: vec![], exit: Exit::Jump(2) },
            Block { offset: 8, preds: vec![1], phis: vec![], insts: vec![bvh_inst()], exit: Exit::Branch { taken: 1, not_taken: 3 } },
            Block { offset: 12, preds: vec![2], phis: vec![], insts: vec![], exit: Exit::End },
        ];
        if varying { blocks[2].phis.push(Phi { reg: Reg::V(2), value: Value(22), args: vec![Value(99)] }); }
        let mut inputs = vec![(Reg::S(10), Value(10))];
        for r in 0..11u8 { if !varying || r != 2 { inputs.push((Reg::V(r), Value(20+u32::from(r)))); } }
        if varying { inputs.push((Reg::V(31), Value(99))); }
        inputs.extend([(Reg::S(20), Value(40)), (Reg::S(21), Value(41)), (Reg::S(22), Value(42))]);
        Program { wave64: false, vgprs: 32, blocks, inputs }
    }
    #[test]
    fn natural_loop_detection_validates_entry_dominance_and_exit() {
        let p = program(false); let st = crate::structure::structure(&p).unwrap(); let idx = SsaDefUseIndex::build(&p);
        let loops = find_natural_bvh_loops(&p, &st, &idx);
        assert_eq!(loops.len(), 1);
        assert_eq!((loops[0].entry, loops[0].header, loops[0].exit), (0,1,3));
        assert_eq!(loops[0].blocks, vec![1,2]);
        // Multiple exit edges are valid when they converge on one exit block.
        let mut multi_exit_edges = p.clone();
        multi_exit_edges.blocks[1].exit = Exit::Branch { taken: 2, not_taken: 3 };
        multi_exit_edges.blocks[3].preds = vec![1, 2];
        let st = crate::structure::structure(&multi_exit_edges).unwrap();
        let loops = find_natural_bvh_loops(
            &multi_exit_edges, &st, &SsaDefUseIndex::build(&multi_exit_edges),
        );
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].exit, 3);
    }
    #[test]
    fn extraction_accepts_invariant_inputs_and_rejects_loop_local_origin() {
        let p = program(false); let st = crate::structure::structure(&p).unwrap(); let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        let resources = Resources { params: vec![(Value(10),0,0)], ..Resources::default() };
        let (inputs, slot) = extract_ray_query_inputs(&p,&idx,&native(),&resources,&candidate,Value(40),Value(41),Value(42)).unwrap();
        assert_eq!(inputs.origin,[Value(22),Value(23),Value(24)]);
        assert_eq!(inputs.direction,[Value(25),Value(26),Value(27)]);
        assert_eq!(inputs.t_max,Value(21)); assert_eq!(slot,3);
        let p = program(true); let st = crate::structure::structure(&p).unwrap(); let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p,&st,&idx).remove(0);
        assert!(extract_ray_query_inputs(&p,&idx,&native(),&resources,&candidate,Value(40),Value(41),Value(42)).is_none());
    }
    #[test]
    fn extraction_rejects_explicit_values_without_ssa_provenance() {
        let p = program(false); let st = crate::structure::structure(&p).unwrap(); let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p,&st,&idx).remove(0);
        let resources = Resources { params: vec![(Value(10),0,0)], ..Resources::default() };
        assert!(extract_ray_query_inputs(&p,&idx,&native(),&resources,&candidate,Value(999),Value(41),Value(42)).is_none());
        assert!(extract_ray_query_inputs(&p,&idx,&native(),&resources,&candidate,Value(40),Value(100),Value(42)).is_none());
    }
    #[test]
    fn unreachable_blocks_do_not_poison_reachable_natural_loops() {
        let mut p = program(false);
        p.blocks.push(Block {
            offset: 16,
            preds: vec![],
            phis: vec![],
            insts: vec![],
            exit: Exit::End,
        });
        let mut st = crate::structure::structure(&program(false)).unwrap();
        st.exits.push(crate::structure::LaneExit::End);
        let idx = SsaDefUseIndex::build(&p);
        let loops = find_natural_bvh_loops(&p, &st, &idx);
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].header, 1);
    }

    #[test]
    fn malformed_predecessor_metadata_rejects_candidate() {
        let original = program(false);
        let st = crate::structure::structure(&original).unwrap();
        let mut malformed = original;
        malformed.blocks[2].preds.push(3);
        let idx = SsaDefUseIndex::build(&malformed);
        assert!(find_natural_bvh_loops(&malformed, &st, &idx).is_empty());
    }

    #[test]
    fn irreducible_multi_entry_cycle_is_not_reported_as_a_natural_loop() {
        let original = program(false);
        let mut st = crate::structure::structure(&original).unwrap();
        let mut p = original;
        p.blocks[0].exit = Exit::Branch { taken: 1, not_taken: 4 };
        p.blocks[1].preds = vec![0, 2];
        p.blocks[2].preds = vec![1, 4];
        p.blocks.push(Block {
            offset: 16,
            preds: vec![0],
            phis: vec![],
            insts: vec![],
            exit: Exit::Jump(2),
        });
        st.exits[0] = crate::structure::LaneExit::Branch { when: crate::structure::Bool::TRUE, taken: 1, not_taken: 4 };
        st.exits.push(crate::structure::LaneExit::Jump(2));
        let idx = SsaDefUseIndex::build(&p);
        assert!(find_natural_bvh_loops(&p, &st, &idx).is_empty());
    }

    #[test]
    fn nested_natural_loops_are_discovered_independently() {
        let inputs = program(false).inputs;
        let p = Program {
            wave64: false,
            vgprs: 32,
            inputs,
            blocks: vec![
                Block { offset: 0, preds: vec![], phis: vec![], insts: vec![], exit: Exit::Jump(1) },
                Block { offset: 4, preds: vec![0, 5], phis: vec![], insts: vec![], exit: Exit::Jump(2) },
                Block { offset: 8, preds: vec![1], phis: vec![], insts: vec![], exit: Exit::Jump(3) },
                Block { offset: 12, preds: vec![2, 4], phis: vec![], insts: vec![], exit: Exit::Jump(4) },
                Block { offset: 16, preds: vec![3], phis: vec![], insts: vec![bvh_inst()], exit: Exit::Branch { taken: 3, not_taken: 5 } },
                Block { offset: 20, preds: vec![4], phis: vec![], insts: vec![], exit: Exit::Branch { taken: 1, not_taken: 6 } },
                Block { offset: 24, preds: vec![5], phis: vec![], insts: vec![], exit: Exit::End },
            ],
        };
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let loops = find_natural_bvh_loops(&p, &st, &idx);
        assert_eq!(loops.iter().map(|candidate| candidate.header).collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(loops[0].exit, 6);
        assert_eq!(loops[1].exit, 5);
    }

    #[test]
    fn multiple_distinct_exit_targets_are_rejected() {
        let mut p = program(false);
        p.blocks[1].exit = Exit::Branch { taken: 2, not_taken: 4 };
        p.blocks[1].preds = vec![0, 2, 4];
        p.blocks[2].exit = Exit::Branch { taken: 1, not_taken: 3 };
        p.blocks[3].preds = vec![2];
        p.blocks.push(Block {
            offset: 16,
            preds: vec![1],
            phis: vec![],
            insts: vec![],
            exit: Exit::Jump(5),
        });
        p.blocks.push(Block {
            offset: 20,
            preds: vec![4],
            phis: vec![],
            insts: vec![],
            exit: Exit::End,
        });
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        assert!(find_natural_bvh_loops(&p, &st, &idx).is_empty());
    }

    #[test]
    fn bvh64_site_extracts_wide_address_operands() {
        let mut p = program(false);
        let mut wide = bvh_inst();
        wide.machine = Instruction::new(0, Encoding::Mimg, 0x0e7, vec![]);
        wide.fields = Fields::Image {
            data: Operand::Vector { reg: 30, dwords: 4 },
            addr: vec![Operand::Vector { reg: 0, dwords: 12 }],
            rsrc: Operand::Scalar { code: 10, dwords: 4 },
            sampler: None,
            dmask: 0xf,
            dim: 0,
            unorm: false,
            r128: false,
            a16: false,
            d16: false,
            tfe: false,
            lwe: false,
            cache: Default::default(),
        };
        wide.reads.extend([(Reg::V(11), Value(31))]);
        p.blocks[2].insts[0] = wide;
        p.inputs.push((Reg::V(11), Value(31)));
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        let resources = Resources {
            params: vec![(Value(10), 0, 0)],
            ..Resources::default()
        };
        let (inputs, _) = extract_ray_query_inputs(
            &p, &idx, &native(), &resources, &candidate,
            Value(40), Value(41), Value(42),
        ).unwrap();
        assert_eq!(inputs.t_max, Value(22));
        assert_eq!(inputs.origin, [Value(23), Value(24), Value(25)]);
        assert_eq!(inputs.direction, [Value(26), Value(27), Value(28)]);
    }

    #[test]
    fn invalid_bvh_site_poison_rejects_candidate_even_after_valid_site() {
        let mut p = program(false);
        let mut invalid = bvh_inst();
        invalid.reads[1].1 = Value(9999);
        p.blocks[2].insts.push(invalid);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        assert!(find_natural_bvh_loops(&p, &st, &idx).is_empty());
    }

    #[test]
    fn input_definition_outside_loop_must_dominate_header() {
        let mut p = program(false);
        let mut outside = bvh_inst();
        outside.writes = vec![(Reg::S(30), Value(500))];
        p.blocks[3].insts.push(outside);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        let resources = Resources {
            params: vec![(Value(10), 0, 0)],
            ..Resources::default()
        };
        assert!(extract_ray_query_inputs(
            &p, &idx, &native(), &resources, &candidate,
            Value(500), Value(41), Value(42),
        ).is_none());
    }

    #[test]
    fn multiple_latches_and_exit_edges_to_one_block_are_supported() {
        let mut p = program(false);
        p.blocks[1].exit = Exit::Branch { taken: 2, not_taken: 4 };
        p.blocks[1].preds = vec![0, 2, 4];
        p.blocks[2].exit = Exit::Branch { taken: 1, not_taken: 3 };
        p.blocks[3].preds = vec![2, 4];
        p.blocks.push(Block {
            offset: 16,
            preds: vec![1],
            phis: vec![],
            insts: vec![bvh_inst()],
            exit: Exit::Branch { taken: 1, not_taken: 3 },
        });
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let loops = find_natural_bvh_loops(&p, &st, &idx);
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].header, 1);
        assert_eq!(loops[0].exit, 3);
        assert_eq!(loops[0].blocks, vec![1, 2, 4]);
        assert_eq!(loops[0].bvh_sites.len(), 2);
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
        assert_eq!(resolve_bvh_root_param(Value(1),&idx,&p,&native,&resources),Some(3));
        native.layout[0].root = RootType::Constants;
        assert_eq!(resolve_bvh_root_param(Value(1),&idx,&p,&native,&resources),None);
    }

    #[test]
    fn backward_slice_follows_bvh_operands_and_exit_phi_liveouts() {
        let mut p = program(false);
        p.blocks[3].phis.push(Phi {
            reg: Reg::V(30),
            value: Value(200),
            args: vec![Value(100)],
        });
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        let roots = loop_exit_liveins(&p, &idx, &candidate).unwrap();
        assert_eq!(roots, vec![Value(100)]);
        let slice = backward_slice(roots, &p, &idx).unwrap();
        assert!(slice.values.contains(&Value(100)));
        assert!(slice.values.contains(&Value(10)));
        assert!(slice.values.contains(&Value(20)));
        assert!(slice.external_inputs.contains(&Value(10)));
        assert!(slice.external_inputs.contains(&Value(20)));
        assert!(slice.definitions.contains(&(2, SsaDefSource::Inst { index: 0 })));
        assert!(loop_has_only_proven_pure_instructions(&p, &candidate));
    }

    #[test]
    fn backward_slice_rejects_unknown_values_and_malformed_exit_phis() {
        let p = program(false);
        let idx = SsaDefUseIndex::build(&p);
        assert!(backward_slice([Value(999_999)], &p, &idx).is_none());
        let mut malformed = p.clone();
        malformed.blocks[3].phis.push(Phi {
            reg: Reg::V(30),
            value: Value(200),
            args: vec![],
        });
        let st = crate::structure::structure(&malformed).unwrap();
        let idx = SsaDefUseIndex::build(&malformed);
        let candidate = find_natural_bvh_loops(&malformed, &st, &idx).remove(0);
        assert!(loop_exit_liveins(&malformed, &idx, &candidate).is_none());
    }

    #[test]
    fn containment_accepts_exit_liveout_and_rejects_escaping_use() {
        let mut p = program(false);
        p.blocks[3].phis.push(Phi {
            reg: Reg::V(30),
            value: Value(200),
            args: vec![Value(100)],
        });
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        let roots = loop_exit_liveins(&p, &idx, &candidate).unwrap();
        let slice = backward_slice(roots, &p, &idx).unwrap();
        assert!(validate_loop_state_containment(&p, &idx, &candidate, &slice));

        let mut leaking = p;
        leaking.blocks[3].exit = Exit::Jump(4);
        leaking.blocks.push(Block {
            offset: 16,
            preds: vec![3],
            phis: vec![],
            insts: vec![],
            exit: Exit::End,
        });
        let mut consumer = bvh_inst();
        consumer.reads = vec![(Reg::V(0), Value(100))];
        consumer.writes.clear();
        leaking.blocks[4].insts.push(consumer);
        let st = crate::structure::structure(&leaking).unwrap();
        let idx = SsaDefUseIndex::build(&leaking);
        let candidate = find_natural_bvh_loops(&leaking, &st, &idx).remove(0);
        let roots = loop_exit_liveins(&leaking, &idx, &candidate).unwrap();
        let slice = backward_slice(roots, &leaking, &idx).unwrap();
        assert!(!validate_loop_state_containment(&leaking, &idx, &candidate, &slice));
    }

    #[test]
    fn containment_rejects_external_memory_side_effects() {
        let mut p = program(false);
        let mut store = bvh_inst();
        store.machine = Instruction::new(4, Encoding::Mimg, 0x008, vec![]);
        store.writes.clear();
        p.blocks[2].insts.push(store);
        let st = crate::structure::structure(&p).unwrap();
        let idx = SsaDefUseIndex::build(&p);
        let candidate = find_natural_bvh_loops(&p, &st, &idx).remove(0);
        let roots = loop_exit_liveins(&p, &idx, &candidate).unwrap();
        let slice = backward_slice(roots, &p, &idx).unwrap();
        assert!(!validate_loop_state_containment(&p, &idx, &candidate, &slice));
    }

}
