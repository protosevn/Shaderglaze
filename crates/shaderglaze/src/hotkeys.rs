//! Shortcuts that work while another application has the focus, through the
//! desktop portal. The desktop asks the user before granting them.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use ashpd::{AppID, WindowIdentifier, zbus};
use futures_util::StreamExt as _;
use tokio::sync::Notify;

use crate::{APP_ID, appimage};

/// Action name, description and suggested keys.
const SHORTCUTS: [(&str, &str, &str); 6] = [
    ("pause", "Pause or resume", "CTRL+LOGO+p"),
    ("snapshot", "Save a snapshot", "CTRL+LOGO+s"),
    ("shader", "Turn the shader on or off", "CTRL+LOGO+a"),
    ("next-shader", "Next shader", "CTRL+LOGO+n"),
    ("fullscreen", "Fullscreen", "CTRL+LOGO+g"),
    (
        "click-through",
        "Turn click-through on or off",
        "CTRL+LOGO+x",
    ),
];

/// Keeps the shortcuts registered until it is dropped.
pub struct Hotkeys(Arc<Notify>);

impl Drop for Hotkeys {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Sends the name of an action whenever its shortcut is pressed, or an error
/// if the desktop does not cooperate. The desktop's dialog stays in front of
/// the window with the handle `parent`.
pub fn register(
    parent: Option<String>,
) -> (
    Hotkeys,
    async_channel::Receiver<Result<&'static str, String>>,
) {
    let stop = Arc::new(Notify::new());
    let (sender, receiver) = async_channel::unbounded();
    let stopped = stop.clone();
    glaze_capture::portal_runtime().spawn(async move {
        tokio::select! {
            result = listen(&sender, parent) => {
                if let Err(error) = result {
                    let _ = sender.send(Err(format!("{error:#}"))).await;
                }
            }
            () = stopped.notified() => {}
        }
    });
    (Hotkeys(stop), receiver)
}

/// Opens a connection on which the desktop knows whose shortcuts these are.
///
/// It could only guess that for applications that it has started itself. It has
/// to be told before anything else, which is why this is a separate connection.
async fn introduce() -> Result<zbus::Connection> {
    let mut attempts = 1;
    if appimage::is_active() {
        match appimage::add_to_menu() {
            // The desktop takes a moment to notice.
            Ok(true) => attempts = 10,
            Ok(false) => {}
            Err(error) => tracing::warn!("could not add Shaderglaze to the menu: {error:#}"),
        }
    }
    let connection = zbus::Connection::session().await?;
    for attempt in 1..=attempts {
        let id = AppID::try_from(APP_ID)?;
        match ashpd::register_host_app_with_connection(connection.clone(), id).await {
            Ok(()) => break,
            Err(error) => tracing::debug!("the desktop does not know this application: {error}"),
        }
        if attempt < attempts {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Ok(connection)
}

async fn listen(
    sender: &async_channel::Sender<Result<&'static str, String>>,
    parent: Option<String>,
) -> Result<()> {
    let connection = introduce().await?;
    let portal = GlobalShortcuts::with_connection(connection)
        .await
        .context("this desktop has no global shortcuts")?;
    let session = portal.create_session(Default::default()).await?;
    let wanted: Vec<_> = SHORTCUTS
        .iter()
        .map(|&(id, description, keys)| {
            NewShortcut::new(id, description).preferred_trigger(Some(keys))
        })
        .collect();
    let parent = parent.map(WindowIdentifier::from_xdg_foreign_exported);
    let mut pressed = portal.receive_activated().await?;
    portal
        .bind_shortcuts(&session, &wanted, parent.as_ref(), Default::default())
        .await?
        .response()
        .context("the desktop did not allow global shortcuts")?;
    while let Some(event) = pressed.next().await {
        let known = SHORTCUTS.iter().find(|s| s.0 == event.shortcut_id());
        if let Some(&(id, ..)) = known {
            sender.send(Ok(id)).await?;
        }
    }
    Ok(())
}
