//! Host pipelines for title pipelines (decision 0007, step 3): the
//! title's graphics state with the translated shaders, under a root
//! signature of our own that the translated shaders' bindings define
//! (`victory_shader::emit`): per stage one block of root constants for the
//! user data, root views for the title's root views, static samplers for
//! the immediate samplers, and directly indexed heaps.

use std::ffi::{CStr, CString};
use std::sync::Arc;

use victory_shader::emit::{ROOT_CBV_SPACE, SAMPLER_SPACE, USER_DATA_SPACE};
use windows::Win32::Graphics::Direct3D::{Fxc::D3DCompile, ID3DBlob, ID3DInclude};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use super::{Shader, Translated};
use crate::host::host;

#[cfg(feature = "diagnostics")]
thread_local! {
    /// The terminal reason this worker's last host pipeline build was refused.
    static LAST_FAILURE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "diagnostics")]
#[allow(dead_code)]
pub(crate) fn clear_failure() {
    LAST_FAILURE.with(|failure| *failure.borrow_mut() = None);
}

#[cfg(feature = "diagnostics")]
#[allow(dead_code)]
pub(crate) fn take_failure() -> Option<String> {
    LAST_FAILURE.with(|failure| failure.borrow_mut().take())
}

#[cfg(feature = "diagnostics")]
fn note_failure(reason: impl Into<String>) {
    LAST_FAILURE.with(|failure| *failure.borrow_mut() = Some(reason.into()));
}

/// A stream's graphics state, owned (the title's stream lives only for the
/// creation call). Subobjects the stream leaves out keep D3D12's defaults.
pub(crate) struct GraphicsState {
    pub(super) blend: D3D12_BLEND_DESC,
    pub(super) sample_mask: u32,
    pub(super) rasterizer: D3D12_RASTERIZER_DESC,
    pub(super) depth: D3D12_DEPTH_STENCIL_DESC,
    pub(super) depth_bounds: bool,
    /// Input elements, their names pointing into `names`.
    pub(super) inputs: Vec<D3D12_INPUT_ELEMENT_DESC>,
    pub(super) names: Vec<CString>,
    pub(super) strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE,
    pub(crate) topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE,
    pub(crate) targets: D3D12_RT_FORMAT_ARRAY,
    pub(super) depth_format: DXGI_FORMAT,
    pub(super) samples: DXGI_SAMPLE_DESC,
}

impl Default for GraphicsState {
    fn default() -> Self {
        let target = D3D12_RENDER_TARGET_BLEND_DESC {
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_ZERO,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_ZERO,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let keep = D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        };
        GraphicsState {
            blend: D3D12_BLEND_DESC {
                RenderTarget: [target; 8],
                ..Default::default()
            },
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_BACK,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            depth: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D12_COMPARISON_FUNC_LESS,
                StencilReadMask: 0xff,
                StencilWriteMask: 0xff,
                FrontFace: keep,
                BackFace: keep,
                ..Default::default()
            },
            depth_bounds: false,
            inputs: Vec::new(),
            names: Vec::new(),
            strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE_DISABLED,
            topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE_UNDEFINED,
            targets: D3D12_RT_FORMAT_ARRAY::default(),
            depth_format: DXGI_FORMAT_UNKNOWN,
            samples: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
        }
    }
}

/// Integer render target formats: D3D12 cannot blend into them.
fn integer_format(f: DXGI_FORMAT) -> bool {
    matches!(
        f,
        DXGI_FORMAT_R32G32B32A32_UINT
            | DXGI_FORMAT_R32G32B32A32_SINT
            | DXGI_FORMAT_R32G32B32_UINT
            | DXGI_FORMAT_R32G32B32_SINT
            | DXGI_FORMAT_R16G16B16A16_UINT
            | DXGI_FORMAT_R16G16B16A16_SINT
            | DXGI_FORMAT_R32G32_UINT
            | DXGI_FORMAT_R32G32_SINT
            | DXGI_FORMAT_R10G10B10A2_UINT
            | DXGI_FORMAT_R8G8B8A8_UINT
            | DXGI_FORMAT_R8G8B8A8_SINT
            | DXGI_FORMAT_R16G16_UINT
            | DXGI_FORMAT_R16G16_SINT
            | DXGI_FORMAT_R32_UINT
            | DXGI_FORMAT_R32_SINT
            | DXGI_FORMAT_R8G8_UINT
            | DXGI_FORMAT_R8G8_SINT
            | DXGI_FORMAT_R16_UINT
            | DXGI_FORMAT_R16_SINT
            | DXGI_FORMAT_R8_UINT
            | DXGI_FORMAT_R8_SINT
    )
}

/// The title's blend state as the host takes it: blending off on integer
/// render targets. The console ignores blending there, and titles leave it
/// on (the world sets it on an `R8_UINT` target), but D3D12 does not allow
/// it: vkd3d-proton refuses such a pipeline with `E_INVALIDARG` ("using
/// integer format is not supported"), and its draws are lost. With one
/// description for every target, each target gets its own copy so the
/// others keep theirs.
fn host_blend(blend: &D3D12_BLEND_DESC, targets: &D3D12_RT_FORMAT_ARRAY) -> D3D12_BLEND_DESC {
    let count = (targets.NumRenderTargets as usize).min(8);
    let per_target = blend.IndependentBlendEnable.as_bool();
    let blends = |i: usize| {
        blend.RenderTarget[if per_target { i } else { 0 }]
            .BlendEnable
            .as_bool()
    };
    if !(0..count).any(|i| integer_format(targets.RTFormats[i]) && blends(i)) {
        return *blend;
    }
    let mut host = *blend;
    if !per_target {
        host.IndependentBlendEnable = true.into();
        host.RenderTarget = [blend.RenderTarget[0]; 8];
    }
    for i in 0..count {
        if integer_format(targets.RTFormats[i]) {
            host.RenderTarget[i].BlendEnable = false.into();
        }
    }
    host
}

impl GraphicsState {
    /// Clone graphics state while repairing the input-element semantic-name
    /// pointers, which otherwise would still point into the base pipeline's
    /// CString allocations.
    pub(crate) fn derived_copy(&self) -> Self {
        let names = self.names.clone();
        let mut inputs = self.inputs.clone();
        for (input, name) in inputs.iter_mut().zip(&names) {
            input.SemanticName = PCSTR(name.as_ptr().cast());
        }
        Self {
            blend: self.blend,
            sample_mask: self.sample_mask,
            rasterizer: self.rasterizer,
            depth: self.depth,
            depth_bounds: self.depth_bounds,
            inputs,
            names,
            strip_cut: self.strip_cut,
            topology: self.topology,
            targets: self.targets,
            depth_format: self.depth_format,
            samples: self.samples,
        }
    }

    /// Apply one Xbox slot-55 record to a copy of the base graphics state.
    /// The caller supplies the 0x148-byte payload after the record's tag.
    pub(crate) fn apply_derived_patch(&mut self, tag: u32, payload: &[u8]) -> bool {
        const DEPTH_SIZE: usize = 0x34;
        const RASTER_SIZE: usize = 0x2c;
        const BLEND_SIZE: usize = 0x148;
        // All record payloads are unaligned in the Xbox record. Read POD
        // descriptors unaligned rather than forming aligned references.
        unsafe {
            match tag {
                // A pipeline stream may omit any of these subobjects. In that
                // case GraphicsState already contains the effective D3D12
                // default, and a derived record is still allowed to override
                // that state. Requiring the base stream to have explicitly
                // supplied the subobject incorrectly rejects valid derived
                // pipelines (notably depth-state tag 0).
                0 if payload.len() >= DEPTH_SIZE => {
                    self.depth = payload.as_ptr().cast::<D3D12_DEPTH_STENCIL_DESC>().read_unaligned();
                    // Depth-bounds is a separate extension and remains as
                    // supplied by the base stream.
                    true
                }
                1 if payload.len() >= RASTER_SIZE => {
                    self.rasterizer = payload.as_ptr().cast::<D3D12_RASTERIZER_DESC>().read_unaligned();
                    true
                }
                2 if payload.len() >= BLEND_SIZE => {
                    self.blend = payload.as_ptr().cast::<D3D12_BLEND_DESC>().read_unaligned();
                    true
                }
                3 if payload.len() >= 4 => {
                    self.sample_mask = payload.as_ptr().cast::<u32>().read_unaligned();
                    true
                }
                5 if payload.len() > 0x11 => {
                    self.depth.StencilReadMask = payload[0x10];
                    self.depth.StencilWriteMask = payload[0x11];
                    true
                }
                _ => false,
            }
        }
    }

    /// Whether the draws are a pass over the screen: no vertex input, no
    /// depth or stencil, a target. Such passes fill tables once; their shaders
    /// are few. (After Belobug/VIctory-Belobug-AMD 18e57db8.)
    pub(crate) fn screen_pass(&self) -> bool {
        self.inputs.is_empty()
            && (self.depth_format == DXGI_FORMAT_UNKNOWN
                || !self.depth.DepthEnable.as_bool() && !self.depth.StencilEnable.as_bool())
            && self.targets.NumRenderTargets > 0
            && self.topology == D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
    }

    /// Takes in one subobject of a stream: its type, then its data at +4
    /// (+8 for those holding pointers).
    ///
    /// # Safety
    /// `at` points at a whole subobject of type `kind`.
    pub(crate) unsafe fn read(&mut self, kind: u32, at: *const u8) {
        // SAFETY: the caller passes a whole subobject.
        unsafe {
            let data = at.add(4);
            match kind {
                8 => {
                    self.blend = data.cast::<D3D12_BLEND_DESC>().read_unaligned();
                }
                9 => {
                    self.sample_mask = data.cast::<u32>().read_unaligned();
                }
                10 => {
                    self.rasterizer = data.cast::<D3D12_RASTERIZER_DESC>().read_unaligned();
                }
                11 => {
                    self.depth = data.cast::<D3D12_DEPTH_STENCIL_DESC>().read_unaligned();
                    self.depth_bounds = false;
                }
                21 => {
                    let d = data.cast::<D3D12_DEPTH_STENCIL_DESC1>().read_unaligned();
                    self.depth_bounds = d.DepthBoundsTestEnable.as_bool();
                    self.depth = D3D12_DEPTH_STENCIL_DESC {
                        DepthEnable: d.DepthEnable,
                        DepthWriteMask: d.DepthWriteMask,
                        DepthFunc: d.DepthFunc,
                        StencilEnable: d.StencilEnable,
                        StencilReadMask: d.StencilReadMask,
                        StencilWriteMask: d.StencilWriteMask,
                        FrontFace: d.FrontFace,
                        BackFace: d.BackFace,
                    };
                }
                12 => {
                    let layout = at.add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().read_unaligned();
                    if layout.pInputElementDescs.is_null() {
                        return;
                    }
                    let elements = std::slice::from_raw_parts(
                        layout.pInputElementDescs,
                        layout.NumElements as usize,
                    );
                    self.names = elements
                        .iter()
                        .map(|e| CStr::from_ptr(e.SemanticName.0.cast()).to_owned())
                        .collect();
                    self.inputs = elements
                        .iter()
                        .zip(&self.names)
                        .map(|(e, name)| D3D12_INPUT_ELEMENT_DESC {
                            SemanticName: PCSTR(name.as_ptr().cast()),
                            Format: DXGI_FORMAT(
                                crate::resource::pc_format(e.Format.0 as u32) as i32
                            ),
                            ..*e
                        })
                        .collect();
                }
                13 => {
                    self.strip_cut =
                        D3D12_INDEX_BUFFER_STRIP_CUT_VALUE(data.cast::<i32>().read_unaligned())
                }
                14 => {
                    self.topology =
                        D3D12_PRIMITIVE_TOPOLOGY_TYPE(data.cast::<i32>().read_unaligned())
                }
                15 => {
                    self.targets = data.cast::<D3D12_RT_FORMAT_ARRAY>().read_unaligned();
                    for f in &mut self.targets.RTFormats {
                        f.0 = crate::resource::target_format(crate::resource::pc_format(
                            f.0 as u32,
                        )) as i32;
                    }
                }
                16 => {
                    let f = data.cast::<u32>().read_unaligned();
                    self.depth_format = DXGI_FORMAT(crate::resource::pc_format(f) as i32);
                }
                17 => self.samples = data.cast::<DXGI_SAMPLE_DESC>().read_unaligned(),
                _ => {}
            }
        }
    }

