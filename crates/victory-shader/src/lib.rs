//! Xbox Series shaders to host shaders.
//!
//! An Xbox Series shader is a standard DXBC container ([`dxbc`]). Its `DXIL`
//! part ([`dxil`]) may carry Xbox additions around the LLVM bitcode: an
//! `XDAT` table before it indexing blobs after it, among them `xbop`
//! (compiler options) and the zlib-compressed GFX10 code. The bitcode may use
//! console-only intrinsics, so the GFX10 code is translated in general.

pub mod bvh;
pub mod dxbc;
pub mod dxil;
pub mod emit;
pub mod gfx10;
pub mod io;
pub mod ir;
pub mod native;
pub mod resource;
pub mod rt_dump;
pub mod spill;
pub mod structure;

/// The version of the portable software translation, part of the SWRT
/// cache key in `victory-gpu`'s `shader_cache`: **bump it with any change
/// that changes SWRT DXIL or its host bindings**. Native RayQuery artifacts
/// have a separate cache version there, so HWRT-only changes do not invalidate
/// the portable shader cache. Changes that do not alter translation (speed,
/// diagnostics, tests, shaders that did not translate before) leave the
/// corresponding version unchanged.
pub const TRANSLATOR_VERSION: u32 = 8;

pub use dxbc::{Container, FourCC, Part};
pub use dxil::{DxilProgram, ShaderKind, XboxExtras};
pub use native::{
    DescriptorLoad, HwStage, NativeProgram, ProgramNotes, ResourceType, RootParam, RootType,
    UsedResource, KIND_TEXTURE_CUBE_ARRAY, native_programs, program_notes,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ShaderError {
    #[error("not a DXBC container")]
    NotDxbc,
    #[error("malformed shader: {0}")]
    Malformed(&'static str),
    #[error("shader allocation failed: {0}")]
    Allocation(&'static str),
    #[error("GFX10 code at {offset:#x}: {reason}")]
    Isa { offset: usize, reason: &'static str },
    /// Valid code the translator cannot handle yet: an opcode name or a construct.
    #[error("GFX10 code at {offset:#x}: {what} is not supported")]
    Unsupported { offset: usize, what: &'static str },
}
