//! The capture thread: gets permission, then receives frames from PipeWire.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use glaze_render::{
    DmabufFrame, DmabufInputPlane, FormatModifier, PixelFormat, Rect, Size, SourceFrame,
};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::stream::{Stream, StreamFlags, StreamRc, StreamState};
use spa::buffer::DataType;
use spa::param::ParamType;
use spa::param::format::{MediaSubtype, MediaType};
use spa::param::video::{VideoFlags, VideoFormat, VideoInfoRaw};
use spa::sys;

use crate::convert::{self, Plane};
use crate::formats::{
    Param, buffer_params, camera_offers, fixed, offered_modifiers, screen_offers,
};
use crate::portal::{self, Grant};
use crate::{CaptureEvent, CaptureRequest, Command, Mailbox};

/// How long gamescope may take to start, and how often to look for it.
const GAME_START: Duration = Duration::from_secs(20);
const GAME_POLL: Duration = Duration::from_millis(100);

/// Identifies one PipeWire buffer that is on loan to the renderer.
///
/// Buffers are replaced whenever the format changes, and a new one can have the
/// address of an old one, so the address alone is not enough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BufferTicket {
    address: usize,
    generation: u64,
}

struct ReturnBuffer {
    ticket: BufferTicket,
    commands: pw::channel::Sender<Command>,
}

impl Drop for ReturnBuffer {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Return(self.ticket));
    }
}

pub(crate) struct Session {
    pub request: CaptureRequest,
    pub importable: Vec<FormatModifier>,
    pub mailbox: Mailbox,
    pub commands: pw::channel::Sender<Command>,
    pub cancel: Arc<tokio::sync::Notify>,
    pub on_event: Arc<dyn Fn(CaptureEvent) + Send + Sync>,
}

enum Target {
    Node(u32),
    Serial(String),
}

impl Session {
    pub fn run(self, receiver: pw::channel::Receiver<Command>) {
        let on_event = self.on_event.clone();
        match self.capture(receiver) {
            Ok(Some(event)) => on_event(event),
            // Stopped by the application, which does not need to be told.
            Ok(None) => {}
            Err(error) => on_event(CaptureEvent::Failed(format!("{error:#}"))),
        }
    }

    fn capture(self, receiver: pw::channel::Receiver<Command>) -> Result<Option<CaptureEvent>> {
        let (cursor, only_windows, token, parent) = match &self.request {
            CaptureRequest::Camera { serial } => {
                let target = Target::Serial(serial.clone());
                (self.on_event)(CaptureEvent::Started {
                    restore_token: None,
                });
                return self.stream(None, target, camera_offers(), receiver);
            }
            CaptureRequest::Game { process } => {
                let Some(serial) = self.wait_for_game(*process)? else {
                    return Ok(None);
                };
                (self.on_event)(CaptureEvent::Started {
                    restore_token: None,
                });
                let offers = screen_offers(&self.importable);
                return self.stream(None, Target::Serial(serial), offers, receiver);
            }
            CaptureRequest::Screen {
                cursor,
                only_windows,
                restore_token,
                parent,
            } => (
                *cursor,
                *only_windows,
                restore_token.clone(),
                parent.clone(),
            ),
        };

        let runtime = portal::portal_runtime();
        let grant = runtime.block_on(async {
            tokio::select! {
                grant = portal::ask(cursor, only_windows, token.as_deref(), parent) => grant.map(Some),
                () = self.cancel.notified() => Ok(None),
            }
        })?;
        let Some(grant) = grant else {
            return Ok(None);
        };
        let Some(grant) = grant else {
            return Ok(Some(CaptureEvent::Cancelled));
        };
        let Grant {
            remote,
            node,
            restore_token,
            session,
        } = grant;
        (self.on_event)(CaptureEvent::Started { restore_token });
        let offers = screen_offers(&self.importable);
        let result = self.stream(Some(remote), Target::Node(node), offers, receiver);
        // Tells the desktop to stop showing its recording indicator.
        let _ = runtime.block_on(session.close());
        result
    }

    /// Waits until gamescope offers its picture. `None` means the application
    /// lost interest.
    fn wait_for_game(&self, process: u32) -> Result<Option<String>> {
        let runtime = portal::portal_runtime();
        let started = Instant::now();
        while started.elapsed() < GAME_START {
            // It is gone from there as soon as the application was told.
            if !Path::new(&format!("/proc/{process}")).exists() {
                bail!("The game closed before it showed a picture.");
            }
            let sources = list_sources()?;
            if let Some(source) = sources.into_iter().find(|s| s.process == Some(process)) {
                return Ok(Some(source.serial));
            }
            let cancelled = runtime.block_on(async {
                tokio::select! {
                    () = tokio::time::sleep(GAME_POLL) => false,
                    () = self.cancel.notified() => true,
                }
            });
            if cancelled {
                return Ok(None);
            }
        }
        bail!("Gamescope did not offer a picture.")
    }

