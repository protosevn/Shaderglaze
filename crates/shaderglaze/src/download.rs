//! Fetches the libretro project's shader collection, when the user asks for it.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

pub const HOME_PAGE: &str = "https://github.com/libretro/slang-shaders";
const ARCHIVE: &str = "https://github.com/libretro/slang-shaders/archive/refs/heads/master.tar.gz";

/// Refuses to unpack more than this, in case the server sends something odd.
const MAX_UNPACKED: u64 = 2 << 30;

/// Where the collection goes. Nothing else is kept there.
pub fn folder() -> Option<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "shaderglaze")?;
    Some(dirs.data_dir().join("libretro-shaders"))
}

/// Downloads and unpacks the collection, replacing an earlier download.
/// `progress` is called with the number of bytes received so far.
pub fn collection(progress: impl FnMut(u64)) -> Result<()> {
    let folder = folder().context("there is no home directory")?;
    let response = ureq::get(ARCHIVE)
        .header("User-Agent", "shaderglaze")
        .call()
        .context("could not reach the download server")?;
    let body = Counted {
        inner: response.into_body().into_reader(),
        received: 0,
        progress,
    };
    install(body, &folder)
}

fn install(archive: impl Read, folder: &Path) -> Result<()> {
    // Unpacked next to its destination and swapped in when complete, so an
    // interrupted download leaves the old one alone.
    let partial = folder.with_extension("partial");
    remove(&partial)?;
    std::fs::create_dir_all(&partial)?;
    let result = unpack(archive, &partial).and_then(|()| {
        remove(folder)?;
        std::fs::rename(&partial, folder)?;
        Ok(())
    });
    if result.is_err() {
        let _ = remove(&partial);
    }
    result
}

fn unpack(archive: impl Read, folder: &Path) -> Result<()> {
    let decoded = flate2::read::GzDecoder::new(archive).take(MAX_UNPACKED);
    let mut archive = tar::Archive::new(decoded);
    let mut files = 0;
    for entry in archive.entries()? {
        let mut entry = entry.context("the download is damaged")?;
        let kind = entry.header().entry_type();
        // Links could point anywhere, and the collection has none.
        if !kind.is_file() && !kind.is_dir() {
            continue;
        }
        // Everything is inside one folder named after the branch.
        let path: PathBuf = entry.path()?.components().skip(1).collect();
        let safe = path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !safe {
            bail!("the download contains an unexpected path");
        }
        let destination = folder.join(&path);
        if kind.is_dir() {
            std::fs::create_dir_all(&destination)?;
            continue;
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(&destination)?;
        std::io::copy(&mut entry, &mut file).context("the download is damaged")?;
        files += 1;
    }
    if files == 0 {
        bail!("the download is empty");
    }
    Ok(())
}

fn remove(folder: &Path) -> Result<()> {
    match std::fs::remove_dir_all(folder) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("could not replace {}", folder.display()))
        }
        _ => Ok(()),
    }
}

struct Counted<R, F> {
    inner: R,
    received: u64,
    progress: F,
}

impl<R: Read, F: FnMut(u64)> Read for Counted<R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.received += count as u64;
        (self.progress)(self.received);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(files: &[(&str, &str)]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        for (name, text) in files {
            let mut header = tar::Header::new_gnu();
            // Written directly, because the library refuses unsafe names.
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, text.as_bytes()).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn a_good_archive_replaces_the_old_one_and_a_bad_one_does_not() {
        let root = std::env::temp_dir().join(format!("shaderglaze-dl-{}", std::process::id()));
        let folder = root.join("collection");
        install(&*archive(&[("top/old.slangp", "old")]), &folder).unwrap();
        install(&*archive(&[("top/crt/new.slangp", "new")]), &folder).unwrap();
        let read = |name: &str| std::fs::read_to_string(folder.join(name)).ok();
        assert_eq!(read("crt/new.slangp").as_deref(), Some("new"));
        assert_eq!(read("old.slangp"), None);

        let mut cut = archive(&[("top/a.slangp", &"x".repeat(5000))]);
        cut.truncate(cut.len() / 2);
        assert!(install(&*cut, &folder).is_err());
        assert!(install(&*archive(&[("top/../../evil", "x")]), &folder).is_err());
        assert!(install(&*archive(&[]), &folder).is_err());
        assert_eq!(read("crt/new.slangp").as_deref(), Some("new"));
        assert!(!root.join("evil").exists());
        assert!(!folder.with_extension("partial").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
