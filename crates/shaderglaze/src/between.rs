//! Stands between a game's gamescope and the desktop, to learn a name for its
//! window.
//!
//! Wayland lets a window lie on top of another program's, but only if that
//! program asks the desktop for a handle and passes it on. Gamescope does not,
//! so this asks in its place. It can also hand the keyboard back to the game.
//! Everything else is passed along as it is.
//!
//! It is a process of its own, because the game has to go on when Shaderglaze
//! is closed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{IoSlice, IoSliceMut, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitCode, Stdio};
use std::sync::{Arc, Weak};

use anyhow::{Context as _, Result, bail};
use parking_lot::Mutex;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

const DISPLAY: &str = "WAYLAND_DISPLAY";
const EXPORTER: &str = "zxdg_exporter_v2";
const ACTIVATION: &str = "xdg_activation_v1";
/// Comes before a token on the standard input.
const ACTIVATE: &str = "activate ";
/// The most file descriptors that Wayland's library takes at once.
const MOST_FDS: usize = 28;

/// What is said on the standard output, one per line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    /// The process ID of the program that was started.
    Process(u32),
    /// The desktop's handle of its newest window.
    Window(String),
}

impl Said {
    pub fn parse(line: &str) -> Option<Self> {
        match line.trim_end().split_once(' ')? {
            ("process", id) => id.parse().ok().map(Self::Process),
            ("window", handle) => Some(Self::Window(handle.to_owned())),
            _ => None,
        }
    }

    fn say(&self) {
        let mut out = std::io::stdout().lock();
        // Shaderglaze may be gone already.
        let _ = match self {
            Self::Process(id) => writeln!(out, "process {id}"),
            Self::Window(handle) => writeln!(out, "window {handle}"),
        };
        let _ = out.flush();
    }
}

/// A window of a program that was started this way.
#[derive(Debug, Clone)]
pub struct Named {
    /// The desktop's handle.
    pub handle: String,
    input: Arc<Mutex<ChildStdin>>,
}

impl Named {
    pub fn new(handle: String, input: Arc<Mutex<ChildStdin>>) -> Self {
        Self { handle, input }
    }

    /// Makes it the active window, with a token from the one that is.
    pub fn activate(&self, token: &str) {
        // It may be gone already.
        let _ = writeln!(self.input.lock(), "{ACTIVATE}{token}");
    }
}

/// What is said over each of the program's connections.
type Talks = Arc<Mutex<Vec<Weak<Mutex<Talk>>>>>;

/// Where the desktop listens, if it speaks Wayland.
fn desktop() -> Option<PathBuf> {
    let name = std::env::var_os(DISPLAY)?;
    let folder = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default();
    // An absolute path replaces the folder.
    Some(Path::new(&folder).join(name))
}

/// Runs a program and passes on what it and the desktop say to each other.
pub fn run(command: &[String]) -> Result<ExitCode> {
    let (program, args) = command.split_first().context("there is nothing to run")?;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::io::stderr().as_fd().try_clone_to_owned()?));
    let place = listen(&mut command)
        .inspect_err(|error| tracing::warn!("cannot stand between: {error:#}"))
        .ok();
    let child = command.spawn();
    let result = child.with_context(|| format!("could not start {program}"));
    let status = result.and_then(|mut child| {
        Said::Process(child.id()).say();
        Ok(child.wait()?)
    });
    if let Some(place) = place {
        let _ = std::fs::remove_file(place);
    }
    let status = status?;
    let code = status.code().or(status.signal().map(|s| 128 + s));
    Ok(ExitCode::from(
        code.and_then(|c| u8::try_from(c).ok()).unwrap_or(1),
    ))
}

/// Makes the command connect to here instead of the desktop.
fn listen(command: &mut Command) -> Result<PathBuf> {
    let desktop = desktop().context("this is not a Wayland session")?;
    UnixStream::connect(&desktop).context("the desktop does not answer")?;
    let folder = std::env::var_os("XDG_RUNTIME_DIR").context("no runtime folder")?;
    let place = Path::new(&folder).join(format!("shaderglaze-{}", std::process::id()));
    let _ = std::fs::remove_file(&place);
    let listener = UnixListener::bind(&place)?;
    command.env(DISPLAY, &place);
    let talks = Talks::default();
    let same = talks.clone();
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            match stand_between(client, &desktop) {
                Ok(talk) => same.lock().push(talk),
                Err(error) => tracing::warn!("could not pass on a connection: {error:#}"),
            }
        }
    });
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if let Some(token) = line.strip_prefix(ACTIVATE) {
                for talk in talks.lock().iter().filter_map(Weak::upgrade) {
                    talk.lock().token = Some(token.to_owned());
                }
            }
        }
    });
    Ok(place)
}

