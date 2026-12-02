//! Platform-level data formats, shared by every Xbox Series title.
//!
//! The modules cover GPU texture layouts and BCPack, XMA2 decoding, and the
//! persistent PCM cache shared by the offline pre-decoder and runtime.

pub mod bcpack;
pub mod texture;
pub mod xma;
pub mod audio_cache;
