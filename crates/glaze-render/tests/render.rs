//! Renders small images on the real GPU and checks individual pixels, with the
//! validation layer on. Skipped where there is no Vulkan 1.3 device.

use std::path::PathBuf;
use std::sync::Arc;

use glaze_render::{
    Aspect, Context, ContextOptions, Crop, DisplayOptions, FilterChain, FormatModifier,
    PixelFormat, PixelFrame, Pixels, PreparedPreset, Rect, Renderer, Size, SourceFrame, Target,
    Zoom,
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
                self.frame,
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
        .render(Size::new(0, 9), &options, 0, Target::Read);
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
            .render(Size::new(16, 12), &options, 0, Target::Export)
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
        .render(Size::new(16, 12), &options, 0, Target::ExportAndRead)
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
            0,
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
