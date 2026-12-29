//! Renders small images on the real GPU and checks individual pixels, with the
//! validation layer on. Skipped where there is no Vulkan 1.3 device.

use std::path::PathBuf;
use std::sync::Arc;

use glaze_render::{
    Aspect, Context, ContextOptions, Crop, DisplayOptions, FilterChain, FormatModifier, Moment,
    PartUse, PixelFormat, PixelFrame, Pixels, PreparedPreset, Rect, Renderer, Size, SourceFrame,
    Target, Tracker, Zoom,
};

const HEADER: &str = "#version 450
layout(push_constant) uniform Push { vec4 SourceSize; vec4 OutputSize; uint FrameCount; float GAIN; } params;
layout(std140, set = 0, binding = 0) uniform UBO { mat4 MVP; } global;
#pragma parameter GAIN \"Gain\" 1.0 0.0 2.0 0.1
#pragma stage vertex
layout(location = 0) in vec4 Position;
layout(location = 1) in vec2 TexCoord;
layout(location = 0) out vec2 uv;
void main() { gl_Position = global.MVP * Position; uv = TexCoord; }
#pragma stage fragment
layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;
layout(set = 0, binding = 1) uniform sampler2D Source;
";

struct Bench {
    dir: PathBuf,
    context: Arc<Context>,
    renderer: Renderer,
    options: DisplayOptions,
    frame: u32,
}

impl Bench {
    fn new(name: &str) -> Option<Self> {
        Self::with_formats(name, &[])
    }

    fn with_formats(name: &str, formats: &[FormatModifier]) -> Option<Self> {
        let options = ContextOptions {
            gpu: None,
            validation: true,
        };
        let context = match Context::new(&options) {
            Ok(context) => context,
            Err(error) => {
                eprintln!("skipped: {error:#}");
                return None;
            }
        };
        let dir = std::env::temp_dir().join(format!("glaze-render-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Some(Self {
            renderer: Renderer::new(&context, formats).unwrap(),
            dir,
            context,
            options: DisplayOptions::default(),
            frame: 0,
        })
    }

    /// Writes one shader per body and a preset that runs them in order.
    fn preset(&mut self, bodies: &[&str], settings: &str) {
        let mut text = format!("shaders = {}\n", bodies.len());
        for (i, body) in bodies.iter().enumerate() {
            std::fs::write(
                self.dir.join(format!("{i}.slang")),
                format!("{HEADER}{body}"),
            )
            .unwrap();
            text += &format!("shader{i} = {i}.slang\n");
        }
        let file = self.dir.join("test.slangp");
        std::fs::write(&file, text + settings).unwrap();
        let prepared = PreparedPreset::load(&file).unwrap();
        let chain = FilterChain::build(&self.context, &prepared).unwrap();
        self.renderer.set_chain(chain);
    }

    fn load(&mut self, width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 3]) {
        let data = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let [r, g, b] = pixel(x, y);
                [b, g, r, 0]
            })
            .collect();
        self.renderer
            .load(SourceFrame::Pixels(PixelFrame {
                size: Size::new(width, height),
                format: PixelFormat::Bgrx,
                stride: width as usize * 4,
                data,
            }))
            .unwrap();
    }

    fn draw(&mut self, width: u32, height: u32) -> Pixels {
        self.frame += 1;
        self.renderer
            .render(
                Size::new(width, height),
                &self.options,
                Moment::whole(self.frame),
                Target::Read,
            )
            .unwrap()
            .unwrap()
            .pixels
            .unwrap()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        if !std::thread::panicking() {
            assert_eq!(self.context.validation_errors(), 0, "validation errors");
        }
    }
}

fn at(pixels: &Pixels, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * pixels.size.width + x) * 4) as usize;
    [pixels.data[i + 2], pixels.data[i + 1], pixels.data[i]]
}

/// Every pixel is different, so any misplacement shows.
fn unique(x: u32, y: u32) -> [u8; 3] {
    [x as u8 * 10, y as u8 * 10, 77]
}

#[test]
fn no_shader_is_an_exact_copy() {
    let Some(mut b) = Bench::new("copy") else {
        return;
    };
    b.load(16, 12, unique);
    let out = b.draw(16, 12);
    for y in 0..12 {
        for x in 0..16 {
            assert_eq!(at(&out, x, y), unique(x, y));
        }
    }
}

