//! Compiles every pass of a preset to SPIR-V, in parallel and through an
//! on-disk cache.

use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::preset::{Preset, PresetPass, WrapMode};
use crate::reflect::{MemberType, Reflection, Varying, unwritten};
use crate::source::{Parameter, ShaderSource};
use crate::{Error, Result};

/// Part of the cache key; bump when the compiler options change.
const CACHE_VERSION: &[u8] = b"glaze-spirv-1";

#[derive(Debug, Clone)]
pub struct CompiledPass {
    pub config: PresetPass,
    /// From the preset, or else the shader's own `#pragma name`.
    pub alias: Option<String>,
    /// From `#pragma format`.
    pub format: Option<String>,
    pub vertex: Vec<u32>,
    pub fragment: Vec<u32>,
    pub reflection: Reflection,
}

#[derive(Debug, Clone)]
pub struct Lut {
    pub name: String,
    pub path: PathBuf,
    pub linear: bool,
    pub mipmap: bool,
    pub wrap: WrapMode,
}

#[derive(Debug, Clone)]
pub struct CompiledPreset {
    pub name: String,
    pub path: PathBuf,
    pub passes: Vec<CompiledPass>,
    pub luts: Vec<Lut>,
    /// Every parameter in the preset once, in declaration order, with defaults
    /// that already include the preset's own values.
    pub parameters: Vec<Parameter>,
}

/// Loads and compiles a `.slangp` or `.slang` file.
pub fn compile_preset(path: &Path) -> Result<CompiledPreset> {
    let preset = Preset::load(path)?;
    let cache = Cache::open();

    let built: Vec<(CompiledPass, Vec<Parameter>)> = preset
        .passes
        .par_iter()
        .map(|pass| compile_pass(pass, cache.as_ref()))
        .collect::<Result<_>>()?;

    let mut parameters: Vec<Parameter> = Vec::new();
    let mut passes = Vec::with_capacity(built.len());
    for (pass, declared) in built {
        for mut parameter in declared {
            if parameters.iter().any(|p| p.name == parameter.name) {
                continue;
            }
            if let Some(&value) = preset.overrides.get(&parameter.name) {
                parameter.default = value;
            }
            parameters.push(parameter);
        }
        passes.push(pass);
    }

    Ok(CompiledPreset {
        name: preset.name(),
        path: preset.path,
        passes,
        luts: preset
            .textures
            .into_iter()
            .map(|t| Lut {
                name: t.name,
                path: t.path,
                linear: t.linear,
                mipmap: t.mipmap,
                wrap: t.wrap,
            })
            .collect(),
        parameters,
    })
}

fn compile_pass(
    config: &PresetPass,
    cache: Option<&Cache>,
) -> Result<(CompiledPass, Vec<Parameter>)> {
    let source = ShaderSource::load(&config.path)?;
    let mut vertex = compile_stage(&source.path, Stage::Vertex, &source.vertex, cache)?;
    let fragment = compile_stage(&source.path, Stage::Fragment, &source.fragment, cache)?;
    if let Some(text) = write_zeros(&source.vertex, &unwritten(&vertex, &fragment)?) {
        vertex = compile_stage(&source.path, Stage::Vertex, &text, cache)?;
    }
    let reflection = Reflection::from_spirv(&vertex)?.merge(Reflection::from_spirv(&fragment)?)?;
    let pass = CompiledPass {
        alias: config.alias.clone().or(source.name),
        config: config.clone(),
        format: source.format,
        vertex,
        fragment,
        reflection,
    };
    Ok((pass, source.parameters))
}

/// Extends a vertex shader so that it also writes `missing`. Reading something
/// that was never written gives a different result on every GPU, but plenty of
/// shaders do it.
fn write_zeros(vertex: &str, missing: &[Varying]) -> Option<String> {
    let (mut outputs, mut writes) = (String::new(), String::new());
    for varying in missing {
        let location = varying.location;
        let (flat, ty) = match varying.ty {
            Some(MemberType::Float) => ("", "float"),
            Some(MemberType::Vec2) => ("", "vec2"),
            Some(MemberType::Vec3) => ("", "vec3"),
            Some(MemberType::Vec4) => ("", "vec4"),
            Some(MemberType::Int) => ("flat ", "int"),
            Some(MemberType::Uint) => ("flat ", "uint"),
            Some(MemberType::Mat4) | None => continue,
        };
        outputs +=
            &format!("layout(location = {location}) {flat}out {ty} glaze_zero_{location};\n");
        writes += &format!(" glaze_zero_{location} = {ty}(0);");
    }
    if outputs.is_empty() {
        return None;
    }
    // Nothing but comments may come before the version.
    let version = vertex.find("#version")?;
    let start = version + vertex[version..].find('\n')? + 1;
    let (head, body) = vertex.split_at(start);
    Some(format!(
        "{head}#define main glaze_main\n{body}\n#undef main\n{outputs}void main() {{ glaze_main();{writes} }}\n"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::Fragment => "fragment",
        }
    }
}

