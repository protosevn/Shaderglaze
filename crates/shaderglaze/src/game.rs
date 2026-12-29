//! Starting games inside gamescope, which offers their picture to capture and
//! hands them the mouse and keyboard its own window gets.

use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use glaze_render::Size;
use gtk::{gio, glib};
use gtk::{gio::prelude::*, glib::KeyFileFlags};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::appimage;
use crate::between::{Named, Said};

const GAMESCOPE: &str = "gamescope";
const ENTRY: &str = "Desktop Entry";

/// Gives gamescope's windows a name that stays the same, so that the desktop
/// can remember that one may be captured. `make install` puts it into place.
const NAME_FILE: &str = "io.github.shaderglaze.Gamescope.desktop";
const NAME_ENTRY: &str = include_str!("../../../data/io.github.shaderglaze.Gamescope.desktop");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Game {
    pub name: String,
    pub command: Vec<String>,
    /// Where to run it. Many older games look for their files there.
    pub folder: Option<PathBuf>,
}

/// A game that was started.
pub struct Running {
    /// The process ID of its gamescope.
    pub process: u32,
    /// Hears about it when the game has closed.
    pub closed: async_channel::Receiver<()>,
    /// Gets its windows, if their handles were asked for.
    pub windows: async_channel::Receiver<Named>,
}

impl Game {
    pub fn from_command(command: Vec<String>) -> Self {
        let program = command.first().map(Path::new);
        let name = program.and_then(Path::file_name).unwrap_or_default();
        Self {
            name: name.to_string_lossy().into_owned(),
            command,
            folder: None,
        }
    }

    pub fn from_file(path: &Path) -> Self {
        Self {
            folder: path.parent().map(Path::to_owned),
            ..Self::from_command(vec![path.to_string_lossy().into_owned()])
        }
    }

    /// Starts the game for a screen of this size, with its refresh rate in
    /// hertz. With `handles`, other windows can be put on top of its own.
    ///
    /// The game is not stopped with Shaderglaze, so nobody loses progress.
    pub fn launch(&self, screen: Size, refresh: u32, handles: bool) -> Result<Running> {
        if find_program(GAMESCOPE).is_none() {
            bail!(
                "Games are started with gamescope, which is not installed. \
                 Your distribution most likely has a package called “gamescope”."
            );
        }
        let program = self.command.first().context("There is nothing to start.")?;
        if find_program(program).is_none() {
            // Gamescope would only show an empty screen for a moment.
            bail!("“{program}” is not a program that can be run.");
        }
        let own = std::env::current_exe().ok().filter(|_| handles);
        let mut command = match &own {
            Some(own) => Command::new(own),
            None => Command::new(GAMESCOPE),
        };
        let mut input = Stdio::null();
        if own.is_some() {
            command.args(["between", GAMESCOPE]).stdout(Stdio::piped());
            input = Stdio::piped();
        }
        command
            .arg("--fullscreen")
            // Otherwise the game is a layer of its own in gamescope's window,
            // and desktops capture it cropped when it does not fill the screen.
            .arg("--force-composition")
            .args(["--output-width", &screen.width.to_string()])
            .args(["--output-height", &screen.height.to_string()])
            .args(["--nested-refresh", &refresh.to_string()])
            .arg("--")
            .args(&self.command)
            .stdin(input);
        if let Some(folder) = self.folder.as_ref().filter(|f| f.is_dir()) {
            command.current_dir(folder);
        }
        appimage::leave(&mut command);
        if appimage::is_active()
            && let Err(error) = name_windows(&glib::user_data_dir())
        {
            tracing::warn!("the desktop will ask for this game every time: {error:#}");
        }
        tracing::info!(?command, "starting a game");
        let mut child = command.spawn().context("Could not start gamescope")?;
        let mut process = child.id();
        let (sender, closed) = async_channel::bounded(1);
        let (handles, windows) = async_channel::unbounded();
        let input = child.stdin.take().map(|input| Arc::new(Mutex::new(input)));
        let mut lines = child.stdout.take().map(|out| BufReader::new(out).lines());
        if let Some(lines) = &mut lines {
            let first = lines.next().and_then(Result::ok);
            match first.as_deref().and_then(Said::parse) {
                Some(Said::Process(id)) => process = id,
                _ => bail!("Could not start gamescope."),
            }
        }
        // Without someone waiting for it, it would never quite go away.
        std::thread::Builder::new()
            .name("game".into())
            .spawn(move || {
                for line in lines.into_iter().flatten().map_while(Result::ok) {
                    if let Some(Said::Window(handle)) = Said::parse(&line)
                        && let Some(input) = &input
                    {
                        tracing::debug!("the game has the window {handle}");
                        let _ = handles.send_blocking(Named::new(handle, input.clone()));
                    }
                }
                match child.wait() {
                    Ok(status) => {
                        tracing::info!("the game has closed: {status}");
                        // Nobody may be interested.
                        let _ = sender.send_blocking(());
                    }
                    Err(error) => tracing::warn!("could not wait for the game: {error}"),
                }
            })?;
        Ok(Running {
            process,
            closed,
            windows,
        })
    }
}