#[test]
fn a_plain_shader_keeps_orientation() {
    let Some(mut b) = Bench::new("orientation") else {
        return;
    };
    b.preset(&["void main() { color = texture(Source, uv); }"], "");
    b.load(16, 12, unique);
    let out = b.draw(16, 12);
    assert_eq!(at(&out, 0, 0), unique(0, 0));
    assert_eq!(at(&out, 15, 0), unique(15, 0));
    assert_eq!(at(&out, 3, 11), unique(3, 11));
}

#[test]
fn flips_and_rotation() {
    let Some(mut b) = Bench::new("flips") else {
        return;
    };
    b.load(16, 12, unique);
    b.options.flip_horizontal = true;
    assert_eq!(at(&b.draw(16, 12), 0, 2), unique(15, 2));
    b.options.flip_vertical = true;
    assert_eq!(at(&b.draw(16, 12), 0, 2), unique(15, 9));

    b.options = DisplayOptions {
        rotated: true,
        ..Default::default()
    };
    // Turned for the shader and back again, so nothing may change on screen.
    b.preset(&["void main() { color = texture(Source, uv); }"], "");
    let out = b.draw(16, 12);
    for (x, y) in [(0, 0), (15, 0), (0, 11), (15, 11), (7, 3)] {
        assert_eq!(at(&out, x, y), unique(x, y));
    }
    // The shader itself sees the image on its side.
    b.preset(
        &["void main() { color = vec4(params.SourceSize.xy / 255.0, 0, 1); }"],
        "",
    );
    assert_eq!(at(&b.draw(16, 12), 5, 5), [12, 16, 0]);
}

#[test]
fn letterbox_is_black_and_centred() {
    let Some(mut b) = Bench::new("letterbox") else {
        return;
    };
    b.load(8, 8, |_, _| [255, 0, 0]);
    let out = b.draw(32, 16);
    assert_eq!(at(&out, 7, 8), [0, 0, 0]);
    assert_eq!(at(&out, 8, 8), [255, 0, 0]);
    assert_eq!(at(&out, 23, 8), [255, 0, 0]);
    assert_eq!(at(&out, 24, 8), [0, 0, 0]);
}

#[test]
fn zoom_larger_than_the_window_shows_the_middle() {
    let Some(mut b) = Bench::new("overflow") else {
        return;
    };
    b.load(16, 12, unique);
    b.options.zoom = Zoom::Fixed(2.0);
    let out = b.draw(16, 12);
    // 32×24 centred in 16×12 starts 8 and 6 pixels in.
    assert_eq!(at(&out, 0, 0), unique(4, 3));
    assert_eq!(at(&out, 15, 11), unique(11, 8));
}

#[test]
fn pixel_size_recovers_enlarged_pixels() {
    let Some(mut b) = Bench::new("pixel") else {
        return;
    };
    for scale in [2, 3, 4] {
        b.load(8 * scale, 6 * scale, |x, y| unique(x / scale, y / scale));
        b.options.pixel_size = scale as f32;
        let out = b.draw(8, 6);
        for y in 0..6 {
            for x in 0..8 {
                assert_eq!(at(&out, x, y), unique(x, y), "x{scale}");
            }
        }
    }
}