    /// Everything the state holds, as text: part of a pipeline's name in
    /// the library and of the key a title pipeline is started early by.
    pub(crate) fn describe(&self) -> String {
        let inputs: Vec<String> = self
            .inputs
            .iter()
            .zip(&self.names)
            .map(|(e, name)| {
                format!(
                    "{name:?} {} {} {} {} {} {}",
                    e.SemanticIndex, e.Format.0, e.InputSlot, e.AlignedByteOffset, e.InputSlotClass.0, e.InstanceDataStepRate
                )
            })
            .collect();
        let bounds = if self.depth_bounds {
            " depth-bounds"
        } else {
            ""
        };
        format!(
            "{:?} {} {:?} {:?}{bounds} {inputs:?} {} {} {:?} {} {:?}",
            self.blend,
            self.sample_mask,
            self.rasterizer,
            self.depth,
            self.strip_cut.0,
            self.topology.0,
            self.targets,
            self.depth_format.0,
            self.samples
        )
    }

    fn depth1(&self) -> D3D12_DEPTH_STENCIL_DESC1 {
        let d = &self.depth;
        D3D12_DEPTH_STENCIL_DESC1 {
            DepthEnable: d.DepthEnable,
            DepthWriteMask: d.DepthWriteMask,
            DepthFunc: d.DepthFunc,
            StencilEnable: d.StencilEnable,
            StencilReadMask: d.StencilReadMask,
            StencilWriteMask: d.StencilWriteMask,
            FrontFace: d.FrontFace,
            BackFace: d.BackFace,
            DepthBoundsTestEnable: self.depth_bounds.into(),
        }
    }

    /// The vertex buffer slots the input layout reads.
    fn slots(&self) -> u32 {
        self.inputs
            .iter()
            .fold(0, |m, e| m | 1 << e.InputSlot.min(31))
    }

    /// The input elements with their byte offsets worked out.
    fn elements(&self) -> Vec<Input> {
        let mut next = [0u32; 32];
        self.inputs
            .iter()
            .map(|e| {
                let slot = e.InputSlot.min(31) as usize;
                let format = e.Format.0 as u32;
                let bytes = crate::resource::element(format).map_or(0, |(b, _)| b as u32);
                // An appended element starts at the next multiple of
                // min(4, its size) after the previous one, where D3D12 (and
                // vkd3d) place it; the host pipeline gets the title's
                // descriptions, so the offsets read here must match.
                let offset = if e.AlignedByteOffset == D3D12_APPEND_ALIGNED_ELEMENT {
                    next[slot]
                        .checked_next_multiple_of(bytes.clamp(1, 4))
                        .unwrap_or(u32::MAX)
                } else {
                    e.AlignedByteOffset
                };
                next[slot] = offset.saturating_add(bytes);
                Input {
                    slot: slot as u32,
                    offset,
                    format,
                    per_instance: e.InputSlotClass == D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                }
            })
            .collect()
    }
}

/// One input element: vertex buffer slot, byte offset, format.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Input {
    pub(crate) slot: u32,
    pub(crate) offset: u32,
    pub(crate) format: u32,
    pub(crate) per_instance: bool,
}

/// The console's own primitive topology types.
const RECTANGLES: i32 = 19;
const QUADS: i32 = 32;

/// Whether the title's root SRVs are bound as one-view tables of the
/// buffer's host copy, whose reads past its end return zeros, rather than
/// as root descriptors, which have no size: a mesh shader's vertex fetch
/// has no record limit, and a read past the copy reaches whatever the host
/// placed after it (memory it has freed: the device is removed, upstream
/// PR #493). `VICTORY_ROOT_SRV_DIRECT=1` goes back to root descriptors.
pub(crate) fn bounded_root_srvs() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ROOT_SRV_DIRECT").is_none())
}

/// One stage of a host pipeline and where its bindings go.
pub(crate) struct Stage {
    pub(crate) shader: Arc<Shader>,
    /// Exact emitted host shader whose resource layout this stage binds.
    /// Keep it beside the binding map: SWRT and HWRT can have different
    /// root resources even when they originate from the same title shader.
    pub(crate) host: victory_shader::emit::HostShader,
    /// The root parameter of its user data, and its size in dwords.
    pub(crate) user_data: Option<(u32, u32)>,
    /// Root parameters of its root views: (title root parameter, ours).
    pub(crate) root_cbvs: Vec<(u8, u32)>,
    pub(crate) root_srvs: Vec<(u8, u32)>,
    /// RTAS bindings: (title root parameter, dword offset in its table, ours).
    pub(crate) root_rtases: Vec<(u8, u32, u32)>,
    /// Root UAVs: one-view tables like the SRVs (or root descriptors with
    /// `VICTORY_ROOT_SRV_DIRECT=1`).
    pub(crate) root_uavs: Vec<(u8, u32)>,
}

impl Stage {
    /// Non-host translation metadata (resource tables, write behaviour,
    /// thread-group dimensions) shared by both variants.
    pub(crate) fn translated(&self) -> &Translated {
        self.shader
            .translated()
            .expect("host pipelines are made from translated shaders")
    }

}

/// Root signature, PSO and per-stage root-parameter maps form one
/// inseparable binding variant.
pub(crate) struct VariantPipeline {
    pub(crate) root: ID3D12RootSignature,
    pub(crate) pso: ID3D12PipelineState,
    pub(crate) stages: Vec<Stage>,
}

/// Build a complete variant from its paired per-stage HostShader records.
/// Root bindings and PSO bytecode must always come from the same record.
struct VariantPipelineConfig<'a> {
    shaders: &'a [Arc<Shader>],
    compute: bool,
    graphics: Option<&'a GraphicsState>,
    depth_bounds: bool,
    aniso_point_mip_supported: bool,
    hwrt: bool,
}

