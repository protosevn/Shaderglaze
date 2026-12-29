//! The render thread. It owns everything Vulkan, so that slow frames, shader
//! compilation and capture never block the user interface.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use glaze_capture::{Capture, CaptureEvent, CaptureRequest};
use glaze_render::{
    Changes, Context, ContextOptions, DisplayOptions, FilterChain, FormatModifier, GpuInfo,
    Lattice, MOST_WAITING, Moment, OutputFrame, PartUse, PixelFormat, Pixels, PreparedPreset,
    Renderer, Size, SourceFrame, Target, Tracker,
};
use glaze_shader::Parameter;
use image::RgbaImage;

use crate::hdr::Hdr;
use crate::overlay::{Overlay, OverlayTarget};
use crate::parts::{self, Parts, Verdict, Watch};

/// Shaders count frames at this rate whatever the screen does, because that is
/// the rate they were written for.
const SHADER_FPS: f64 = 60.0;

pub enum Command {
    /// Draw a frame if anything changed. Always answered with
    /// [`Event::Frame`] or [`Event::Unchanged`].
    Draw {
        window: Size,
        refresh: Refresh,
    },
    SetDisplay(DisplayOptions),
    SetParts(Parts),
    SetHdr(Hdr),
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

/// The refresh of the screen that a frame is meant for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Refresh {
    /// How many there were, counting only those that are drawn on.
    pub count: u64,
    /// How many there are per second.
    pub rate: f64,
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
        part_use: PartUse,
    },
    /// Each frame is now shown in this many parts.
    PartsChanged {
        count: u32,
        trouble: Option<Verdict>,
    },
    /// The overlay now shows HDR, or no longer does.
    HdrChanged(bool),
    ShaderFailed {
        path: PathBuf,
        error: String,
    },
    SourceOpened {
        size: Option<Size>,
        restore_token: Option<String>,
    },
    SourceResized(Size),
    /// How large the pixels in the picture are, or that this is not known (any
    /// more). Only with [`DisplayOptions::automatic`].
    Measured(Option<Lattice>),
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
    Capture(u64, CaptureEvent, Instant),
    ShaderReady(u64, PathBuf, Vec<(String, f32)>, Result<Box<FilterChain>>),
    Measured(u64, Answer),
}

struct Answer {
    found: Option<Lattice>,
    /// Looking at the same picture again may change the answer.
    unsure: bool,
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
            .send(Message::Capture(QUIT, CaptureEvent::Ended, Instant::now()));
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

/// How long to do with fewer parts before trying again. It doubles each time that
/// this does not work.
const FIRST_RETRY: Duration = Duration::from_secs(10);
const LAST_RETRY: Duration = Duration::from_secs(300);

/// An open overlay. Nobody asks for its frames, so this keeps track of when the
/// next one is due.
struct Showing {
    overlay: Overlay,
    target: OverlayTarget,
    /// Something may have changed since the last frame.
    wanted: bool,
    last: Instant,
    /// Refreshes so far, while each of them gets a picture.
    count: u64,
}

/// Looks now and then how large the pixels of the picture are.
struct Measuring {
    /// Goes to a thread of its own, because a search can take longer than the
    /// screen waits for a frame.
    pictures: Sender<(u64, Changes)>,
    /// When to look next, if there is a reason to.
    due: Option<Instant>,
    last: Instant,
    /// An answer is on its way.
    busy: bool,
    found: Option<Lattice>,
    /// How often in a row nothing was found.
    misses: u32,
}

impl Measuring {
    fn new(answers: Sender<Message>) -> Self {
        let (pictures, inbox) = crossbeam_channel::unbounded::<(u64, Changes)>();
        std::thread::Builder::new()
            .name("measure".into())
            .spawn(move || {
                let (mut tracker, mut current) = (Tracker::default(), 0);
                for (generation, changes) in inbox {
                    if generation != current {
                        (tracker, current) = (Tracker::default(), generation);
                    }
                    let answer = Answer {
                        found: tracker.update(&changes),
                        unsure: tracker.is_unsure(),
                    };
                    if answers.send(Message::Measured(generation, answer)).is_err() {
                        break;
                    }
                }
            })
            .expect("could not start a thread");
        Self {
            pictures,
            due: None,
            last: Instant::now(),
            busy: false,
            found: None,
            misses: 0,
        }
    }