    /// Receives frames until told to stop, or until the source goes away.
    fn stream(
        &self,
        remote: Option<OwnedFd>,
        target: Target,
        offers: Vec<Param>,
        receiver: pw::channel::Receiver<Command>,
    ) -> Result<Option<CaptureEvent>> {
        pw::init();
        let main_loop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&main_loop, None)?;
        let core = match remote {
            Some(fd) => context.connect_fd_rc(fd, None),
            None => context.connect_rc(None),
        }
        .context("could not connect to PipeWire")?;

        let mut properties = properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        };
        let node = match target {
            Target::Node(id) => Some(id),
            Target::Serial(serial) => {
                properties.insert(*pw::keys::TARGET_OBJECT, serial);
                None
            }
        };
        let stream = StreamRc::new(core, "Shaderglaze input", properties)?;

        let outcome = Rc::new(RefCell::new(None));
        let state = Rc::new(RefCell::new(Buffers::default()));
        let receiving = Receiving {
            format: Format::Unknown,
            preferred: self.importable.iter().map(|f| f.modifier).collect(),
            buffers: state.clone(),
            mailbox: self.mailbox.clone(),
            commands: self.commands.clone(),
            on_event: self.on_event.clone(),
            complained: false,
        };
        let _listener = stream
            .add_local_listener_with_user_data(receiving)
            .state_changed({
                let main_loop = main_loop.clone();
                let outcome = outcome.clone();
                move |_, _, old, new| {
                    tracing::debug!("capture stream: {old:?} -> {new:?}");
                    let event = match new {
                        StreamState::Error(message) if old == StreamState::Connecting => {
                            CaptureEvent::Failed(format!("the source is not available: {message}"))
                        }
                        StreamState::Error(_) => CaptureEvent::Ended,
                        StreamState::Unconnected if old != StreamState::Unconnected => {
                            CaptureEvent::Ended
                        }
                        _ => return,
                    };
                    outcome.borrow_mut().get_or_insert(event);
                    main_loop.quit();
                }
            })
            .param_changed(|stream, receiving, id, param| {
                if id != ParamType::Format.as_raw() {
                    return;
                }
                if let Some(param) = param
                    && let Err(error) = receiving.negotiate(stream, param)
                {
                    receiving.complain(&error);
                }
            })
            .add_buffer(|_, receiving, buffer| receiving.buffers.borrow_mut().added(buffer))
            .remove_buffer(|_, receiving, buffer| receiving.buffers.borrow_mut().removed(buffer))
            .process(|stream, receiving| {
                if let Err(error) = receiving.receive(stream) {
                    receiving.complain(&error);
                }
            })
            .register()?;

        let _receiver = receiver.attach(main_loop.loop_(), {
            let (main_loop, stream) = (main_loop.clone(), stream.downgrade());
            move |command| match command {
                Command::Stop => main_loop.quit(),
                Command::UseMemory => {
                    if let Some(stream) = stream.upgrade() {
                        tracing::warn!("falling back to copying frames through memory");
                        let offers = screen_offers(&[]);
                        let mut pods: Vec<_> = offers.iter().map(Param::pod).collect();
                        if let Err(error) = stream.update_params(&mut pods) {
                            tracing::error!("could not change the capture format: {error}");
                        }
                    }
                }
                Command::Return(ticket) => {
                    if let Some(stream) = stream.upgrade()
                        && state.borrow().is_current(ticket)
                    {
                        // SAFETY: the buffer came from this stream and has not
                        // been removed since.
                        unsafe { stream.queue_raw_buffer(ticket.address as *mut _) };
                    }
                }
            }
        });

        let mut pods: Vec<_> = offers.iter().map(Param::pod).collect();
        stream.connect(
            spa::utils::Direction::Input,
            node,
            // Without DONT_RECONNECT, closing a captured window could make the
            // session manager connect us to a webcam instead.
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::DONT_RECONNECT,
            &mut pods,
        )?;
        main_loop.run();
        let _ = stream.disconnect();
        Ok(outcome.take())
    }
}

/// Tracks which buffers exist.
#[derive(Default)]
struct Buffers {
    current: HashMap<usize, u64>,
    generation: u64,
}