fn stand_between(client: UnixStream, desktop: &Path) -> Result<Weak<Mutex<Talk>>> {
    let desktop = UnixStream::connect(desktop)?;
    let talk = Arc::new(Mutex::new(Talk::default()));
    let (to_client, to_desktop) = (client.try_clone()?, desktop.try_clone()?);
    let listening = talk.clone();
    let result = Arc::downgrade(&talk);
    // One for each direction, so that a full buffer never holds up the other.
    std::thread::spawn(move || {
        pass_on(&client, &to_desktop, |bytes| talk.lock().client_says(bytes));
    });
    std::thread::spawn(move || {
        pass_on(&desktop, &to_client, |bytes| {
            let (bytes, handle) = listening.lock().desktop_says(bytes);
            if let Some(handle) = handle {
                Said::Window(handle).say();
            }
            bytes
        });
    });
    Ok(result)
}

/// Hands on whole messages until one side hangs up.
fn pass_on(from: &UnixStream, to: &UnixStream, mut change: impl FnMut(&[u8]) -> Vec<u8>) {
    let mut result = Ok(());
    let (mut waiting, mut fds) = (Vec::new(), VecDeque::new());
    let mut buffer = vec![0; 1 << 16];
    while result.is_ok() {
        match receive(from, &mut buffer, &mut fds) {
            Ok(0) => break,
            Ok(count) => waiting.extend_from_slice(&buffer[..count]),
            Err(error) => {
                result = Err(error);
                break;
            }
        }
        let whole = whole_messages(&waiting);
        let bytes = change(&waiting[..whole]);
        waiting.drain(..whole);
        result = send(to, &bytes, &mut fds);
    }
    if let Err(error) = result {
        tracing::debug!("a connection ended: {error:#}");
    }
    // The other side should hear about it, and the other thread too.
    let _ = to.shutdown(std::net::Shutdown::Both);
    let _ = from.shutdown(std::net::Shutdown::Both);
}

fn receive(from: &UnixStream, buffer: &mut [u8], fds: &mut VecDeque<OwnedFd>) -> Result<usize> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MOST_FDS))];
    let mut extra = RecvAncillaryBuffer::new(&mut space);
    let received = loop {
        let mut parts = [IoSliceMut::new(buffer)];
        match recvmsg(from, &mut parts, &mut extra, RecvFlags::CMSG_CLOEXEC) {
            Err(rustix::io::Errno::INTR) => {}
            other => break other?,
        }
    };
    for message in extra.drain() {
        if let RecvAncillaryMessage::ScmRights(received) = message {
            fds.extend(received);
        }
    }
    Ok(received.bytes)
}

/// File descriptors may arrive before the message they belong to, but not
/// after it.
fn send(to: &UnixStream, mut bytes: &[u8], fds: &mut VecDeque<OwnedFd>) -> Result<()> {
    while !bytes.is_empty() {
        let now: Vec<_> = fds.drain(..fds.len().min(MOST_FDS)).collect();
        // If there are more, they need some bytes to go with.
        let count = if fds.is_empty() { bytes.len() } else { 4 };
        let borrowed: Vec<_> = now.iter().map(|fd| fd.as_fd()).collect();
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MOST_FDS))];
        let mut extra = SendAncillaryBuffer::new(&mut space);
        if !borrowed.is_empty() && !extra.push(SendAncillaryMessage::ScmRights(&borrowed)) {
            bail!("too many file descriptors");
        }
        let sent = loop {
            let parts = [IoSlice::new(&bytes[..count])];
            match sendmsg(to, &parts, &mut extra, SendFlags::NOSIGNAL) {
                Err(rustix::io::Errno::INTR) => {}
                other => break other?,
            }
        };
        bytes = &bytes[sent..];
    }
    Ok(())
}

/// How many bytes at the start are complete messages.
fn whole_messages(bytes: &[u8]) -> usize {
    messages(bytes).map(|m| m.bytes.len()).sum()
}

struct Message<'a> {
    object: u32,
    code: u16,
    bytes: &'a [u8],
}

