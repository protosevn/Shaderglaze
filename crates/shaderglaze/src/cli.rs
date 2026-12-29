//! The command line. Without a subcommand it opens the window.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use glaze_render::{Aspect, Context, DisplayOptions, Size, SourceFrame};
use glaze_shader::{CompiledPreset, Library};

use crate::engine;
use crate::profile::{self, Profile};

/// Real-time shader effects for screens, windows, cameras and images.
#[derive(Debug, Parser)]
#[command(version, args_conflicts_with_subcommands = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Task>,
    #[command(flatten)]
    pub window: WindowArgs,
}

#[derive(Debug, Clone, Default, Args)]
pub struct WindowArgs {
    /// A profile (.sgp), a shader (.slangp or .slang) or an image to open
    pub files: Vec<PathBuf>,
    /// Ask for a screen or window to capture right away
    #[arg(short, long)]
    pub capture: bool,
    /// Capture a camera whose name contains this
    #[arg(long, value_name = "NAME", conflicts_with = "capture")]
    pub camera: Option<String>,
    /// Start a game inside gamescope, show it through the shader, and close
    /// along with it. Comes last, because everything after it belongs to the game
    #[arg(
        long,
        value_name = "COMMAND",
        num_args = 1..,
        allow_hyphen_values = true,
        conflicts_with_all = ["capture", "camera"]
    )]
    pub launch: Vec<String>,
    /// Start paused
    #[arg(short, long)]
    pub paused: bool,
    /// Start in fullscreen
    #[arg(short, long)]
    pub fullscreen: bool,
    /// Use the GPU whose name contains this
    #[arg(long, value_name = "NAME")]
    pub gpu: Option<String>,
    /// Ignore the default profile and the last session
    #[arg(short, long)]
    pub safe: bool,
}