impl Buffers {
    fn added(&mut self, buffer: *mut pw::sys::pw_buffer) {
        self.generation += 1;
        self.current.insert(buffer as usize, self.generation);
    }

    fn removed(&mut self, buffer: *mut pw::sys::pw_buffer) {
        self.current.remove(&(buffer as usize));
    }

    fn ticket(&self, buffer: *mut pw::sys::pw_buffer) -> Option<BufferTicket> {
        let address = buffer as usize;
        let generation = *self.current.get(&address)?;
        Some(BufferTicket {
            address,
            generation,
        })
    }

    fn is_current(&self, ticket: BufferTicket) -> bool {
        self.current.get(&ticket.address) == Some(&ticket.generation)
    }
}

enum Format {
    Unknown,
    Raw(VideoInfoRaw),
    MotionJpeg,
}

/// What the stream callbacks work with.
struct Receiving {
    format: Format,
    /// Modifiers the renderer can open, best first.
    preferred: Vec<u64>,
    buffers: Rc<RefCell<Buffers>>,
    mailbox: Mailbox,
    commands: pw::channel::Sender<Command>,
    on_event: Arc<dyn Fn(CaptureEvent) + Send + Sync>,
    complained: bool,
}

impl Receiving {
    /// Logs the first problem only; a bad stream repeats it for every frame.
    fn complain(&mut self, error: &anyhow::Error) {
        if !self.complained {
            tracing::error!("{error:#}");
            self.complained = true;
        }
    }

    fn negotiate(&mut self, stream: &Stream, param: &spa::pod::Pod) -> Result<()> {
        let (kind, subtype) = spa::param::format_utils::parse_format(param)?;
        if kind != MediaType::Video {
            bail!("the source does not send video");
        }
        if subtype == MediaSubtype::Mjpg {
            self.format = Format::MotionJpeg;
            return update(stream, &buffer_params(false));
        }
        let mut info = VideoInfoRaw::new();
        info.parse(param)?;
        tracing::debug!(
            "capture format: {:?} {}x{} modifier {:#x}",
            info.format(),
            info.size().width,
            info.size().height,
            info.modifier()
        );
        if info
            .flags()
            .contains(VideoFlags::MODIFIER_FIXATION_REQUIRED)
        {
            // The producer has narrowed our list down to what works for it.
            // Settle on what we like best of that; we are called again after.
            let offered = offered_modifiers(param);
            let best = self.preferred.iter().find(|m| offered.contains(m));
            let mut offers: Vec<_> = best
                .map(|&modifier| fixed(info.format(), modifier))
                .into_iter()
                .collect();
            offers.extend(screen_offers(&[]));
            return update(stream, &offers);
        }
        let dmabuf = info.flags().contains(VideoFlags::MODIFIER);
        self.format = Format::Raw(info);
        self.complained = false;
        update(stream, &buffer_params(dmabuf))
    }

    fn receive(&mut self, stream: &Stream) -> Result<()> {
        // Only the newest frame is of interest.
        let mut newest: *mut pw::sys::pw_buffer = std::ptr::null_mut();
        loop {
            // SAFETY: every buffer taken here is queued again below, or by the
            // guard that travels with the frame.
            let next = unsafe { stream.dequeue_raw_buffer() };
            if next.is_null() {
                break;
            }
            if !newest.is_null() {
                // SAFETY: as above.
                unsafe { stream.queue_raw_buffer(newest) };
            }
            newest = next;
        }
        if newest.is_null() {
            return Ok(());
        }

        // SAFETY: PipeWire keeps a dequeued buffer valid until it is queued.
        let frame = unsafe { self.read(newest) };
        match frame {
            Ok(Some(frame @ SourceFrame::Dmabuf(_))) => self.deliver(frame),
            other => {
                // SAFETY: nothing refers to the buffer any more.
                unsafe { stream.queue_raw_buffer(newest) };
                if let Some(frame) = other? {
                    self.deliver(frame);
                }
            }
        }
        Ok(())
    }

    fn deliver(&self, frame: SourceFrame) {
        self.mailbox.put(frame);
        (self.on_event)(CaptureEvent::Frame);
    }