/// Build a complete variant from its paired per-stage HostShader records.
/// Root bindings and PSO bytecode must always come from the same record.
fn build_variant_pipeline(
    device: &ID3D12Device,
    stages: &[(&Arc<Shader>, D3D12_SHADER_VISIBILITY)],
    config: VariantPipelineConfig<'_>,
) -> windows::core::Result<VariantPipeline> {
    let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
    let mut ranges: Vec<Box<D3D12_DESCRIPTOR_RANGE1>> = Vec::new();
    let mut rtas_params = std::collections::HashMap::<u8, (u32, u32)>::new();
    let mut samplers = Vec::new();
    let mut bound = Vec::with_capacity(stages.len());

    for (shader, visibility) in stages {
        let translated = shader.translated().expect("translated stages checked before variant build");
        let selected = if config.hwrt {
            translated.variants.hwrt.as_ref().unwrap_or(&translated.variants.swrt)
        } else {
            &translated.variants.swrt
        };
        let mut stage = Stage {
            shader: (*shader).clone(),
            host: selected.clone(),
            user_data: None,
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_rtases: Vec::new(),
            root_uavs: Vec::new(),
        };
        let t = &stage.host;
        let dwords = t.user_data_dwords();
        if dwords > 0 {
            stage.user_data = Some((params.len() as u32, dwords));
            params.push(D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: USER_DATA_SPACE,
                        Num32BitValues: dwords,
                    },
                },
                ShaderVisibility: *visibility,
            });
        }
        for (slots, kind, out) in [
            (&t.root_cbvs, D3D12_ROOT_PARAMETER_TYPE_CBV, &mut stage.root_cbvs),
            (&t.root_srvs, D3D12_ROOT_PARAMETER_TYPE_SRV, &mut stage.root_srvs),
            (&t.root_uavs, D3D12_ROOT_PARAMETER_TYPE_UAV, &mut stage.root_uavs),
        ] {
            for &slot in slots {
                let uav = kind == D3D12_ROOT_PARAMETER_TYPE_UAV;
                let ours = if uav {
                    slot == victory_shader::emit::SLOT_FAULTS
                } else {
                    slot == victory_shader::emit::SLOT_STRIDES
                        || slot == victory_shader::emit::SLOT_MEMORY
                };
                if (uav || kind == D3D12_ROOT_PARAMETER_TYPE_SRV)
                    && !ours
                    && bounded_root_srvs()
                {
                    ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                        RangeType: if uav { D3D12_DESCRIPTOR_RANGE_TYPE_UAV } else { D3D12_DESCRIPTOR_RANGE_TYPE_SRV },
                        NumDescriptors: 1,
                        BaseShaderRegister: u32::from(slot),
                        RegisterSpace: ROOT_CBV_SPACE,
                        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                            | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                        OffsetInDescriptorsFromTableStart: 0,
                    }));
                    let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last().unwrap();
                    out.push((slot, params.len() as u32));
                    params.push(D3D12_ROOT_PARAMETER1 {
                        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                        Anonymous: D3D12_ROOT_PARAMETER1_0 {
                            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                                NumDescriptorRanges: 1,
                                pDescriptorRanges: range,
                            },
                        },
                        ShaderVisibility: *visibility,
                    });
                    continue;
                }
                out.push((slot, params.len() as u32));
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: kind,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                            ShaderRegister: u32::from(slot),
                            RegisterSpace: ROOT_CBV_SPACE,
                            Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                        },
                    },
                    ShaderVisibility: *visibility,
                });
            }
        }
        for rtas in &t.root_rtases {
            let slot = rtas.slot;
            let table_offset_dwords = rtas.table_offset_dwords;
            let param = if let Some(&(previous_offset, param)) = rtas_params.get(&slot) {
                debug_assert_eq!(previous_offset, table_offset_dwords);
                param
            } else {
                ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                    NumDescriptors: 1,
                    BaseShaderRegister: u32::from(slot),
                    RegisterSpace: ROOT_CBV_SPACE,
                    Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                        | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                    OffsetInDescriptorsFromTableStart: 0,
                }));
                let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last().unwrap();
                let param = params.len() as u32;
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: range,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                });
                rtas_params.insert(slot, (table_offset_dwords, param));
                param
            };
            stage.root_rtases.push((slot, table_offset_dwords, param));
        }
        for (n, sampler) in t.static_samplers.iter().enumerate() {
            samplers.push(D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER(sampler.filter_for_host(config.aniso_point_mip_supported) as i32),
                AddressU: D3D12_TEXTURE_ADDRESS_MODE(sampler.address[0] as i32),
                AddressV: D3D12_TEXTURE_ADDRESS_MODE(sampler.address[1] as i32),
                AddressW: D3D12_TEXTURE_ADDRESS_MODE(sampler.address[2] as i32),
                MipLODBias: sampler.mip_lod_bias,
                MaxAnisotropy: sampler.max_anisotropy,
                ComparisonFunc: D3D12_COMPARISON_FUNC(sampler.comparison as i32),
                BorderColor: D3D12_STATIC_BORDER_COLOR(sampler.border as i32),
                MinLOD: sampler.min_lod,
                MaxLOD: sampler.max_lod,
                ShaderRegister: n as u32,
                RegisterSpace: SAMPLER_SPACE,
                ShaderVisibility: *visibility,
            });
        }
        bound.push(stage);
    }

    // RTAS descriptor tables are ordinary SRV ranges; they do not preclude
    // the directly-indexed heaps required by shaders using ResourceDescriptorHeap.
    let (root, root_blob) = root_signature_with_indexing(device, &params, &samplers, config.compute, true)?;
    let bytecode = |index: usize| -> D3D12_SHADER_BYTECODE {
        let Some(stage) = bound.get(index) else { return D3D12_SHADER_BYTECODE::default() };
        D3D12_SHADER_BYTECODE {
            pShaderBytecode: stage.host.dxil.as_ptr().cast(),
            BytecodeLength: stage.host.dxil.len(),
        }
    };
    let pso = if config.compute {
        let cs = bytecode(0);
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: cs,
            ..Default::default()
        };
        let name = super::library::name("compute", &root_blob, &[&code_bytes(&cs)], "");
        super::library::pipeline(
            &name,
            |library, name| unsafe { library.LoadComputePipeline(name, &desc) },
            || unsafe { device.CreateComputePipelineState(&desc) },
        )?
    } else {
        let g = config.graphics.expect("graphics variant requires graphics state");
        let vs = bytecode(0);
        let ps = bytecode(1);
        let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: vs,
            PS: ps,
            BlendState: host_blend(&g.blend, &g.targets),
            SampleMask: g.sample_mask,
            RasterizerState: g.rasterizer,
            DepthStencilState: g.depth,
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: g.inputs.as_ptr(),
                NumElements: g.inputs.len() as u32,
            },
            IBStripCutValue: g.strip_cut,
            PrimitiveTopologyType: match g.topology.0 {
                RECTANGLES | QUADS => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                _ => g.topology,
            },
            NumRenderTargets: g.targets.NumRenderTargets,
            RTVFormats: g.targets.RTFormats,
            DSVFormat: g.depth_format,
            SampleDesc: g.samples,
            ..Default::default()
        };
        let name = super::library::name(
            "graphics",
            &root_blob,
            &[&code_bytes(&vs), &code_bytes(&ps)],
            &g.describe(),
        );
        if config.depth_bounds {
            graphics_depth_bounds_pipeline(device, &root, &desc, g.depth1(), &name)?
        } else {
            super::library::pipeline(
                &name,
                |library, name| unsafe { library.LoadGraphicsPipeline(name, &desc) },
                || unsafe { device.CreateGraphicsPipelineState(&desc) },
            )?
        }
    };
    let label = format!("{:?}", config.shaders);
    crate::host::name(&pso, || label);
    Ok(VariantPipeline { root, pso, stages: bound })
}

pub(crate) struct HostPipeline {
    /// The always-available software traversal binding variant.
    pub(crate) swrt: VariantPipeline,
    /// Native ray-query variant when any stage has one; other stages retain SWRT.
    pub(crate) hwrt: Option<VariantPipeline>,
    /// A compute pipeline (else graphics).
    pub(crate) compute: bool,
    /// A mesh pipeline (graphics without vertex input).
    pub(crate) mesh: bool,
    /// A diagnostic no-op replacement for a shader that did not translate.
    pub(crate) stub: bool,
    /// The vertex buffer slots it reads (bit per slot).
    pub(crate) slots: u32,
    pub(crate) inputs: Vec<Input>,
    /// Has the geometry stage that completes the console's rectangles
    /// (`victory_shader::emit::rect_list_gs`): its rectangle draws go out
    /// as the title gives them, three vertices a rectangle.
    pub(crate) rects: bool,
    /// Its shaders, for reports of slow submissions.
    pub(crate) name: String,
    /// Its depth, stencil, cull and blend state in short, for the frame
    /// listing (empty for compute).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pub(crate) state: String,
}

/// A native variant is valid only when at least one stage produced an
/// HWRT shader and no stage had a RayQuery that failed the proof or emitter.
fn can_build_hwrt_variant(has_hwrt: bool, blocked: bool) -> bool {
    has_hwrt && !blocked
}

/// One shared root signature cannot bind two different descriptors to the
/// same shader register across stages.
fn root_rtases_compatible<'a>(
    bindings: impl IntoIterator<Item = &'a victory_shader::emit::RootRtAs>,
) -> bool {
    let mut offsets = std::collections::HashMap::new();
    for binding in bindings {
        if offsets
            .insert(binding.slot, binding.table_offset_dwords)
            .is_some_and(|previous| previous != binding.table_offset_dwords)
        {
            return false;
        }
    }
    true
}

fn hwrt_root_bindings_compatible(stages: &[(Arc<Shader>, Stage)]) -> bool {
    let mut bindings = Vec::new();
    let mut ordinary_slots = std::collections::HashSet::new();
    for (shader, _) in stages {
        let Some(translated) = shader.translated() else {
            continue;
        };
        let selected = translated
            .variants
            .hwrt
            .as_ref()
            .unwrap_or(&translated.variants.swrt);
        ordinary_slots.extend(selected.root_cbvs.iter().copied());
        ordinary_slots.extend(selected.root_srvs.iter().copied());
        ordinary_slots.extend(selected.root_uavs.iter().copied());
        ordinary_slots.extend(
            selected.root_indexed_views.iter().map(|view| view.table_slot),
        );
        if let Some(hwrt) = &translated.variants.hwrt {
            if hwrt.root_rtases.is_empty() {
                return false;
            }
            bindings.extend(hwrt.root_rtases.iter());
        }
    }
    if bindings.iter().any(|binding| ordinary_slots.contains(&binding.slot)) {
        return false;
    }
    root_rtases_compatible(bindings)
}

/// Logs a pipeline that gets no host pipeline, once per reason.
fn refuse(reason: &'static str, shaders: &[Arc<Shader>]) -> Option<HostPipeline> {
    #[cfg(feature = "diagnostics")]
    note_failure(reason);
    static SEEN: std::sync::Mutex<Vec<&str>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&reason) {
        seen.push(reason);
        tracing::warn!(?shaders, "no host pipeline: {reason} (logged once)");
    }
    None
}

