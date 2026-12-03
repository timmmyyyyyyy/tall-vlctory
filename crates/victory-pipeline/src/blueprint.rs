//! Portable clean-room PSO blueprints: metadata only, never shader bytes.
use std::fmt;
pub const BLUEPRINT_SCHEMA_VERSION:u32=1;
pub const ROOT_SIGNATURE_BLUEPRINT_VERSION:u32=1;
pub const PSO_BLUEPRINT_VERSION:u32=1;
#[derive(Debug,Clone,Copy,PartialEq,Eq,PartialOrd,Ord,Hash)] pub enum ShaderStage{Vertex,Pixel,Domain,Hull,Geometry,Compute,Amplification,Mesh}
#[derive(Debug,Clone,PartialEq,Eq,PartialOrd,Ord,Hash)] pub struct ShaderReference{pub stage:ShaderStage,pub container_hash:[u8;32]}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum RootParameterKind{Constants,Cbv,Srv,Uav,DescriptorTable}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum ShaderVisibility{All,Vertex,Pixel,Geometry,Hull,Domain,Amplification,Mesh}
#[derive(Debug,Clone,PartialEq,Eq)] pub struct RootParameterBlueprint{pub kind:RootParameterKind,pub shader_register:u32,pub register_space:u32,pub count_or_dwords:u32,pub visibility:ShaderVisibility}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum FilterMode{Point,Linear,Anisotropic}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum AddressMode{Wrap,Mirror,Clamp,Border,MirrorOnce}
#[derive(Debug,Clone,PartialEq,Eq)] pub struct StaticSamplerBlueprint{pub shader_register:u32,pub register_space:u32,pub filter:FilterMode,pub address_u:AddressMode,pub address_v:AddressMode,pub address_w:AddressMode,pub max_anisotropy:u8}
#[derive(Debug,Clone,PartialEq,Eq)] pub struct RootSignatureBlueprint{pub schema_version:u32,pub parameters:Vec<RootParameterBlueprint>,pub static_samplers:Vec<StaticSamplerBlueprint>,pub flags:u32}
impl RootSignatureBlueprint{pub fn validate(&self)->Result<(),BlueprintError>{if self.schema_version!=ROOT_SIGNATURE_BLUEPRINT_VERSION{return Err(BlueprintError::UnsupportedRootSchema(self.schema_version))}
if self.parameters.len()>64||self.static_samplers.len()>2032{return Err(BlueprintError::LimitExceeded)}
if self.parameters.iter().any(|p|p.count_or_dwords==0||p.shader_register>65535||p.register_space>65535){return Err(BlueprintError::InvalidRootParameter)}
if self.static_samplers.iter().any(|s|s.shader_register>65535||s.register_space>65535||!(1..=16).contains(&s.max_anisotropy)){return Err(BlueprintError::InvalidSampler)}Ok(())}}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum BlendFactor{Zero,One,SrcColor,InvSrcColor,SrcAlpha,InvSrcAlpha,DestAlpha,InvDestAlpha,DestColor,InvDestColor,SrcAlphaSat,BlendFactor,InvBlendFactor,Src1Color,InvSrc1Color,Src1Alpha,InvSrc1Alpha}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum BlendOperation{Add,Subtract,ReverseSubtract,Min,Max}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum LogicOperation{Clear,Set,Copy,CopyInverted,Noop,Invert,And,Nand,Or,Nor,Xor,Equiv,AndReverse,AndInverted,OrReverse,OrInverted}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum FillMode{Wireframe,Solid}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum CullMode{None,Front,Back}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum Comparison{Never,Less,Equal,LessEqual,Greater,NotEqual,GreaterEqual,Always}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum StencilOperation{Keep,Zero,Replace,IncrementClamp,DecrementClamp,Invert,IncrementWrap,DecrementWrap}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum PrimitiveTopology{Undefined,Point,Line,Triangle,Patch}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum VertexFormat{R32G32B32A32Float,R32G32B32Float,R32G32Float,R32Float,R16G16B16A16Float,R16G16Float,R16Float,R8G8B8A8Unorm,R8G8B8A8Uint,R16G16B16A16Uint,R32Uint,R16Uint,R8Uint}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum RenderTargetFormat{Unknown,R8Unorm,R8Uint,R8G8Unorm,R8G8B8A8Unorm,R8G8B8A8Uint,R10G10B10A2Unorm,R16Float,R16G16Float,R16G16B16A16Float,R32Float,R32Uint,R32G32Float,R32G32B32A32Float}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum DepthFormat{Unknown,D16Unorm,D24UnormS8Uint,D32Float,D32FloatS8X24Uint}
#[derive(Debug,Clone,PartialEq)] pub struct InputElementBlueprint{pub semantic:String,pub semantic_index:u32,pub format:VertexFormat,pub input_slot:u32,pub byte_offset:u32,pub per_instance:bool,pub instance_step_rate:u32}
#[derive(Debug,Clone,Copy,PartialEq)] pub struct RenderTargetBlendBlueprint{pub enabled:bool,pub source:BlendFactor,pub destination:BlendFactor,pub operation:BlendOperation,pub source_alpha:BlendFactor,pub destination_alpha:BlendFactor,pub alpha_operation:BlendOperation,pub logic_enabled:bool,pub logic:LogicOperation,pub write_mask:u8}
#[derive(Debug,Clone,PartialEq)] pub struct GraphicsStateBlueprint{pub schema_version:u32,pub alpha_to_coverage:bool,pub independent_blend:bool,pub blend_targets:Vec<RenderTargetBlendBlueprint>,pub sample_mask:u32,pub fill:FillMode,pub cull:CullMode,pub front_counter_clockwise:bool,pub depth_bias:i32,pub depth_bias_clamp:f32,pub slope_scaled_depth_bias:f32,pub depth_clip:bool,pub multisample:bool,pub antialiased_line:bool,pub depth_enabled:bool,pub depth_write:bool,pub depth_comparison:Comparison,pub stencil_enabled:bool,pub stencil_read_mask:u8,pub stencil_write_mask:u8,pub depth_bounds:bool,pub topology:PrimitiveTopology,pub input_layout:Vec<InputElementBlueprint>,pub strip_cut:u8,pub render_targets:Vec<RenderTargetFormat>,pub depth_target:DepthFormat,pub sample_count:u8,pub sample_quality:u32}
impl GraphicsStateBlueprint{pub fn validate(&self)->Result<(),BlueprintError>{if self.schema_version!=PSO_BLUEPRINT_VERSION{return Err(BlueprintError::UnsupportedPsoSchema(self.schema_version))}
if self.blend_targets.len()>8||self.render_targets.len()>8||self.input_layout.len()>32{return Err(BlueprintError::LimitExceeded)}
if self.sample_count==0||!self.sample_count.is_power_of_two()||self.sample_count>16{return Err(BlueprintError::InvalidSampleCount)}
if !self.depth_bias_clamp.is_finite()||!self.slope_scaled_depth_bias.is_finite(){return Err(BlueprintError::InvalidFloat)}
if self.input_layout.iter().any(|e|e.semantic.is_empty()||e.semantic.len()>128||e.semantic.as_bytes().contains(&0)||e.input_slot>31){return Err(BlueprintError::InvalidInputLayout)}Ok(())}}
#[derive(Debug,Clone,PartialEq)] pub enum PipelineKind{Compute,Graphics}
#[derive(Debug,Clone,PartialEq)] pub struct PipelineBlueprint{pub schema_version:u32,pub key:String,pub kind:PipelineKind,pub shaders:Vec<ShaderReference>,pub root_signature:RootSignatureBlueprint,pub graphics_state:Option<GraphicsStateBlueprint>}
impl PipelineBlueprint{pub fn validate(&self)->Result<(),BlueprintError>{if self.schema_version!=BLUEPRINT_SCHEMA_VERSION{return Err(BlueprintError::UnsupportedBlueprintSchema(self.schema_version))}
if self.key.len()!=32||!self.key.bytes().all(|b|b.is_ascii_hexdigit()){return Err(BlueprintError::InvalidKey)}
if self.shaders.is_empty()||self.shaders.len()>8{return Err(BlueprintError::InvalidShaderList)}self.root_signature.validate()?;match(&self.kind,&self.graphics_state){(PipelineKind::Compute,None)if self.shaders.iter().any(|s|s.stage==ShaderStage::Compute)=>Ok(()),(PipelineKind::Graphics,Some(g))if !self.shaders.iter().any(|s|s.stage==ShaderStage::Compute)=>g.validate(),_=>Err(BlueprintError::KindMismatch)}}}
#[derive(Debug,Clone,PartialEq,Eq)] pub enum BlueprintError{UnsupportedBlueprintSchema(u32),UnsupportedRootSchema(u32),UnsupportedPsoSchema(u32),InvalidKey,InvalidShaderList,InvalidRootParameter,InvalidSampler,InvalidInputLayout,InvalidSampleCount,InvalidFloat,LimitExceeded,KindMismatch}
impl fmt::Display for BlueprintError{fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{write!(f,"invalid pipeline blueprint: {self:?}")}}
impl std::error::Error for BlueprintError{}