    /// Returns `None` for buffers without a picture, which compositors send to
    /// report pointer movement.
    ///
    /// # Safety
    /// `buffer` must have been dequeued and not queued again.
    unsafe fn read(&self, buffer: *mut pw::sys::pw_buffer) -> Result<Option<SourceFrame>> {
        // SAFETY: valid by the function's contract; PipeWire guarantees that
        // `datas` has `n_datas` entries, each with a chunk.
        let (spa_buffer, datas) = unsafe {
            let spa_buffer = &*(*buffer).buffer;
            let count = spa_buffer.n_datas as usize;
            if count == 0 || spa_buffer.datas.is_null() {
                return Ok(None);
            }
            (
                spa_buffer,
                std::slice::from_raw_parts(spa_buffer.datas, count),
            )
        };
        // SAFETY: as above.
        let chunk = |data: &sys::spa_data| unsafe { *data.chunk };
        let first = &datas[0];
        if chunk(first).flags & sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 {
            return Ok(None);
        }
        let is_dmabuf = DataType::from_raw(first.type_) == DataType::DmaBuf;
        // Some producers leave the size at zero for dmabufs.
        if !is_dmabuf && chunk(first).size == 0 {
            return Ok(None);
        }

        let info = match &self.format {
            Format::Unknown => return Ok(None),
            Format::MotionJpeg => {
                // SAFETY: the memory stays mapped while we hold the buffer.
                let plane = unsafe { mapped(first)? };
                return Ok(Some(SourceFrame::Pixels(convert::from_jpeg(plane.data)?)));
            }
            Format::Raw(info) => info,
        };
        let size = Size::new(info.size().width, info.size().height);
        // SAFETY: the metadata belongs to the buffer we hold.
        let content = unsafe { crop_of(spa_buffer) }
            .filter(|c| !c.size.is_empty() && c.x >= 0 && c.y >= 0)
            .unwrap_or(Rect { x: 0, y: 0, size });

        if is_dmabuf {
            let format = convert::direct(info.format())
                .ok_or_else(|| anyhow!("unexpected format {:?}", info.format()))?;
            let guard = self.lend(buffer)?;
            return self
                .dmabuf(datas, format, info.modifier(), size, content, guard)
                .map(|frame| Some(SourceFrame::Dmabuf(frame)));
        }

        // SAFETY: as for motion JPEG.
        let mut planes = datas
            .iter()
            .map(|d| unsafe { mapped(d) })
            .collect::<Result<Vec<Plane<'_>>>>()?;
        if planes[0].stride == 0 {
            planes[0].stride = default_stride(info.format(), size.width as usize);
        }
        if planes.len() == 1 {
            planes = convert::split_planes(info.format(), size, planes[0])?;
        }
        let origin = (content.x as usize, content.y as usize);
        convert::to_rgb(info.format(), content.size, origin, &planes)
            .map(|frame| Some(SourceFrame::Pixels(frame)))
    }

    fn lend(&self, buffer: *mut pw::sys::pw_buffer) -> Result<ReturnBuffer> {
        let ticket = self
            .buffers
            .borrow()
            .ticket(buffer)
            .ok_or_else(|| anyhow!("PipeWire sent a buffer it never announced"))?;
        Ok(ReturnBuffer {
            ticket,
            commands: self.commands.clone(),
        })
    }

    fn dmabuf(
        &self,
        datas: &[sys::spa_data],
        format: PixelFormat,
        modifier: u64,
        size: Size,
        content: Rect,
        guard: ReturnBuffer,
    ) -> Result<DmabufFrame> {
        let planes = datas
            .iter()
            .map(|data| {
                // SAFETY: the descriptor stays open while we hold the buffer,
                // and every data entry has a chunk.
                let (fd, chunk) = unsafe {
                    let fd = BorrowedFd::borrow_raw(data.fd as i32);
                    (fd.try_clone_to_owned()?, *data.chunk)
                };
                Ok(DmabufInputPlane {
                    fd,
                    offset: chunk.offset,
                    stride: chunk.stride as u32,
                })
            })
            .collect::<Result<_>>()?;
        Ok(DmabufFrame {
            size,
            format,
            modifier,
            planes,
            content,
            guard: Box::new(guard),
        })
    }
}

fn update(stream: &Stream, params: &[Param]) -> Result<()> {
    let mut pods: Vec<_> = params.iter().map(Param::pod).collect();
    stream.update_params(&mut pods)?;
    Ok(())
}

fn default_stride(format: VideoFormat, width: usize) -> usize {
    match format {
        VideoFormat::YUY2 | VideoFormat::UYVY => width.next_multiple_of(2) * 2,
        VideoFormat::NV12 | VideoFormat::I420 => width.next_multiple_of(4),
        VideoFormat::RGB | VideoFormat::BGR => (width * 3).next_multiple_of(4),
        _ => width * 4,
    }
}