impl HostPipeline {
    /// A host pipeline for vertex and pixel shaders with the graphics
    /// state `g`, or for one compute shader.
    pub(crate) fn new(shaders: &[Arc<Shader>], g: Option<&GraphicsState>, driver_oom: &mut bool) -> Option<HostPipeline> {
        // For the report when the host device is removed: what this thread
        // has in the library from here on.
        super::library::label(format!("{shaders:?}"));
        let find = |stage| shaders.iter().find(|s| s.stage == stage);
        let compute = match shaders {
            [cs] if cs.stage == "compute" => Some(cs),
            _ => None,
        };
        if compute.is_none()
            && shaders
                .iter()
                .any(|s| !matches!(s.stage, "vertex" | "pixel" | "mesh"))
        {
            return refuse(
                "only vertex, mesh, pixel and compute stages are translated",
                shaders,
            );
        }
        let mesh = find("mesh");
        let stages = if let Some(cs) = compute {
            vec![(cs, D3D12_SHADER_VISIBILITY_ALL)]
        } else {
            let first = match (mesh, find("vertex")) {
                (Some(ms), _) => (ms, D3D12_SHADER_VISIBILITY_MESH),
                (None, Some(vs)) => (vs, D3D12_SHADER_VISIBILITY_VERTEX),
                (None, None) => return refuse("no vertex or mesh shader", shaders),
            };
            let mut stages = vec![first];
            stages.extend(find("pixel").map(|ps| (ps, D3D12_SHADER_VISIBILITY_PIXEL)));
            stages
        };
        let Some(host) = host() else {
            return refuse("the host D3D12 device is unavailable", shaders);
        };
        let missing = {
            let _shaders = crate::timeline::span("pipeline: get translated shaders");
            stages.iter().any(|(shader, _)| shader.translated().is_none())
        };
        if missing {
            if super::stub_pipelines_enabled() {
                return match stub_pipeline(&host.device, shaders, compute.is_some(), mesh.is_some(), g) {
                    Ok(pipeline) => {
                        note_stub_pipeline(shaders);
                        Some(pipeline)
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, ?shaders, "VICTORY_STUB_PIPELINES could not create the no-op fallback");
                        #[cfg(feature = "diagnostics")]
                        note_failure(format!("no-op shader fallback failed: {error}"));
                        None
                    }
                };
            }
            return refuse("one or more translated shaders are missing", shaders);
        }
        if mesh.is_some() && !host.mesh_shaders() {
            return refuse("the host GPU has no mesh shaders (or no shader model 6.6)", shaders);
        }
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS19::default();
        // SAFETY: the feature query writes the structure of the given size.
        // Older runtimes may not recognize OPTIONS19; that means no support.
        let aniso_point_mip_supported = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS19,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
        }
        .is_ok()
            && options.AnisoFilterWithPointMipSupported.as_bool();

        // Compute and ordinary vertex/pixel graphics pipelines share the
        // complete variant builder. Mesh and rectangle-GS pipelines stay on
        // the legacy SWRT-only path below because their special PSO fallback
        // behavior is not interchangeable between variants.
        let ordinary_graphics = compute.is_none()
            && mesh.is_none()
            && g.is_some_and(|state| state.topology.0 != RECTANGLES);
        if compute.is_some() || ordinary_graphics {
            let depth_bounds = if let Some(state) = g {
                if state.depth_bounds && host.depth_bounds() {
                    true
                } else {
                    if state.depth_bounds {
                        static SEEN: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                            tracing::warn!(
                                "a pipeline enables the depth bounds test, which the host GPU does not support: its draws pass at every depth"
                            );
                        }
                    }
                    false
                }
            } else {
                false
            };
            let swrt = match build_variant_pipeline(
                &host.device,
                &stages,
                VariantPipelineConfig {
                    shaders,
                    compute: compute.is_some(),
                    graphics: g,
                    depth_bounds,
                    aniso_point_mip_supported,
                    hwrt: false,
                },
            ) {
                Ok(variant) => variant,
                Err(error) => {
                    *driver_oom |= error.code().0 == 0x8007_000Eu32 as i32;
                    tracing::warn!(error = %error, ?shaders, "host SWRT variant refused");
                    #[cfg(feature = "diagnostics")]
                    note_failure(format!("SWRT root signature or PSO creation failed: {error}"));
                    host.log_messages();
                    return None;
                }
            };
            let has_hwrt = stages.iter().any(|(shader, _)| {
                shader
                    .translated()
                    .is_some_and(|translated| translated.variants.hwrt.is_some())
            });
            let blocked_hwrt = stages.iter().any(|(shader, _)| {
                shader
                    .translated()
                    .is_some_and(|translated| translated.hwrt_blocked)
            });
            let incompatible_rtases = !hwrt_root_bindings_compatible(&stages);
            if incompatible_rtases {
                tracing::debug!("native RayQuery variants use conflicting offsets for one root parameter; retaining SWRT");
            }
            let hwrt = if can_build_hwrt_variant(has_hwrt, blocked_hwrt || incompatible_rtases) {
                match build_variant_pipeline(
                    &host.device,
                    &stages,
                    VariantPipelineConfig {
                        shaders,
                        compute: compute.is_some(),
                        graphics: g,
                        depth_bounds,
                        aniso_point_mip_supported,
                        hwrt: true,
                    },
                ) {
                    Ok(variant) => Some(variant),
                    Err(error) => {
                        *driver_oom |= error.code().0 == 0x8007_000Eu32 as i32;
                        tracing::warn!(error = %error, ?shaders, "host HWRT variant refused; retaining SWRT");
                        None
                    }
                }
            } else {
                None
            };
            let name = format!("{shaders:?}");
            tracing::info!(?shaders, hwrt = hwrt.is_some(), "host pipeline variants");
            return Some(HostPipeline {
                compute: compute.is_some(),
                mesh: false,
                stub: false,
                swrt,
                hwrt,
                name,
                slots: g.map_or(0, GraphicsState::slots),
                inputs: g.map_or_else(Vec::new, GraphicsState::elements),
                rects: false,
                state: g.map_or_else(String::new, GraphicsState::describe),
            });
        }

        // The root signature the translated shaders' bindings define.
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
        // The ranges table parameters point at, alive until the root
        // signature is made.
        let mut ranges: Vec<Box<D3D12_DESCRIPTOR_RANGE1>> = Vec::new();
    let mut rtas_params = std::collections::HashMap::<u8, (u32, u32)>::new();
        let mut samplers = Vec::new();
        let mut bound = Vec::new();
        for &(shader, visibility) in &stages {
            let mut stage = Stage {
                shader: shader.clone(),
                host: shader.translated()?.variants.swrt.clone(),
                user_data: None,
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_rtases: Vec::new(),
                root_uavs: Vec::new(),
            };
            let t = &stage.host;
            let dwords = t.user_data_dwords();
            if dwords > 0 {
                stage.user_data = Some((params.len() as u32, dwords));
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Constants: D3D12_ROOT_CONSTANTS {
                            ShaderRegister: 0,
                            RegisterSpace: USER_DATA_SPACE,
                            Num32BitValues: dwords,
                        },
                    },
                    ShaderVisibility: visibility,
                });
            }
            for (slots, kind, out) in [
                (
                    &t.root_cbvs,
                    D3D12_ROOT_PARAMETER_TYPE_CBV,
                    &mut stage.root_cbvs,
                ),
                (
                    &t.root_srvs,
                    D3D12_ROOT_PARAMETER_TYPE_SRV,
                    &mut stage.root_srvs,
                ),
                (
                    &t.root_uavs,
                    D3D12_ROOT_PARAMETER_TYPE_UAV,
                    &mut stage.root_uavs,
                ),
            ] {
                for &slot in slots {
                    let uav = kind == D3D12_ROOT_PARAMETER_TYPE_UAV;
                    // Ours, not the title's, stay root descriptors: the
                    // table of strides, the directory of title memory by
                    // address and its fault notes.
                    let ours = if uav {
                        slot == victory_shader::emit::SLOT_FAULTS
                    } else {
                        slot == victory_shader::emit::SLOT_STRIDES
                            || slot == victory_shader::emit::SLOT_MEMORY
                    };
                    if (uav || kind == D3D12_ROOT_PARAMETER_TYPE_SRV) && !ours && bounded_root_srvs() {
                        // A one-view table: the view's size bounds the
                        // reads (and a root UAV's writes), which a root
                        // descriptor leaves unbounded.
                        // (Our own table of strides stays a descriptor.)
                        ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                            RangeType: if uav {
                                D3D12_DESCRIPTOR_RANGE_TYPE_UAV
                            } else {
                                D3D12_DESCRIPTOR_RANGE_TYPE_SRV
                            },
                            NumDescriptors: 1,
                            BaseShaderRegister: u32::from(slot),
                            RegisterSpace: ROOT_CBV_SPACE,
                            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                                | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                            OffsetInDescriptorsFromTableStart: 0,
                        }));
                        let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last()?;
                        out.push((slot, params.len() as u32));
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                                    NumDescriptorRanges: 1,
                                    pDescriptorRanges: range,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                        continue;
                    }
                    out.push((slot, params.len() as u32));
                    params.push(D3D12_ROOT_PARAMETER1 {
                        ParameterType: kind,
                        Anonymous: D3D12_ROOT_PARAMETER1_0 {
                            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                ShaderRegister: u32::from(slot),
                                RegisterSpace: ROOT_CBV_SPACE,
                                Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                            },
                        },
                        ShaderVisibility: visibility,
                    });
                }
            }
            // RTAS SRVs are always descriptor-table resources. A root
            // descriptor table is required for a t# acceleration-structure
            // SRV even when ordinary root SRVs use direct GPUVA descriptors.
            for rtas in &t.root_rtases {
                let slot = rtas.slot;
                let table_offset_dwords = rtas.table_offset_dwords;
                let param = if let Some(&(previous_offset, param)) = rtas_params.get(&slot) {
                    debug_assert_eq!(previous_offset, table_offset_dwords);
                    param
                } else {
                    ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                        NumDescriptors: 1,
                        BaseShaderRegister: u32::from(slot),
                        RegisterSpace: ROOT_CBV_SPACE,
                        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                            | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                        OffsetInDescriptorsFromTableStart: 0,
                    }));
                    let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last()?;
                    let param = params.len() as u32;
                    params.push(D3D12_ROOT_PARAMETER1 {
                        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                        Anonymous: D3D12_ROOT_PARAMETER1_0 {
                            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                                NumDescriptorRanges: 1,
                                pDescriptorRanges: range,
                            },
                        },
                        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                    });
                    rtas_params.insert(slot, (table_offset_dwords, param));
                    param
                };
                stage.root_rtases.push((slot, table_offset_dwords, param));
            }
            for (n, s) in t.static_samplers.iter().enumerate() {
                samplers.push(D3D12_STATIC_SAMPLER_DESC {
                    Filter: D3D12_FILTER(s.filter_for_host(aniso_point_mip_supported) as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                    MipLODBias: s.mip_lod_bias,
                    MaxAnisotropy: s.max_anisotropy,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
                    BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
                    MinLOD: s.min_lod,
                    MaxLOD: s.max_lod,
                    ShaderRegister: n as u32,
                    RegisterSpace: SAMPLER_SPACE,
                    ShaderVisibility: visibility,
                });
            }
            bound.push(stage);
        }
        // RTAS descriptor tables are SRV ranges and can coexist with
        // directly-indexed heaps. Keep the flags enabled for every variant.
        let (root, root_blob) = match root_signature_with_indexing(
            &host.device,
            &params,
            &samplers,
            compute.is_some(),
            true,
        ) {
            Ok(root) => root,
            Err(e) => {
                tracing::warn!(error = %e, ?shaders, "host root signature refused");
                #[cfg(feature = "diagnostics")]
                note_failure(format!("root signature creation failed: {e}"));
                return None;
            }
        };
        let code = |i: usize| {
            stages.get(i).and_then(|(s, _)| s.translated()).map_or(
                D3D12_SHADER_BYTECODE::default(),
                |t| D3D12_SHADER_BYTECODE {
                    pShaderBytecode: t.host.dxil.as_ptr().cast(),
                    BytecodeLength: t.host.dxil.len(),
                },
            )
        };
        let Some(g) = g else {
            return refuse("graphics state not kept (plain description)", shaders);
        };
        let depth_bounds = if g.depth_bounds {
            if host.depth_bounds() {
                true
            } else {
                static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                    tracing::warn!(
                        "a pipeline enables the depth bounds test, which the host GPU does not support: its draws pass at every depth"
                    );
                }
                false
            }
        } else {
            false
        };
        let state = g.describe();
        if mesh.is_some() {
            // "triangles": the stream names its topology since it did not
            // load from the library without one (see `mesh_pipeline`); a
            // new name keeps such entries, stored before, from being
            // looked up again.
            let name = super::library::name(
                "mesh triangles",
                &root_blob,
                &[&code_bytes(&code(0)), &code_bytes(&code(1))],
                &state,
            );
            let pso = match mesh_pipeline(&host.device, &root, code(0), code(1), g, depth_bounds, &name) {
                Ok(pso) => pso,
                Err(e) => {
                    *driver_oom |= e.code().0 == 0x8007_000Eu32 as i32;
                    tracing::warn!(error = %e, ?shaders, "host mesh pipeline refused");
                    #[cfg(feature = "diagnostics")]
                    note_failure(format!("mesh pipeline-state creation failed: {e}"));
                    host.log_messages();
                    return None;
                }
            };
            tracing::info!(?shaders, "host mesh pipeline");
            crate::host::name(&pso, || format!("{shaders:?}"));
            return Some(HostPipeline {
                compute: false,
                mesh: true,
                stub: false,
                swrt: VariantPipeline { root, pso, stages: bound },
                hwrt: None,
                name: format!("{shaders:?}"),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                state: String::new(),
            });
        }

        // A pipeline the title makes for rectangles gets a geometry stage
        // that completes each one from the three vertices the vertex
        // shader made. Without it (refused here or by the host) the draws
        // fall back on what `draw` does for rectangles.
        let mut rect_gs = None;
        if g.topology.0 == RECTANGLES {
            let ps = stages.get(1).and_then(|(s, _)| s.translated());
            let vs = &stages[0].0.translated()?.host.dxil;
            match victory_shader::emit::rect_list_gs(vs, ps.map(|t| &t.host.dxil[..])) {
                Ok(gs) => rect_gs = Some(gs),
                Err(e) => tracing::warn!(error = %e, ?shaders, "no rectangle geometry stage"),
            }
        }
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer the description never releases.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: code(0),
            PS: code(1),
            GS: rect_gs.as_ref().map_or(D3D12_SHADER_BYTECODE::default(), |gs| {
                D3D12_SHADER_BYTECODE {
                    pShaderBytecode: gs.as_ptr().cast(),
                    BytecodeLength: gs.len(),
                }
            }),
            BlendState: host_blend(&g.blend, &g.targets),
            SampleMask: g.sample_mask,
            RasterizerState: g.rasterizer,
            DepthStencilState: g.depth,
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: g.inputs.as_ptr(),
                NumElements: g.inputs.len() as u32,
            },
            IBStripCutValue: g.strip_cut,
            // The console's rectangle and quad types draw as triangles on
            // the host (see `draw`).
            PrimitiveTopologyType: match g.topology.0 {
                RECTANGLES | QUADS => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                _ => g.topology,
            },
            NumRenderTargets: g.targets.NumRenderTargets,
            RTVFormats: g.targets.RTFormats,
            DSVFormat: g.depth_format,
            SampleDesc: g.samples,
            ..Default::default()
        };
        // A pipeline with the geometry stage has a name of its own in the
        // library; the others keep theirs.
        let name = |gs: Option<&Vec<u8>>| match gs {
            Some(gs) => super::library::name(
                "graphics rectangles",
                &root_blob,
                &[&code_bytes(&code(0)), &code_bytes(&code(1)), &gs[..]],
                &state,
            ),
            None => super::library::name(
                "graphics",
                &root_blob,
                &[&code_bytes(&code(0)), &code_bytes(&code(1))],
                &state,
            ),
        };
        let make = |desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC, name: &str| {
            if depth_bounds {
                return graphics_depth_bounds_pipeline(&host.device, &root, desc, g.depth1(), name);
            }
            super::library::pipeline(
                name,
                // SAFETY: the description points at live data.
                |library, name| unsafe { library.LoadGraphicsPipeline(name, desc) },
                // SAFETY: as above.
                || unsafe { host.device.CreateGraphicsPipelineState(desc) },
            )
        };
        let mut made = make(&desc, &name(rect_gs.as_ref()));
        if made.is_err() && rect_gs.is_some() {
            // The host refused the geometry stage: once more without it.
            tracing::warn!(?shaders, "host pipeline refused with the rectangle geometry stage");
            host.log_messages();
            desc.GS = D3D12_SHADER_BYTECODE::default();
            rect_gs = None;
            made = make(&desc, &name(None));
        }
        let pso = match made {
            Ok(pso) => pso,
            Err(e) => {
                *driver_oom |= e.code().0 == 0x8007_000Eu32 as i32;
                tracing::warn!(error = %e, ?shaders, "host pipeline refused");
                #[cfg(feature = "diagnostics")]
                note_failure(format!("graphics pipeline-state creation failed: {e}"));
                host.log_messages();
                return None;
            }
        };
        tracing::info!(?shaders, "host pipeline");
        crate::host::name(&pso, || format!("{shaders:?}"));
        tracing::debug!(
            ?shaders,
            depth = ?g.depth,
            depth_bounds,
            dsv = g.depth_format.0,
            targets = ?&g.targets.RTFormats[..g.targets.NumRenderTargets.min(8) as usize],
            blend = ?g.blend.RenderTarget[0],
            cull = g.rasterizer.CullMode.0,
            "host graphics state"
        );
        Some(HostPipeline {
            compute: false,
            mesh: false,
            stub: false,
            swrt: VariantPipeline { root, pso, stages: bound },
            hwrt: None,
            name: format!("{shaders:?}"),
            slots: g.slots(),
            inputs: g.elements(),
            rects: rect_gs.is_some(),
            state: {
                let (d, r, b) = (&g.depth, &g.rasterizer, &g.blend.RenderTarget[0]);
                let face = |f: &D3D12_DEPTH_STENCILOP_DESC| {
                    format!(
                        "fail {} depth-fail {} pass {} func {}",
                        f.StencilFailOp.0, f.StencilDepthFailOp.0, f.StencilPassOp.0, f.StencilFunc.0
                    )
                };
                let bounds = if depth_bounds { " bounds true" } else { "" };
                format!(
                    "depth {} write {} func {}{bounds}; stencil {} read {:#x} write {:#x} front [{}] back [{}]; cull {} front-ccw {}; blend {} src {} dst {} op {} mask {:#x}",
                    d.DepthEnable.as_bool(),
                    d.DepthWriteMask.0,
                    d.DepthFunc.0,
                    d.StencilEnable.as_bool(),
                    d.StencilReadMask,
                    d.StencilWriteMask,
                    face(&d.FrontFace),
                    face(&d.BackFace),
                    r.CullMode.0,
                    r.FrontCounterClockwise.as_bool(),
                    b.BlendEnable.as_bool(),
                    b.SrcBlend.0,
                    b.DestBlend.0,
                    b.BlendOp.0,
                    b.RenderTargetWriteMask
                )
            },
        })
    }
}

