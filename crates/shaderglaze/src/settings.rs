//! What the application remembers between runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::game::Game;

const MAX_RECENT: usize = 10;
const MAX_RECENT_GAMES: usize = 5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Part of the name of the GPU to use. Empty picks one automatically.
    pub gpu: String,
    /// Keep the screen on while something is being captured.
    pub keep_awake: bool,
    /// Shortcuts that work while another application has the focus.
    pub global_shortcuts: bool,
    /// The user has read how click-through works, with the picture in front of
    /// everything.
    pub overlay_explained: bool,
    pub show_sidebar: bool,
    pub window_width: i32,
    pub window_height: i32,
    /// Lets the portal reuse the last choice of screen or window.
    pub restore_token: Option<String>,
    /// Profile to start with.
    pub default_profile: Option<PathBuf>,
    pub recent_profiles: Vec<PathBuf>,
    /// More places to look for shaders.
    pub shader_folders: Vec<PathBuf>,
    /// Favourite shaders, as `category/name`.
    pub favorites: Vec<String>,
    pub recent_games: Vec<Game>,
    /// Lets the portal capture a game's window again without asking, by name.
    pub game_tokens: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            gpu: String::new(),
            keep_awake: true,
            global_shortcuts: false,
            overlay_explained: false,
            show_sidebar: true,
            window_width: 1180,
            window_height: 760,
            restore_token: None,
            default_profile: None,
            recent_profiles: Vec::new(),
            shader_folders: Vec::new(),
            favorites: Vec::new(),
            recent_games: Vec::new(),
            game_tokens: BTreeMap::new(),
        }
    }
}

impl Settings {
    fn path() -> Option<PathBuf> {
        let dirs = directories::ProjectDirs::from("", "", "shaderglaze")?;
        Some(dirs.config_dir().join("settings.toml"))
    }

    /// Falls back to the defaults, so a damaged file never keeps the
    /// application from starting.
    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|error| {
                tracing::warn!("ignoring {}: {error}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path().context("there is no home directory")?;
        let folder = path.parent().context("there is no settings folder")?;
        std::fs::create_dir_all(folder)?;
        // Written next to the old file and swapped in, so a crash or a full
        // disk cannot leave half a file.
        let new = path.with_extension("new");
        std::fs::write(&new, toml::to_string_pretty(self)?)?;
        std::fs::rename(&new, &path).with_context(|| format!("could not write {}", path.display()))
    }

    pub fn add_recent_game(&mut self, game: Game) {
        self.recent_games.retain(|g| *g != game);
        self.recent_games.insert(0, game);
        self.recent_games.truncate(MAX_RECENT_GAMES);
    }

    pub fn add_recent(&mut self, path: &Path) {
        self.recent_profiles.retain(|p| p != path);
        self.recent_profiles.insert(0, path.to_owned());
        self.recent_profiles.truncate(MAX_RECENT);
    }

    /// Returns whether it is a favourite now.
    pub fn toggle_favorite(&mut self, id: &str) -> bool {
        let before = self.favorites.len();
        self.favorites.retain(|f| f != id);
        if self.favorites.len() < before {
            return false;
        }
        self.favorites.push(id.to_owned());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_missing_fields() {
        let mut settings = Settings::default();
        settings.add_recent(Path::new("/a"));
        settings.toggle_favorite("crt/x");
        let text = toml::to_string_pretty(&settings).unwrap();
        assert_eq!(toml::from_str::<Settings>(&text).unwrap(), settings);
        assert_eq!(toml::from_str::<Settings>("").unwrap(), Settings::default());
    }

    #[test]
    fn recent_profiles_are_unique_and_limited() {
        let mut settings = Settings::default();
        for i in 0..20 {
            settings.add_recent(Path::new(&format!("/{i}")));
        }
        settings.add_recent(Path::new("/15"));
        assert_eq!(settings.recent_profiles.len(), MAX_RECENT);
        assert_eq!(settings.recent_profiles[0], Path::new("/15"));
        assert_eq!(settings.recent_profiles[1], Path::new("/19"));
    }

    #[test]
    fn favourites_toggle() {
        let mut settings = Settings::default();
        assert!(settings.toggle_favorite("a"));
        assert!(!settings.toggle_favorite("a"));
        assert!(settings.favorites.is_empty());
    }
}
