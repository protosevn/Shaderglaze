//! Files that are part of the program: a few shaders, so it is useful before a
//! collection is installed, and its icon, so it looks right before it is.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

macro_rules! files {
    ($($path:literal),* $(,)?) => {
        [$(($path, include_str!(concat!("../../../data/shaders/", $path)))),*]
    };
}

const ICON: (&str, &str) = (
    "hicolor/scalable/apps/io.github.shaderglaze.Shaderglaze.svg",
    include_str!("../../../data/icons/io.github.shaderglaze.Shaderglaze.svg"),
);

const SHADERS: [(&str, &str); 16] = files![
    "glaze/Glaze CRT.slangp",
    "glaze/Handheld LCD.slangp",
    "glaze/Scanlines.slangp",
    "glaze/Sharp Pixels.slangp",
    "glaze/Worn Tape.slangp",
    "glaze/src/blur-x.slang",
    "glaze/src/blur-y.slang",
    "glaze/src/blur.inc",
    "glaze/src/common.inc",
    "glaze/src/crt.slang",
    "glaze/src/lcd.slang",
    "glaze/src/linearize.slang",
    "glaze/src/scanlines.slang",
    "glaze/src/sharp.slang",
    "glaze/src/tape.slang",
    "glaze/src/vertex.inc",
];

pub const CATEGORY: &str = "glaze";
pub const DEFAULT: &str = "Glaze CRT";

/// Puts the shaders where the compiler can read them and returns that place.
pub fn install_shaders() -> Result<PathBuf> {
    install("builtin", &SHADERS)
}

/// Puts the icon into a theme folder and returns that.
pub fn install_icon() -> Result<PathBuf> {
    install("icons", &[ICON])
}

/// Puts the icon into the theme folder `root`.
pub fn install_icon_to(root: &Path) -> Result<()> {
    write_to(root, &[ICON])
}

fn install(folder: &str, files: &[(&str, &str)]) -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "shaderglaze")
        .context("there is no home directory")?;
    let root = dirs.cache_dir().join(folder);
    write_to(&root, files)?;
    Ok(root)
}

fn write_to(root: &Path, files: &[(&str, &str)]) -> Result<()> {
    for (name, text) in files {
        let path = root.join(name);
        if std::fs::read(&path).is_ok_and(|old| old == text.as_bytes()) {
            continue;
        }
        std::fs::create_dir_all(path.parent().expect("every file is in a folder"))?;
        std::fs::write(&path, text)
            .with_context(|| format!("could not write {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_shader_compiles() {
        let root = std::env::temp_dir().join(format!("shaderglaze-test-{}", std::process::id()));
        write_to(&root, &SHADERS).unwrap();
        let library = glaze_shader::Library::scan(std::slice::from_ref(&root));
        assert_eq!(library.entries.len(), 5);
        assert!(library.find(CATEGORY, DEFAULT).is_some());
        for entry in &library.entries {
            glaze_shader::compile_preset(&entry.path).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
