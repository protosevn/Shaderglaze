//! Captures a screen, window or camera for a few seconds, reports what arrived
//! and saves the last frame.
//!
//! `cargo run -p glaze-capture --example grab -- <out.png> [camera name] [--memory]`

use std::sync::mpsc;
use std::time::{Duration, Instant};

use glaze_capture::{Capture, CaptureEvent, CaptureRequest, list_cameras};
use glaze_render::{
    Context, ContextOptions, DisplayOptions, Moment, PixelFormat, Rect, Renderer, SourceFrame,
    Target,
};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .init();
    let (flags, mut names): (Vec<_>, Vec<_>) =
        std::env::args().skip(1).partition(|a| a.starts_with("--"));
    anyhow::ensure!(!names.is_empty(), "give an output file");
    let output = names.remove(0);

    let context = Context::new(&ContextOptions {
        gpu: None,
        validation: true,
    })?;
    let request = match names.pop() {
        Some(name) => {
            let cameras = list_cameras()?;
            let found = cameras.iter().find(|c| c.name.contains(&name));
            CaptureRequest::Camera {
                serial: found
                    .ok_or_else(|| anyhow::anyhow!("no such camera in {cameras:?}"))?
                    .serial
                    .clone(),
            }
        }
        None => CaptureRequest::Screen {
            cursor: true,
            only_windows: false,
            restore_token: None,
            parent: None,
        },
    };
    let importable = if flags.iter().any(|f| f == "--memory") {
        Vec::new()
    } else {
        context.importable_modifiers(PixelFormat::Bgrx)
    };
    println!("importable: {}", importable.len());

    let (sender, events) = mpsc::channel();
    let capture = Capture::start(request, importable, move |event| {
        let _ = sender.send(event);
    })?;
    let mut renderer = Renderer::new(&context, &[])?;
    let (mut dmabufs, mut copies) = (0, 0);
    let mut deadline = None;
    loop {
        let left = deadline.map_or(Duration::from_secs(60), |d: Instant| {
            d.saturating_duration_since(Instant::now())
        });
        match events.recv_timeout(left) {
            Ok(CaptureEvent::Frame) => {
                let Some(frame) = capture.mailbox().take() else {
                    continue;
                };
                match &frame {
                    SourceFrame::Dmabuf(_) => dmabufs += 1,
                    SourceFrame::Pixels(_) => copies += 1,
                }
                renderer.load(frame)?;
            }
            Ok(CaptureEvent::Started { restore_token }) => {
                println!("started, token: {}", restore_token.is_some());
                deadline = Some(Instant::now() + Duration::from_secs(2));
            }
            Ok(other) => {
                println!("{other:?}");
                break;
            }
            Err(_) => break,
        }
    }
    let Some(size) = renderer.source_size() else {
        anyhow::bail!("no frames arrived");
    };
    println!("{dmabufs} dmabufs, {copies} copies, {size:?}");
    let drawn = renderer.render(
        size,
        &DisplayOptions::default(),
        Moment::whole(0),
        Target::Read,
    )?;
    let pixels = drawn.and_then(|d| d.pixels).expect("asked for pixels");
    pixels.to_rgba(Rect { x: 0, y: 0, size }).save(&output)?;
    println!("validation errors: {}", context.validation_errors());
    Ok(())
}
