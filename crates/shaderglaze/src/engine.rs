//! The render thread. It owns everything Vulkan, so that slow frames, shader
//! compilation and capture never block the user interface.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use glaze_capture::{Capture, CaptureEvent, CaptureRequest};
use glaze_render::{
    Context, ContextOptions, DisplayOptions, FilterChain, FormatModifier, GpuInfo, OutputFrame,
    PixelFormat, Pixels, PreparedPreset, Renderer, Size, SourceFrame, Target,
};
use glaze_shader::Parameter;
use image::RgbaImage;

use crate::overlay::{Overlay, OverlayTarget};

/// Shaders count frames at this rate whatever the screen does, because that is
/// the rate they were written for.
const SHADER_FPS: f64 = 60.0;

pub enum Command {
    /// Draw a frame if anything changed. Always answered with
    /// [`Event::Frame`] or [`Event::Unchanged`].
    Draw {
        window: Size,
    },
    SetDisplay(DisplayOptions),
    SetPaused(bool),
    /// `None` shows the input as it is.
    LoadShader {
        path: Option<PathBuf>,
        parameters: Vec<(String, f32)>,
    },
    SetParameter(String, f32),
    OpenImage(PathBuf),
    OpenTestPattern,
    Capture(CaptureRequest),
    CloseSource,
    /// Answered with [`Event::Snapshot`].
    Snapshot,
    /// The user interface cannot show dmabufs after all.
    StopExporting,
    /// Show frames in front of everything else, instead of handing them out.
    /// Answered with [`Event::OverlayOpened`].
    OpenOverlay(OverlayTarget),
    CloseOverlay,
}

pub enum Event {
    Ready {
        gpu: GpuInfo,
    },
    /// Nothing works without a renderer.
    Broken(String),
    Frame(Frame),
    /// Nothing to draw. With `sleep`, [`Event::Wake`] will tell when that is
    /// worth asking again.
    Unchanged {
        sleep: bool,
    },
    Wake,
    ShaderLoaded {
        path: Option<PathBuf>,
        parameters: Vec<ShaderParameter>,
        /// Textures that nothing provides.
        missing: Vec<String>,
    },
    ShaderFailed {
        path: PathBuf,
        error: String,
    },
    SourceOpened {
        size: Option<Size>,
        restore_token: Option<String>,
    },
    SourceResized(Size),
    SourceClosed(Closed),
    Snapshot(Result<RgbaImage, String>),
    /// Without an error, it stays open until it is told to close or until
    /// [`Event::OverlayLost`].
    OverlayOpened(Result<(), String>),
    OverlayLost,
}

