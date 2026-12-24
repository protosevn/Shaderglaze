//! Reads libretro `.slangp` presets and `.slang` shaders and turns them into
//! SPIR-V plus the reflection data a Vulkan renderer needs.
//!
//! Nothing in this crate touches a GPU, so presets can be checked or compiled
//! on any thread.

mod compile;
mod library;
mod preset;
mod reflect;
mod source;

use std::path::PathBuf;

pub use compile::{CompiledPass, CompiledPreset, Lut, Stage, compile_glsl, compile_preset};
pub use library::{Library, LibraryEntry, default_roots};
pub use preset::{Preset, PresetPass, PresetTexture, Scale, ScaleAxis, WrapMode};
pub use reflect::{BlockMember, MemberType, Reflection, SampledTexture, UniformBlock};
pub use source::{Parameter, ShaderSource};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {message}")]
    Preset { path: PathBuf, message: String },
    #[error("{path}: {message}")]
    Shader { path: PathBuf, message: String },
    #[error("{path} ({stage} stage) failed to compile:\n{message}")]
    Compile {
        path: PathBuf,
        stage: &'static str,
        message: String,
    },
    #[error("invalid SPIR-V: {0}")]
    Spirv(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