#[test]
fn finds_enlarged_pixels_by_itself() {
    let Some(mut b) = Bench::new("automatic") else {
        return;
    };
    // Like a game: neighbours are often, but not always, different.
    let game = |x: u32, y: u32| {
        [
            (x / 3 * 40) as u8,
            (y / 2 * 30) as u8,
            (x * y % 7 * 9) as u8,
        ]
    };
    b.options.automatic = true;
    b.options.aspect = Aspect::Stretch;
    let mut tracker = Tracker::default();
    for (width, height) in [(320, 216), (256, 240), (320, 240), (640, 480), (320, 216)] {
        // As 4:3 in the middle of a wide screen, not smoothed.
        let shown =
            |x: u32, y: u32| (x * 2 + 1) * width / 3840 + 1000 * ((y * 2 + 1) * height / 2880);
        b.load(2560, 1440, |x, y| match x.checked_sub(320) {
            Some(x) if x < 1920 => game(shown(x, y) % 1000, shown(x, y) / 1000),
            _ => [0; 3],
        });
        let changes = b.renderer.measure(&b.options).unwrap().unwrap();
        let found = tracker.update(&changes);
        let name = format!("{width}×{height}: {found:?}");
        b.renderer.set_found(found);
        // One screen pixel for each of the game's, and its bars.
        let columns = (2560.0 * width as f32 / 1920.0 / 2.0).round() as u32 * 2;
        let out = b.draw(columns, height);
        let bar = (columns - width) / 2;
        for y in 0..height {
            for x in 0..width {
                assert_eq!(at(&out, bar + x, y), game(x, y), "{x},{y} of {name}");
            }
        }
    }
    // With smooth pictures there is nothing to find.
    b.load(2560, 1440, |x, y| {
        [
            (x / 10) as u8,
            (y / 6) as u8,
            ((x * 7 + y * 13) % 251) as u8,
        ]
    });
    let changes = b.renderer.measure(&b.options).unwrap().unwrap();
    assert_eq!(Tracker::default().update(&changes), None);
}

#[test]
fn crop_removes_edges() {
    let Some(mut b) = Bench::new("crop") else {
        return;
    };
    b.load(16, 12, unique);
    b.options.crop = Crop {
        left: 3,
        top: 2,
        right: 1,
        bottom: 4,
    };
    let out = b.draw(12, 6);
    assert_eq!(at(&out, 0, 0), unique(3, 2));
    assert_eq!(at(&out, 11, 5), unique(14, 7));
}

#[test]
fn stretch_ignores_proportions() {
    let Some(mut b) = Bench::new("stretch") else {
        return;
    };
    b.load(4, 4, |_, _| [9, 9, 9]);
    b.options.aspect = Aspect::Stretch;
    let out = b.draw(40, 8);
    assert_eq!(at(&out, 0, 0), [9, 9, 9]);
    assert_eq!(at(&out, 39, 7), [9, 9, 9]);
}

#[test]
fn passes_aliases_and_sizes() {
    let Some(mut b) = Bench::new("passes") else {
        return;
    };
    b.preset(
        &[
            "void main() { color = vec4(params.OutputSize.xy / 255.0, 0.0, 1.0); }",
            "void main() { color = vec4(0.2, 0.2, 0.2, 1.0); }",
            "layout(set = 0, binding = 2) uniform sampler2D First;
             layout(set = 0, binding = 3) uniform sampler2D PassOutput1;
             layout(set = 0, binding = 4) uniform sampler2D Original;
             void main() {
                 color = vec4(texture(First, uv).rg, texture(PassOutput1, uv).b, 1.0);
                 if (uv.x > 0.5) color = texture(Original, uv);
             }",
        ],
        "alias0 = First\nscale_type0 = source\nscale0 = 2.0\nscale_type1 = absolute\nscale1 = 5\n",
    );
    b.load(16, 12, |_, _| [1, 2, 3]);
    let out = b.draw(64, 48);
    assert_eq!(at(&out, 1, 1), [32, 24, 51]);
    assert_eq!(at(&out, 60, 1), [1, 2, 3]);
}

#[test]
fn feedback_carries_over_between_frames() {
    let Some(mut b) = Bench::new("feedback") else {
        return;
    };
    b.preset(
        &[
            "layout(set = 0, binding = 2) uniform sampler2D PassFeedback0;
             void main() { color = texture(PassFeedback0, uv) + vec4(10.0 / 255.0); }",
            "void main() { color = texture(Source, uv); }",
        ],
        "",
    );
    b.load(4, 4, |_, _| [0, 0, 0]);
    assert!(b.renderer.chain().is_animated());
    for n in 1..=5 {
        assert_eq!(at(&b.draw(4, 4), 2, 2), [n * 10; 3]);
    }
}

