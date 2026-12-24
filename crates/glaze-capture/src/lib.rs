//! Where frames come from: screens and windows through the desktop portal,
//! cameras and capture cards through PipeWire, and image files.

mod convert;
mod formats;
mod portal;
mod still;
mod stream;

use std::sync::Arc;

use glaze_render::{FormatModifier, SourceFrame};
use parking_lot::Mutex;

pub use portal::portal_runtime;
pub use still::{load_image, test_pattern};
pub use stream::{Camera, list_cameras};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureRequest {
    /// Let the user pick a screen or window in the desktop's own dialog.
    Screen {
        /// Include the mouse pointer in the picture.
        cursor: bool,
        /// Do not offer whole screens.
        only_windows: bool,
        /// Skips the dialog by reusing an earlier choice, if still valid.
        restore_token: Option<String>,
        /// Window that the dialog belongs to and stays in front of, as
        /// exported through Wayland's xdg-foreign protocol.
        parent: Option<String>,
    },
    /// A PipeWire video source, by its `object.serial`.
    Camera { serial: String },
    /// The picture of a gamescope that was just started, by its process ID.
    ///
    /// Gamescope copies it through memory that is slow to write for graphics
    /// cards of their own. Capturing its window is much faster.
    Game { process: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    /// The user made a choice. The token can restore it next time.
    Started {
        restore_token: Option<String>,
    },
    /// A new frame is waiting in the mailbox.
    Frame,
    /// The user closed the dialog without choosing.
    Cancelled,
    /// The window was closed, the camera unplugged, and so on.
    Ended,
    Failed(String),
}

/// Holds the latest frame only: a slow consumer skips frames instead of
/// falling behind.
#[derive(Clone, Default)]
pub struct Mailbox(Arc<Mutex<Option<SourceFrame>>>);

impl Mailbox {
    pub fn take(&self) -> Option<SourceFrame> {
        self.0.lock().take()
    }

    fn put(&self, frame: SourceFrame) {
        let unread = self.0.lock().replace(frame);
        // Dropped outside the lock, because that gives a buffer back.
        drop(unread);
    }
}

pub(crate) enum Command {
    Stop,
    /// Stop using dmabufs, because the renderer could not open one.
    UseMemory,
    /// The renderer is done with a buffer.
    Return(stream::BufferTicket),
}

/// A running capture. Dropping it stops the capture without blocking.
pub struct Capture {
    commands: pipewire::channel::Sender<Command>,
    cancel: Arc<tokio::sync::Notify>,
    mailbox: Mailbox,
}

impl Capture {
    /// Starts capturing on a new thread, where `on_event` is called.
    ///
    /// `importable` lists the dmabuf formats the renderer can open.
    pub fn start(
        request: CaptureRequest,
        importable: Vec<FormatModifier>,
        on_event: impl Fn(CaptureEvent) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let (commands, receiver) = pipewire::channel::channel();
        let cancel = Arc::new(tokio::sync::Notify::new());
        let mailbox = Mailbox::default();
        let session = stream::Session {
            request,
            importable,
            mailbox: mailbox.clone(),
            commands: commands.clone(),
            cancel: cancel.clone(),
            on_event: Arc::new(on_event),
        };
        std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || session.run(receiver))?;
        Ok(Self {
            commands,
            cancel,
            mailbox,
        })
    }

    pub fn mailbox(&self) -> &Mailbox {
        &self.mailbox
    }

    /// Asks for frames in ordinary memory from now on.
    pub fn use_memory(&self) {
        let _ = self.commands.send(Command::UseMemory);
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.cancel.notify_one();
        let _ = self.commands.send(Command::Stop);
    }
}