/// A stream subobject: its type, then its description, pointer-aligned.
#[repr(C, align(8))]
struct Sub<T>(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, T);

fn stream_pipeline<S>(
    device: &ID3D12Device,
    stream: &mut S,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows_core::Interface;
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<S>(),
        pPipelineStateSubobjectStream: std::ptr::from_mut(stream).cast(),
    };
    let device = device.cast::<ID3D12Device2>()?;
    super::library::pipeline(
        name,
        // SAFETY: the stream holds whole subobjects pointing at live data.
        |library, name| unsafe { library.LoadPipeline(name, &desc) },
        // SAFETY: as above.
        || unsafe { device.CreatePipelineState(&desc) },
    )
}

/// A graphics pipeline enabling the depth bounds test: `D3D12_GRAPHICS_PIPELINE_STATE_DESC`
/// has no field for `DepthBoundsTestEnable`, so it is created and loaded as a
/// pipeline-state stream with `DEPTH_STENCIL1`.
fn graphics_depth_bounds_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC1,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows_core::Interface;
    #[repr(C)]
    struct Stream {
        root: Sub<*mut std::ffi::c_void>,
        vs: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D3D12_DEPTH_STENCIL_DESC1>,
        input: Sub<D3D12_INPUT_LAYOUT_DESC>,
        strip_cut: Sub<D3D12_INDEX_BUFFER_STRIP_CUT_VALUE>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
    }
    #[repr(C)]
    struct StreamGs {
        base: Stream,
        gs: Sub<D3D12_SHADER_BYTECODE>,
    }
    let targets = D3D12_RT_FORMAT_ARRAY {
        RTFormats: d.RTVFormats,
        NumRenderTargets: d.NumRenderTargets,
    };
    let base = Stream {
        root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
        vs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, d.VS),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, d.PS),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, d.BlendState),
        mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, d.SampleMask),
        raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, d.RasterizerState),
        depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, depth),
        input: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT, d.InputLayout),
        strip_cut: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE, d.IBStripCutValue),
        topology: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY, d.PrimitiveTopologyType),
        targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
        dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, d.DSVFormat),
        samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, d.SampleDesc),
    };
    if d.GS.pShaderBytecode.is_null() {
        let mut stream = base;
        stream_pipeline(device, &mut stream, name)
    } else {
        let mut stream = StreamGs {
            base,
            gs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS, d.GS),
        };
        stream_pipeline(device, &mut stream, name)
    }
}

/// A mesh pipeline from the title's graphics state: the pipeline-state
/// stream form (no input layout).
///
/// The stream names a triangle topology, which D3D12 does not need for a
/// mesh shader: without it the pipeline library refuses to load a stored
/// pipeline with the very stream it was made from (`E_INVALIDARG`; debug
/// layer message 972, "does not match the one used to create the PSO"), so
/// every mesh pipeline was compiled again, and its store then refused (970,
/// "already exists"). The translation makes triangle mesh shaders only
/// (`mesh_prologue` refuses others), and the debug layer wants the two to
/// agree (1323).
fn mesh_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    ms: D3D12_SHADER_BYTECODE,
    ps: D3D12_SHADER_BYTECODE,
    g: &GraphicsState,
    depth_bounds: bool,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream<D> {
        root: Sub<*mut std::ffi::c_void>,
        ms: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
    }
    let build = |depth: Sub<_>| {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, g.sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, g.rasterizer),
            depth,
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name)
    };
    if depth_bounds {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, g.sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, g.rasterizer),
            depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, g.depth1()),
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name)
    } else {
        build(Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL, g.depth))
    }
}

/// The bytes of shader code (none for an absent stage).
fn code_bytes(code: &D3D12_SHADER_BYTECODE) -> Vec<u8> {
    if code.pShaderBytecode.is_null() {
        return Vec::new();
    }
    // SAFETY: a translation's own bytes, alive while its shader is.
    unsafe { std::slice::from_raw_parts(code.pShaderBytecode.cast::<u8>(), code.BytecodeLength) }.to_vec()
}

/// The heaps translated SM 6.6 shaders index directly. RayQuery shaders use
/// explicit t# descriptor tables and keep the root signature compatible with SM 6.5.
pub(crate) const DIRECTLY_INDEXED: D3D12_ROOT_SIGNATURE_FLAGS = D3D12_ROOT_SIGNATURE_FLAGS(
    D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED.0
        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED.0,
);

/// The text of a D3D blob (the serializer's reason for a refusal).
pub(crate) fn blob_text(blob: &ID3DBlob) -> String {
    // SAFETY: the blob's own buffer, read before the blob is released.
    let text = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    String::from_utf8_lossy(text)
        .trim_end_matches(['\0', '\n'])
        .to_owned()
}

/// Why the D3D12 runtime in use refuses to serialize an empty root
/// signature with `flags`; `None` if it serializes it. It is the runtime
/// (`d3d12.dll`, or the Agility SDK's `D3D12Core.dll`), not the card or its
/// driver, that knows the flags: Windows 10's in-box runtime stops at shader
/// model 6.5 and refuses the directly indexed heap flags with "Unsupported
/// bit-flag set", so every host pipeline is refused there.
pub(crate) fn runtime_refuses(flags: D3D12_ROOT_SIGNATURE_FLAGS) -> Option<String> {
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                Flags: flags,
                ..Default::default()
            },
        },
    };
    let mut blob: Option<ID3DBlob> = None;
    let mut error: Option<ID3DBlob> = None;
    // SAFETY: an empty description; both blobs are owned here.
    let made = unsafe { D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) };
    match made {
        Ok(()) => None,
        Err(e) => Some(error.as_ref().map_or_else(|| e.to_string(), blob_text)),
    }
}