/// Adds the entry for gamescope, unless there is one already.
fn name_windows(data: &Path) -> Result<()> {
    let file = Path::new("applications").join(NAME_FILE);
    let known = glib::KeyFile::new().load_from_data_dirs(&file, KeyFileFlags::NONE);
    if known.is_ok() {
        return Ok(());
    }
    let path = data.join(file);
    std::fs::create_dir_all(path.parent().expect("it is in a folder"))?;
    std::fs::write(&path, NAME_ENTRY).with_context(|| format!("could not write {}", path.display()))
}

/// Finds a program the way a shell would.
fn find_program(name: &str) -> Option<PathBuf> {
    let runs = |path: &PathBuf| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        return Some(PathBuf::from(name)).filter(runs);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|folder| folder.join(name))
        .find(runs)
}

/// The games in the application menu, by name.
pub fn installed() -> Vec<(Game, Option<gio::Icon>)> {
    let mut games: Vec<_> = gio::AppInfo::all()
        .into_iter()
        .filter(|app| app.should_show())
        .filter_map(|app| {
            let entry = glib::KeyFile::new();
            let file = Path::new("applications").join(app.id()?);
            entry.load_from_data_dirs(file, KeyFileFlags::NONE).ok()?;
            Some((from_entry(app.name().into(), &entry)?, app.icon()))
        })
        .collect();
    games.sort_by_key(|(game, _)| game.name.to_lowercase());
    games
}

fn from_entry(name: String, entry: &glib::KeyFile) -> Option<Game> {
    let text = |key| entry.string(ENTRY, key).ok().filter(|t| !t.is_empty());
    if !text("Categories")?.split(';').any(|c| c == "Game") {
        return None;
    }
    let command = parse_exec(&text("Exec")?)?;
    // These only ask a running Steam to start the game, outside gamescope.
    if command.iter().any(|part| part.starts_with("steam://")) {
        return None;
    }
    Some(Game {
        name,
        command,
        folder: text("Path").map(|path| PathBuf::from(path.as_str())),
    })
}

/// Splits an `Exec` line and drops its placeholders for files.
fn parse_exec(line: &str) -> Option<Vec<String>> {
    let parts = glib::shell_parse_argv(line).ok()?;
    let parts = parts.into_iter().filter_map(|p| p.into_string().ok());
    let command: Vec<_> = parts
        .filter(|p| !(p.len() == 2 && p.starts_with('%') && p != "%%"))
        .map(|p| p.replace("%%", "%"))
        .collect();
    (!command.is_empty()).then_some(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(lines: &str) -> Option<Game> {
        let file = glib::KeyFile::new();
        file.load_from_data(&format!("[{ENTRY}]\n{lines}"), KeyFileFlags::NONE)
            .unwrap();
        from_entry("A Game".into(), &file)
    }

    #[test]
    fn games_are_read_from_the_application_menu() {
        let game = entry(
            "Exec=\"/games/My Game/run.sh\" --rate 100%% %U\n\
             Path=/games/My Game\nCategories=Game;Emulator;\n",
        );
        let expected = Game {
            name: "A Game".into(),
            command: ["/games/My Game/run.sh", "--rate", "100%"]
                .map(str::to_owned)
                .to_vec(),
            folder: Some("/games/My Game".into()),
        };
        assert_eq!(game, Some(expected));
    }

    #[test]
    fn what_cannot_run_in_gamescope_is_left_out() {
        assert_eq!(entry("Exec=editor %F\nCategories=Graphics;\n"), None);
        assert_eq!(entry("Exec=editor\n"), None);
        let steam = "Exec=steam steam://rungameid/1\nCategories=Game;\n";
        assert_eq!(entry(steam), None);
    }

    #[test]
    fn a_missing_program_is_noticed() {
        assert!(find_program("sh").is_some());
        assert!(find_program("/bin/sh").is_some());
        assert_eq!(find_program("/etc/passwd"), None);
        assert_eq!(find_program("there-is-no-such-program"), None);
    }
}
