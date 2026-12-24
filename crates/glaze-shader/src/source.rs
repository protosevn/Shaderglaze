//! The `.slang` format: Vulkan GLSL holding both stages in one file, with
//! `#pragma` lines for stages, parameters and the framebuffer format.

use std::path::{Path, PathBuf};

use crate::preset::{parse_number, read_text, resolve_path};
use crate::{Error, Result};

const MAX_INCLUDE_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct Parameter {
    pub name: String,
    pub description: String,
    pub default: f32,
    pub min: f32,
    pub max: f32,
    pub step: f32,
}

impl Parameter {
    /// Shader authors use parameters without a useful range as headings in the
    /// list: from 0 to 0, or a single tiny step for frontends that hide those.
    pub fn is_heading(&self) -> bool {
        let range = self.max - self.min;
        range < 0.0011 || (range < 0.011 && self.step >= range)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ShaderSource {
    pub path: PathBuf,
    pub vertex: String,
    pub fragment: String,
    pub name: Option<String>,
    pub format: Option<String>,
    pub parameters: Vec<Parameter>,
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Both,
    Vertex,
    Fragment,
}

impl ShaderSource {
    pub fn load(path: &Path) -> Result<Self> {
        let mut lines = Vec::new();
        expand_includes(path, &mut lines, 0)?;
        Self::parse(path, &lines)
    }

    fn parse(path: &Path, lines: &[String]) -> Result<Self> {
        let mut out = Self {
            path: path.to_owned(),
            ..Self::default()
        };
        let mut stage = Stage::Both;

        for line in lines {
            if let Some(pragma) = pragma(line) {
                let (word, rest) = split_word(pragma);
                match word {
                    "stage" => {
                        stage = match rest.trim() {
                            "vertex" => Stage::Vertex,
                            "fragment" => Stage::Fragment,
                            other => {
                                return Err(Error::Shader {
                                    path: path.to_owned(),
                                    message: format!("unknown stage `{other}`"),
                                });
                            }
                        };
                        continue;
                    }
                    "name" => {
                        out.name = Some(rest.trim().to_owned());
                        continue;
                    }
                    "format" => {
                        out.format = Some(rest.trim().to_owned());
                        continue;
                    }
                    "parameter" => {
                        // Shared includes repeat declarations in every pass.
                        if let Some(p) = parse_parameter(rest)
                            && !out.parameters.iter().any(|q| q.name == p.name)
                        {
                            out.parameters.push(p);
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            if stage != Stage::Fragment {
                out.vertex.push_str(line);
                out.vertex.push('\n');
            }
            if stage != Stage::Vertex {
                out.fragment.push_str(line);
                out.fragment.push('\n');
            }
        }
        Ok(out)
    }
}

fn directive<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = line.trim_start().strip_prefix('#')?.trim_start();
    let rest = rest.strip_prefix(name)?;
    (rest.is_empty() || rest.starts_with([' ', '\t', '"', '<'])).then_some(rest)
}

fn pragma(line: &str) -> Option<&str> {
    directive(line, "pragma").map(str::trim_start)
}

fn split_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    text.split_once(char::is_whitespace).unwrap_or((text, ""))
}

/// `NAME "Description" default min max [step]`
fn parse_parameter(text: &str) -> Option<Parameter> {
    let (name, rest) = split_word(text);
    let (_, rest) = rest.split_once('"')?;
    let (description, numbers) = rest.split_once('"')?;
    let numbers: Vec<f32> = numbers.split_whitespace().map_while(parse_number).collect();
    let [default, min, max, ref step @ ..] = numbers[..] else {
        return None;
    };
    let step = match step.first() {
        Some(&s) if s > 0.0 => s,
        _ => (max - min).abs() / 100.0,
    };
    Some(Parameter {
        name: name.to_owned(),
        description: description.trim().to_owned(),
        default,
        min,
        max,
        step,
    })
}

fn expand_includes(path: &Path, lines: &mut Vec<String>, depth: usize) -> Result<()> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err(Error::Shader {
            path: path.to_owned(),
            message: "#include nesting is too deep (is it circular?)".into(),
        });
    }
    let text = read_text(path)?;
    let base = path.parent().unwrap_or(Path::new(""));
    for line in text.trim_start_matches('\u{feff}').lines() {
        let optional = pragma(line).and_then(|p| p.strip_prefix("include_optional"));
        let target = directive(line, "include").or(optional).and_then(quoted);
        let Some(target) = target else {
            lines.push(line.to_owned());
            continue;
        };
        let file = resolve_path(base, target);
        if optional.is_some() && !file.exists() {
            continue;
        }
        expand_includes(&file, lines, depth + 1)?;
    }
    Ok(())
}

fn quoted(text: &str) -> Option<&str> {
    text.split('"').nth(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_have_no_useful_range() {
        let parameter = |max, step| Parameter {
            name: String::new(),
            description: String::new(),
            default: 0.0,
            min: 0.0,
            max,
            step,
        };
        for (max, step) in [(0.0, 0.0), (0.01, 0.01), (0.001, 0.0001), (0.0001, 1.0)] {
            assert!(parameter(max, step).is_heading(), "{max} {step}");
        }
        for (max, step) in [(1.0, 1.0), (0.01, 0.001), (0.05, 0.05)] {
            assert!(!parameter(max, step).is_heading(), "{max} {step}");
        }
    }

    fn parse(text: &str) -> ShaderSource {
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        ShaderSource::parse(Path::new("t.slang"), &lines).unwrap()
    }

    #[test]
    fn splits_stages_and_shares_the_preamble() {
        let s = parse("#version 450\nA\n#pragma stage vertex\nV\n#pragma stage fragment\nF\n");
        assert_eq!(s.vertex, "#version 450\nA\nV\n");
        assert_eq!(s.fragment, "#version 450\nA\nF\n");
    }

    #[test]
    fn reads_pragmas() {
        let s = parse(
            "#pragma name Blur\n #pragma format R16G16B16A16_SFLOAT\n\
             #pragma parameter A \"Gain amount\" 1.0 0.0 2.0 0.1\n\
             #pragma parameter A \"Repeated\" 9.0 0.0 9.0 0.1\n\
             #pragma parameter H \"[ Heading ]\" 0.0 0.0 0.0 0.0\n\
             #pragma parameter B \"No step\" 5 0 10\n",
        );
        assert_eq!(s.name.as_deref(), Some("Blur"));
        assert_eq!(s.format.as_deref(), Some("R16G16B16A16_SFLOAT"));
        assert_eq!(s.parameters.len(), 3);
        assert_eq!(s.parameters[0].description, "Gain amount");
        assert_eq!(s.parameters[0].step, 0.1);
        assert!(s.parameters[1].is_heading());
        assert_eq!(s.parameters[2].step, 0.1);
        assert!(s.vertex.is_empty());
    }

    #[test]
    fn unknown_pragmas_reach_the_compiler() {
        assert_eq!(
            parse("#pragma optimize(on)\n").vertex,
            "#pragma optimize(on)\n"
        );
    }

    #[test]
    fn unknown_stage_is_an_error() {
        let lines = vec!["#pragma stage compute".to_owned()];
        assert!(ShaderSource::parse(Path::new("t"), &lines).is_err());
    }
}