// Credit: Mike7581, ProjectLeonida/mandy commit 78159b88658f5a923a67b1b5c5380258a669ca39;
// runtime/src/stub_pipeline.h and LEONIDA_STUB_PIPELINES (GPL-3.0). This is the host-D3D12 adaptation:
// graphics draws use an off-screen vertex shader; compute and mesh work
// is not dispatched. Stubs are diagnostic only and never run title code.
fn compile_stub_shader(source: &'static str, target: &'static [u8]) -> Result<Vec<u8>, String> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: source and NUL-terminated entry/profile strings stay live
    // through compilation; returned blobs are owned by this function.
    let result = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None::<&ID3DInclude>,
            PCSTR(c"main".as_ptr().cast()),
            PCSTR(target.as_ptr()),
            windows::Win32::Graphics::Direct3D::Fxc::D3DCOMPILE_ENABLE_STRICTNESS,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(error) = result {
        return Err(errors.as_ref().map_or_else(|| error.to_string(), blob_text));
    }
    let code = code.ok_or_else(|| "D3DCompile returned no stub shader bytecode".to_owned())?;
    // SAFETY: the blob owns this byte range until it is dropped below.
    let bytes = unsafe {
        std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
    };
    Ok(bytes.to_vec())
}

fn stub_vertex_shader() -> Result<&'static [u8], String> {
    static CODE: std::sync::OnceLock<Result<Vec<u8>, String>> = std::sync::OnceLock::new();
    match CODE.get_or_init(|| {
        compile_stub_shader(
            "float4 main(uint vertex_id : SV_VertexID) : SV_Position { return float4(2.0, 2.0, 2.0, 1.0); }",
            b"vs_5_1\0",
        )
    }) {
        Ok(code) => Ok(code),
        Err(error) => Err(error.clone()),
    }
}

fn stub_compute_shader() -> Result<&'static [u8], String> {
    static CODE: std::sync::OnceLock<Result<Vec<u8>, String>> = std::sync::OnceLock::new();
    match CODE.get_or_init(|| {
        compile_stub_shader(
            "[numthreads(1, 1, 1)] void main(uint3 id : SV_DispatchThreadID) {}",
            b"cs_5_1\0",
        )
    }) {
        Ok(code) => Ok(code),
        Err(error) => Err(error.clone()),
    }
}

fn stub_pixel_shader() -> Result<&'static [u8], String> {
    static CODE: std::sync::OnceLock<Result<Vec<u8>, String>> = std::sync::OnceLock::new();
    match CODE.get_or_init(|| compile_stub_shader("void main() {}", b"ps_5_1\0")) {
        Ok(code) => Ok(code),
        Err(error) => Err(error.clone()),
    }
}

fn note_stub_pipeline(shaders: &[Arc<Shader>]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static MADE: AtomicU64 = AtomicU64::new(0);
    let count = MADE.fetch_add(1, Ordering::Relaxed) + 1;
    if count.is_power_of_two() {
        tracing::warn!(
            count,
            ?shaders,
            "VICTORY_STUB_PIPELINES: created a no-op host pipeline; its game shader will not execute"
        );
    }
}

fn stub_pipeline(
    device: &ID3D12Device,
    shaders: &[Arc<Shader>],
    compute: bool,
    mesh: bool,
    graphics: Option<&GraphicsState>,
) -> Result<HostPipeline, String> {
    let placeholder_compute = compute || mesh;
    let flags = if placeholder_compute {
        D3D12_ROOT_SIGNATURE_FLAG_NONE
    } else {
        D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
    };
    // The stub shaders consume no title bindings: this is deliberately an
    // empty root signature, unlike the translated pipelines' resource map.
    let (root, _) = root_signature_flags(device, &[], &[], flags)
        .map_err(|error| format!("empty stub root signature refused: {error}"))?;

    let pso = if placeholder_compute {
        let code = stub_compute_shader()?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: the borrowed root signature and shader bytes outlive
            // the CreateComputePipelineState call.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: code.as_ptr().cast(),
                BytecodeLength: code.len(),
            },
            ..Default::default()
        };
        // Compute and mesh stubs are never bound or dispatched. The small
        // compute PSO only gives the shared HostPipeline record an owned PSO.
        unsafe { device.CreateComputePipelineState(&desc) }
            .map_err(|error| format!("no-op compute PSO refused: {error}"))?
    } else {
        let graphics = graphics.ok_or_else(|| "graphics state was not kept".to_owned())?;
        let vs = stub_vertex_shader()?;
        let ps = stub_pixel_shader()?;
        let mut depth = graphics.depth;
        depth.DepthEnable = false.into();
        depth.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ZERO;
        depth.StencilEnable = false.into();
        let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: the borrowed root signature and shader bytes outlive
            // the CreateGraphicsPipelineState call.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vs.as_ptr().cast(),
                BytecodeLength: vs.len(),
            },
            PS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ps.as_ptr().cast(),
                BytecodeLength: ps.len(),
            },
            // No pixel shader or input layout: all generated vertices are
            // outside clip space, so this PSO cannot write a render target.
            BlendState: host_blend(&graphics.blend, &graphics.targets),
            SampleMask: graphics.sample_mask,
            RasterizerState: graphics.rasterizer,
            DepthStencilState: depth,
            InputLayout: D3D12_INPUT_LAYOUT_DESC::default(),
            IBStripCutValue: graphics.strip_cut,
            PrimitiveTopologyType: match graphics.topology.0 {
                RECTANGLES | QUADS => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                _ => graphics.topology,
            },
            NumRenderTargets: graphics.targets.NumRenderTargets,
            RTVFormats: graphics.targets.RTFormats,
            DSVFormat: graphics.depth_format,
            SampleDesc: graphics.samples,
            ..Default::default()
        };
        unsafe { device.CreateGraphicsPipelineState(&desc) }
            .map_err(|error| format!("no-op graphics PSO refused: {error}"))?
    };

    let kind = if compute { "compute" } else if mesh { "mesh" } else { "graphics" };
    let name = format!("VICTORY_STUB_{kind} {shaders:?}");
    crate::host::name(&pso, || name.clone());
    Ok(HostPipeline {
        compute,
        mesh,
        stub: true,
        swrt: VariantPipeline { root, pso, stages: Vec::new() },
        hwrt: None,
        slots: 0,
        inputs: Vec::new(),
        rects: false,
        name,
        state: "no-op diagnostic fallback".to_owned(),
    })
}

#[cfg(test)]
fn root_signature(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
) -> windows::core::Result<(ID3D12RootSignature, Vec<u8>)> {
    root_signature_with_indexing(device, params, samplers, compute, true)
}

fn root_signature_with_indexing(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
    directly_indexed: bool,
) -> windows::core::Result<(ID3D12RootSignature, Vec<u8>)> {
    let input = if compute {
        D3D12_ROOT_SIGNATURE_FLAG_NONE
    } else {
        D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
    };
    let heap_flags = if directly_indexed {
        DIRECTLY_INDEXED
    } else {
        D3D12_ROOT_SIGNATURE_FLAG_NONE
    };
    root_signature_flags(device, params, samplers, input | heap_flags)
}