impl Message<'_> {
    /// The n-th word of its arguments.
    fn word(&self, index: usize) -> Option<u32> {
        word(self.bytes, 2 + index)
    }

    /// The text that starts at the n-th word, and the index of the word after.
    fn text(&self, index: usize) -> Option<(&str, usize)> {
        let length = self.word(index)? as usize;
        let start = 12 + index * 4;
        let text = self.bytes.get(start..start + length.checked_sub(1)?)?;
        Some((
            std::str::from_utf8(text).ok()?,
            index + 1 + length.div_ceil(4),
        ))
    }
}

fn word(bytes: &[u8], index: usize) -> Option<u32> {
    let bytes = bytes.get(index * 4..index * 4 + 4)?;
    Some(u32::from_ne_bytes(bytes.try_into().ok()?))
}

fn messages(mut bytes: &[u8]) -> impl Iterator<Item = Message<'_>> {
    std::iter::from_fn(move || {
        let (object, head) = (word(bytes, 0)?, word(bytes, 1)?);
        // A length that cannot be is left for the receiver to complain about.
        let length = ((head >> 16) as usize).max(8);
        let (message, rest) = bytes.split_at_checked(length)?;
        bytes = rest;
        let code = head as u16;
        Some(Message {
            object,
            code,
            bytes: message,
        })
    })
}

fn message(object: u32, code: u16, arguments: &[&[u8]]) -> Vec<u8> {
    let length: usize = 8 + arguments.iter().map(|a| a.len()).sum::<usize>();
    let mut bytes = object.to_ne_bytes().to_vec();
    bytes.extend(((length as u32) << 16 | u32::from(code)).to_ne_bytes());
    bytes.extend(arguments.iter().copied().flatten());
    bytes
}

fn text(text: &str) -> Vec<u8> {
    let mut bytes = (text.len() as u32 + 1).to_ne_bytes().to_vec();
    bytes.extend(text.as_bytes());
    bytes.push(0);
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes
}

/// The display object always has this ID.
const ROOT: u32 = 1;

/// What is known about one connection.
///
/// Objects of ours need IDs, which only the client hands out. So this keeps
/// those of a few of its callbacks: they are answered as always, but the
/// client is not told that the desktop is done with the ID.
#[derive(Default)]
struct Talk {
    registries: HashSet<u32>,
    /// The registry and the name under which windows can be exported.
    offer: Option<(u32, u32)>,
    exporter: Option<u32>,
    /// The same for making windows active.
    activation_offer: Option<(u32, u32)>,
    activation: Option<u32>,
    /// What to make the window active with, as soon as possible.
    token: Option<String>,
    window_managers: HashSet<u32>,
    /// The surface of each `xdg_surface`.
    surfaces: HashMap<u32, u32>,
    /// The newest window's `xdg_toplevel` and surface.
    window: Option<(u32, u32)>,
    /// It has no handle yet.
    is_new: bool,
    exported: HashSet<u32>,
    /// IDs to keep as soon as the desktop is done with them.
    wanted: HashSet<u32>,
    kept: Vec<u32>,
}

impl Talk {
    fn client_says(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        for request in messages(bytes) {
            self.learn(&request);
            out.extend(request.bytes);
            self.ask(&mut out);
            self.activate(&mut out);
        }
        out
    }

    fn learn(&mut self, request: &Message) {
        let (object, code) = (request.object, request.code);
        let surface = self.window.map(|(_, surface)| surface);
        if object == ROOT {
            match code {
                0 => self.want(request.word(0)),
                1 => self.registries.extend(request.word(0)),
                _ => {}
            }
        } else if self.registries.contains(&object) {
            // bind(name, interface, version, id)
            if let Some(("xdg_wm_base", next)) = request.text(1) {
                self.window_managers.extend(request.word(next + 1));
            }
        } else if self.window_managers.contains(&object) {
            // get_xdg_surface(id, surface)
            if let (2, Some(id), Some(surface)) = (code, request.word(0), request.word(1)) {
                self.surfaces.insert(id, surface);
            } else if code == 0 {
                self.window_managers.remove(&object);
            }
        } else if let Some(&surface) = self.surfaces.get(&object) {
            // get_toplevel(id)
            if let (1, Some(id)) = (code, request.word(0)) {
                self.window = Some((id, surface));
                self.is_new = true;
            } else if code == 0 {
                self.surfaces.remove(&object);
            }
        } else if Some(object) == surface && code == 3 {
            // frame(callback)
            self.want(request.word(0));
        } else if self.window.is_some_and(|(window, _)| window == object) && code == 0 {
            self.window = None;
        }
    }

