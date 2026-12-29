//! A Wayland surface that lies on top of another program's window.
//!
//! X11 windows, which the ordinary overlay is one of, can only show what fits
//! between black and white. Wayland's can be brighter on HDR screens, but a
//! program can only put them in front of its own windows, or of those that it
//! was given a handle for. See [`crate::between`] for where that comes from.
//!
//! The pointer goes through it, but the desktop still makes it the active
//! window at times. It then passes that on to the window it lies on.

use std::io::Write as _;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use glaze_render::{Size, Window};
use rustix::event::{PollFd, PollFlags, poll};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_compositor::WlCompositor,
    wl_keyboard::{self, WlKeyboard},
    wl_output::{self, WlOutput},
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_seat::WlSeat,
    wl_surface::WlSurface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy as _, QueueHandle, WEnum, delegate_noop,
};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_output_v1::WpColorManagementOutputV1,
    wp_color_manager_v1::{self, WpColorManagerV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1::{self, XdgActivationTokenV1},
    xdg_activation_v1::XdgActivationV1,
};
use wayland_protocols::xdg::foreign::zv2::client::{
    zxdg_imported_v2::{self, ZxdgImportedV2},
    zxdg_importer_v2::ZxdgImporterV2,
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

use crate::between::Named;

/// The surface, as long as nobody closes it.
pub struct Above {
    surface: WlSurface,
    size: Size,
    lost: Arc<AtomicBool>,
    /// Wakes the thread that listens to the desktop, to end it.
    waker: UnixStream,
    listener: Option<JoinHandle<()>>,
    connection: Connection,
}

/// What the desktop has said.
#[derive(Default)]
struct State {
    /// The connectors of the screens, in the order of their index.
    screens: Vec<Option<String>>,
    /// The size to have on the desktop, once it is settled.
    size: Option<(i32, i32)>,
    settled: bool,
    viewport: Option<WpViewport>,
    lost: Arc<AtomicBool>,
    /// Itself, the seat, and how to pass the keyboard on to the window below.
    surface: Option<WlSurface>,
    seat: Option<WlSeat>,
    activation: Option<XdgActivationV1>,
    window: Option<Named>,
    light: ScreenLight,
    /// Everything about the light was said.
    told: bool,
}

/// What a screen can show at the moment.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ScreenLight {
    /// It is in HDR mode.
    pub hdr: bool,
    /// The brightness of white and the most it can do, in candela per square
    /// metre.
    pub white: u32,
    pub peak: u32,
}

struct Desktop {
    connection: Connection,
    globals: GlobalList,
    queue: EventQueue<State>,
    state: State,
    /// The one that was asked for.
    screen: Option<WlOutput>,
}

/// Connects to the desktop and finds the screen.
fn connect(connector: Option<&str>) -> Result<Desktop> {
    let connection = Connection::connect_to_env().context("this is not a Wayland session")?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
    let handle = queue.handle();
    let mut state = State::default();
    let screens: Vec<WlOutput> = globals.contents().with_list(|list| {
        let screens = list
            .iter()
            .filter(|g| g.interface == WlOutput::interface().name);
        screens
            // Older ones do not tell their name.
            .filter(|g| g.version >= 4)
            .enumerate()
            .map(|(index, g)| globals.registry().bind(g.name, 4, &handle, index))
            .collect()
    });
    state.screens = vec![None; screens.len()];
    queue.roundtrip(&mut state)?;
    let wanted = state
        .screens
        .iter()
        .position(|name| name.as_deref() == connector);
    let screen = wanted.and_then(|index| screens.get(index).cloned());
    Ok(Desktop {
        connection,
        globals,
        queue,
        state,
        screen,
    })
}

/// Asks what a screen can show. Nothing, if the desktop does not tell.
pub fn screen_light(connector: &str) -> Result<ScreenLight> {
    let Desktop {
        connection: _connection,
        globals,
        mut queue,
        mut state,
        screen,
    } = connect(Some(connector))?;
    let handle = queue.handle();
    let screen = screen.context("the desktop does not know this screen")?;
    let manager: WpColorManagerV1 = globals.bind(&handle, 1..=1, ())?;
    let description = manager
        .get_output(&screen, &handle, ())
        .get_image_description(&handle, ());
    for _ in 0..4 {
        queue.roundtrip(&mut state)?;
        if state.told {
            break;
        }
    }
    description.destroy();
    Ok(state.light)
}