fn root_signature_flags(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
) -> windows::core::Result<(ID3D12RootSignature, Vec<u8>)> {
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: windows::Win32::Graphics::Direct3D12::D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: flags,
            },
        },
    };
    // SAFETY: the description points at live arrays; the blob is read in
    // full before it is released.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut error: Option<ID3DBlob> = None;
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            if let Some(error) = error {
                tracing::warn!("root signature: {}", blob_text(&error));
            }
            return Err(e);
        }
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        Ok((device.CreateRootSignature(0, bytes)?, bytes.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    #[test]
    fn one_unliftable_ray_query_stage_blocks_a_mixed_hwrt_pipeline() {
        assert!(super::can_build_hwrt_variant(true, false));
        assert!(!super::can_build_hwrt_variant(true, true));
        assert!(!super::can_build_hwrt_variant(false, false));
    }
    use std::sync::atomic::Ordering;

    use super::*;
    use windows::core::Interface;

    fn synthetic_compute_shader(
        swrt_dxil: Vec<u8>,
        hwrt_dxil: Option<Vec<u8>>,
    ) -> Arc<Shader> {
        use victory_shader::emit::{HostShader, HostShaderVariants, RootRtAs};
        use victory_shader::native::HwStage;

        let make_host = |dxil, root_cbvs, root_rtases| HostShader {
            stage: HwStage::Cs,
            dxil,
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs,
            root_srvs: Vec::new(),
            root_rtases,
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
        };
        let swrt = make_host(swrt_dxil, vec![1], Vec::new());
        let hwrt = hwrt_dxil.map(|dxil| make_host(dxil, Vec::new(), vec![RootRtAs { slot: 2, table_offset_dwords: 4 }]));
        let translated = Translated {
            variants: HostShaderVariants {
                swrt: swrt.clone(),
                hwrt,
            },
            host: swrt,
            hwrt_blocked: false,
            threads: None,
            used: Vec::new(),
            tables: crate::draw::TablePlan::new(&[], &[]),
            stores: false,
            stores_by_address: false,
            picks: std::sync::atomic::AtomicU8::new(0),
        };
        let shader = Shader {
            stage: "compute",
            hash: "layer3-test".to_owned(),
            content_hash: [0; 32],
            container: Vec::new(),
            ambient: None,
            probe: None,
            translated: std::sync::OnceLock::new(),
        };
        assert!(shader.translated.set(Some(translated)).is_ok());
        Arc::new(shader)
    }

    /// The native variant owns a separately built root signature, PSO and
    /// stage binding map; SWRT-only shaders leave the optional variant absent.
    #[test]
    fn hwrt_root_bindings_reject_conflicting_offsets_for_the_same_slot() {
        use victory_shader::emit::RootRtAs;
        let a = RootRtAs { slot: 2, table_offset_dwords: 4 };
        let same = RootRtAs { slot: 2, table_offset_dwords: 4 };
        let conflict = RootRtAs { slot: 2, table_offset_dwords: 8 };
        let other_slot = RootRtAs { slot: 3, table_offset_dwords: 8 };
        assert!(root_rtases_compatible([&a, &same, &other_slot]));
        assert!(!root_rtases_compatible([&a, &conflict]));
    }

    #[test]
    fn host_pipeline_builds_independent_swrt_and_hwrt_variants() {
        let Some(host) = host() else {
            eprintln!("no host D3D12 device; skipped");
            return;
        };
        let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
            HighestShaderModel: D3D_SHADER_MODEL_6_6,
        };
        let supports_sm66 = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_SHADER_MODEL,
                (&raw mut model).cast(),
                size_of_val(&model) as u32,
            )
        }
        .is_ok()
            && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
        if !supports_sm66 || runtime_refuses(DIRECTLY_INDEXED).is_some() {
            eprintln!("host runtime does not support the SWRT direct-indexed root signature; skipped");
            return;
        }
        let Some(dxc) = dxc() else {
            eprintln!("no PC dxc.exe; skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let swrt_dxil = compile(
            &dxc,
            dir.path(),
            "[numthreads(1, 1, 1)] void main(uint3 id : SV_DispatchThreadID) { uint x = id.x; }",
            "cs_6_6",
        );
        let hwrt_dxil = compile(
            &dxc,
            dir.path(),
            "[numthreads(2, 1, 1)] void main(uint3 id : SV_DispatchThreadID) { uint x = id.x + 1; }",
            "cs_6_6",
        );

        let shader = synthetic_compute_shader(swrt_dxil.clone(), Some(hwrt_dxil.clone()));
        let mut driver_oom = false;
        let pipeline = HostPipeline::new(&[shader], None, &mut driver_oom)
            .expect("SWRT compute pipeline should build");
        let hwrt = pipeline.hwrt.as_ref().expect("HWRT variant should build");
        assert_ne!(pipeline.swrt.root.as_raw(), hwrt.root.as_raw());
        assert_ne!(pipeline.swrt.pso.as_raw(), hwrt.pso.as_raw());
        assert_eq!(pipeline.swrt.stages.len(), 1);
        assert_eq!(hwrt.stages.len(), 1);
        assert_eq!(pipeline.swrt.stages[0].host.dxil, swrt_dxil);
        assert_eq!(hwrt.stages[0].host.dxil, hwrt_dxil);
        assert_eq!(pipeline.swrt.stages[0].root_cbvs, vec![(1, 0)]);
        assert!(pipeline.swrt.stages[0].root_rtases.is_empty());
        assert_eq!(hwrt.stages[0].root_rtases, vec![(2, 4, 0)]);
        assert!(hwrt.stages[0].root_cbvs.is_empty());

        let swrt_only = synthetic_compute_shader(swrt_dxil, None);
        let pipeline = HostPipeline::new(&[swrt_only], None, &mut driver_oom)
            .expect("SWRT-only compute pipeline should build");
        assert!(pipeline.hwrt.is_none());
    }

    #[test]
    fn diagnostic_stub_shaders_compile_as_d3d12_sm51() {
        assert!(!stub_vertex_shader().expect("stub vertex shader").is_empty());
        assert!(!stub_pixel_shader().expect("stub pixel shader").is_empty());
        assert!(!stub_compute_shader().expect("stub compute shader").is_empty());
    }

    /// A triangle mesh shader of our own and a pixel shader for it.
    const MS: &str = "struct V { float4 p : SV_Position; };
        [outputtopology(\"triangle\")] [numthreads(1, 1, 1)]
        void main(out vertices V v[3], out indices uint3 t[1]) {
            SetMeshOutputCounts(3, 1);
            v[0].p = float4(0, 0, 0, 1);
            v[1].p = float4(1, 0, 0, 1);
            v[2].p = float4(0, 1, 0, 1);
            t[0] = uint3(0, 1, 2);
        }";
    const PS: &str = "float4 main() : SV_Target { return 1; }";

    /// The PC `dxc.exe` (`VICTORY_PC_DXC`, else the newest Windows SDK's).
    fn dxc() -> Option<PathBuf> {
        let dxc = match std::env::var_os("VICTORY_PC_DXC") {
            Some(p) => PathBuf::from(p),
            None => victory_shader::emit::validator::Validator::default_path()?
                .with_file_name("dxc.exe"),
        };
        dxc.exists().then_some(dxc)
    }

    fn compile(dxc: &Path, dir: &Path, src: &str, profile: &str) -> Vec<u8> {
        let (hlsl, out) = (
            dir.join(format!("{profile}.hlsl")),
            dir.join(format!("{profile}.dxil")),
        );
        std::fs::write(&hlsl, src).unwrap();
        let status = std::process::Command::new(dxc)
            .args(["-nologo", "-T", profile, "-E", "main", "-Fo"])
            .arg(&out)
            .arg(&hlsl)
            .status()
            .unwrap();
        assert!(status.success(), "dxc failed for {profile}");
        std::fs::read(out).unwrap()
    }

    fn code(bytes: &[u8]) -> D3D12_SHADER_BYTECODE {
        D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        }
    }

    /// A mesh pipeline made once is loaded from the library the next time,
    /// not compiled again (a stream without a topology never loads).
    #[test]
    fn a_mesh_pipeline_loads_from_the_library() {
        let Some(host) = host() else {
            return; // no host GPU here
        };
        if !host.mesh_shaders() {
            eprintln!("no host mesh shader support; skipped");
            return;
        }
        let Some(dxc) = dxc() else {
            eprintln!("no PC dxc.exe; skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let ms = compile(&dxc, dir.path(), MS, "ms_6_5");
        let ps = compile(&dxc, dir.path(), PS, "ps_6_5");
        let (root, root_blob) = root_signature(&host.device, &[], &[], false).unwrap();
        let mut g = GraphicsState::default();
        // This pipeline has only a color target, with no depth buffer.
        g.depth.DepthEnable = false.into();
        g.targets.NumRenderTargets = 1;
        g.targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        let name = super::super::library::name("mesh test", &root_blob, &[&ms, &ps], &g.describe());
        mesh_pipeline(&host.device, &root, code(&ms), code(&ps), &g, false, &name).expect("made");
        let loaded = super::super::library::LOADED.load(Ordering::Relaxed);
        mesh_pipeline(&host.device, &root, code(&ms), code(&ps), &g, false, &name).expect("made again");
        assert!(
            super::super::library::LOADED.load(Ordering::Relaxed) > loaded,
            "the mesh pipeline was compiled again instead of loaded from the library"
        );
    }

    fn targets(formats: &[DXGI_FORMAT]) -> D3D12_RT_FORMAT_ARRAY {
        let mut t = D3D12_RT_FORMAT_ARRAY {
            NumRenderTargets: formats.len() as u32,
            ..Default::default()
        };
        t.RTFormats[..formats.len()].copy_from_slice(formats);
        t
    }

    fn blending(independent: bool) -> D3D12_BLEND_DESC {
        let mut b = GraphicsState::default().blend;
        b.IndependentBlendEnable = independent.into();
        for t in &mut b.RenderTarget {
            t.BlendEnable = true.into();
            t.SrcBlend = D3D12_BLEND_SRC_ALPHA;
            t.DestBlend = D3D12_BLEND_INV_SRC_ALPHA;
        }
        b
    }

    /// The runtime's refusal reads as #168's log does. A device that reports
    /// shader model 6.6 comes from a runtime that knows 6.6, so that runtime
    /// serializes the directly indexed heaps. The converse does not hold: the
    /// runtime knows the flags whatever the card supports.
    #[test]
    fn the_runtime_refuses_flags_it_does_not_know() {
        let unknown = D3D12_ROOT_SIGNATURE_FLAGS(0x80_0000);
        let why = runtime_refuses(unknown).expect("an unknown flag serialized");
        assert_eq!(
            why,
            "Unsupported bit-flag set (root signature flags 800000)."
        );
        assert_eq!(
            runtime_refuses(D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT),
            None
        );
        let Some(host) = crate::host::host() else {
            return;
        };
        let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
            HighestShaderModel: D3D_SHADER_MODEL_6_6,
        };
        // SAFETY: the query writes the structure of the given size.
        let sm66 = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_SHADER_MODEL,
                (&raw mut model).cast(),
                size_of_val(&model) as u32,
            )
        }
        .is_ok()
            && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
        let flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT | DIRECTLY_INDEXED;
        if sm66 {
            assert_eq!(runtime_refuses(flags), None);
        }
        if sm66 {
            assert!(root_signature(&host.device, &[], &[], false).is_ok());
            assert!(root_signature(&host.device, &[], &[], true).is_ok());
        }
    }

    #[test]
    fn integer_targets_do_not_blend() {
        let t = targets(&[
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            DXGI_FORMAT_R8_UINT,
        ]);
        for independent in [false, true] {
            let host = host_blend(&blending(independent), &t);
            assert!(host.IndependentBlendEnable.as_bool());
            assert!(host.RenderTarget[0].BlendEnable.as_bool());
            assert!(host.RenderTarget[1].BlendEnable.as_bool());
            assert!(!host.RenderTarget[2].BlendEnable.as_bool());
            // The rest of the target's state is the title's.
            assert_eq!(host.RenderTarget[2].SrcBlend, D3D12_BLEND_SRC_ALPHA);
            assert_eq!(host.RenderTarget[0].DestBlend, D3D12_BLEND_INV_SRC_ALPHA);
        }
    }

    #[test]
    fn blend_states_without_integer_blending_are_kept() {
        // No integer target.
        let b = blending(false);
        let t = targets(&[DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R11G11B10_FLOAT]);
        assert_eq!(host_blend(&b, &t), b);
        // An integer target that does not blend.
        let mut b = blending(true);
        b.RenderTarget[1].BlendEnable = false.into();
        let t = targets(&[DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R32_UINT]);
        assert_eq!(host_blend(&b, &t), b);
        // Integer formats past the targets in use.
        let mut t = targets(&[DXGI_FORMAT_R8G8B8A8_UNORM]);
        t.RTFormats[1] = DXGI_FORMAT_R8_UINT;
        assert_eq!(host_blend(&blending(false), &t), blending(false));
    }

    const VS: &str = "float4 main(uint i : SV_VertexID) : SV_Position {
        float2 p = float2((i << 1) & 2, i & 2);
        return float4(p * 2.0 - 1.0, 0.75, 1.0);
    }";

    /// A graphics pipeline with `DepthBoundsTestEnable` loads back from the
    /// pipeline library and culls or passes fragments according to
    /// `OMSetDepthBounds` (including across a command-list cut).
    #[test]
    fn depth_bounds_pipeline_loads_and_filters_draws() {
        let Some(host) = host() else {
            return;
        };
        if !host.depth_bounds() {
            eprintln!("no host depth bounds support; skipped");
            return;
        }
        let Some(dxc) = dxc() else {
            eprintln!("no PC dxc.exe; skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let vs = compile(&dxc, dir.path(), VS, "vs_6_5");
        let ps = compile(&dxc, dir.path(), PS, "ps_6_5");
        let (root, root_blob) = root_signature(&host.device, &[], &[], false).unwrap();

        let mut g = GraphicsState::default();
        // WARP can ignore depth bounds with DepthEnable off even when it
        // reports support. ALWAYS with writes off leaves bounds as the
        // only test that can reject the draw.
        #[repr(C, align(8))]
        struct Sub21(u32, D3D12_DEPTH_STENCIL_DESC1);
        let sub = Sub21(
            21,
            D3D12_DEPTH_STENCIL_DESC1 {
                DepthEnable: true.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
                DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                DepthBoundsTestEnable: true.into(),
                ..Default::default()
            },
        );
        // SAFETY: `sub` is a complete subobject 21.
        unsafe { g.read(21, (&raw const sub).cast()) };
        assert!(g.depth_bounds);
        assert!(g.describe().contains("depth-bounds"));
        g.rasterizer.CullMode = D3D12_CULL_MODE_NONE;
        g.targets.NumRenderTargets = 1;
        g.targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        g.depth_format = DXGI_FORMAT_D32_FLOAT;

        let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: borrowed pointer, never released by the descriptor.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: code(&vs),
            PS: code(&ps),
            BlendState: g.blend,
            SampleMask: g.sample_mask,
            RasterizerState: g.rasterizer,
            DepthStencilState: g.depth,
            IBStripCutValue: g.strip_cut,
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: g.targets.RTFormats,
            DSVFormat: g.depth_format,
            SampleDesc: g.samples,
            ..Default::default()
        };
        let name = super::super::library::name(
            "graphics depth-bounds test",
            &root_blob,
            &[&vs, &ps],
            &g.describe(),
        );
        graphics_depth_bounds_pipeline(&host.device, &root, &desc, g.depth1(), &name)
            .expect("depth-bounds PSO made");
        let loaded = super::super::library::LOADED.load(Ordering::Relaxed);
        let pso = graphics_depth_bounds_pipeline(&host.device, &root, &desc, g.depth1(), &name)
            .expect("depth-bounds PSO made again");
        assert!(
            super::super::library::LOADED.load(Ordering::Relaxed) > loaded,
            "the depth-bounds pipeline was compiled again instead of loaded from the library"
        );

        // The depth bounds test reads the stored 0.5, distinct from the
        // incoming vertex depth of 0.75.
        let make_tex = |format, flags, state, clear: D3D12_CLEAR_VALUE| {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let rd = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 4,
                Height: 4,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Flags: flags,
                ..Default::default()
            };
            let mut out: Option<ID3D12Resource> = None;
            // SAFETY: valid heap and resource descriptions.
            unsafe {
                host.device
                    .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &rd, state, Some(&clear), &mut out)
                    .unwrap();
            }
            out.unwrap()
        };
        let color = make_tex(
            DXGI_FORMAT_R8G8B8A8_UNORM,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_CLEAR_VALUE {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Anonymous: D3D12_CLEAR_VALUE_0 { Color: [0.0; 4] },
            },
        );
        let depth = make_tex(
            DXGI_FORMAT_D32_FLOAT,
            D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            D3D12_RESOURCE_STATE_DEPTH_WRITE,
            D3D12_CLEAR_VALUE {
                Format: DXGI_FORMAT_D32_FLOAT,
                Anonymous: D3D12_CLEAR_VALUE_0 {
                    DepthStencil: D3D12_DEPTH_STENCIL_VALUE {
                        Depth: 0.5,
                        Stencil: 0,
                    },
                },
            },
        );
        let readback = {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let rd = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 1024,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut out: Option<ID3D12Resource> = None;
            // SAFETY: valid readback buffer description.
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &rd,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut out,
                    )
                    .unwrap();
            }
            out.unwrap()
        };

        // The directly indexed root signature requires both heaps.
        let heaps = [
            Some(host.fallback_view_heap().expect("CBV/SRV/UAV heap").clone()),
            Some(host.fallback_sampler_heap().expect("sampler heap").clone()),
        ];
        let run_draw = |min: f32, max: f32| -> u8 {
            let mut state = crate::draw::State::default();
            let first_list = host.new_list().unwrap();
            state.set_depth_bounds(&first_list, min, max);
            first_list.close();
            // Replay onto a second host list, exercising `State::replay`.
            let list = host.new_list().unwrap();
            state.replay(&list);
            let rtv = host.rtv(Some(&color), None);
            let dsv = host.dsv(&depth, None);
            let vp = D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: 4.0,
                Height: 4.0,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let rect = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: 4,
                bottom: 4,
            };
            // SAFETY: open command list, live resources and views.
            unsafe {
                list.list.ClearRenderTargetView(rtv, &[0.0; 4], None);
                list.list.ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH, 0.5, 0, None);
                list.list.OMSetRenderTargets(1, Some(&rtv), false, Some(&dsv));
                list.list.RSSetViewports(&[vp]);
                list.list.RSSetScissorRects(&[rect]);
                list.list.SetDescriptorHeaps(&heaps);
                list.list.SetGraphicsRootSignature(&root);
                list.list.SetPipelineState(&pso);
                list.list
                    .IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                list.list.DrawInstanced(3, 1, 0, 0);
                list.list.ResourceBarrier(&[crate::host::transition(
                    &color,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&readback),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                                Width: 4,
                                Height: 4,
                                Depth: 1,
                                RowPitch: 256,
                            },
                        },
                    },
                };
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&color),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                list.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                list.list.ResourceBarrier(&[crate::host::transition(
                    &color,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                )]);
            }
            list.close();
            host.execute(&[&list]);
            let mut ptr = std::ptr::null_mut();
            // SAFETY: `execute` waited for the GPU; readback holds 1024 bytes.
            unsafe {
                readback.Map(0, None, Some(&mut ptr)).unwrap();
                let pixel = *ptr.cast::<u8>();
                readback.Unmap(0, None);
                pixel
            }
        };

        assert_eq!(run_draw(0.6, 1.0), 0, "depth 0.5 outside [0.6, 1.0] must be rejected");
        assert_eq!(run_draw(0.0, 0.4), 0, "depth 0.5 outside [0.0, 0.4] must be rejected");
        assert_eq!(run_draw(0.4, 0.6), 255, "depth 0.5 inside [0.4, 0.6] must pass");
    }

    fn element(format: DXGI_FORMAT, offset: u32) -> D3D12_INPUT_ELEMENT_DESC {
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(c"TEXCOORD".as_ptr().cast()),
            SemanticIndex: 0,
            Format: format,
            InputSlot: 0,
            AlignedByteOffset: offset,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        }
    }

    fn offsets(inputs: &[D3D12_INPUT_ELEMENT_DESC]) -> Vec<u32> {
        let state = GraphicsState {
            inputs: inputs.to_vec(),
            ..GraphicsState::default()
        };
        state.elements().iter().map(|e| e.offset).collect()
    }

    /// An appended element after one of 1 or 2 bytes started right after
    /// it; D3D12 aligns it to min(4, its size), so the rectangle expansion
    /// read its vertices from the wrong bytes.
    #[test]
    fn appended_elements_are_aligned() {
        const APPEND: u32 = D3D12_APPEND_ALIGNED_ELEMENT;
        // RG8 (2 bytes) then RG32 float: 4, not 2.
        let a = [
            element(DXGI_FORMAT_R8G8_UNORM, 0),
            element(DXGI_FORMAT_R32G32_FLOAT, APPEND),
        ];
        assert_eq!(offsets(&a), [0, 4]);
        // R8 then R16 float: 2, not 1; then R8 packs right after it.
        let b = [
            element(DXGI_FORMAT_R8_UNORM, 0),
            element(DXGI_FORMAT_R16_FLOAT, APPEND),
            element(DXGI_FORMAT_R8_UNORM, APPEND),
        ];
        assert_eq!(offsets(&b), [0, 2, 4]);
        // Already aligned layouts are unchanged.
        let c = [
            element(DXGI_FORMAT_R8G8B8A8_UNORM, 0),
            element(DXGI_FORMAT_R32G32_FLOAT, APPEND),
            element(DXGI_FORMAT_R32G32B32_FLOAT, APPEND),
        ];
        assert_eq!(offsets(&c), [0, 4, 12]);
    }

    /// An explicit offset near 4 GiB overflowed the next appended offset
    /// (a panic in debug builds).
    #[test]
    fn a_huge_explicit_offset_does_not_overflow() {
        let inputs = [
            element(DXGI_FORMAT_R32G32B32A32_FLOAT, u32::MAX - 8),
            element(DXGI_FORMAT_R32_FLOAT, D3D12_APPEND_ALIGNED_ELEMENT),
        ];
        let _ = offsets(&inputs);
    }
}