    /// Keeps the ID of a callback if there are not enough yet.
    fn want(&mut self, id: Option<u32>) {
        let missing = [self.exporter, self.activation];
        let needed = 1 + missing.iter().filter(|id| id.is_none()).count();
        if self.kept.len() + self.wanted.len() < needed {
            self.wanted.extend(id);
        }
    }

    /// Asks for the handle of a new window, once all is there for it.
    fn ask(&mut self, out: &mut Vec<u8>) {
        let (Some((_, surface)), true) = (self.window, self.is_new) else {
            return;
        };
        if self.exporter.is_none() && self.kept.len() >= 2 {
            self.exporter = self.bind(self.offer, EXPORTER, out);
        }
        if let Some(exporter) = self.exporter
            && let Some(id) = self.kept.pop()
        {
            // export_toplevel(id, surface)
            out.extend(message(
                exporter,
                1,
                &[&id.to_ne_bytes(), &surface.to_ne_bytes()],
            ));
            self.exported.insert(id);
            self.is_new = false;
        }
    }

    fn bind(&mut self, offer: Option<(u32, u32)>, name: &str, out: &mut Vec<u8>) -> Option<u32> {
        let (registry, number) = offer?;
        let id = self.kept.pop()?;
        let (number, version) = (number.to_ne_bytes(), 1_u32.to_ne_bytes());
        let arguments = [&number[..], &text(name), &version, &id.to_ne_bytes()];
        out.extend(message(registry, 0, &arguments));
        Some(id)
    }

    fn activate(&mut self, out: &mut Vec<u8>) {
        let (Some((_, surface)), Some(_)) = (self.window, &self.token) else {
            return;
        };
        if self.activation.is_none() {
            self.activation = self.bind(self.activation_offer, ACTIVATION, out);
        }
        if let Some(activation) = self.activation
            && let Some(token) = self.token.take()
        {
            // activate(token, surface)
            let arguments = [&text(&token)[..], &surface.to_ne_bytes()];
            out.extend(message(activation, 2, &arguments));
        }
    }

