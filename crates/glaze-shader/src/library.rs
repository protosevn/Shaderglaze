//! Finds shader presets on disk.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::preset::is_complete;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryEntry {
    pub name: String,
    /// Directory relative to the library root, such as `crt` or
    /// `bezel/Mega_Bezel/Presets`.
    pub category: String,
    pub path: PathBuf,
}

impl LibraryEntry {
    /// Case-insensitive match of every word in the query.
    pub fn matches(&self, query: &str) -> bool {
        let haystack = format!("{} {}", self.name, self.category).to_lowercase();
        query
            .to_lowercase()
            .split_whitespace()
            .all(|word| haystack.contains(word))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Library {
    pub entries: Vec<LibraryEntry>,
}

/// Places a libretro shader collection may already be installed, in order of
/// preference.
pub fn default_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dirs) = directories::ProjectDirs::from("", "", "shaderglaze") {
        roots.push(dirs.data_dir().join("shaders"));
    }
    if let Some(dirs) = directories::BaseDirs::new() {
        roots.push(dirs.config_dir().join("retroarch/shaders/shaders_slang"));
        roots.push(
            dirs.home_dir()
                .join(".var/app/org.libretro.RetroArch/config/retroarch/shaders/shaders_slang"),
        );
    }
    roots.push("/usr/share/libretro/shaders/shaders_slang".into());
    roots.push("/usr/share/shaderglaze/shaders".into());
    roots
}

impl Library {
    /// Scans the given roots. A preset present in several of them is listed
    /// once, from the first.
    pub fn scan(roots: &[PathBuf]) -> Self {
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        for root in roots {
            let mut found = Vec::new();
            walk(root, &mut found, 0);
            let found: Vec<_> = found.into_par_iter().filter(|p| is_complete(p)).collect();
            for path in found {
                let relative = path.strip_prefix(root).unwrap_or(&path).to_owned();
                if !seen.insert(relative.clone()) {
                    continue;
                }
                let text = |p: Option<&Path>| {
                    p.map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()
                };
                entries.push(LibraryEntry {
                    name: text(relative.file_stem().map(Path::new)),
                    category: text(relative.parent()),
                    path,
                });
            }
        }
        entries.sort_by_cached_key(|e| (e.category.to_lowercase(), e.name.to_lowercase()));
        Self { entries }
    }

    pub fn find(&self, category: &str, name: &str) -> Option<&LibraryEntry> {
        self.entries
            .iter()
            .find(|e| e.name == name && e.category == category)
            .or_else(|| self.entries.iter().find(|e| e.name == name))
    }
}

fn walk(dir: &Path, found: &mut Vec<PathBuf>, depth: usize) {
    // Bounds the scan if a symlink points back up the tree.
    if depth > 16 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if path.is_dir() {
            walk(&path, found, depth + 1);
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("slangp"))
        {
            found.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_searches_and_prefers_earlier_roots() {
        let base = std::env::temp_dir().join(format!("glaze-library-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for file in [
            "a/crt/geom.slangp",
            "a/blur/kawase.slangp",
            "b/crt/geom.slangp",
            "b/x.slang",
        ] {
            let path = base.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "shaders = 1").unwrap();
        }
        // Only meant to be used by other presets.
        std::fs::write(base.join("a/crt/values.slangp"), "GAIN = 2").unwrap();
        let library = Library::scan(&[base.join("a"), base.join("b"), base.join("missing")]);
        assert_eq!(library.entries.len(), 2);
        let geom = library.find("crt", "geom").unwrap();
        assert_eq!(geom.path, base.join("a/crt/geom.slangp"));
        assert!(geom.matches("GEO crt"));
        assert!(!geom.matches("geom blur"));
    }
}
