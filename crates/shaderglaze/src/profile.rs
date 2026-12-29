//! Profiles: a shader with its settings, saved to a file.
//!
//! The format is the one ShaderGlass uses, so profiles can be exchanged with
//! it. Lines look like `Key "value"`; unknown keys are skipped, because some of
//! ShaderGlass' settings only make sense on Windows.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use glaze_render::{Aspect, Crop, DisplayOptions, Zoom};

use crate::hdr::Hdr;
use crate::parts::Parts;

pub const EXTENSION: &str = "sgp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShaderRef {
    /// Found by name, so that it works on another computer.
    Library {
        category: String,
        name: String,
    },
    File(PathBuf),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub shader: Option<ShaderRef>,
    pub display: DisplayOptions,
    /// Draw on every n-th refresh of the screen.
    pub frame_divisor: u32,
    pub parts: Parts,
    pub hdr: Hdr,
    pub cursor: bool,
    /// Parameters that differ from the shader's defaults.
    pub parameters: Vec<(String, f32)>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            shader: None,
            display: DisplayOptions::default(),
            frame_divisor: 1,
            parts: Parts::Automatic,
            hdr: Hdr::Automatic,
            cursor: true,
            parameters: Vec::new(),
        }
    }
}

impl Profile {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let mut profile = Self::parse(&text)
            .with_context(|| format!("{} is not a usable profile", path.display()))?;
        if let Some(ShaderRef::File(shader)) = &mut profile.shader
            && shader.is_relative()
            && let Some(folder) = path.parent()
        {
            *shader = folder.join(&shader);
        }
        Ok(profile)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        std::fs::write(path, self.to_text())
            .with_context(|| format!("could not write {}", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let mut profile = Self::default();
        let (mut category, mut name) = (String::new(), None);
        let mut versioned = false;
        for line in text.lines() {
            let Some((key, value)) = split_line(line) else {
                continue;
            };
            let value = value.as_str();
            let on = value == "1";
            match key {
                "ProfileVersion" => {
                    if !value.starts_with("1.") {
                        bail!("it was made by a newer version ({value})");
                    }
                    versioned = true;
                }
                "PixelSize" => {
                    if let Some(size) = number(value).filter(|&s| s >= 1.0) {
                        profile.display.pixel_size = size;
                    }
                }
                "AutoPixelSize" => profile.display.automatic = on,
                "Lines" => {
                    profile.display.lines = value.parse().ok().filter(|&lines| lines > 0);
                }
                "AspectRatio" => {
                    if let Some(ratio) = number(value) {
                        profile.display.aspect = if ratio > 0.0 {
                            Aspect::PixelRatio(exact_ratio(ratio))
                        } else {
                            Aspect::Stretch
                        };
                    }
                }
                "OutputScale" => {
                    profile.display.zoom = match number(value) {
                        Some(percent) if percent > 0.0 => Zoom::Fixed(percent / 100.0),
                        _ => Zoom::Fit,
                    }
                }
                "FrameSkip" => {
                    if let Ok(divisor) = value.parse() {
                        profile.frame_divisor = std::cmp::max(divisor, 1);
                    }
                }
                "SubFrames" => {
                    profile.parts = match value.parse() {
                        Ok(count @ 1..) => Parts::Fixed(count),
                        _ => Parts::Automatic,
                    }
                }
                "Hdr" => {
                    profile.hdr = match value {
                        "On" => Hdr::On,
                        "Off" => Hdr::Off,
                        _ => Hdr::Automatic,
                    }
                }
                "HdrWhite" => {
                    if let Some(white) = number(value).filter(|w| *w > 0.0) {
                        profile.display.white = white;
                    }
                }
                "FlipH" => profile.display.flip_horizontal = on,
                "FlipV" => profile.display.flip_vertical = on,
                "Vertical" => profile.display.rotated = on,
                "CaptureCursor" => profile.cursor = on,
                "CroppedArea" => {
                    let edges: Vec<u32> = value
                        .split_whitespace()
                        .map(|n| n.parse().unwrap_or(0))
                        .collect();
                    if let [left, top, right, bottom] = edges[..] {
                        profile.display.crop = Crop {
                            left,
                            top,
                            right,
                            bottom,
                        };
                    }
                }
                "ShaderCategory" => category = value.to_owned(),
                "ShaderName" => name = Some(value.to_owned()),
                "ShaderPath" => {
                    profile.shader = Some(ShaderRef::File(value.replace('\\', "/").into()));
                }
                _ => {
                    // Written as `Param-<pass>-<name>`. Parameters are shared
                    // by all passes here, as they are in RetroArch.
                    let parameter = key
                        .strip_prefix("Param-")
                        .and_then(|rest| rest.split_once('-'))
                        .map(|(_, name)| name);
                    if let (Some(name), Some(value)) = (parameter, number(value)) {
                        profile.parameters.retain(|(n, _)| n != name);
                        profile.parameters.push((name.to_owned(), value));
                    }
                }
            }
        }
        if !versioned {
            bail!("it has no version");
        }
        if let Some(name) = name {
            profile.shader = Some(ShaderRef::Library { category, name });
        }
        Ok(profile)
    }

    fn to_text(&self) -> String {
        let mut text = String::new();
        let mut line = |key: &str, value: &dyn std::fmt::Display| {
            let value = value.to_string().replace('\\', "\\\\").replace('"', "\\\"");
            writeln!(text, "{key} \"{value}\"").expect("writing to a string cannot fail");
        };
        let display = &self.display;
        line("ProfileVersion", &"1.1");
        line("PixelSize", &display.pixel_size);
        // ShaderGlass does not have the next two, and skips them.
        if display.automatic {
            line("AutoPixelSize", &1);
        }
        if let Some(lines) = display.lines {
            line("Lines", &lines);
        }
        match display.aspect {
            // The names ShaderGlass gives its presets.
            Aspect::PixelRatio(0.9375) => line("AspectRatio", &"0.94"),
            Aspect::PixelRatio(r) if (r - SNES).abs() < 1e-4 => line("AspectRatio", &"0.86"),
            Aspect::PixelRatio(2.0) => line("AspectRatio", &"2.0"),
            Aspect::PixelRatio(ratio) => line("AspectRatio", &ratio),
            Aspect::Stretch => line("AspectRatio", &"0"),
        }
        match &self.shader {
            Some(ShaderRef::Library { category, name }) => {
                line("ShaderCategory", category);
                line("ShaderName", name);
            }
            Some(ShaderRef::File(path)) => line("ShaderPath", &path.display()),
            None => {}
        }
        line("FrameSkip", &self.frame_divisor);
        // Not in ShaderGlass, either.
        if let Parts::Fixed(count) = self.parts {
            line("SubFrames", &count);
        }
        match self.hdr {
            Hdr::Automatic => {}
            Hdr::Off => line("Hdr", &"Off"),
            Hdr::On => line("Hdr", &"On"),
        }
        if display.white != DisplayOptions::default().white {
            line("HdrWhite", &display.white);
        }
        match display.zoom {
            Zoom::Fit => line("OutputScale", &"Free"),
            Zoom::Fixed(scale) => line("OutputScale", &(scale * 100.0)),
        }
        line("FlipH", &u8::from(display.flip_horizontal));
        line("FlipV", &u8::from(display.flip_vertical));
        line("Vertical", &u8::from(display.rotated));
        line("CaptureCursor", &u8::from(self.cursor));
        let crop = display.crop;
        if crop != Crop::default() {
            line(
                "CroppedArea",
                &format_args!("{} {} {} {}", crop.left, crop.top, crop.right, crop.bottom),
            );
        }
        for (name, value) in &self.parameters {
            line(&format!("Param-0-{name}"), value);
        }
        text
    }
}

/// Eight pixels shown in the width of seven.
pub const SNES: f32 = 6.0 / 7.0;

/// ShaderGlass writes shortened names for ratios that are not round.
fn exact_ratio(ratio: f32) -> f32 {
    match ratio {
        0.94 => 0.9375,
        0.86 => SNES,
        other => other,
    }
}

fn number(text: &str) -> Option<f32> {
    text.trim().parse().ok().filter(|n: &f32| n.is_finite())
}

/// Splits `Key "value"`, undoing the escapes C++'s `std::quoted` writes.
fn split_line(line: &str) -> Option<(&str, String)> {
    let (key, rest) = line.trim().split_once(char::is_whitespace)?;
    let rest = rest.trim();
    let Some(quoted) = rest.strip_prefix('"') else {
        return Some((key, rest.to_owned()));
    };
    let mut value = String::new();
    let mut characters = quoted.chars();
    while let Some(c) = characters.next() {
        match c {
            '"' => break,
            '\\' => value.extend(characters.next()),
            other => value.push(other),
        }
    }
    Some((key, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_shaderglass_profile() {
        let text = r#"ProfileVersion "1.1"
PixelSize "4.5"
DPIScaling "0"
AspectRatio "0.94"
ShaderCategory "crt"
ShaderName "crt-geom"
FrameSkip "3"
OutputScale "150"
FlipH "0"
FlipV "1"
Vertical "0"
Clone "1"
CaptureCursor "0"
InputArea "0 0 0 0"
CroppedArea "1 2 3 4"
CaptureWindow "Some \"game\""
Param-0-CRTgamma "2.500000"
Param-12-my-odd-name "1.0"
"#;
        let profile = Profile::parse(text).unwrap();
        assert_eq!(profile.display.pixel_size, 4.5);
        assert_eq!(profile.display.aspect, Aspect::PixelRatio(0.9375));
        assert_eq!(profile.display.zoom, Zoom::Fixed(1.5));
        assert!(profile.display.flip_vertical && !profile.display.flip_horizontal);
        assert_eq!(profile.display.crop.bottom, 4);
        assert_eq!(profile.frame_divisor, 3);
        assert!(!profile.cursor);
        assert_eq!(
            profile.shader,
            Some(ShaderRef::Library {
                category: "crt".into(),
                name: "crt-geom".into()
            })
        );
        assert_eq!(
            profile.parameters,
            [("CRTgamma".into(), 2.5), ("my-odd-name".into(), 1.0)]
        );
    }

    #[test]
    fn survives_a_round_trip() {
        let mut profile = Profile {
            shader: Some(ShaderRef::File("/shaders/a \"b\"/c.slangp".into())),
            frame_divisor: 2,
            parts: Parts::Fixed(4),
            hdr: Hdr::On,
            cursor: false,
            parameters: vec![("A".into(), 0.1), ("B".into(), -3.0)],
            ..Default::default()
        };
        profile.display.rotated = true;
        profile.display.crop.left = 7;
        profile.display.lines = Some(216);
        profile.display.automatic = true;
        for aspect in [
            Aspect::Stretch,
            Aspect::PixelRatio(1.2),
            Aspect::PixelRatio(0.9375),
            Aspect::PixelRatio(SNES),
            Aspect::PixelRatio(1.37),
        ] {
            for zoom in [Zoom::Fit, Zoom::Fixed(2.5)] {
                profile.display.aspect = aspect;
                profile.display.zoom = zoom;
                assert_eq!(Profile::parse(&profile.to_text()).unwrap(), profile);
            }
        }
    }

    #[test]
    fn bad_values_keep_the_defaults() {
        let text = "ProfileVersion \"1.0\"\nPixelSize \"x\"\nLines \"0\"\nAspectRatio \"nan\"\nFrameSkip \"0\"";
        assert_eq!(Profile::parse(text).unwrap(), Profile::default());
    }

    #[test]
    fn other_files_are_rejected() {
        assert!(Profile::parse("hello world").is_err());
        assert!(Profile::parse("ProfileVersion \"2.0\"").is_err());
    }
}