    /// There is something new to look at.
    fn wanted(&mut self) {
        // Pictures without enlarged pixels take longest, and rarely get any.
        let pause = if self.misses < 20 { 100 } else { 500 };
        self.due
            .get_or_insert(self.last + Duration::from_millis(pause));
    }

    fn wanted_now(&mut self) {
        self.misses = 0;
        self.due = Some(Instant::now());
    }
}

struct Worker {
    /// Uses the renderer's device, so it goes first.
    showing: Option<Showing>,
    renderer: Renderer,
    context: Arc<Context>,
    events: async_channel::Sender<Event>,
    helpers: Sender<Message>,
    display: DisplayOptions,
    parts: Parts,
    hdr: Hdr,
    /// What the user interface knows.
    told_parts: u32,
    /// Draw a new part on every n-th refresh only, because more are too much.
    hold: u32,
    watch: Watch,
    /// Parts do not work out on this screen.
    given_up: bool,
    /// When to see whether everything is faster by now, and how long to wait
    /// for that the next time.
    retry: Option<Instant>,
    retried: Option<Instant>,
    patience: Duration,
    last_part: Instant,
    /// Of the last frame in the window.
    verdict: Verdict,
    /// When the frames arrived that wait to be shown in parts, oldest first.
    waiting: VecDeque<Instant>,
    measuring: Measuring,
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
    last_moment: Moment,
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
            measuring: Measuring::new(helpers.clone()),
            helpers,
            display: DisplayOptions::default(),
            parts: Parts::default(),
            hdr: Hdr::default(),
            told_parts: 1,
            hold: 1,
            watch: Watch::default(),
            given_up: false,
            retry: None,
            retried: None,
            patience: FIRST_RETRY,
            last_part: Instant::now(),
            verdict: Verdict::Fine,
            waiting: VecDeque::new(),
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
            last_moment: Moment::whole(0),
            last_input: None,
        })
    }

    fn run(&mut self, inbox: &Receiver<Message>) {
        loop {
            let (frame, look) = (self.next_frame(), self.next_look());
            let message = match frame.into_iter().chain(look).min() {
                Some(due) => match inbox.recv_deadline(due) {
                    Err(RecvTimeoutError::Timeout) => {
                        let now = Instant::now();
                        if frame.is_some_and(|due| due <= now) {
                            self.show();
                        }
                        if look.is_some_and(|due| due <= now) {
                            self.look();
                        }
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
                Message::Capture(QUIT, ..) => break,
                Message::Capture(generation, event, at) => {
                    if generation == self.source_generation {
                        self.captured(event, at);
                    }
                }
                Message::ShaderReady(generation, path, parameters, result) => {
                    if generation == self.shader_generation {
                        self.shader_ready(path, &parameters, result);
                    }
                }
                Message::Measured(generation, answer) => {
                    self.measuring.busy = false;
                    if generation == self.source_generation {
                        self.measured(answer);
                    }
                }
                Message::Command(command) => self.obey(command),
            }
        }
    }

    /// When to look at the size of the pixels again, if there is a need.
    fn next_look(&self) -> Option<Instant> {
        self.measuring
            .due
            .filter(|_| self.display.automatic && self.last_input.is_some())
            .filter(|_| !self.measuring.busy)
    }

    fn look(&mut self) {
        self.measuring.due = None;
        self.measuring.last = Instant::now();
        match self.renderer.measure(&self.display) {
            Ok(Some(changes)) => {
                tracing::trace!(took = ?self.measuring.last.elapsed(), "measured");
                let picture = (self.source_generation, changes);
                self.measuring.busy = self.measuring.pictures.send(picture).is_ok();
            }
            Ok(None) => {}
            Err(error) => tracing::warn!("could not measure the picture: {error:#}"),
        }
    }

    fn measured(&mut self, answer: Answer) {
        let measuring = &mut self.measuring;
        measuring.misses = match answer.found {
            Some(_) => 0,
            None => measuring.misses.saturating_add(1),
        };
        if answer.unsure {
            measuring.wanted();
        }
        if answer.found != measuring.found {
            tracing::info!("pixels in the picture: {:?}", answer.found);
            measuring.found = answer.found;
            self.spare_nothing();
            self.renderer.set_found(answer.found);
            self.tell(Event::Measured(answer.found));
            self.touch();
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
            Command::Draw { window, refresh } => self.draw(window, refresh),
            Command::SetParts(parts) => {
                if std::mem::replace(&mut self.parts, parts) != parts {
                    self.start_parts_over();
                    self.touch();
                }
            }
            Command::SetHdr(hdr) => {
                if std::mem::replace(&mut self.hdr, hdr) != hdr {
                    self.touch();
                }
            }
            Command::SetDisplay(display) => {
                let before = std::mem::replace(&mut self.display, display);
                if (before.automatic, before.crop) != (display.automatic, display.crop) {
                    self.measuring.wanted_now();
                }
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
                let answer = self.open_overlay(target);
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

    fn open_overlay(&mut self, target: OverlayTarget) -> Result<()> {
        let overlay = Overlay::open(&self.context, &target, self.wants_hdr())?;
        // For snapshots taken before anything is shown.
        self.last_window = overlay.presenter.size();
        self.tell(Event::HdrChanged(overlay.presenter.is_hdr()));
        self.showing = Some(Showing {
            overlay,
            target,
            wanted: true,
            last: Instant::now(),
            count: 0,
        });
        self.start_parts_over();
        self.dirty = true;
        self.show();
        Ok(())
    }

    fn wants_hdr(&self) -> bool {
        self.hdr.is_wanted(self.renderer.chain().wants_hdr())
    }

    /// Opens another overlay if the shader or the settings need one now.
    fn check_hdr(&mut self) {
        let wanted = self.wants_hdr();
        let differs =
            |s: &mut Showing| s.target.hdr.is_some() && s.overlay.presenter.is_hdr() != wanted;
        let Some(old) = self.showing.take_if(differs) else {
            return;
        };
        let mut target = old.target.clone();
        if let Err(error) = self.open_overlay(target.clone()) {
            tracing::error!("could not open another overlay: {error:#}");
            self.showing = Some(old);
        } else if let Some(new) = &mut self.showing
            && new.overlay.presenter.is_hdr() != wanted
        {
            // It does not work here, and would not the next time.
            target.hdr = None;
            new.target = target;
        }
    }

    fn close_overlay(&mut self) {
        if self.showing.take().is_some() {
            self.tell(Event::HdrChanged(false));
            self.start_parts_over();
            // The user interface was not asking while the overlay was open.
            self.asleep = true;
            self.touch();
        }
    }

    /// When the overlay should get its next frame, if it needs one.
    fn next_frame(&self) -> Option<Instant> {
        let showing = self.showing.as_ref()?;
        let animated = self.renderer.chain().is_animated() && !self.paused;
        let refresh = showing.overlay.refresh();
        let due = if self.parts_at(self.overlay_rate(showing)) > 1 {
            // The screen sets the pace. This is only for when it does not.
            showing.last + refresh / 2
        } else {
            // A little early, so that a frame is never late for its refresh.
            showing.last + refresh.mul_f64(0.98 * f64::from(showing.overlay.divisor))
        };
        (self.last_input.is_some() || self.capture.is_some())
            .then_some(due)
            .filter(|_| showing.wanted || animated)
    }

    /// Pictures per second that are drawn for the overlay.
    fn overlay_rate(&self, showing: &Showing) -> f64 {
        showing.overlay.refresh_rate / f64::from(showing.overlay.divisor)
    }

    /// In how many parts to show each frame, if this many could be drawn per
    /// second.
    fn parts_at(&self, rate: f64) -> u32 {
        if self.paused || self.given_up {
            return 1;
        }
        let shader = self.renderer.chain().part_use();
        self.parts.count(shader, rate / f64::from(self.hold))
    }

    fn start_parts_over(&mut self) {
        self.given_up = false;
        self.retry = None;
        self.retried = None;
        self.spare_nothing();
    }

    /// Goes back to drawing as much as possible, some time after that did not
    /// work.
    fn retry_parts(&mut self) {
        if self.retry.is_some_and(|at| Instant::now() >= at) {
            self.retry = None;
            self.retried = Some(Instant::now());
            self.given_up = false;
            self.spare_nothing();
        }
    }

    /// Something changed that may make drawing faster.
    fn spare_nothing(&mut self) {
        self.hold = 1;
        self.watch = Watch::default();
    }

    /// Draws less often if there is no other way.
    fn heed(&mut self, verdict: Verdict) {
        let in_front = self.showing.is_some();
        match verdict {
            Verdict::Fine => return,
            Verdict::SlowShader(refreshes) if self.hold == 1 => self.hold = refreshes,
            Verdict::SlowShader(_) => self.hold += 1,
            // In the window, the parts are at least at the right time.
            Verdict::SlowScreen if !in_front => self.hold += 1,
            Verdict::SlowScreen => self.given_up = true,
        }
        self.watch.restart();
        if self.retry.is_none() {
            // It is not the next step down, but new trouble.
            let failed = self.retried.is_some_and(|at| at.elapsed() < LAST_RETRY / 5);
            self.patience = if failed {
                (self.patience * 2).min(LAST_RETRY)
            } else {
                FIRST_RETRY
            };
        }
        self.retry = Some(Instant::now() + self.patience);
    }

    fn tell_parts(&mut self, count: u32, trouble: Option<Verdict>) {
        if self.told_parts != count && !self.paused {
            // Until the pixel size is known, there is much more to draw.
            let passing = self.display.automatic && self.measuring.found.is_none();
            // Once is enough to hear about it.
            let news = !passing && self.patience == FIRST_RETRY;
            let trouble = trouble.filter(|v| *v != Verdict::Fine && news);
            tracing::info!(count, ?trouble, "parts per frame");
            self.told_parts = count;
            self.tell(Event::PartsChanged { count, trouble });
        }
    }

    /// Draws the next frame of the overlay, if anything changed.
    fn show(&mut self) {
        self.check_hdr();
        let Some(mut showing) = self.showing.take() else {
            return;
        };
        self.retry_parts();
        let parts = self.parts_at(self.overlay_rate(&showing));
        let lost = showing.overlay.is_lost();
        let result = (!lost)
            .then_some(())
            .ok_or_else(|| anyhow!("the desktop has closed it"))
            .and_then(|()| showing.overlay.presenter.set_steady(parts > 1))
            .and_then(|()| {
                if parts > 1 {
                    self.show_part(&mut showing, parts)
                } else {
                    self.show_whole(&mut showing)
                }
            });
        let verdict = match result {
            Ok(verdict) => verdict,
            Err(error) => {
                tracing::error!("could not draw on the overlay: {error:#}");
                self.showing = Some(showing);
                self.close_overlay();
                self.tell(Event::OverlayLost);
                return;
            }
        };
        let rate = self.overlay_rate(&showing);
        self.showing = Some(showing);
        self.heed(verdict);
        self.tell_parts(self.parts_at(rate), Some(verdict));
    }

    fn show_whole(&mut self, showing: &mut Showing) -> Result<Verdict> {
        showing.last = Instant::now();
        showing.wanted = false;
        let fresh = self.take_input();
        let moment = Moment::whole(self.clock.frame_count());
        let animated = self.renderer.chain().is_animated() && !self.paused;
        let changed = self.dirty || fresh || (animated && moment != self.last_moment);
        if self.last_input.is_none() || !changed {
            return Ok(Verdict::Fine);
        }
        let presenter = &mut showing.overlay.presenter;
        let shown = self.renderer.present(presenter, &self.display, moment)?;
        let shown = shown.is_some();
        tracing::trace!(shown, "overlay frame");
        // Without room for another frame, try again next time.
        self.dirty = !shown;
        showing.wanted = !shown;
        self.last_window = showing.overlay.presenter.size();
        self.last_moment = moment;
        Ok(Verdict::Fine)
    }

    /// Every refresh of the screen gets a picture, and waiting for room for
    /// the next one keeps this in step.
    fn show_part(&mut self, showing: &mut Showing, parts: u32) -> Result<Verdict> {
        let since_last = showing.last.elapsed();
        showing.last = Instant::now();
        showing.wanted = true;
        let every = u64::from(showing.overlay.divisor * self.hold);
        let moment = parts::moment(showing.count / every, parts);
        let again = !showing.count.is_multiple_of(every);
        // The parts belong to the same frame, or it would tear.
        if moment.part == 1 && !again {
            self.take_next_input();
        }
        if self.last_input.is_none() {
            return Ok(Verdict::Fine);
        }
        let presenter = &mut showing.overlay.presenter;
        let mut shown = None;
        if again {
            shown = self.renderer.present_again(presenter)?;
        }
        if shown.is_none() {
            shown = self.renderer.present(presenter, &self.display, moment)?;
        }
        tracing::trace!(?shown, ?moment, again, "overlay part");
        self.last_window = showing.overlay.presenter.size();
        self.last_moment = moment;
        self.dirty = false;
        let Some(drawing) = shown else {
            // Nobody sees it, so there is nothing to be in step with.
            self.watch.restart();
            return Ok(Verdict::Fine);
        };
        showing.count += 1;
        let refresh = showing.overlay.refresh();
        Ok(self.watch.note(drawing, since_last, refresh))
    }

    fn close_source(&mut self) {
        self.source_generation += 1;
        self.capture = None;
        self.renderer.clear_source();
        self.waiting.clear();
        self.last_input = None;
        self.measuring.due = None;
        if self.measuring.found.take().is_some() {
            self.tell(Event::Measured(None));
        }
        self.touch();
    }

    fn open_still(&mut self, frame: Result<SourceFrame>) {
        match frame.and_then(|frame| self.renderer.load(frame)) {
            Ok(()) => {
                self.last_input = self.renderer.source_size();
                self.measuring.wanted_now();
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
            let _ = helpers.send(Message::Capture(generation, event, Instant::now()));
        });
        match capture {
            Ok(capture) => self.capture = Some(capture),
            Err(error) => {
                self.tell(Event::SourceClosed(Closed::Failed(error.to_string())));
            }
        }
    }

    fn captured(&mut self, event: CaptureEvent, at: Instant) {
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
                // The rest stay in the mailbox until it is time to draw. With
                // several parts per frame, that is too late to choose.
                if self.told_parts > 1 && self.receive(Renderer::queue) {
                    self.waiting.push_back(at);
                    if self.waiting.len() > MOST_WAITING {
                        self.waiting.pop_front();
                    }
                }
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
                    self.start_parts_over();
                    self.tell(Event::ShaderLoaded {
                        path: None,
                        parameters: Vec::new(),
                        missing: Vec::new(),
                        part_use: PartUse::Ignores,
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
        let part_use = chain.part_use();
        self.renderer.set_chain(*chain);
        self.start_parts_over();
        self.tell(Event::ShaderLoaded {
            path: Some(path),
            parameters,
            missing,
            part_use,
        });
        self.touch();
    }

    /// Goes on to the next frame to show in parts. Returns whether there is
    /// one.
    fn take_next_input(&mut self) -> bool {
        if self.waiting.is_empty() {
            // From before each frame was shown in parts.
            return self.take_input();
        }
        let ages: Vec<_> = self.waiting.iter().map(Instant::elapsed).collect();
        let count = parts::frames_to_take(&ages);
        tracing::trace!(?ages, count, "next frame");
        self.go_on_by(count);
        count > 0
    }

    /// Takes over the newest captured frame. Returns whether there was one.
    fn take_input(&mut self) -> bool {
        let fresh = self.receive(Renderer::load);
        if fresh {
            self.waiting.clear();
            self.check_size();
        } else if !self.waiting.is_empty() {
            // Left over from showing each frame in parts.
            self.go_on_by(self.waiting.len());
            return true;
        }
        fresh
    }

    fn go_on_by(&mut self, count: usize) {
        self.waiting.drain(..count);
        self.renderer.next_source(count);
        self.check_size();
    }

    fn check_size(&mut self) {
        let size = self.renderer.source_size();
        if size != self.last_input {
            self.last_input = size;
            self.measuring.wanted_now();
            if let Some(size) = size {
                self.tell(Event::SourceResized(size));
            }
        }
    }

    /// Hands the newest captured frame to the renderer.
    fn receive(&mut self, accept: fn(&mut Renderer, SourceFrame) -> Result<()>) -> bool {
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
        if let Err(error) = accept(&mut self.renderer, frame) {
            tracing::warn!("could not use a captured frame: {error:#}");
            if shared {
                capture.use_memory();
            }
            return false;
        }
        self.measuring.wanted();
        true
    }

    fn draw(&mut self, window: Size, refresh: Refresh) {
        if self.showing.is_some() {
            return self.tell(Event::Unchanged { sleep: true });
        }
        self.asleep = false;
        if window != self.last_window {
            self.spare_nothing();
        }
        self.retry_parts();
        let parts = self.parts_at(refresh.rate);
        self.tell_parts(parts, Some(self.verdict));
        let moment = if parts > 1 {
            parts::moment(refresh.count / u64::from(self.hold), parts)
        } else {
            Moment::whole(self.clock.frame_count())
        };
        // The parts belong to the same frame, or it would tear.
        let same_frame = parts > 1
            && (moment.frame, moment.parts) == (self.last_moment.frame, self.last_moment.parts);
        let fresh = if parts > 1 {
            !same_frame && self.take_next_input()
        } else {
            self.take_input()
        };
        let animated = (self.renderer.chain().is_animated() || parts > 1) && !self.paused;
        let changed = self.dirty
            || fresh
            || window != self.last_window
            || (animated && moment != self.last_moment);
        if self.last_input.is_none() || !changed {
            self.asleep = !animated || self.last_input.is_none();
            return self.tell(Event::Unchanged { sleep: self.asleep });
        }
        let target = if self.export {
            Target::Export
        } else {
            Target::Read
        };
        let start = Instant::now();
        match self.renderer.render(window, &self.display, moment, target) {
            Ok(Some(rendered)) => {
                self.verdict = Verdict::Fine;
                if parts > 1 {
                    let since_last = start - std::mem::replace(&mut self.last_part, start);
                    let time = Duration::from_secs_f64(1.0 / refresh.rate) * self.hold;
                    self.verdict = self.watch.note(start.elapsed(), since_last, time);
                    self.heed(self.verdict);
                }
                self.dirty = false;
                self.last_window = window;
                self.last_moment = moment;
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
        // Not just the part that was shown last.
        let moment = Moment::whole(self.last_moment.frame);
        let drawn = self
            .renderer
            .render(self.last_window, &self.display, moment, Target::Read)?;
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
    if display.automatic
        && let Some(changes) = renderer.measure(display)?
    {
        let found = Tracker::default().update(&changes);
        tracing::info!("pixels in the picture: {found:?}");
        renderer.set_found(found);
    }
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
        let drawn = renderer.render(window, display, Moment::whole(count), Target::Read)?;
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
