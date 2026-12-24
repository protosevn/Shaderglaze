//! Running from an AppImage, which brings its own copy of GTK along.
//!
//! The libraries are found through their run path, so only the files that GTK
//! loads need environment variables. Programs started from here must not see
//! those, because they use the libraries of the system.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use glib::{KeyFile, KeyFileFlags};
use gtk::glib;

use crate::{APP_ID, builtin};

const ENTRY: &str = "Desktop Entry";
const MENU_ENTRY: &str = include_str!("../../../data/io.github.shaderglaze.Shaderglaze.desktop");

/// Set by the AppImage itself, for the program inside.
const RUNTIME: [&str; 4] = ["APPDIR", "APPIMAGE", "ARGV0", "OWD"];

/// What the variables were before they were changed.
static ORIGINAL: OnceLock<Vec<(&str, Option<OsString>)>> = OnceLock::new();

/// Points GTK to its files.
///
/// # Safety
/// No other thread may be running yet.
pub unsafe fn prepare() {
    let Some(root) = std::env::var_os("APPDIR").and_then(|r| root(Path::new(&r))) else {
        return;
    };
    let changes = variables(&root, std::env::var_os("XDG_DATA_DIRS"));
    let original = changes.iter().map(|(key, _)| (*key, std::env::var_os(key)));
    let _ = ORIGINAL.set(original.collect());
    for (key, value) in changes {
        // SAFETY: by the function's contract, nobody reads them right now.
        unsafe { std::env::set_var(key, value) };
    }
}

/// The variable can also come from another AppImage that started this program.
fn root(claimed: &Path) -> Option<PathBuf> {
    let root = claimed.canonicalize().ok()?;
    let program = std::env::current_exe().ok()?;
    program.starts_with(&root).then_some(root)
}

fn variables(root: &Path, data_dirs: Option<OsString>) -> [(&'static str, OsString); 4] {
    let (lib, share) = (root.join("usr/lib"), root.join("usr/share"));
    // The themes and icons of the system come first.
    let mut data_dirs = data_dirs
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    data_dirs.push(":");
    data_dirs.push(&share);
    [
        ("XDG_DATA_DIRS", data_dirs),
        (
            "GSETTINGS_SCHEMA_DIR",
            share.join("glib-2.0/schemas").into(),
        ),
        ("GIO_MODULE_DIR", lib.join("gio").into()),
        ("GDK_PIXBUF_MODULE_FILE", lib.join("loaders.cache").into()),
    ]
}

pub fn is_active() -> bool {
    ORIGINAL.get().is_some()
}

/// Gives a program the environment that this one was started with.
pub fn leave(command: &mut Command) {
    let Some(original) = ORIGINAL.get() else {
        return;
    };
    for key in RUNTIME {
        command.env_remove(key);
    }
    for (key, value) in original {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
}

/// Adds this AppImage to the applications menu, unless Shaderglaze is there.
///
/// Desktops only grant some things, such as global shortcuts, to applications
/// that they know. The entry disappears by itself when the AppImage is deleted.
/// Returns whether it is new.
pub fn add_to_menu() -> Result<bool> {
    let program = std::env::var_os("APPIMAGE").context("this AppImage has been unpacked")?;
    let program = PathBuf::from(program);
    let own = glib::user_data_dir();
    let bundled = std::env::var_os("APPDIR").map(PathBuf::from);
    let mut folders = glib::system_data_dirs();
    folders.retain(|folder| bundled.as_ref().is_none_or(|b| !folder.starts_with(b)));
    folders.push(own.clone());
    let file = format!("applications/{APP_ID}.desktop");
    if folders.iter().any(|folder| starts(&folder.join(&file))) {
        return Ok(false);
    }
    builtin::install_icon_to(&own.join("icons"))?;
    let path = own.join(&file);
    std::fs::create_dir_all(own.join("applications"))?;
    std::fs::write(&path, menu_entry(&program)?)
        .with_context(|| format!("could not write {}", path.display()))?;
    Ok(true)
}

/// Whether there is an entry at `path` and its program still exists.
fn starts(path: &Path) -> bool {
    let entry = KeyFile::new();
    entry.load_from_file(path, KeyFileFlags::NONE).is_ok()
        && entry.string(ENTRY, "TryExec").map_or(true, |program| {
            !program.starts_with('/') || Path::new(&program).exists()
        })
}

fn menu_entry(program: &Path) -> Result<String> {
    let program = program.to_str().context("its path is not valid text")?;
    let mut quoted = String::new();
    for c in program.chars() {
        match c {
            '"' | '`' | '$' | '\\' => quoted.extend(['\\', c]),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    let entry = KeyFile::new();
    entry.load_from_data(MENU_ENTRY, KeyFileFlags::KEEP_COMMENTS)?;
    entry.set_string(ENTRY, "Exec", &format!("\"{quoted}\" %F"));
    entry.set_string(ENTRY, "TryExec", program);
    Ok(entry.to_data().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_entry_starts_the_appimage() {
        let read = |path: &str| {
            let entry = KeyFile::new();
            let text = menu_entry(Path::new(path)).unwrap();
            entry.load_from_data(&text, KeyFileFlags::NONE).unwrap();
            let value = |key| entry.string(ENTRY, key).unwrap().to_string();
            assert_eq!(value("Icon"), APP_ID);
            assert_eq!(value("TryExec"), path);
            value("Exec")
        };
        assert_eq!(read("/a b/S.AppImage"), r#""/a b/S.AppImage" %F"#);
        assert_eq!(read(r#"/50%/$x"\y"#), r#""/50%%/\$x\"\\y" %F"#);
    }

    #[test]
    fn an_entry_without_its_program_does_not_count() {
        let path = std::env::temp_dir().join(format!("shaderglaze-entry-{}", std::process::id()));
        for (program, expected) in [("/usr", true), ("/there/is/nothing/here", false)] {
            std::fs::write(&path, menu_entry(Path::new(program)).unwrap()).unwrap();
            assert_eq!(starts(&path), expected);
        }
        std::fs::write(&path, MENU_ENTRY).unwrap();
        assert!(starts(&path));
        std::fs::remove_file(&path).unwrap();
        assert!(!starts(&path));
    }

    #[test]
    fn the_system_comes_before_the_bundled_files() {
        let data_dirs = |before: Option<&str>| {
            let [(key, value), ..] = variables(Path::new("/app"), before.map(Into::into));
            assert_eq!(key, "XDG_DATA_DIRS");
            value.into_string().unwrap()
        };
        let fallback = "/usr/local/share:/usr/share:/app/usr/share";
        assert_eq!(data_dirs(None), fallback);
        assert_eq!(data_dirs(Some("")), fallback);
        assert_eq!(data_dirs(Some("/a:/b")), "/a:/b:/app/usr/share");
    }

    #[test]
    fn another_appimage_is_not_mistaken_for_this_one() {
        assert_eq!(root(Path::new("/usr/share")), None);
        assert_eq!(root(Path::new("/there/is/nothing/here")), None);
        assert!(root(Path::new("/")).is_some());
    }
}