/// The used part of a mapped plane.
///
/// # Safety
/// `data` must belong to a dequeued buffer that outlives the result.
unsafe fn mapped<'a>(data: &sys::spa_data) -> Result<Plane<'a>> {
    if data.data.is_null() {
        bail!("the captured frame is not readable");
    }
    // SAFETY: the mapping is `maxsize` bytes long, and the range is clamped to
    // that because the producer writes the chunk.
    unsafe {
        let chunk = *data.chunk;
        let offset = chunk.offset.min(data.maxsize);
        let length = chunk.size.min(data.maxsize - offset);
        Ok(Plane {
            data: std::slice::from_raw_parts(
                data.data.cast::<u8>().add(offset as usize),
                length as usize,
            ),
            stride: usize::try_from(chunk.stride).unwrap_or(0),
        })
    }
}

/// # Safety
/// `buffer` must be valid.
unsafe fn crop_of(buffer: &sys::spa_buffer) -> Option<Rect> {
    // SAFETY: `metas` has `n_metas` entries, and one of this type and size
    // points at a region.
    unsafe {
        if buffer.metas.is_null() {
            return None;
        }
        std::slice::from_raw_parts(buffer.metas, buffer.n_metas as usize)
            .iter()
            .find(|m| {
                m.type_ == sys::SPA_META_VideoCrop
                    && m.size as usize >= size_of::<sys::spa_meta_region>()
                    && !m.data.is_null()
            })
            .map(|m| {
                let region = (*m.data.cast::<sys::spa_meta_region>()).region;
                Rect {
                    x: region.position.x,
                    y: region.position.y,
                    size: Size::new(region.size.width, region.size.height),
                }
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Camera {
    pub name: String,
    pub serial: String,
}

/// Lists the video sources PipeWire knows about. Takes a round trip to the
/// server, so call it off the main thread.
pub fn list_cameras() -> Result<Vec<Camera>> {
    let sources = list_sources()?.into_iter();
    // Games are not cameras, and get captured by launching them.
    let cameras = sources.filter(|s| s.name != "gamescope").map(|s| Camera {
        name: s.name,
        serial: s.serial,
    });
    Ok(cameras.collect())
}

struct VideoSource {
    name: String,
    serial: String,
    client: Option<String>,
    /// The process that offers it.
    process: Option<u32>,
}

fn list_sources() -> Result<Vec<VideoSource>> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context
        .connect_rc(None)
        .context("could not connect to PipeWire")?;
    let registry = core.get_registry_rc()?;

    let found: Rc<RefCell<Vec<VideoSource>>> = Rc::default();
    // By the client's ID.
    let processes: Rc<RefCell<HashMap<String, u32>>> = Rc::default();
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let (found, processes) = (found.clone(), processes.clone());
            move |global| {
                let Some(properties) = global.props else {
                    return;
                };
                if let Some(process) = properties.get("pipewire.sec.pid")
                    && let Ok(process) = process.parse()
                {
                    let client = global.id.to_string();
                    processes.borrow_mut().insert(client, process);
                }
                if properties.get("media.class") != Some("Video/Source") {
                    return;
                }
                let name = ["node.description", "node.nick", "node.name"]
                    .iter()
                    .find_map(|key| properties.get(key));
                if let (Some(name), Some(serial)) = (name, properties.get("object.serial")) {
                    found.borrow_mut().push(VideoSource {
                        name: name.to_owned(),
                        serial: serial.to_owned(),
                        client: properties.get("client.id").map(str::to_owned),
                        process: None,
                    });
                }
            }
        })
        .register();

    // The server answers in order, so once this is done we have seen them all.
    let pending = core.sync(0)?;
    let _core_listener = core
        .add_listener_local()
        .done({
            let main_loop = main_loop.clone();
            move |id, sequence| {
                if id == pw::core::PW_ID_CORE && sequence == pending {
                    main_loop.quit();
                }
            }
        })
        .error({
            let main_loop = main_loop.clone();
            move |_, _, _, message| {
                tracing::warn!("PipeWire: {message}");
                main_loop.quit();
            }
        })
        .register();
    main_loop.run();
    let (mut found, processes) = (found.take(), processes.take());
    for source in &mut found {
        let client = source.client.as_ref();
        source.process = client.and_then(|c| processes.get(c)).copied();
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_address_is_a_different_buffer() {
        let mut buffers = Buffers::default();
        let address = 0x1000 as *mut pw::sys::pw_buffer;
        assert_eq!(buffers.ticket(address), None);
        buffers.added(address);
        let ticket = buffers.ticket(address).unwrap();
        assert!(buffers.is_current(ticket));
        buffers.removed(address);
        assert!(!buffers.is_current(ticket));
        buffers.added(address);
        assert!(!buffers.is_current(ticket));
    }
}
