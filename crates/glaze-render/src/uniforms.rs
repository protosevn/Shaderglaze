//! Maps the names a slang shader uses to what the renderer can supply.

use glaze_shader::{CompiledPreset, MemberType};

use crate::geometry::Size;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextureRef {
    /// The previous pass' output, or the input image for the first pass.
    Source,
    /// The input image this many frames ago; 0 is the current one.
    History(usize),
    Output(usize),
    /// What a pass produced in the previous frame.
    Feedback(usize),
    Lut(usize),
}

impl TextureRef {
    /// Resolves a sampler name as seen by pass `pass`.
    pub fn from_name(name: &str, pass: usize, preset: &CompiledPreset) -> Option<Self> {
        let count = preset.passes.len();
        // A pass that names one which has not run yet can only mean the result
        // from last time.
        let output = |index: usize| {
            if index < pass {
                Self::Output(index)
            } else {
                Self::Feedback(index)
            }
        };
        let alias = |name: &str| {
            preset
                .passes
                .iter()
                .position(|p| p.alias.as_deref() == Some(name))
        };
        let numbered = |prefix: &str| name.strip_prefix(prefix)?.parse::<usize>().ok();

        match name {
            "Source" => return Some(Self::Source),
            "Original" => return Some(Self::History(0)),
            _ => {}
        }
        if let Some(index) = alias(name) {
            return Some(output(index));
        }
        if let Some(index) = name.strip_suffix("Feedback").and_then(alias) {
            return Some(Self::Feedback(index));
        }
        if let Some(index) = preset.luts.iter().position(|l| l.name == name) {
            return Some(Self::Lut(index));
        }
        if let Some(n) = numbered("OriginalHistory") {
            return Some(Self::History(n));
        }
        if let Some(n) = numbered("PassOutput").filter(|&n| n < count) {
            return Some(output(n));
        }
        if let Some(n) = numbered("PassFeedback").filter(|&n| n < count) {
            return Some(Self::Feedback(n));
        }
        numbered("User")
            .filter(|&n| n < preset.luts.len())
            .map(Self::Lut)
    }