#[test]
fn feedback_from_the_last_pass() {
    let Some(mut b) = Bench::new("last") else {
        return;
    };
    b.preset(
        &[
            "layout(set = 0, binding = 2) uniform sampler2D PassFeedback0;
           void main() { color = texture(PassFeedback0, uv) + vec4(20.0 / 255.0); }",
        ],
        "",
    );
    b.load(4, 4, |_, _| [0, 0, 0]);
    for n in 1..=3 {
        assert_eq!(at(&b.draw(8, 8), 2, 2), [n * 20; 3]);
    }
}

#[test]
fn history_returns_older_inputs() {
    let Some(mut b) = Bench::new("history") else {
        return;
    };
    b.preset(
        &[
            "layout(set = 0, binding = 2) uniform sampler2D OriginalHistory2;
           void main() { color = texture(OriginalHistory2, uv); }",
        ],
        "",
    );
    let mut seen = Vec::new();
    for n in 1..=5 {
        b.load(4, 4, |_, _| [n * 10; 3]);
        seen.push(at(&b.draw(4, 4), 1, 1)[0]);
    }
    assert_eq!(seen, [0, 0, 10, 20, 30]);
}

#[test]
fn parameters_and_frame_count() {
    let Some(mut b) = Bench::new("parameters") else {
        return;
    };
    b.preset(
        &["void main() { color = vec4(params.GAIN * 0.5, float(params.FrameCount) / 255.0, 0, 1); }"],
        "GAIN = 0.4\nframe_count_mod0 = 3\n",
    );
    b.load(4, 4, |_, _| [0, 0, 0]);
    assert!(b.renderer.chain().is_animated());
    assert_eq!(at(&b.draw(4, 4), 0, 0), [51, 1, 0]);
    b.renderer.chain_mut().set_parameter("GAIN", 1.0);
    assert_eq!(at(&b.draw(4, 4), 0, 0)[1], 2);
    let out = b.draw(4, 4);
    assert_eq!(at(&out, 0, 0)[1], 0, "FrameCount wraps");
    assert!(at(&out, 0, 0)[0] >= 127);
}

#[test]
fn still_shaders_are_not_animated() {
    let Some(mut b) = Bench::new("still") else {
        return;
    };
    b.preset(&["void main() { color = texture(Source, uv); }"], "");
    assert!(!b.renderer.chain().is_animated());
}

#[test]
fn textures_and_mipmaps() {
    let Some(mut b) = Bench::new("textures") else {
        return;
    };
    image::RgbaImage::from_fn(2, 1, |x, _| image::Rgba([x as u8 * 200, 50, 0, 255]))
        .save(b.dir.join("lut.png"))
        .unwrap();
    b.preset(
        &[
            "void main() { color = texture(Source, uv); }",
            "layout(set = 0, binding = 2) uniform sampler2D Lut;
             void main() {
                 color = uv.y < 0.5 ? texture(Lut, uv) : textureLod(Source, uv, 10.0);
             }",
        ],
        "textures = Lut\nLut = lut.png\nmipmap_input1 = true\nfilter_linear1 = true\nwrap_mode1 = clamp_to_edge\n",
    );
    // A checkerboard averages to grey in the smallest level.
    b.load(8, 8, |x, y| [((x + y) % 2 * 200) as u8; 3]);
    let out = b.draw(8, 8);
    assert_eq!(at(&out, 1, 1), [0, 50, 0]);
    assert_eq!(at(&out, 6, 1), [200, 50, 0]);
    let grey = at(&out, 4, 6)[0];
    assert!((98..=102).contains(&grey), "{grey}");
}