#[cfg(test)]
mod derived_tests {
    use super::*;

    #[test]
    fn derived_patches_apply_to_effective_defaults_and_require_complete_payloads() {
        let mut state = GraphicsState::default();
        let mut payload = vec![0u8; 0x148];

        // A stream may omit these subobjects; the effective D3D12 defaults
        // are still valid base state for a derived-pipeline override.
        let depth = D3D12_DEPTH_STENCIL_DESC {
            StencilReadMask: 0x21,
            StencilWriteMask: 0x43,
            ..Default::default()
        };
        unsafe {
            payload.as_mut_ptr().cast::<D3D12_DEPTH_STENCIL_DESC>().write_unaligned(depth);
        }
        assert!(state.apply_derived_patch(0, &payload));
        assert_eq!(state.depth.StencilReadMask, 0x21);
        assert_eq!(state.depth.StencilWriteMask, 0x43);

        let rasterizer = D3D12_RASTERIZER_DESC {
            DepthBias: 17,
            ..Default::default()
        };
        unsafe {
            payload.as_mut_ptr().cast::<D3D12_RASTERIZER_DESC>().write_unaligned(rasterizer);
        }
        assert!(state.apply_derived_patch(1, &payload));
        assert_eq!(state.rasterizer.DepthBias, 17);

        let target = D3D12_RENDER_TARGET_BLEND_DESC {
            RenderTargetWriteMask: 0x5a,
            ..Default::default()
        };
        let blend = D3D12_BLEND_DESC {
            RenderTarget: [target; 8],
            ..Default::default()
        };
        unsafe {
            payload.as_mut_ptr().cast::<D3D12_BLEND_DESC>().write_unaligned(blend);
        }
        assert!(state.apply_derived_patch(2, &payload));
        assert_eq!(state.blend.RenderTarget[0].RenderTargetWriteMask, 0x5a);

        payload[..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        assert!(state.apply_derived_patch(3, &payload));
        assert_eq!(state.sample_mask, 0x1234_5678);

        payload[0x10] = 0x65;
        payload[0x11] = 0x87;
        assert!(state.apply_derived_patch(5, &payload));
        assert_eq!(state.depth.StencilReadMask, 0x65);
        assert_eq!(state.depth.StencilWriteMask, 0x87);

        assert!(!state.apply_derived_patch(0, &payload[..0x33]));
        assert!(!state.apply_derived_patch(1, &payload[..0x2b]));
        assert!(!state.apply_derived_patch(2, &payload[..0x147]));
        assert!(!state.apply_derived_patch(3, &payload[..3]));
        assert!(!state.apply_derived_patch(5, &payload[..0x11]));
        assert!(!state.apply_derived_patch(4, &payload));
    }
}