    /// What the client gets, and the handle of its window if it came.
    fn desktop_says(&mut self, bytes: &[u8]) -> (Vec<u8>, Option<String>) {
        let mut out = Vec::with_capacity(bytes.len());
        let mut handle = None;
        for event in messages(bytes) {
            if self.registries.contains(&event.object) && event.code == 0 {
                // global(name, interface, version)
                let offer = event.word(0).map(|name| (event.object, name));
                match event.text(1) {
                    Some((EXPORTER, _)) => self.offer = self.offer.or(offer),
                    Some((ACTIVATION, _)) => {
                        self.activation_offer = self.activation_offer.or(offer);
                    }
                    _ => {}
                }
            } else if self.exported.contains(&event.object) {
                handle = event.text(0).map(|(handle, _)| handle.to_owned());
                continue;
            } else if (event.object, event.code) == (ROOT, 1)
                && let Some(id) = event.word(0)
                && self.wanted.remove(&id)
            {
                // delete_id(id)
                self.kept.push(id);
                continue;
            }
            out.extend(event.bytes);
        }
        (out, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(numbers: &[u32]) -> Vec<u8> {
        numbers.iter().flat_map(|n| n.to_ne_bytes()).collect()
    }

    fn global(registry: u32, name: u32, interface: &str) -> Vec<u8> {
        let (name, version) = (numbers(&[name]), numbers(&[1]));
        message(registry, 0, &[&name, &text(interface), &version])
    }

    fn done(callback: u32) -> [Vec<u8>; 2] {
        [
            message(callback, 0, &[&numbers(&[7])]),
            message(ROOT, 1, &[&numbers(&[callback])]),
        ]
    }

    #[test]
    fn asks_for_a_handle_without_the_client_noticing() {
        let mut talk = Talk::default();
        // Registry 2, and two round trips with 3 and 4.
        let start = [
            message(ROOT, 1, &[&numbers(&[2])]),
            message(ROOT, 0, &[&numbers(&[3])]),
            message(ROOT, 0, &[&numbers(&[4])]),
        ]
        .concat();
        assert_eq!(talk.client_says(&start), start);
        let globals = [global(2, 11, "xdg_wm_base"), global(2, 12, EXPORTER)].concat();
        assert_eq!(talk.desktop_says(&globals), (globals.clone(), None));
        for id in [3, 4] {
            // The answer arrives, but not that the ID can be used again.
            let [answer, gone] = done(id);
            let both = [answer.clone(), gone].concat();
            assert_eq!(talk.desktop_says(&both), (answer, None));
        }
        let window = [
            message(
                2,
                0,
                &[&numbers(&[11]), &text("xdg_wm_base"), &numbers(&[1, 5])],
            ),
            message(5, 2, &[&numbers(&[6, 20])]),
            message(6, 1, &[&numbers(&[7])]),
        ]
        .concat();
        let expected = [
            window.clone(),
            message(2, 0, &[&numbers(&[12]), &text(EXPORTER), &numbers(&[1, 4])]),
            message(4, 1, &[&numbers(&[3, 20])]),
        ]
        .concat();
        assert_eq!(talk.client_says(&window), expected);

        let told = message(3, 0, &[&text("a-handle")]);
        assert_eq!(
            talk.desktop_says(&told),
            (Vec::new(), Some("a-handle".into()))
        );
        // Once is enough, and two more IDs are kept, for the next window and
        // for making it active.
        for id in 8..12 {
            let sync = message(ROOT, 0, &[&numbers(&[id])]);
            assert_eq!(talk.client_says(&sync), sync);
            let (passed, _) = talk.desktop_says(&done(id).concat());
            assert_eq!(whole_messages(&passed), passed.len());
            assert_eq!(messages(&passed).count(), if id < 10 { 1 } else { 2 });
        }
    }

    #[test]
    fn hands_the_keyboard_to_the_window() {
        let mut talk = Talk {
            registries: [2].into(),
            window: Some((7, 20)),
            kept: vec![3],
            ..Talk::default()
        };
        talk.desktop_says(&global(2, 13, ACTIVATION));
        let request = message(20, 6, &[]);
        assert_eq!(talk.client_says(&request), request);
        for bind in [true, false] {
            talk.token = Some("a-token".into());
            let mut expected = request.clone();
            if bind {
                let arguments = [&numbers(&[13])[..], &text(ACTIVATION), &numbers(&[1, 3])];
                expected.extend(message(2, 0, &arguments));
            }
            expected.extend(message(3, 2, &[&text("a-token"), &numbers(&[20])]));
            assert_eq!(talk.client_says(&request), expected);
            assert_eq!(talk.client_says(&request), request);
        }
    }

    #[test]
    fn a_window_that_closed_is_not_asked_about() {
        let mut talk = Talk {
            registries: [2].into(),
            offer: Some((2, 12)),
            window_managers: [5].into(),
            ..Talk::default()
        };
        let window = [
            message(5, 2, &[&numbers(&[6, 20])]),
            message(6, 1, &[&numbers(&[7])]),
            message(7, 0, &[]),
        ]
        .concat();
        assert_eq!(talk.client_says(&window), window);
        talk.kept = vec![3, 4];
        let request = message(20, 1, &[]);
        assert_eq!(talk.client_says(&request), request);
    }

    #[test]
    fn messages_are_only_passed_on_whole() {
        let both = [message(3, 1, &[&numbers(&[1, 2])]), message(4, 0, &[])].concat();
        assert_eq!(whole_messages(&both), 24);
        assert_eq!(whole_messages(&both[..23]), 16);
        assert_eq!(whole_messages(&both[..15]), 0);
    }

    #[test]
    fn file_descriptors_come_along() {
        let (from, input) = UnixStream::pair().unwrap();
        let (output, to) = UnixStream::pair().unwrap();
        std::thread::spawn(move || pass_on(&input, &output, <[u8]>::to_vec));
        let file = || OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        // More than fit into one go, together with half a message.
        let bytes = [message(3, 1, &[&numbers(&[1; 30])]), message(4, 0, &[])].concat();
        let (first, second) = bytes.split_at(60);
        send(&from, first, &mut (0..28).map(|_| file()).collect()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        send(&from, second, &mut (0..20).map(|_| file()).collect()).unwrap();
        drop(from);
        let (mut seen, mut fds, mut buffer) = (Vec::new(), VecDeque::new(), [0; 4096]);
        while let Ok(count @ 1..) = receive(&to, &mut buffer, &mut fds) {
            seen.extend_from_slice(&buffer[..count]);
        }
        assert_eq!((seen, fds.len()), (bytes, 48));
    }
}