#[test]
fn undeclared_textures_are_empty() {
    let Some(mut b) = Bench::new("undeclared") else {
        return;
    };
    b.preset(
        &["layout(set = 0, binding = 2) uniform sampler2D Label;
           void main() {
               vec4 label = texture(Label, uv);
               color = mix(texture(Source, uv), vec4(1.0), label.a) + label;
           }"],
        "",
    );
    let prepared = PreparedPreset::load(&b.dir.join("test.slangp")).unwrap();
    let chain = FilterChain::build(&b.context, &prepared).unwrap();
    assert_eq!(chain.missing_textures(), ["Label"]);
    b.load(8, 8, unique);
    let out = b.draw(8, 8);
    assert_eq!(at(&out, 3, 5), unique(3, 5));
}

#[test]
fn unsized_wrong_and_hostile_input_is_refused() {
    let Some(mut b) = Bench::new("hostile") else {
        return;
    };
    let frame = |width, height, stride, length| {
        SourceFrame::Pixels(PixelFrame {
            size: Size::new(width, height),
            format: PixelFormat::Rgbx,
            stride,
            data: vec![0; length],
        })
    };
    assert!(b.renderer.load(frame(0, 4, 0, 0)).is_err());
    assert!(b.renderer.load(frame(4, 4, 16, 63)).is_err());
    assert!(
        b.renderer
            .load(frame(1 << 20, 1, 4 << 20, 4 << 20))
            .is_err()
    );
    b.load(4, 4, unique);
    let options = DisplayOptions::default();
    let none = b
        .renderer
        .render(Size::new(0, 9), &options, Moment::whole(0), Target::Read);
    assert!(none.unwrap().is_none());
}

#[test]
fn exported_frames_are_recycled_only_once_released() {
    const LINEAR: u64 = 0;
    let fourcc = u32::from_le_bytes(*b"XR24");
    let formats = [FormatModifier {
        fourcc,
        modifier: LINEAR,
    }];
    let Some(mut b) = Bench::with_formats("export", &formats) else {
        return;
    };
    if !b.renderer.can_export() {
        return;
    }
    b.load(16, 12, unique);
    let options = DisplayOptions::default();
    let mut held = Vec::new();
    loop {
        let drawn = b
            .renderer
            .render(
                Size::new(16, 12),
                &options,
                Moment::whole(0),
                Target::Export,
            )
            .unwrap();
        match drawn {
            Some(drawn) => held.push(drawn.frame.unwrap()),
            None => break,
        }
        assert!(held.len() < 20, "the pool never runs out");
    }
    assert_eq!(held[0].format.modifier, LINEAR);
    assert!(held[0].planes[0].stride >= 64);
    held.pop();
    let again = b
        .renderer
        .render(
            Size::new(16, 12),
            &options,
            Moment::whole(0),
            Target::ExportAndRead,
        )
        .unwrap()
        .unwrap();
    assert!(again.frame.is_some());
    let picture = again.pixels.unwrap().to_rgba(Rect {
        x: -5,
        y: 2,
        size: Size::new(10, 100),
    });
    assert_eq!(picture.dimensions(), (5, 10));
    assert_eq!(picture.get_pixel(4, 0).0, [40, 20, 77, 255]);
}

#[test]
fn a_frame_shared_by_another_renderer_can_be_captured() {
    use glaze_render::{DmabufFrame, DmabufInputPlane};
    let Some(mut consumer) = Bench::new("consumer") else {
        return;
    };
    let formats = consumer.context.importable_modifiers(PixelFormat::Bgrx);
    let Some(mut producer) = Bench::with_formats("producer", &formats) else {
        return;
    };
    if !producer.renderer.can_export() {
        return;
    }
    producer.load(64, 48, |x, y| [x as u8 * 3, y as u8 * 5, 9]);
    let frame = producer
        .renderer
        .render(
            Size::new(64, 48),
            &DisplayOptions::default(),
            Moment::whole(0),
            Target::Export,
        )
        .unwrap()
        .unwrap()
        .frame
        .unwrap();
    consumer
        .renderer
        .load(SourceFrame::Dmabuf(DmabufFrame {
            size: frame.size,
            format: PixelFormat::Bgrx,
            modifier: frame.format.modifier,
            planes: frame
                .planes
                .iter()
                .map(|p| DmabufInputPlane {
                    fd: frame.fd.try_clone().unwrap(),
                    offset: p.offset,
                    stride: p.stride,
                })
                .collect(),
            content: Rect {
                x: 8,
                y: 4,
                size: Size::new(32, 24),
            },
            guard: Box::new(()),
        }))
        .unwrap();
    let out = consumer.draw(32, 24);
    assert_eq!(at(&out, 0, 0), [24, 20, 9]);
    assert_eq!(at(&out, 31, 23), [117, 135, 9]);
}

const PARTS: &str = "layout(push_constant) uniform Push {
    uint FrameCount; uint CurrentSubFrame; uint TotalSubFrames;
} params;
";