    /// Resolves the name of a size uniform: `SourceSize`, `PassOutputSize3`,
    /// `BlurSize` and so on.
    fn from_size_name(name: &str, pass: usize, preset: &CompiledPreset) -> Option<Self> {
        if let Some(texture) = name.strip_suffix("Size") {
            return Self::from_name(texture, pass, preset);
        }
        // Numbered ones carry the index at the very end.
        let digits = name.trim_end_matches(|c: char| c.is_ascii_digit());
        let index = &name[digits.len()..];
        let texture = digits.strip_suffix("Size")?;
        if index.is_empty() {
            return None;
        }
        Self::from_name(&format!("{texture}{index}"), pass, preset)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Uniform {
    Mvp,
    OutputSize,
    FinalViewportSize,
    TextureSize(TextureRef),
    FrameCount,
    /// Of the frame, if it is shown in several.
    Part,
    Parts,
    /// 1 if the picture is for an HDR screen.
    HdrMode,
    /// How bright white is there.
    BrightnessNits,
    /// Index into the preset's parameters.
    Parameter(usize),
    ConstantInt(i32),
    ConstantFloat(f32),
    OriginalAspect,
    /// Not something this renderer knows; left at zero.
    Unknown,
}

impl Uniform {
    pub fn from_name(name: &str, pass: usize, preset: &CompiledPreset) -> Self {
        // Parameters win, so a shader can declare one with a built-in's name.
        if let Some(index) = preset.parameters.iter().position(|p| p.name == name) {
            return Self::Parameter(index);
        }
        match name {
            "MVP" => Self::Mvp,
            "OutputSize" => Self::OutputSize,
            "FinalViewportSize" => Self::FinalViewportSize,
            "FrameCount" => Self::FrameCount,
            "CurrentSubFrame" => Self::Part,
            "TotalSubFrames" => Self::Parts,
            "FrameDirection" => Self::ConstantInt(1),
            "HDRMode" => Self::HdrMode,
            "BrightnessNits" => Self::BrightnessNits,
            "Rotation" | "ExpandGamut" => Self::ConstantInt(0),
            "FrameTimeDelta" => Self::ConstantInt(16_667),
            "OriginalFPS" => Self::ConstantFloat(60.0),
            "OriginalAspect" | "OriginalAspectRotated" => Self::OriginalAspect,
            _ => TextureRef::from_size_name(name, pass, preset)
                .map_or(Self::Unknown, Self::TextureSize),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Value {
    Float(f32),
    Int(i32),
    Vec4([f32; 4]),
    Mat4([f32; 16]),
}

impl From<Size> for Value {
    fn from(size: Size) -> Self {
        Self::Vec4(size.as_vec4())
    }
}

/// Writes a value the way the shader declared the member. Shaders disagree on
/// whether counters are `uint`, `int` or `float`, so scalars are converted.
pub(crate) fn write(block: &mut [u8], offset: u32, ty: MemberType, value: Value) {
    let Some(target) = block.get_mut(offset as usize..) else {
        return;
    };
    let mut put = |bytes: &[u8]| {
        let length = bytes.len().min(target.len());
        target[..length].copy_from_slice(&bytes[..length]);
    };
    match (ty, value) {
        (MemberType::Float, Value::Float(v)) => put(&v.to_ne_bytes()),
        (MemberType::Float, Value::Int(v)) => put(&(v as f32).to_ne_bytes()),
        (MemberType::Int | MemberType::Uint, Value::Int(v)) => put(&v.to_ne_bytes()),
        (MemberType::Int, Value::Float(v)) => put(&(v as i32).to_ne_bytes()),
        (MemberType::Uint, Value::Float(v)) => put(&(v as u32).to_ne_bytes()),
        (MemberType::Vec2, Value::Vec4(v)) => put(bytemuck::cast_slice(&v[..2])),
        (MemberType::Vec3, Value::Vec4(v)) => put(bytemuck::cast_slice(&v[..3])),
        (MemberType::Vec4, Value::Vec4(v)) => put(bytemuck::cast_slice(&v)),
        (MemberType::Mat4, Value::Mat4(v)) => put(bytemuck::cast_slice(&v)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use glaze_shader::{CompiledPass, Lut, Parameter, PresetPass, Reflection, WrapMode};

    use super::*;

    fn preset() -> CompiledPreset {
        let pass = |alias: Option<&str>| CompiledPass {
            config: PresetPass::new(PathBuf::new()),
            alias: alias.map(str::to_owned),
            format: None,
            vertex: vec![],
            fragment: vec![],
            reflection: Reflection::default(),
        };
        CompiledPreset {
            name: String::new(),
            path: PathBuf::new(),
            passes: vec![pass(Some("Blur")), pass(None), pass(Some("Glow"))],
            luts: vec![Lut {
                name: "Mask".into(),
                path: PathBuf::new(),
                linear: false,
                mipmap: false,
                wrap: WrapMode::default(),
            }],
            parameters: vec![Parameter {
                name: "GAIN".into(),
                description: String::new(),
                default: 1.0,
                min: 0.0,
                max: 1.0,
                step: 0.1,
            }],
        }
    }

    #[test]
    fn texture_names() {
        let p = preset();
        let at = |name, pass| TextureRef::from_name(name, pass, &p);
        assert_eq!(at("Source", 1), Some(TextureRef::Source));
        assert_eq!(at("Original", 1), Some(TextureRef::History(0)));
        assert_eq!(at("OriginalHistory3", 1), Some(TextureRef::History(3)));
        assert_eq!(at("Blur", 1), Some(TextureRef::Output(0)));
        assert_eq!(at("BlurFeedback", 1), Some(TextureRef::Feedback(0)));
        assert_eq!(at("PassOutput0", 2), Some(TextureRef::Output(0)));
        assert_eq!(at("PassFeedback2", 0), Some(TextureRef::Feedback(2)));
        assert_eq!(at("Mask", 0), Some(TextureRef::Lut(0)));
        assert_eq!(at("PassOutput9", 2), None);
        assert_eq!(at("Nonsense", 2), None);
    }

    #[test]
    fn naming_a_later_pass_means_its_previous_frame() {
        let p = preset();
        assert_eq!(
            TextureRef::from_name("Glow", 0, &p),
            Some(TextureRef::Feedback(2))
        );
        assert_eq!(
            TextureRef::from_name("Glow", 2, &p),
            Some(TextureRef::Feedback(2))
        );
    }

    #[test]
    fn uniform_names() {
        let p = preset();
        let at = |name| Uniform::from_name(name, 2, &p);
        assert_eq!(at("SourceSize"), Uniform::TextureSize(TextureRef::Source));
        assert_eq!(
            at("OriginalSize"),
            Uniform::TextureSize(TextureRef::History(0))
        );
        assert_eq!(
            at("OriginalHistorySize2"),
            Uniform::TextureSize(TextureRef::History(2))
        );
        assert_eq!(
            at("PassOutputSize1"),
            Uniform::TextureSize(TextureRef::Output(1))
        );
        assert_eq!(
            at("PassFeedbackSize1"),
            Uniform::TextureSize(TextureRef::Feedback(1))
        );
        assert_eq!(at("BlurSize"), Uniform::TextureSize(TextureRef::Output(0)));
        assert_eq!(at("MaskSize"), Uniform::TextureSize(TextureRef::Lut(0)));
        assert_eq!(at("GAIN"), Uniform::Parameter(0));
        assert_eq!(at("FinalViewportSize"), Uniform::FinalViewportSize);
        assert_eq!(at("Whatever"), Uniform::Unknown);
    }

    #[test]
    fn scalars_are_converted_and_writes_stay_in_bounds() {
        let mut block = [0u8; 8];
        write(&mut block, 0, MemberType::Float, Value::Int(3));
        write(&mut block, 4, MemberType::Uint, Value::Float(7.9));
        assert_eq!(block[..4], 3.0f32.to_ne_bytes());
        assert_eq!(block[4..], 7u32.to_ne_bytes());
        write(&mut block, 4, MemberType::Vec4, Value::Vec4([1.0; 4]));
        write(&mut block, 400, MemberType::Float, Value::Float(1.0));
    }
}