/// Compiles plain Vulkan GLSL, through the same cache as presets.
pub fn compile_glsl(stage: Stage, text: &str) -> Result<Vec<u32>> {
    compile_stage(Path::new("built-in"), stage, text, Cache::open().as_ref())
}

fn compile_stage(path: &Path, stage: Stage, text: &str, cache: Option<&Cache>) -> Result<Vec<u32>> {
    let kind = match stage {
        Stage::Vertex => shaderc::ShaderKind::Vertex,
        Stage::Fragment => shaderc::ShaderKind::Fragment,
    };
    let stage = stage.name();
    let key = Cache::key(stage, text);
    if let Some(words) = cache.and_then(|c| c.load(&key)) {
        return Ok(words);
    }

    let fail = |message: String| Error::Compile {
        path: path.to_owned(),
        stage,
        message,
    };
    let compiler = shaderc::Compiler::new().map_err(|e| fail(e.to_string()))?;
    let mut options = shaderc::CompileOptions::new().map_err(|e| fail(e.to_string()))?;
    options.set_target_env(
        shaderc::TargetEnv::Vulkan,
        shaderc::EnvVersion::Vulkan1_1 as u32,
    );
    options.set_source_language(shaderc::SourceLanguage::GLSL);
    // Optimising would strip the names reflection relies on. Drivers optimise
    // the module again anyway.
    options.set_optimization_level(shaderc::OptimizationLevel::Zero);
    options.set_suppress_warnings();

    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let artifact = compiler
        .compile_into_spirv(text, kind, &name, "main", Some(&options))
        .map_err(|e| fail(e.to_string()))?;
    let words = artifact.as_binary().to_vec();
    if let Some(cache) = cache {
        cache.store(&key, &words);
    }
    Ok(words)
}

struct Cache {
    dir: PathBuf,
}

impl Cache {
    fn open() -> Option<Self> {
        let dir = directories::ProjectDirs::from("", "", "shaderglaze")?
            .cache_dir()
            .join("spirv");
        std::fs::create_dir_all(&dir).ok()?;
        Some(Self { dir })
    }

    fn key(stage: &str, text: &str) -> String {
        let mut hasher = blake3::Hasher::new();
        for part in [CACHE_VERSION, stage.as_bytes(), text.as_bytes()] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        hasher.finalize().to_hex().to_string()
    }

    fn load(&self, key: &str) -> Option<Vec<u32>> {
        let bytes = std::fs::read(self.dir.join(key)).ok()?;
        // A short read or damaged file must not reach the driver. The leading
        // hash covers the rest of the file.
        let (hash, body) = bytes.split_at_checked(blake3::OUT_LEN)?;
        if blake3::hash(body).as_bytes() != hash || body.len() % 4 != 0 {
            return None;
        }
        Some(
            body.as_chunks()
                .0
                .iter()
                .map(|&word| u32::from_le_bytes(word))
                .collect(),
        )
    }