/// The header with other values in place of the usual ones.
fn header_with(values: &str) -> String {
    let start = HEADER.find("layout(push_constant)").unwrap();
    let end = start + HEADER[start..].find('\n').unwrap() + 1;
    format!("{}{values}{}", &HEADER[..start], &HEADER[end..])
        .replace("#pragma parameter GAIN \"Gain\" 1.0 0.0 2.0 0.1\n", "")
}

impl Bench {
    /// Writes and loads a preset with one shader in a folder.
    fn shader_in(&mut self, folder: &str, text: &str) {
        std::fs::create_dir_all(self.dir.join(folder)).unwrap();
        std::fs::write(self.dir.join(folder).join("it.slang"), text).unwrap();
        let preset = self.dir.join("one.slangp");
        std::fs::write(
            &preset,
            format!("shaders = 1\nshader0 = {folder}/it.slang\n"),
        )
        .unwrap();
        let prepared = PreparedPreset::load(&preset).unwrap();
        let chain = FilterChain::build(&self.context, &prepared).unwrap();
        self.renderer.set_chain(chain);
    }

    fn draw_at(&mut self, moment: Moment, target: Target) -> Pixels {
        let window = Size::new(4, 4);
        let drawn = self.renderer.render(window, &self.options, moment, target);
        let pixels = drawn.unwrap().unwrap().pixels.unwrap();
        assert_eq!(self.context.validation_errors(), 0);
        pixels
    }

    /// The brightness of the first pixel on an HDR screen.
    fn nits(&mut self) -> [f64; 3] {
        let pixels = self.draw_at(Moment::whole(0), Target::ReadHdr);
        let word = u32::from_le_bytes(pixels.data[..4].try_into().unwrap());
        [0, 10, 20].map(|shift| {
            let y = (f64::from(word >> shift & 1023) / 1023.0).powf(1.0 / 78.84375);
            let light = (y - 0.8359375).max(0.0) / (18.8515625 - 18.6875 * y);
            light.powf(1.0 / 0.1593017578125) * 10000.0
        })
    }
}

#[test]
fn shaders_learn_which_part_of_a_frame_they_draw() {
    let Some(mut bench) = Bench::new("parts") else {
        return;
    };
    bench.load(4, 4, |_, _| [0; 3]);
    let body = "void main() {
        color = vec4(params.CurrentSubFrame, params.TotalSubFrames, params.FrameCount, 255.0) / 255.0;
    }";
    let text = format!("{}{body}", header_with(PARTS));
    bench.shader_in("subframe-bfi", &text);
    assert_eq!(bench.renderer.chain().part_use(), PartUse::Needs);
    let (frame, parts) = (9, 6);
    for part in 1..=parts {
        let moment = Moment { frame, part, parts };
        let pixels = bench.draw_at(moment, Target::Read);
        assert_eq!(at(&pixels, 1, 1), [part as u8, 6, 9]);
    }
    let pixels = bench.draw_at(Moment::whole(3), Target::Read);
    assert_eq!(at(&pixels, 1, 1), [1, 1, 3]);

    bench.shader_in("elsewhere", &text);
    assert_eq!(bench.renderer.chain().part_use(), PartUse::Reads);
    bench.preset(&["void main() { color = texture(Source, uv); }"], "");
    assert_eq!(bench.renderer.chain().part_use(), PartUse::Ignores);
}

#[test]
fn the_parts_of_a_frame_share_their_history() {
    let Some(mut bench) = Bench::new("parts-history") else {
        return;
    };
    let body = "layout(set = 0, binding = 2) uniform sampler2D OriginalHistory1;
    void main() { color = vec4(texture(Source, uv).r, texture(OriginalHistory1, uv).r, 0, 1); }";
    bench.preset(&[body], "");
    for frame in 1..5 {
        let shade = frame as u8 * 10;
        bench.load(4, 4, |_, _| [shade; 3]);
        for part in 1..=3 {
            let moment = Moment {
                frame,
                part,
                parts: 3,
            };
            let pixels = bench.draw_at(moment, Target::Read);
            assert_eq!(at(&pixels, 1, 1), [shade, shade - 10, 0], "{moment:?}");
        }
    }
}

