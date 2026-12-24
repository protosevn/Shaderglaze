//! The `.slangp` preset format: `key = value` lines, optionally layered on top
//! of other presets with `#reference`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::{Error, Result};

/// Deep reference chains are legitimate (some bezel packs nest six levels), but
/// anything past this is a cycle.
const MAX_REFERENCE_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScaleAxis {
    /// Multiple of the previous pass' output.
    Source(f32),
    /// Multiple of the final viewport.
    Viewport(f32),
    /// Multiple of the chain's input image.
    Original(f32),
    /// Fixed size in pixels.
    Absolute(u32),
}

impl ScaleAxis {
    pub fn resolve(self, source: u32, viewport: u32, original: u32) -> u32 {
        let scaled = |base: u32, factor: f32| (base as f32 * factor).round() as u32;
        match self {
            Self::Source(f) => scaled(source, f),
            Self::Viewport(f) => scaled(viewport, f),
            Self::Original(f) => scaled(original, f),
            Self::Absolute(px) => px,
        }
        .max(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scale {
    pub x: ScaleAxis,
    pub y: ScaleAxis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WrapMode {
    #[default]
    ClampToBorder,
    ClampToEdge,
    Repeat,
    MirroredRepeat,
}

impl WrapMode {
    fn parse(value: &str) -> Self {
        match value {
            "clamp_to_edge" => Self::ClampToEdge,
            "repeat" => Self::Repeat,
            "mirrored_repeat" => Self::MirroredRepeat,
            _ => Self::ClampToBorder,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PresetPass {
    pub path: PathBuf,
    pub alias: Option<String>,
    /// `None` when the preset does not ask for a size. That matters for the
    /// last pass, which then renders at viewport size.
    pub scale: Option<Scale>,
    pub filter_linear: bool,
    pub mipmap_input: bool,
    pub float_framebuffer: bool,
    pub srgb_framebuffer: bool,
    pub wrap: WrapMode,
    /// `FrameCount` wraps at this value; 0 means it never does.
    pub frame_count_mod: u32,
}

impl PresetPass {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            alias: None,
            scale: None,
            filter_linear: false,
            mipmap_input: false,
            float_framebuffer: false,
            srgb_framebuffer: false,
            wrap: WrapMode::default(),
            frame_count_mod: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PresetTexture {
    pub name: String,
    pub path: PathBuf,
    pub linear: bool,
    pub mipmap: bool,
    pub wrap: WrapMode,
}

#[derive(Debug, Clone)]
pub struct Preset {
    pub path: PathBuf,
    pub passes: Vec<PresetPass>,
    pub textures: Vec<PresetTexture>,
    /// Parameter defaults the preset changes from what the shaders declare.
    pub overrides: BTreeMap<String, f32>,
}

impl Preset {
    /// Loads a `.slangp` preset, or wraps a lone `.slang` shader in one.
    pub fn load(path: &Path) -> Result<Self> {
        let is_shader = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("slang"));
        if is_shader {
            return Ok(Self {
                path: path.to_owned(),
                passes: vec![PresetPass::new(path.to_owned())],
                textures: Vec::new(),
                overrides: BTreeMap::new(),
            });
        }
        let mut entries = BTreeMap::new();
        read_entries(path, &mut entries, 0)?;
        Reader {
            entries: &entries,
            used: HashSet::new(),
        }
        .preset(path)
    }

    pub fn name(&self) -> String {
        self.path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// Whether a file describes a preset. Some only have parameter values for other
/// presets to `#reference`.
pub(crate) fn is_complete(path: &Path) -> bool {
    // One that cannot be read should be listed, and say why when it is picked.
    read_text(path).map_or(true, |text| {
        text.lines().any(|line| {
            let line = line.trim().trim_start_matches('\u{feff}');
            let key = line.split_once('=').map(|(key, _)| unquote(key));
            line.starts_with("#reference") || key == Some("shaders")
        })
    })
}

struct Entry {
    value: String,
    /// Paths are relative to the file that mentions them, which with
    /// `#reference` is not always the preset being loaded.
    base: PathBuf,
}

fn read_entries(path: &Path, entries: &mut BTreeMap<String, Entry>, depth: usize) -> Result<()> {
    if depth > MAX_REFERENCE_DEPTH {
        return Err(Error::Preset {
            path: path.to_owned(),
            message: "#reference nesting is too deep (is it circular?)".into(),
        });
    }
    let text = read_text(path)?;
    let base = path.parent().unwrap_or(Path::new("")).to_owned();

    for line in text.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if let Some(rest) = line.strip_prefix("#reference") {
            let target = unquote(rest);
            read_entries(&resolve_path(&base, target), entries, depth + 1)?;
        } else if line.starts_with('#') || line.starts_with("//") {
            continue;
        } else if let Some((key, value)) = line.split_once('=') {
            entries.insert(
                unquote(key).to_owned(),
                Entry {
                    value: unquote(value).to_owned(),
                    base: base.clone(),
                },
            );
        }
    }
    Ok(())
}

/// Returns the quoted part of a value, or the bare value without a trailing
/// comment.
fn unquote(raw: &str) -> &str {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('"') {
        return rest.split('"').next().unwrap_or_default().trim();
    }
    let end = [raw.find("//"), raw.find('#'), raw.find('"')]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(raw.len());
    raw[..end].trim()
}

struct Reader<'a> {
    entries: &'a BTreeMap<String, Entry>,
    used: HashSet<String>,
}

impl Reader<'_> {
    fn preset(mut self, path: &Path) -> Result<Preset> {
        let fail = |message: String| Error::Preset {
            path: path.to_owned(),
            message,
        };

        let count: usize = self
            .get("shaders")
            .ok_or_else(|| fail("missing the `shaders` pass count".into()))?
            .parse()
            .map_err(|_| fail("`shaders` is not a number".into()))?;
        if count == 0 {
            return Err(fail("the preset has no passes".into()));
        }

        let mut passes = Vec::with_capacity(count);
        for index in 0..count {
            let file = self
                .path(&format!("shader{index}"))
                .ok_or_else(|| fail(format!("missing `shader{index}`")))?;
            passes.push(self.pass(index, file));
        }

        let mut textures = Vec::new();
        for name in self.get("textures").unwrap_or_default().split(';') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let file = self
                .path(name)
                .ok_or_else(|| fail(format!("texture `{name}` has no path")))?;
            textures.push(PresetTexture {
                name: name.to_owned(),
                path: file,
                linear: self.flag(&format!("{name}_linear")),
                mipmap: self.flag(&format!("{name}_mipmap")),
                wrap: self.wrap(&format!("{name}_wrap_mode")),
            });
        }
        // An older way of listing overrides; the values are ordinary keys.
        self.get("parameters");

        // Whatever is left over is a parameter value.
        let overrides = self
            .entries
            .iter()
            .filter(|(key, _)| !self.used.contains(*key))
            .filter_map(|(key, entry)| Some((key.clone(), parse_number(&entry.value)?)))
            .collect();

        Ok(Preset {
            path: path.to_owned(),
            passes,
            textures,
            overrides,
        })
    }

    fn pass(&mut self, index: usize, path: PathBuf) -> PresetPass {
        PresetPass {
            path,
            alias: self.get(&format!("alias{index}")).filter(|a| !a.is_empty()),
            scale: self.scale(index),
            filter_linear: self.flag(&format!("filter_linear{index}")),
            mipmap_input: self.flag(&format!("mipmap_input{index}")),
            float_framebuffer: self.flag(&format!("float_framebuffer{index}")),
            srgb_framebuffer: self.flag(&format!("srgb_framebuffer{index}")),
            wrap: self.wrap(&format!("wrap_mode{index}")),
            frame_count_mod: self
                .get(&format!("frame_count_mod{index}"))
                .and_then(|v| parse_number(&v))
                .map_or(0, |v| v.max(0.0) as u32),
        }
    }

    fn scale(&mut self, index: usize) -> Option<Scale> {
        let both_type = self.get(&format!("scale_type{index}"));
        let both_factor = self.get(&format!("scale{index}"));
        let mut axis = |name: &str| {
            let kind = self.get(&format!("scale_type_{name}{index}"));
            let factor = self.get(&format!("scale_{name}{index}"));
            (
                kind.or_else(|| both_type.clone()),
                factor.or_else(|| both_factor.clone()),
            )
        };
        let (x, y) = (axis("x"), axis("y"));
        if x.0.is_none() && x.1.is_none() && y.0.is_none() && y.1.is_none() {
            return None;
        }
        let build = |(kind, factor): (Option<String>, Option<String>)| {
            let factor = factor.and_then(|f| parse_number(&f)).unwrap_or(1.0);
            match kind.as_deref() {
                Some("viewport") => ScaleAxis::Viewport(factor),
                Some("original") => ScaleAxis::Original(factor),
                Some("absolute") => ScaleAxis::Absolute(factor.max(1.0) as u32),
                _ => ScaleAxis::Source(factor),
            }
        };
        Some(Scale {
            x: build(x),
            y: build(y),
        })
    }

    fn get(&mut self, key: &str) -> Option<String> {
        let entry = self.entries.get(key)?;
        self.used.insert(key.to_owned());
        Some(entry.value.clone())
    }

    fn path(&mut self, key: &str) -> Option<PathBuf> {
        let value = self.get(key).filter(|v| !v.is_empty())?;
        let base = &self.entries[key].base;
        let path = resolve_path(base, &value);
        if !path.exists() {
            // Some collections have copies of presets one folder further down,
            // with the paths of the original.
            let above = resolve_path(&base.join(".."), &value);
            if above.exists() {
                return Some(above);
            }
        }
        Some(path)
    }

    fn flag(&mut self, key: &str) -> bool {
        self.get(key)
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    }

    fn wrap(&mut self, key: &str) -> WrapMode {
        self.get(key)
            .map(|v| WrapMode::parse(&v))
            .unwrap_or_default()
    }
}

/// Accepts C-style literals such as `1.0f`, which some presets contain.
pub(crate) fn parse_number(value: &str) -> Option<f32> {
    let value = value.trim();
    value
        .parse()
        .or_else(|_| value.trim_end_matches(['f', 'F']).parse())
        .ok()
}

/// Shader packs are not reliably UTF-8, but everything that matters is ASCII.
pub(crate) fn read_text(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).map_err(|source| Error::Read {
        path: path.to_owned(),
        source,
    })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Joins a path from a shader pack onto its base directory.
///
/// Many packs are written on Windows, so backslashes are accepted and, if the
/// exact name does not exist, a case-insensitive match is tried.
pub(crate) fn resolve_path(base: &Path, relative: &str) -> PathBuf {
    let joined = normalize(&base.join(relative.replace('\\', "/")));
    if joined.exists() {
        return joined;
    }
    match_ignoring_case(&joined).unwrap_or(joined)
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn match_ignoring_case(path: &Path) -> Option<PathBuf> {
    let mut found = PathBuf::new();
    for part in path.components() {
        let exact = found.join(part);
        if exact.exists() {
            found = exact;
            continue;
        }
        let wanted = part.as_os_str().to_string_lossy();
        let dir = if found.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &found
        };
        found = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&wanted)
            })?
            .path();
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glaze-preset-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn textures_may_be_one_folder_further_up() {
        let dir = dir("above");
        std::fs::create_dir_all(dir.join("copies/tv")).unwrap();
        std::fs::write(dir.join("mask.png"), "").unwrap();
        let text = "shaders = 1\nshader0 = a.slang\ntextures = \"A;B\"\n\
                    A = ../mask.png\nB = ../none.png\n";
        let file = dir.join("copies/tv/a.slangp");
        std::fs::write(&file, text).unwrap();
        let textures = Preset::load(&file).unwrap().textures;
        assert_eq!(textures[0].path, dir.join("mask.png"));
        // One that is nowhere is reported where it should have been.
        assert_eq!(textures[1].path, dir.join("copies/none.png"));
    }

    #[test]
    fn values_lose_quotes_and_comments() {
        assert_eq!(unquote(r#" "a b.slang" // note"#), "a b.slang");
        assert_eq!(unquote(" 1.5 # note"), "1.5");
        assert_eq!(unquote(" true // note"), "true");
        assert_eq!(unquote(""), "");
        assert_eq!(parse_number("2.0f"), Some(2.0));
        assert_eq!(parse_number("nope"), None);
    }

    #[test]
    fn reads_passes_scales_textures_and_overrides() {
        let dir = dir("full");
        let file = dir.join("a.slangp");
        std::fs::write(
            &file,
            r#"
shaders = "2"
shader0 = first.slang
scale_type0 = source
scale0 = 2.0
alias0 = "Half"
mipmap_input0 = true
shader1 = "sub/second.slang"
scale_type_x1 = viewport
scale_x1 = 0.5
scale_type_y1 = absolute
scale_y1 = 240
wrap_mode1 = "mirrored_repeat"
frame_count_mod1 = 60
textures = "Mask;Noise"
Mask = mask.png
Mask_linear = true
Noise = noise.png
Noise_wrap_mode = "repeat"
GAIN = 1.25
"#,
        )
        .unwrap();
        let preset = Preset::load(&file).unwrap();
        assert_eq!(preset.passes.len(), 2);
        let first = &preset.passes[0];
        assert_eq!(first.alias.as_deref(), Some("Half"));
        assert!(first.mipmap_input && !first.filter_linear);
        assert_eq!(first.scale.unwrap().x, ScaleAxis::Source(2.0));
        let second = &preset.passes[1];
        assert_eq!(second.path, dir.join("sub/second.slang"));
        assert_eq!(second.scale.unwrap().x, ScaleAxis::Viewport(0.5));
        assert_eq!(second.scale.unwrap().y, ScaleAxis::Absolute(240));
        assert_eq!(second.wrap, WrapMode::MirroredRepeat);
        assert_eq!(second.frame_count_mod, 60);
        assert_eq!(preset.textures.len(), 2);
        assert!(preset.textures[0].linear);
        assert_eq!(preset.textures[1].wrap, WrapMode::Repeat);
        assert_eq!(preset.overrides.len(), 1);
        assert_eq!(preset.overrides["GAIN"], 1.25);
    }

    #[test]
    fn references_layer_and_keep_their_own_base_directory() {
        let dir = dir("reference");
        std::fs::create_dir_all(dir.join("base")).unwrap();
        std::fs::write(
            dir.join("base/base.slangp"),
            "shaders = 1\nshader0 = pass.slang\nGAIN = 1.0\nKEEP = 3\n",
        )
        .unwrap();
        let top = dir.join("top.slangp");
        std::fs::write(&top, "#reference \"base/base.slangp\"\nGAIN = 2.0\n").unwrap();
        let preset = Preset::load(&top).unwrap();
        assert_eq!(preset.passes[0].path, dir.join("base/pass.slang"));
        assert_eq!(preset.overrides["GAIN"], 2.0);
        assert_eq!(preset.overrides["KEEP"], 3.0);
    }

    #[test]
    fn circular_references_are_reported() {
        let dir = dir("cycle");
        let file = dir.join("loop.slangp");
        std::fs::write(&file, "#reference \"loop.slangp\"\n").unwrap();
        assert!(matches!(Preset::load(&file), Err(Error::Preset { .. })));
    }

    #[test]
    fn windows_style_paths_resolve() {
        let dir = dir("case");
        std::fs::create_dir_all(dir.join("Shaders")).unwrap();
        std::fs::write(dir.join("Shaders/Pass.slang"), "").unwrap();
        assert_eq!(
            resolve_path(&dir, r"shaders\pass.slang"),
            dir.join("Shaders/Pass.slang")
        );
        assert_eq!(
            resolve_path(&dir, r"other\..\Shaders\Pass.slang"),
            dir.join("Shaders/Pass.slang")
        );
    }

    #[test]
    fn scale_rounds_and_never_reaches_zero() {
        assert_eq!(ScaleAxis::Source(0.5).resolve(321, 0, 0), 161);
        assert_eq!(ScaleAxis::Viewport(0.0001).resolve(0, 100, 0), 1);
        assert_eq!(ScaleAxis::Original(2.0).resolve(1, 1, 240), 480);
    }
}
