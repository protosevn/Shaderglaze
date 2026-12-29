//! Renders a few frames with every preset under a directory and reports the
//! ones that fail, trip the validation layer or draw nothing. Set `NO_VALIDATION`
//! to go without the validation layer, or
//! `VK_KHRONOS_VALIDATION_DUPLICATE_MESSAGE_LIMIT=0` to have it report every
//! error rather than the first ten of each kind.
//!
//! `cargo run --release -p glaze-render --example library -- <dir> [filter]`

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use glaze_render::{
    Context, ContextOptions, DisplayOptions, FilterChain, Moment, PartUse, PixelFormat, PixelFrame,
    PreparedPreset, Renderer, Size, SourceFrame, Target,
};

const WORKERS: usize = 8;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .init();
    let mut args = std::env::args().skip(1);
    let root = args.next().expect("give a directory");
    let filter = args.next().unwrap_or_default();
    let mut library = glaze_shader::Library::scan(&[root.into()]);
    library.entries.retain(|e| e.matches(&filter));

    let next = AtomicUsize::new(0);
    let (failed, blank, invalid) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let start = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                let options = ContextOptions {
                    gpu: None,
                    validation: std::env::var_os("NO_VALIDATION").is_none(),
                };
                let context = Context::new(&options).unwrap();
                let mut renderer = Renderer::new(&context, &[]).unwrap();
                renderer.load(test_picture()).unwrap();
                while let Some(entry) = library.entries.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let name = format!("{}/{}", entry.category, entry.name);
                    let before = context.validation_errors();
                    match draw(&context, &mut renderer, &entry.path) {
                        Ok(true) => {}
                        Ok(false) => {
                            blank.fetch_add(1, Ordering::Relaxed);
                            println!("blank    {name}");
                        }
                        Err(error) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            println!("failed   {name}: {error:#}");
                        }
                    }
                    if context.validation_errors() > before {
                        invalid.fetch_add(1, Ordering::Relaxed);
                        println!("invalid  {name}");
                    }
                }
            });
        }
    });
    println!(
        "{} presets in {:.0?}: {} failed, {} blank, {} with validation errors",
        library.entries.len(),
        start.elapsed(),
        failed.into_inner(),
        blank.into_inner(),
        invalid.into_inner(),
    );
    Ok(())
}

fn draw(
    context: &std::sync::Arc<Context>,
    renderer: &mut Renderer,
    path: &std::path::Path,
) -> anyhow::Result<bool> {
    let prepared = PreparedPreset::load(path)?;
    renderer.set_chain(FilterChain::build(context, &prepared)?);
    let hdr = renderer.chain().wants_hdr();
    let parts = match renderer.chain().part_use() {
        PartUse::Needs => 2,
        _ => 1,
    };
    let (window, options) = (Size::new(640, 480), DisplayOptions::default());
    let mut lit = false;
    // Some presets open with an animation on black, so also look later on.
    for frame in [0, 1, 2, 3, 3000, 3001, 3002, 3003] {
        for part in 1..=parts {
            let moment = Moment { frame, part, parts };
            let mut draw = |target| {
                let drawn = renderer.render(window, &options, moment, target)?;
                let pixels = drawn.and_then(|d| d.pixels).expect("nothing was drawn");
                anyhow::Ok(pixels.data)
            };
            lit |= draw(Target::Read)?
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[..3].iter().any(|&c| c > 24));
            if hdr {
                draw(Target::ReadHdr)?;
            }
        }
    }
    Ok(lit)
}

fn test_picture() -> SourceFrame {
    let size = Size::new(320, 240);
    let data = (0..size.height)
        .flat_map(|y| (0..size.width).map(move |x| (x, y)))
        .flat_map(|(x, y)| {
            let tile = ((x / 16 + y / 16) % 2 * 90) as u8;
            [
                (x * 255 / 320) as u8 | tile,
                (y * 165 / 240) as u8 + tile,
                160,
                255,
            ]
        })
        .collect();
    SourceFrame::Pixels(PixelFrame {
        size,
        format: PixelFormat::Rgbx,
        stride: 320 * 4,
        data,
    })
}