impl Above {
    /// Covers the screen that `connector` belongs to with a surface in front
    /// of the window with this handle. It has `size` pixels.
    pub fn open(window: &Named, connector: Option<&str>, size: Size) -> Result<Self> {
        let Desktop {
            connection,
            globals,
            mut queue,
            mut state,
            screen,
        } = connect(connector)?;
        let handle = queue.handle();
        let compositor: WlCompositor = globals.bind(&handle, 1..=6, ())?;
        let shell: XdgWmBase = globals.bind(&handle, 1..=6, ())?;
        let viewporter: WpViewporter = globals.bind(&handle, 1..=1, ())?;
        let importer: ZxdgImporterV2 = globals
            .bind(&handle, 1..=1, ())
            .context("the desktop does not let windows of different programs stack")?;

        let surface = compositor.create_surface(&handle, ());
        // Before it shows up, so that there is no moment at which it is in the
        // way.
        let nothing = compositor.create_region(&handle, ());
        surface.set_input_region(Some(&nothing));
        nothing.destroy();
        let role = shell.get_xdg_surface(&surface, &handle, ());
        let toplevel = role.get_toplevel(&handle, ());
        toplevel.set_title("Shaderglaze overlay".into());
        // When switching between applications, it belongs to the game.
        toplevel.set_app_id("gamescope".into());
        let parent = importer.import_toplevel(window.handle.clone(), &handle, ());
        parent.set_parent_of(&surface);
        toplevel.set_fullscreen(screen.as_ref());
        if let (Ok(seat), Ok(activation)) = (
            globals.bind::<WlSeat, _, _>(&handle, 1..=7, ()),
            globals.bind(&handle, 1..=1, ()),
        ) {
            seat.get_keyboard(&handle, ());
            state.surface = Some(surface.clone());
            state.seat = Some(seat);
            state.activation = Some(activation);
            state.window = Some(window.clone());
        }
        surface.commit();

        for _ in 0..50 {
            queue.roundtrip(&mut state)?;
            if state.settled || state.lost.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let Some((width, height)) = state.size.filter(|_| state.settled) else {
            bail!("the desktop does not show the overlay");
        };
        // The desktop may use larger units than pixels.
        let viewport = viewporter.get_viewport(&surface, &handle, ());
        viewport.set_destination(width, height);
        state.viewport = Some(viewport);

        let lost = state.lost.clone();
        let (waker, woken) = UnixStream::pair()?;
        let listener = std::thread::Builder::new().name("above".into()).spawn({
            let connection = connection.clone();
            move || {
                if let Err(error) = listen(&connection, queue, &mut state, &woken) {
                    tracing::warn!("lost the desktop: {error:#}");
                }
                state.lost.store(true, Ordering::Relaxed);
            }
        })?;
        tracing::debug!(
            ?size,
            width,
            height,
            "opened a surface above {}",
            window.handle
        );
        Ok(Self {
            surface,
            size,
            lost,
            waker,
            listener: Some(listener),
            connection,
        })
    }

    /// For a [`glaze_render::Presenter`], which has to be gone before this.
    pub fn window(&self, hdr: bool) -> Window {
        Window::Wayland {
            display: self.connection.backend().display_ptr().cast(),
            surface: self.surface.id().as_ptr().cast(),
            size: self.size,
            hdr,
        }
    }

    /// Whether the desktop has taken it away, or the window under it is gone.
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

impl Drop for Above {
    fn drop(&mut self) {
        let _ = self.waker.write_all(&[0]);
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
        // Without its surface, the desktop also drops the rest right away.
        self.surface.destroy();
        let _ = self.connection.flush();
    }
}

/// Answers the desktop until there is something to read from `woken`.
fn listen(
    connection: &Connection,
    mut queue: EventQueue<State>,
    state: &mut State,
    woken: &UnixStream,
) -> Result<()> {
    loop {
        queue.dispatch_pending(state)?;
        connection.flush()?;
        // Others read from the connection too, such as the graphics driver.
        let Some(reader) = queue.prepare_read() else {
            continue;
        };
        let fd = reader.connection_fd();
        let mut fds = [
            PollFd::new(&fd, PollFlags::IN),
            PollFd::from_borrowed_fd(woken.as_fd(), PollFlags::IN),
        ];
        match poll(&mut fds, None) {
            Err(rustix::io::Errno::INTR) => continue,
            other => other?,
        };
        if !fds[1].revents().is_empty() {
            return Ok(());
        }
        match reader.read() {
            Err(wayland_client::backend::WaylandError::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock => {}
            other => drop(other?),
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.screens[*index] = Some(name);
        }
    }
}

impl Dispatch<XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        shell: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        role: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            role.ack_configure(serial);
            state.settled = true;
            if let (Some(viewport), Some((width, height))) = (&state.viewport, state.size) {
                viewport.set_destination(width, height);
            }
        }
    }
}

impl Dispatch<XdgToplevel, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => {
                state.size = Some((width, height));
            }
            xdg_toplevel::Event::Close => state.lost.store(true, Ordering::Relaxed),
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Enter { serial, .. } = event
            && let (Some(activation), Some(seat)) = (&state.activation, &state.seat)
            && let Some(surface) = &state.surface
        {
            let token = activation.get_activation_token(handle, ());
            token.set_serial(serial, seat);
            token.set_surface(surface);
            token.commit();
        }
    }
}

impl Dispatch<XdgActivationTokenV1, ()> for State {
    fn event(
        state: &mut Self,
        object: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            tracing::debug!("passing the keyboard on");
            if let Some(window) = &state.window {
                window.activate(&token);
            }
            object.destroy();
        }
    }
}

impl Dispatch<ZxdgImportedV2, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgImportedV2,
        event: zxdg_imported_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_imported_v2::Event::Destroyed = event {
            state.lost.store(true, Ordering::Relaxed);
        }
    }
}

impl Dispatch<WpImageDescriptionV1, ()> for State {
    fn event(
        state: &mut Self,
        description: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_v1::Event::Ready { .. } => {
                description.get_information(handle, ());
            }
            wp_image_description_v1::Event::Failed { .. } => state.told = true,
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionInfoV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionInfoV1,
        event: wp_image_description_info_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wp_color_manager_v1::TransferFunction;
        use wp_image_description_info_v1::Event;
        match event {
            Event::TfNamed { tf } => {
                state.light.hdr = tf == WEnum::Value(TransferFunction::St2084Pq);
            }
            Event::Luminances {
                max_lum,
                reference_lum,
                ..
            } => {
                state.light.white = reference_lum;
                state.light.peak = state.light.peak.max(max_lum);
            }
            // Of the screen itself, instead of what the numbers can express.
            Event::TargetLuminance { max_lum, .. } => state.light.peak = max_lum,
            Event::Done => state.told = true,
            _ => {}
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: ZxdgImporterV2);
delegate_noop!(State: XdgActivationV1);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore WpColorManagerV1);
delegate_noop!(State: ignore WpColorManagementOutputV1);