#[test]
fn ordinary_pictures_get_their_brightness_on_hdr_screens() {
    let Some(mut bench) = Bench::new("hdr-plain") else {
        return;
    };
    let near = |a: f64, b: f64| (a - b).abs() <= b * 0.02 + 0.05;
    for white in [100.0, 203.0, 1000.0] {
        bench.options.white = white;
        bench.load(4, 4, |_, _| [255; 3]);
        let seen = bench.nits();
        assert!(
            seen.iter().all(|n| near(*n, white.into())),
            "{seen:?} for {white}"
        );
        bench.load(4, 4, |_, _| [128; 3]);
        let expected = f64::from(white) * (128.0_f64 / 255.0).powf(2.2);
        let seen = bench.nits();
        assert!(
            seen.iter().all(|n| near(*n, expected)),
            "{seen:?} for {expected}"
        );
        bench.load(4, 4, |_, _| [0; 3]);
        assert!(bench.nits().iter().all(|n| *n < 0.01));
    }
    assert!(!bench.renderer.chain().wants_hdr());
}

/// Half of full scale, which is 92.25 cd/m² for HDR screens.
const HALF: &str = "vec4(vec3(0.5), 1.0)";

#[test]
fn hdr_shaders_reach_the_screen_unchanged() {
    let Some(mut bench) = Bench::new("hdr-shaders") else {
        return;
    };
    bench.load(4, 4, |_, _| [0; 3]);
    let is_half = |nits: [f64; 3]| nits.iter().all(|n| (n - 92.25).abs() < 1.0);
    let ten_bits = "#pragma format A2B10G10R10_UNORM_PACK32\n";

    // Always HDR. Other screens get what comes closest.
    let values = "layout(push_constant) uniform Push { float FrameCount; } params;\n";
    let head = header_with(&format!("{ten_bits}{values}"));
    bench.shader_in(
        "always",
        &format!("{head}void main() {{ color = {HALF}; }}"),
    );
    assert!(bench.renderer.chain().wants_hdr());
    assert!(is_half(bench.nits()));
    bench.options.white = 92.25;
    let pixels = bench.draw_at(Moment::whole(0), Target::Read);
    assert!(at(&pixels, 1, 1).iter().all(|v| *v >= 253));
    bench.options.white = 200.0;

    // With a switch, which is off as long as the screen is not HDR.
    let values = "layout(push_constant) uniform Push { float hcrt_hdr; } params;
#pragma parameter hcrt_hdr \"SDR | HDR\" 1.0 0.0 1.0 1.0\n";
    let head = header_with(&format!("{ten_bits}{values}"));
    let body =
        format!("void main() {{ color = params.hcrt_hdr > 0.0 ? {HALF} : vec4(1, 0, 0, 1); }}");
    bench.shader_in("switched", &format!("{head}{body}"));
    assert!(bench.renderer.chain().wants_hdr());
    assert!(is_half(bench.nits()));
    let pixels = bench.draw_at(Moment::whole(0), Target::Read);
    assert_eq!(at(&pixels, 1, 1), [255, 0, 0]);
    bench.renderer.chain_mut().set_parameter("hcrt_hdr", 0.0);
    assert!(!bench.renderer.chain().wants_hdr());
    // Red of BT.709, as bright as white makes it.
    let [r, g, b] = bench.nits();
    assert!((r - 125.5).abs() < 2.0 && (g - 13.8).abs() < 1.0 && (b - 3.3).abs() < 0.5);

    // It asks what the screen can do.
    let values =
        "layout(push_constant) uniform Push { uint HDRMode; float BrightnessNits; } params;\n";
    let head = header_with(&format!("#pragma format R16G16B16A16_SFLOAT\n{values}"));
    let body = format!(
        "void main() {{ color = params.HDRMode == 1u ? {HALF} : vec4(params.BrightnessNits / 255.0); }}"
    );
    bench.shader_in("told", &format!("{head}{body}"));
    assert!(bench.renderer.chain().wants_hdr());
    assert!(is_half(bench.nits()));
    let pixels = bench.draw_at(Moment::whole(0), Target::Read);
    assert_eq!(at(&pixels, 1, 1), [200; 3]);
}
