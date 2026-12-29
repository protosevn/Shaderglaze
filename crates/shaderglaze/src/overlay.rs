//! A window that lies in front of everything else and cannot be touched.
//!
//! Wayland does not let applications put themselves on top, or keep out of the
//! way of the pointer from the start. X11 does, and desktops still run it for
//! older applications. A window that asks to be left alone by the window
//! manager is in front of all others, never becomes the active one, and with
//! an empty input shape it does not get any clicks either.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use glaze_render::{Context, Presenter, Size, Window};
use x11rb::COPY_DEPTH_FROM_PARENT;
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::xcb_ffi::XCBConnection;

use crate::above::Above;
use crate::between::Named;

/// What to cover, and how often to show something new.
#[derive(Debug, Clone)]
pub struct OverlayTarget {
    /// The name of its connector, such as `DP-1`.
    pub connector: Option<String>,
    /// Its position on the desktop, if the name is not known here.
    pub position: (i32, i32),
    /// Refreshes of the screen per second.
    pub refresh_rate: f64,
    /// Draw on every n-th refresh only.
    pub divisor: u32,
    /// What it takes to show more than white, if that is possible.
    pub hdr: Option<HdrTarget>,
}

#[derive(Debug, Clone)]
pub struct HdrTarget {
    /// The window to lie on.
    pub window: Named,
    /// The pixels of the screen.
    pub size: Size,
}

pub struct Overlay {
    pub presenter: Presenter,
    pub refresh_rate: f64,
    pub divisor: u32,
    // After the presenter, which uses it until it is dropped.
    base: Base,
}

enum Base {
    /// Closing the connection also closes the window.
    X11 {
        _connection: XCBConnection,
    },
    Wayland(Above),
}

impl Overlay {
    pub fn open(context: &Arc<Context>, target: &OverlayTarget, hdr: bool) -> Result<Self> {
        if let Some(place) = target.hdr.as_ref().filter(|_| hdr) {
            match Self::open_hdr(context, target, place) {
                Ok(overlay) => return Ok(overlay),
                Err(error) => tracing::warn!("no HDR: {error:#}"),
            }
        }
        Self::open_x11(context, target)
    }

    fn open_hdr(context: &Arc<Context>, target: &OverlayTarget, place: &HdrTarget) -> Result<Self> {
        let above = Above::open(&place.window, target.connector.as_deref(), place.size)?;
        // SAFETY: `Self` keeps the surface until after the presenter is gone.
        let presenter = unsafe { Presenter::new(context, above.window(true)) }?;
        tracing::debug!(?target, "opened an HDR overlay");
        Ok(Self {
            presenter,
            refresh_rate: target.refresh_rate,
            divisor: target.divisor,
            base: Base::Wayland(above),
        })
    }

    fn open_x11(context: &Arc<Context>, target: &OverlayTarget) -> Result<Self> {
        let (connection, screen) =
            XCBConnection::connect(None).context("there is no X11 server")?;
        let screen = &connection.setup().roots[screen];
        let (root, black) = (screen.root, screen.black_pixel);

        connection
            .extension_information(shape::X11_EXTENSION_NAME)?
            .context("the X11 server does not know input shapes")?;
        let monitors = connection.randr_get_monitors(root, true)?.reply()?.monitors;
        let names = monitors
            .iter()
            .map(|m| Ok(connection.get_atom_name(m.name)?.reply()?.name))
            .collect::<Result<Vec<_>>>()?;
        let Some(monitor) = pick_monitor(&monitors, &names, target) else {
            bail!("the X11 server has no screens");
        };

        let window = connection.generate_id()?;
        let attributes = CreateWindowAux::new()
            .background_pixel(black)
            .border_pixel(black)
            // Without the window manager: no frame, no focus, always on top.
            .override_redirect(1);
        connection.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            monitor.x,
            monitor.y,
            monitor.width,
            monitor.height,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &attributes,
        )?;
        connection.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Shaderglaze overlay",
        )?;
        connection.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"shaderglaze-overlay\0Shaderglaze\0",
        )?;
        // Before it shows up, so that there is no moment at which it is in the
        // way.
        connection
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &[],
            )?
            .check()?;
        connection.map_window(window)?.check()?;
        connection.sync()?;

        // SAFETY: the window was just created on this connection, and `Self`
        // keeps the connection until after the presenter is gone.
        let presenter = unsafe {
            let connection = connection.get_raw_xcb_connection();
            Presenter::new(context, Window::X11 { connection, window })
        }?;
        tracing::debug!(?target, size = ?presenter.size(), "opened an overlay");
        Ok(Self {
            presenter,
            refresh_rate: target.refresh_rate,
            divisor: target.divisor,
            base: Base::X11 {
                _connection: connection,
            },
        })
    }
}

impl Overlay {
    /// Whether it can no longer be seen.
    pub fn is_lost(&self) -> bool {
        matches!(&self.base, Base::Wayland(above) if above.is_lost())
    }

    /// The time between two refreshes of the screen.
    pub fn refresh(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.refresh_rate.max(1.0))
    }
}

fn pick_monitor<'a>(
    monitors: &'a [MonitorInfo],
    names: &[Vec<u8>],
    target: &OverlayTarget,
) -> Option<&'a MonitorInfo> {
    let named = target.connector.as_deref().and_then(|wanted| {
        let index = names.iter().position(|n| n == wanted.as_bytes())?;
        monitors.get(index)
    });
    let placed = || {
        monitors
            .iter()
            .find(|m| (i32::from(m.x), i32::from(m.y)) == target.position)
    };
    named
        .or_else(placed)
        .or_else(|| monitors.iter().find(|m| m.primary))
        .or_else(|| monitors.first())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(connector: Option<&str>, position: (i32, i32)) -> OverlayTarget {
        OverlayTarget {
            connector: connector.map(str::to_owned),
            position,
            refresh_rate: 60.0,
            divisor: 1,
            hdr: None,
        }
    }

    #[test]
    fn the_right_screen_is_covered() {
        let monitor = |x, primary| MonitorInfo {
            x,
            primary,
            width: 100,
            height: 100,
            ..Default::default()
        };
        let monitors = [monitor(0, false), monitor(100, true), monitor(200, false)];
        let names = [b"DP-1".to_vec(), b"DP-2".to_vec(), b"HDMI-A-1".to_vec()];
        let x = |target: OverlayTarget| pick_monitor(&monitors, &names, &target).map(|m| m.x);
        assert_eq!(x(target(Some("HDMI-A-1"), (0, 0))), Some(200));
        assert_eq!(x(target(Some("other"), (0, 0))), Some(0));
        assert_eq!(x(target(None, (200, 0))), Some(200));
        assert_eq!(x(target(None, (7, 7))), Some(100));
        assert!(pick_monitor(&[], &[], &target(None, (0, 0))).is_none());
    }
}