#[derive(Debug, Subcommand)]
pub enum Task {
    /// Apply a shader to an image and save the result
    Render(RenderArgs),
    /// Compile shaders and report errors
    Check {
        /// Presets, shaders, folders, or names as shown by `list`
        #[arg(required = true)]
        shaders: Vec<String>,
    },
    /// List the shaders that were found
    List {
        /// Only those that contain all of these words
        query: Vec<String>,
        #[arg(long, value_enum, default_value_t)]
        show: Show,
    },
    /// List a shader's parameters
    Parameters {
        /// A file, or a name as shown by `list`
        shader: String,
    },
    /// List the GPUs that can be used
    Gpus,
    /// Run a program and tell the handles of its windows
    #[command(hide = true)]
    Between {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum Show {
    #[default]
    Names,
    Paths,
}

#[derive(Debug, Args)]
pub struct RenderArgs {
    /// The image to start from. Without one, a test pattern is used
    #[arg(short, long)]
    input: Option<PathBuf>,
    /// Where to save the result, as PNG
    #[arg(short, long)]
    output: PathBuf,
    /// A shader file, or a name as shown by `list`
    #[arg(short, long, conflicts_with = "profile")]
    shader: Option<String>,
    /// Take the shader and all settings from a profile
    #[arg(long)]
    profile: Option<PathBuf>,
    /// Size of the result. By default that of the input
    #[arg(long, value_name = "WIDTHxHEIGHT", value_parser = parse_size)]
    size: Option<Size>,
    /// Pixels of the input per original pixel, or `auto` to find out
    #[arg(long, value_name = "FACTOR", value_parser = parse_pixel_size)]
    pixel_size: Option<PixelSize>,
    /// Lines of the original picture, if its pixels are not as tall as wide
    #[arg(long, value_name = "NUMBER", value_parser = clap::value_parser!(u32).range(1..))]
    lines: Option<u32>,
    /// Height of a pixel compared to its width, such as 1.2
    #[arg(long, value_name = "RATIO")]
    aspect: Option<f32>,
    /// Set a shader parameter
    #[arg(long = "set", value_name = "NAME=VALUE", value_parser = parse_parameter)]
    parameters: Vec<(String, f32)>,
    /// Draw this many frames and keep the last, for shaders that build up
    #[arg(long, default_value_t = 8)]
    frames: u32,
    /// Use the GPU whose name contains this
    #[arg(long, value_name = "NAME")]
    gpu: Option<String>,
}

fn parse_size(text: &str) -> Result<Size, String> {
    let parsed = text
        .split_once(['x', 'X', '×'])
        .and_then(|(w, h)| Some(Size::new(w.trim().parse().ok()?, h.trim().parse().ok()?)));
    match parsed {
        Some(size) if !size.is_empty() => Ok(size),
        _ => Err("expected something like 1920x1080".into()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PixelSize {
    Automatic,
    Fixed(f32),
}

fn parse_pixel_size(text: &str) -> Result<PixelSize, String> {
    if text.eq_ignore_ascii_case("auto") {
        return Ok(PixelSize::Automatic);
    }
    match text.parse() {
        Ok(size) if f32::is_finite(size) && size >= 1.0 => Ok(PixelSize::Fixed(size)),
        _ => Err("expected `auto`, or a number that is 1 or more".into()),
    }
}

fn parse_parameter(text: &str) -> Result<(String, f32), String> {
    text.split_once('=')
        .and_then(|(name, value)| Some((name.trim().to_owned(), value.trim().parse().ok()?)))
        .ok_or_else(|| "expected something like GAMMA=2.2".into())
}

/// What a file given by the user is, going by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Profile,
    Shader,
    Image,
}

pub fn kind_of(path: &Path) -> FileKind {
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        profile::EXTENSION => FileKind::Profile,
        "slangp" | "slang" => FileKind::Shader,
        _ => FileKind::Image,
    }
}

pub fn run(task: Task, library: &Library) -> Result<()> {
    match task {
        Task::Between { .. } => unreachable!("it is run before anything else"),
        Task::Render(args) => render(args, library),
        Task::Check { shaders } => check(&shaders, library),
        Task::List { query, show } => {
            let query = query.join(" ");
            for entry in library.entries.iter().filter(|e| e.matches(&query)) {
                match show {
                    Show::Names => println!("{}/{}", entry.category, entry.name),
                    Show::Paths => println!("{}", entry.path.display()),
                }
            }
            Ok(())
        }
        Task::Parameters { shader } => {
            let preset = glaze_shader::compile_preset(&find_shader(&shader, library)?)?;
            for p in &preset.parameters {
                if p.is_heading() {
                    println!("\n{}", p.description.trim());
                } else {
                    println!(
                        "{:<28} {:>8}  {} to {}  {}",
                        p.name, p.default, p.min, p.max, p.description
                    );
                }
            }
            Ok(())
        }
        Task::Gpus => {
            for gpu in Context::available_gpus()? {
                println!("{}", gpu.name);
            }
            Ok(())
        }
    }
}

/// Accepts a path, `category/name` or just a name.
fn find_shader(text: &str, library: &Library) -> Result<PathBuf> {
    let path = PathBuf::from(text);
    if path.is_file() {
        return Ok(path);
    }
    let (category, name) = text.rsplit_once('/').unwrap_or(("", text));
    library
        .find(category, name)
        .map(|entry| entry.path.clone())
        .with_context(|| format!("there is no shader called {text}"))
}

fn render(args: RenderArgs, library: &Library) -> Result<()> {
    let mut profile = match &args.profile {
        Some(path) => Profile::load(path)?,
        None => Profile::default(),
    };
    let shader = match (&args.shader, &profile.shader) {
        (Some(text), _) => Some(find_shader(text, library)?),
        (None, Some(profile::ShaderRef::File(path))) => Some(path.clone()),
        (None, Some(profile::ShaderRef::Library { category, name })) => {
            Some(find_shader(&format!("{category}/{name}"), library)?)
        }
        (None, None) => None,
    };
    let display: &mut DisplayOptions = &mut profile.display;
    if let Some(lines) = args.lines {
        display.lines = Some(lines);
        display.automatic = false;
    }
    match args.pixel_size {
        Some(PixelSize::Automatic) => display.automatic = true,
        Some(PixelSize::Fixed(size)) => {
            display.pixel_size = size;
            display.automatic = false;
        }
        None => {}
    }
    if let Some(ratio) = args.aspect {
        if !(ratio.is_finite() && ratio > 0.0) {
            bail!("the aspect ratio has to be more than 0");
        }
        display.aspect = Aspect::PixelRatio(ratio);
    }
    let input = match &args.input {
        Some(path) => glaze_capture::load_image(path)?,
        None => glaze_capture::test_pattern(),
    };
    let job = engine::Still {
        gpu: args.gpu,
        shader: shader.as_deref(),
        saved_parameters: &profile.parameters,
        given_parameters: &args.parameters,
        display: &profile.display,
        window: args.size,
        frames: args.frames,
    };
    let picture = engine::render_still(SourceFrame::Pixels(input), job)?;
    picture
        .save_with_format(&args.output, image::ImageFormat::Png)
        .with_context(|| format!("could not write {}", args.output.display()))
}

fn check(shaders: &[String], library: &Library) -> Result<()> {
    let mut presets = Vec::new();
    for shader in shaders {
        let folder = PathBuf::from(shader);
        if folder.is_dir() {
            let found = Library::scan(&[folder]);
            presets.extend(found.entries.into_iter().map(|e| e.path));
        } else {
            presets.push(find_shader(shader, library)?);
        }
    }
    let mut failed = 0;
    for path in &presets {
        let problems = match glaze_shader::compile_preset(path) {
            Ok(preset) => texture_problems(&preset),
            Err(error) => vec![format!("{error:#}")],
        };
        failed += usize::from(!problems.is_empty());
        for problem in problems {
            println!("{}: {problem}", path.display());
        }
    }
    println!("{} of {} are fine", presets.len() - failed, presets.len());
    if failed > 0 {
        bail!("{failed} have problems");
    }
    Ok(())
}

fn texture_problems(preset: &CompiledPreset) -> Vec<String> {
    let files = preset.luts.iter().filter(|lut| !lut.path.is_file());
    files
        .map(|lut| format!("the texture {} does not exist", lut.path.display()))
        .chain(
            glaze_render::missing_textures(preset)
                .iter()
                .map(|name| format!("nothing provides the texture `{name}`")),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        use clap::CommandFactory as _;
        Cli::command().debug_assert();
        let cli = Cli::parse_from(["shaderglaze", "-f", "a.sgp", "b.png"]);
        assert!(cli.window.fullscreen && cli.command.is_none());
        assert_eq!(cli.window.files.len(), 2);
    }

    #[test]
    fn sizes_and_parameters() {
        assert_eq!(parse_size("640x480"), Ok(Size::new(640, 480)));
        assert!(parse_size("640").is_err() && parse_size("0x5").is_err());
        assert_eq!(parse_parameter("A=1.5"), Ok(("A".into(), 1.5)));
        assert!(parse_parameter("A").is_err());
        assert_eq!(parse_pixel_size("auto"), Ok(PixelSize::Automatic));
        assert_eq!(parse_pixel_size("4.5"), Ok(PixelSize::Fixed(4.5)));
        assert!(parse_pixel_size("0.5").is_err() && parse_pixel_size("nan").is_err());
    }

    #[test]
    fn files_are_told_apart_by_extension() {
        assert_eq!(kind_of(Path::new("a.SGP")), FileKind::Profile);
        assert_eq!(kind_of(Path::new("a.slangp")), FileKind::Shader);
        assert_eq!(kind_of(Path::new("a.webp")), FileKind::Image);
    }
}