    /// Failing to write only costs a recompile next time.
    fn store(&self, key: &str, words: &[u32]) {
        let body: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut bytes = blake3::hash(&body).as_bytes().to_vec();
        bytes.extend_from_slice(&body);
        let temporary = self
            .dir
            .join(format!("{key}.{:?}.tmp", std::thread::current().id()));
        let result = std::fs::write(&temporary, bytes)
            .and_then(|()| std::fs::rename(&temporary, self.dir.join(key)));
        if let Err(error) = result {
            tracing::debug!("could not cache a compiled shader: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reflect::MemberType;

    const SHADER: &str = r#"#version 450
layout(push_constant) uniform Push { vec4 SourceSize; uint FrameCount; float GAIN; } params;
layout(std140, set = 0, binding = 0) uniform UBO { mat4 MVP; vec4 OutputSize; float weights[3]; float LAST; } global;
#pragma parameter GAIN "Gain" 1.0 0.0 2.0 0.1
#pragma stage vertex
layout(location = 0) in vec4 Position;
layout(location = 1) in vec2 TexCoord;
layout(location = 0) out vec2 uv;
void main() { gl_Position = global.MVP * Position; uv = TexCoord; }
#pragma stage fragment
layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;
layout(set = 0, binding = 2) uniform sampler2D Source;
layout(set = 0, binding = 3) uniform sampler2D OriginalHistory2;
void main() { color = texture(Source, uv) * params.GAIN * global.LAST + texture(OriginalHistory2, uv); }
"#;

    fn write(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glaze-compile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(name);
        std::fs::write(&file, text).unwrap();
        file
    }

    #[test]
    fn compiles_and_reflects_a_shader() {
        let preset = compile_preset(&write("ok.slang", SHADER)).unwrap();
        let r = &preset.passes[0].reflection;

        let push = r.push_constants.as_ref().unwrap();
        assert_eq!(push.size, 24);
        assert_eq!(push.members[1].name, "FrameCount");
        assert_eq!(push.members[1].ty, MemberType::Uint);
        assert!(
            !push.members[1].used,
            "FrameCount is declared but never read"
        );
        assert!(push.members[2].used);
        assert_eq!(push.members[2].offset, 20);

        let ubo = r.uniforms.as_ref().unwrap();
        assert_eq!(ubo.binding, 0);
        assert_eq!(ubo.members[0].ty, MemberType::Mat4);
        assert!(ubo.members[0].used, "only the vertex stage reads MVP");
        assert_eq!(ubo.members[1].offset, 64);
        // The array isn't addressable by name, but the member after it is.
        assert_eq!(ubo.members[2].name, "LAST");
        assert_eq!(ubo.members[2].offset, 128);
        assert_eq!(ubo.size, 132);

        let names: Vec<_> = r.textures.iter().map(|t| (&*t.name, t.binding)).collect();
        assert_eq!(names, [("Source", 2), ("OriginalHistory2", 3)]);
    }

    #[test]
    fn the_vertex_stage_writes_everything_that_is_read() {
        let inputs = "layout(location = 1) in vec3 a;\nlayout(location = 2) flat in int b;\n\
                      layout(location = 0) out vec4 color;";
        let text = SHADER
            .replace("layout(location = 0) out vec4 color;", inputs)
            .replace("color = ", "color = vec4(a, float(b)) + ");
        let source = ShaderSource::load(&write("read.slang", &text)).unwrap();
        let compile = |stage, text: &str| compile_glsl(stage, text).unwrap();
        let fragment = compile(Stage::Fragment, &source.fragment);

        let missing = unwritten(&compile(Stage::Vertex, &source.vertex), &fragment).unwrap();
        let found: Vec<_> = missing.iter().map(|v| (v.location, v.ty)).collect();
        let expected = [(1, Some(MemberType::Vec3)), (2, Some(MemberType::Int))];
        assert_eq!(found, expected);

        let pass = &compile_preset(&source.path).unwrap().passes[0];
        assert_eq!(unwritten(&pass.vertex, &fragment).unwrap(), []);
    }

    #[test]
    fn preset_values_replace_parameter_defaults() {
        write("over.slang", SHADER);
        let preset = write(
            "over.slangp",
            "shaders = 1\nshader0 = over.slang\nGAIN = 0.25\n",
        );
        assert_eq!(compile_preset(&preset).unwrap().parameters[0].default, 0.25);
    }

    #[test]
    fn compile_errors_name_the_file_and_stage() {
        let file = write("bad.slang", "#version 450\n#pragma stage vertex\nnope\n");
        let error = compile_preset(&file).unwrap_err().to_string();
        assert!(error.contains("bad.slang (vertex stage)"), "{error}");
    }

    #[test]
    fn damaged_cache_entries_are_ignored() {
        let dir = std::env::temp_dir().join(format!("glaze-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = Cache { dir };
        cache.store("k", &[1, 2, 3]);
        assert_eq!(cache.load("k"), Some(vec![1, 2, 3]));
        let file = cache.dir.join("k");
        let mut bytes = std::fs::read(&file).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&file, bytes).unwrap();
        assert_eq!(cache.load("k"), None);
        assert_eq!(cache.load("missing"), None);
    }
}
