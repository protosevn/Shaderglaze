//! Asks the desktop for a screen or window. On Wayland this is the only way to
//! see other applications, and the user stays in control of what is shared.

use std::os::fd::OwnedFd;
use std::sync::LazyLock;

use anyhow::{Context as _, Result, anyhow};
use ashpd::WindowIdentifier;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, ResponseError, Session};

/// Runs everything that talks to the portal.
///
/// The portal library shares one D-Bus connection between all calls and serves
/// it from the runtime it was first used on, so that has to keep running.
pub fn portal_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("portal")
            .enable_all()
            .build()
            .expect("could not start a thread")
    });
    &RUNTIME
}

pub(crate) struct Grant {
    /// A connection to PipeWire that can only see the chosen source.
    pub remote: OwnedFd,
    pub node: u32,
    pub restore_token: Option<String>,
    /// The capture ends when this is closed.
    pub session: Session<Screencast>,
}

/// Returns `None` if the user dismissed the dialog.
pub(crate) async fn ask(
    cursor: bool,
    only_windows: bool,
    restore_token: Option<&str>,
    parent: Option<String>,
) -> Result<Option<Grant>> {
    let portal = Screencast::new()
        .await
        .context("this desktop has no screen capture portal")?;
    let sources = portal.available_source_types().await?;
    let cursors = portal.available_cursor_modes().await.unwrap_or_default();
    let wanted = if cursor {
        CursorMode::EMBEDDED
    } else {
        CursorMode::HIDDEN
    };

    let offered = if only_windows && sources.contains(SourceType::WINDOW) {
        SourceType::WINDOW
    } else {
        SourceType::MONITOR | SourceType::WINDOW
    };
    let mut options = SelectSourcesOptions::default()
        .set_sources(sources & offered)
        .set_multiple(false);
    if cursors.contains(wanted) {
        options = options.set_cursor_mode(wanted);
    }
    // Remembering a choice needs version 4 of the portal.
    if portal.version() >= 4 {
        options = options
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(restore_token);
    }

    let parent = parent.map(WindowIdentifier::from_xdg_foreign_exported);
    let session = portal.create_session(Default::default()).await?;
    let answer = async {
        portal.select_sources(&session, options).await?.response()?;
        portal
            .start(&session, parent.as_ref(), Default::default())
            .await?
            .response()
    }
    .await;
    let streams = match answer {
        Ok(streams) => streams,
        Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
            let _ = session.close().await;
            return Ok(None);
        }
        Err(error) => return Err(error).context("the desktop refused screen capture"),
    };
    let node = streams
        .streams()
        .last()
        .ok_or_else(|| anyhow!("the desktop did not share anything"))?
        .pipe_wire_node_id();
    let remote = portal
        .open_pipe_wire_remote(&session, Default::default())
        .await?;
    Ok(Some(Grant {
        remote,
        node,
        restore_token: streams.restore_token().map(str::to_owned),
        session,
    }))
}