pub enum Frame {
    Shared(OutputFrame),
    Copied(Pixels),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Closed {
    /// By the user, in this application or in the portal's dialog.
    ByUser,
    /// The captured window or device is gone.
    Ended,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShaderParameter {
    pub info: Parameter,
    pub value: f32,
}

/// Everything the thread waits for, from the user interface or its helpers.
enum Message {
    Command(Command),
    Capture(u64, CaptureEvent),
    ShaderReady(u64, PathBuf, Vec<(String, f32)>, Result<Box<FilterChain>>),
}

/// Handle to the render thread, which ends when this is dropped.
pub struct Engine {
    messages: Sender<Message>,
}

impl Engine {
    /// `accepted` lists the dmabuf formats the user interface can show.
    pub fn start(
        gpu: Option<String>,
        accepted: Vec<FormatModifier>,
    ) -> (Self, async_channel::Receiver<Event>) {
        let (messages, inbox) = crossbeam_channel::unbounded();
        let (events, outbox) = async_channel::unbounded();
        let helpers = messages.clone();
        std::thread::Builder::new()
            .name("render".into())
            .spawn(
                move || match Worker::new(gpu, &accepted, helpers, events.clone()) {
                    Ok(mut worker) => worker.run(&inbox),
                    Err(error) => {
                        let _ = events.send_blocking(Event::Broken(format!("{error:#}")));
                    }
                },
            )
            .expect("could not start a thread");
        (Self { messages }, outbox)
    }

    pub fn send(&self, command: Command) {
        // Fails only if the thread is gone, which was reported as an event.
        let _ = self.messages.send(Message::Command(command));
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // The helpers hold senders as well, so closing the channel is not
        // enough to end the thread.
        self.send(Command::CloseSource);
        let _ = self
            .messages
            .send(Message::Capture(QUIT, CaptureEvent::Ended));
    }
}

const QUIT: u64 = u64::MAX;

/// A clock that can be stopped.
struct Clock {
    elapsed: Duration,
    running_since: Option<Instant>,
}

impl Clock {
    fn frame_count(&self) -> u32 {
        let running = self.running_since.map_or(Duration::ZERO, |t| t.elapsed());
        ((self.elapsed + running).as_secs_f64() * SHADER_FPS) as u64 as u32
    }

    fn set_running(&mut self, running: bool) {
        match (self.running_since, running) {
            (Some(since), false) => {
                self.elapsed += since.elapsed();
                self.running_since = None;
            }
            (None, true) => self.running_since = Some(Instant::now()),
            _ => {}
        }
    }
}

/// An open overlay. Nobody asks for its frames, so this keeps track of when the
/// next one is due.
struct Showing {
    overlay: Overlay,
    /// Something may have changed since the last frame.
    wanted: bool,
    last: Instant,
}

struct Worker {
    /// Uses the renderer's device, so it goes first.
    showing: Option<Showing>,
    renderer: Renderer,
    context: Arc<Context>,
    events: async_channel::Sender<Event>,
    helpers: Sender<Message>,
    display: DisplayOptions,
    clock: Clock,
    paused: bool,
    export: bool,
    capture: Option<Capture>,
    /// Tells events of the current capture from late ones of the previous.
    source_generation: u64,
    shader_generation: u64,
    /// Something other than time or input changed since the last frame.
    dirty: bool,
    /// The user interface stopped asking for frames.
    asleep: bool,
    last_window: Size,
    last_count: u32,
    last_input: Option<Size>,
}

impl Worker {
    fn new(
        gpu: Option<String>,
        accepted: &[FormatModifier],
        helpers: Sender<Message>,
        events: async_channel::Sender<Event>,
    ) -> Result<Self> {
        let context = Context::new(&ContextOptions {
            gpu,
            validation: std::env::var_os("SHADERGLAZE_VALIDATION").is_some(),
        })?;
        let renderer = Renderer::new(&context, accepted)?;
        let _ = events.send_blocking(Event::Ready {
            gpu: context.gpu().clone(),
        });
        Ok(Self {
            showing: None,
            export: renderer.can_export(),
            renderer,
            context,
            events,
            helpers,
            display: DisplayOptions::default(),
            clock: Clock {
                elapsed: Duration::ZERO,
                running_since: Some(Instant::now()),
            },
            paused: false,
            capture: None,
            source_generation: 0,
            shader_generation: 0,
            dirty: true,
            asleep: false,
            last_window: Size::default(),
            last_count: 0,
            last_input: None,
        })
    }

    fn run(&mut self, inbox: &Receiver<Message>) {
        loop {
            let message = match self.next_frame() {
                Some(due) => match inbox.recv_deadline(due) {
                    Err(RecvTimeoutError::Timeout) => {
                        self.show();
                        continue;
                    }
                    other => other.ok(),
                },
                None => inbox.recv().ok(),
            };
            let Some(message) = message else {
                break;
            };
            match message {
                Message::Capture(QUIT, _) => break,
                Message::Capture(generation, event) => {
                    if generation == self.source_generation {
                        self.captured(event);
                    }
                }
                Message::ShaderReady(generation, path, parameters, result) => {
                    if generation == self.shader_generation {
                        self.shader_ready(path, &parameters, result);
                    }
                }
                Message::Command(command) => self.obey(command),
            }
        }
    }

    fn tell(&self, event: Event) {
        let _ = self.events.send_blocking(event);
    }

    fn touch(&mut self) {
        self.dirty = true;
        self.wake();
    }

    fn wake(&mut self) {
        if let Some(showing) = &mut self.showing {
            showing.wanted = true;
        } else if self.asleep {
            self.asleep = false;
            self.tell(Event::Wake);
        }
    }

    fn obey(&mut self, command: Command) {
        match command {
            Command::Draw { window } => self.draw(window),
            Command::SetDisplay(display) => {
                self.display = display;
                self.touch();
            }
            Command::SetPaused(paused) => {
                self.paused = paused;
                self.clock.set_running(!paused);
                self.touch();
            }
            Command::LoadShader { path, parameters } => self.load_shader(path, parameters),
            Command::SetParameter(name, value) => {
                self.renderer.chain_mut().set_parameter(&name, value);
                self.touch();
            }
            Command::OpenImage(path) => {
                self.close_source();
                let frame = glaze_capture::load_image(&path);
                self.open_still(frame.map(SourceFrame::Pixels));
            }
            Command::OpenTestPattern => {
                self.close_source();
                self.open_still(Ok(SourceFrame::Pixels(glaze_capture::test_pattern())));
            }
            Command::Capture(request) => self.start_capture(request),
            Command::CloseSource => {
                self.close_source();
                self.tell(Event::SourceClosed(Closed::ByUser));
            }
            Command::Snapshot => {
                let result = self.snapshot();
                self.tell(Event::Snapshot(result.map_err(|e| format!("{e:#}"))));
            }
            Command::OpenOverlay(target) => {
                let result = Overlay::open(&self.context, &target);
                if let Ok(overlay) = &result {
                    // For snapshots taken before anything is shown.
                    self.last_window = overlay.presenter.size();
                }
                let answer = result.map(|overlay| {
                    self.showing = Some(Showing {
                        overlay,
                        wanted: true,
                        last: Instant::now(),
                    });
                    self.dirty = true;
                    self.show();
                });
                self.tell(Event::OverlayOpened(answer.map_err(|e| format!("{e:#}"))));
            }
            Command::CloseOverlay => self.close_overlay(),
            Command::StopExporting => {
                tracing::warn!("falling back to copying frames to the window");
                self.export = false;
                self.touch();
            }
        }
    }

    fn close_overlay(&mut self) {
        if self.showing.take().is_some() {
            // The user interface was not asking while the overlay was open.
            self.asleep = true;
            self.touch();
        }
    }

    /// When the overlay should get its next frame, if it needs one.
    fn next_frame(&self) -> Option<Instant> {
        let showing = self.showing.as_ref()?;
        let animated = self.renderer.chain().is_animated() && !self.paused;
        let due = showing.last + showing.overlay.interval;
        (self.last_input.is_some() || self.capture.is_some())
            .then_some(due)
            .filter(|_| showing.wanted || animated)
    }

    /// Draws the next frame of the overlay, if anything changed.
    fn show(&mut self) {
        let Some(mut showing) = self.showing.take() else {
            return;
        };
        showing.last = Instant::now();
        showing.wanted = false;
        let fresh = self.take_input();
        let count = self.clock.frame_count();
        let animated = self.renderer.chain().is_animated() && !self.paused;
        let changed = self.dirty || fresh || (animated && count != self.last_count);
        if self.last_input.is_none() || !changed {
            self.showing = Some(showing);
            return;
        }
        let presenter = &mut showing.overlay.presenter;
        match self.renderer.present(presenter, &self.display, count) {
            Ok(shown) => {
                tracing::trace!(shown, "overlay frame");
                // Without room for another frame, try again next time.
                self.dirty = !shown;
                showing.wanted = !shown;
                self.last_window = showing.overlay.presenter.size();
                self.last_count = count;
                self.showing = Some(showing);
            }
            Err(error) => {
                tracing::error!("could not draw on the overlay: {error:#}");
                self.showing = Some(showing);
                self.close_overlay();
                self.tell(Event::OverlayLost);
            }
        }
    }

    fn close_source(&mut self) {
        self.source_generation += 1;
        self.capture = None;
        self.renderer.clear_source();
        self.last_input = None;
        self.touch();
    }

    fn open_still(&mut self, frame: Result<SourceFrame>) {
        match frame.and_then(|frame| self.renderer.load(frame)) {
            Ok(()) => {
                self.last_input = self.renderer.source_size();
                self.tell(Event::SourceOpened {
                    size: self.last_input,
                    restore_token: None,
                });
                self.touch();
            }
            Err(error) => self.tell(Event::SourceClosed(Closed::Failed(format!("{error:#}")))),
        }
    }

    fn start_capture(&mut self, request: CaptureRequest) {
        self.close_source();
        let generation = self.source_generation;
        let importable = if self.context.can_share_images() {
            [PixelFormat::Bgrx, PixelFormat::Rgbx]
                .into_iter()
                .flat_map(|format| self.context.importable_modifiers(format))
                .collect()
        } else {
            Vec::new()
        };
        let helpers = self.helpers.clone();
        let capture = Capture::start(request, importable, move |event| {
            let _ = helpers.send(Message::Capture(generation, event));
        });
        match capture {
            Ok(capture) => self.capture = Some(capture),
            Err(error) => {
                self.tell(Event::SourceClosed(Closed::Failed(error.to_string())));
            }
        }
    }

    fn captured(&mut self, event: CaptureEvent) {
        let closed = match event {
            CaptureEvent::Started { restore_token } => {
                self.tell(Event::SourceOpened {
                    size: None,
                    restore_token,
                });
                return;
            }
            CaptureEvent::Frame => {
                // Others have to hear about the first frame, and a window that
                // is covered by the source would never ask for it.
                if self.last_input.is_none() && self.take_input() {
                    self.touch();
                }
                // The rest stay in the mailbox until it is time to draw.
                if !self.paused {
                    self.wake();
                }
                return;
            }
            CaptureEvent::Cancelled => Closed::ByUser,
            CaptureEvent::Ended => Closed::Ended,
            CaptureEvent::Failed(error) => Closed::Failed(error),
        };
        self.close_source();
        self.tell(Event::SourceClosed(closed));
    }

    fn load_shader(&mut self, path: Option<PathBuf>, parameters: Vec<(String, f32)>) {
        self.shader_generation += 1;
        let Some(path) = path else {
            match FilterChain::build(&self.context, &PreparedPreset::none()) {
                Ok(chain) => {
                    self.renderer.set_chain(chain);
                    self.tell(Event::ShaderLoaded {
                        path: None,
                        parameters: Vec::new(),
                        missing: Vec::new(),
                    });
                    self.touch();
                }
                Err(error) => tracing::error!("could not remove the shader: {error:#}"),
            }
            return;
        };
        // The current shader keeps running until the new one is ready.
        let (context, helpers) = (self.context.clone(), self.helpers.clone());
        let generation = self.shader_generation;
        std::thread::spawn(move || {
            let chain = PreparedPreset::load(&path)
                .and_then(|p| FilterChain::build(&context, &p))
                .map(Box::new);
            let _ = helpers.send(Message::ShaderReady(generation, path, parameters, chain));
        });
    }

    fn shader_ready(
        &mut self,
        path: PathBuf,
        overrides: &[(String, f32)],
        result: Result<Box<FilterChain>>,
    ) {
        let mut chain = match result {
            Ok(chain) => chain,
            Err(error) => {
                let error = format!("{error:#}");
                return self.tell(Event::ShaderFailed { path, error });
            }
        };
        let parameters: Vec<_> = chain
            .parameters()
            .iter()
            .map(|info| ShaderParameter {
                value: overrides
                    .iter()
                    .find(|(name, _)| *name == info.name)
                    .map_or(info.default, |&(_, value)| value),
                info: info.clone(),
            })
            .collect();
        for parameter in &parameters {
            chain.set_parameter(&parameter.info.name, parameter.value);
        }
        let missing = chain.missing_textures().to_vec();
        self.renderer.set_chain(*chain);
        self.tell(Event::ShaderLoaded {
            path: Some(path),
            parameters,
            missing,
        });
        self.touch();
    }

    /// Takes over the newest captured frame. Returns whether there was one.
    fn take_input(&mut self) -> bool {
        // When paused, the first frame still has to come through.
        if self.paused && self.last_input.is_some() {
            return false;
        }
        let Some(capture) = &self.capture else {
            return false;
        };
        let Some(frame) = capture.mailbox().take() else {
            return false;
        };
        let shared = matches!(frame, SourceFrame::Dmabuf(_));
        if let Err(error) = self.renderer.load(frame) {
            tracing::warn!("could not use a captured frame: {error:#}");
            if shared {
                capture.use_memory();
            }
            return false;
        }
        let size = self.renderer.source_size();
        if size != self.last_input {
            self.last_input = size;
            if let Some(size) = size {
                self.tell(Event::SourceResized(size));
            }
        }
        true
    }

    fn draw(&mut self, window: Size) {
        if self.showing.is_some() {
            return self.tell(Event::Unchanged { sleep: true });
        }
        self.asleep = false;
        let fresh = self.take_input();
        let count = self.clock.frame_count();
        let animated = self.renderer.chain().is_animated() && !self.paused;
        let changed = self.dirty
            || fresh
            || window != self.last_window
            || (animated && count != self.last_count);
        if self.last_input.is_none() || !changed {
            self.asleep = !animated || self.last_input.is_none();
            return self.tell(Event::Unchanged { sleep: self.asleep });
        }
        let target = if self.export {
            Target::Export
        } else {
            Target::Read
        };
        match self.renderer.render(window, &self.display, count, target) {
            Ok(Some(rendered)) => {
                self.dirty = false;
                self.last_window = window;
                self.last_count = count;
                let frame = match (rendered.frame, rendered.pixels) {
                    (Some(frame), _) => Frame::Shared(frame),
                    (None, Some(pixels)) => Frame::Copied(pixels),
                    (None, None) => return self.tell(Event::Unchanged { sleep: false }),
                };
                self.tell(Event::Frame(frame));
            }
            Ok(None) => {
                // Every image is still on screen: try again next time.
                self.dirty = true;
                self.tell(Event::Unchanged { sleep: false });
            }
            Err(error) => {
                tracing::error!("could not draw: {error:#}");
                self.asleep = true;
                self.dirty = false;
                self.tell(Event::Unchanged { sleep: true });
            }
        }
    }

    fn snapshot(&mut self) -> Result<RgbaImage> {
        let count = self.last_count;
        let drawn = self
            .renderer
            .render(self.last_window, &self.display, count, Target::Read)?;
        let Some((area, pixels)) = drawn.and_then(|d| Some((d.geometry.placement, d.pixels?)))
        else {
            anyhow::bail!("there is no picture to save");
        };
        Ok(pixels.to_rgba(area))
    }
}

/// Draws one picture without a window, for scripts and tests.
pub struct Still<'a> {
    pub gpu: Option<String>,
    pub shader: Option<&'a Path>,
    /// From a profile, which may be older than the shader.
    pub saved_parameters: &'a [(String, f32)],
    /// Typed by the user, so unknown names are mistakes.
    pub given_parameters: &'a [(String, f32)],
    pub display: &'a DisplayOptions,
    pub window: Option<Size>,
    pub frames: u32,
}

pub fn render_still(input: SourceFrame, job: Still<'_>) -> Result<RgbaImage> {
    let Still {
        gpu,
        shader,
        display,
        window,
        frames,
        ..
    } = job;
    let context = Context::new(&ContextOptions {
        gpu,
        validation: false,
    })?;
    let mut renderer = Renderer::new(&context, &[])?;
    if let Some(path) = shader {
        let mut chain = FilterChain::build(&context, &PreparedPreset::load(path)?)?;
        for (name, value) in job.saved_parameters {
            chain.set_parameter(name, *value);
        }
        for (name, value) in job.given_parameters {
            if !chain.parameters().iter().any(|p| p.name == *name) {
                anyhow::bail!("the shader has no parameter named {name}");
            }
            chain.set_parameter(name, *value);
        }
        renderer.set_chain(chain);
    }
    renderer.load(input)?;
    let window = window.unwrap_or_else(|| {
        let (width, height) = display.natural_size(renderer.source_size().unwrap_or_default());
        let zoom = match display.zoom {
            glaze_render::Zoom::Fixed(zoom) => zoom,
            glaze_render::Zoom::Fit => 1.0,
        };
        Size::new(
            (width * zoom).round() as u32,
            (height * zoom).round() as u32,
        )
        .clamped(context.max_image_size())
    });
    // Shaders with feedback need a few frames to settle.
    for count in 0..frames.max(1) {
        let drawn = renderer.render(window, display, count, Target::Read)?;
        if count + 1 == frames.max(1)
            && let Some(pixels) = drawn.and_then(|d| d.pixels)
        {
            return Ok(pixels.to_rgba(glaze_render::Rect {
                x: 0,
                y: 0,
                size: window,
            }));
        }
    }
    anyhow::bail!("nothing was drawn; is the size {window:?} within the GPU's limits?")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_clock_stands_still() {
        let mut clock = Clock {
            elapsed: Duration::from_secs(2),
            running_since: None,
        };
        assert_eq!(clock.frame_count(), 120);
        clock.set_running(true);
        clock.set_running(true);
        std::thread::sleep(Duration::from_millis(40));
        clock.set_running(false);
        let stopped = clock.frame_count();
        assert!((122..180).contains(&stopped));
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(clock.frame_count(), stopped);
    }
}
