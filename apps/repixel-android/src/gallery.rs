//! The phone's pictures, as the gallery lists them, and saving a result beside them.
//!
//! Android lets an app that may read photos read them by path in shared storage (`DCIM`, `Pictures`, `Download`),
//! and lets any app add pictures to `Pictures` by path; the system adds both to its media index itself.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// How deep under each folder the gallery looks: `Pictures/Screenshots/` is found, deeper folders are not.
const DEPTH: usize = 2;

/// The file name extensions RePixel opens (its desktop Open dialog's list).
const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "tif", "tiff"];

/// One picture the gallery offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Photo {
    /// Where it is.
    pub path: PathBuf,
    /// Its file name.
    pub name: String,
    /// When it last changed.
    pub modified: SystemTime,
}

/// The pictures in `folders` and their sub-folders (to [`DEPTH`]), newest first, at most `limit`. Hidden files and
/// folders (a leading dot, such as `.thumbnails`) are skipped; a folder that cannot be read is skipped too.
pub fn scan(folders: &[PathBuf], limit: usize) -> Vec<Photo> {
    let mut photos = Vec::new();
    for folder in folders {
        collect(folder, DEPTH, &mut photos);
    }
    photos.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.path.cmp(&b.path)));
    photos.dedup_by(|a, b| a.path == b.path);
    photos.truncate(limit);
    photos
}

fn collect(folder: &Path, depth: usize, photos: &mut Vec<Photo>) {
    let Ok(entries) = fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() {
            if depth > 0 {
                collect(&path, depth - 1, photos);
            }
        } else if kind.is_file() && is_picture(&path) {
            let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            photos.push(Photo { path, name, modified });
        }
    }
}

fn is_picture(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTENSIONS.iter().any(|known| e.eq_ignore_ascii_case(known)))
}

/// The model files (`.pth`, `.safetensors`) directly in `folder`, newest first: what a person fetched with the
/// browser to install by hand.
pub fn model_files(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else { return Vec::new() };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file() && p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("pth") || e.eq_ignore_ascii_case("safetensors"))
        })
        .map(|p| (fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH), p))
        .collect();
    files.sort_by_key(|(when, _)| std::cmp::Reverse(*when));
    files.into_iter().map(|(_, p)| p).collect()
}

/// Copies the result at `staged` into `folder` (made if missing) under its own name, or with ` (2)`, ` (3)` … before
/// the extension when that name is taken, so nothing is overwritten. Returns where it went.
pub fn publish(staged: &Path, folder: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(folder)?;
    let name = staged.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the result has no file name"))?;
    let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = Path::new(name).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for n in 1..10_000u32 {
        let candidate = if n == 1 { folder.join(name) } else { folder.join(format!("{stem} ({n}){ext}")) };
        // `create_new` claims the name, so two saves at once cannot pick the same one.
        match fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(mut out) => {
                let mut input = fs::File::open(staged)?;
                io::copy(&mut input, &mut out)?;
                out.sync_all()?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "too many results with this name"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn touch(path: &Path, age_secs: u64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"x").unwrap();
        let when = SystemTime::now() - Duration::from_secs(age_secs);
        fs::File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
    }

    #[test]
    fn scan_lists_pictures_newest_first_and_skips_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("DCIM/Camera/old.jpg"), 300);
        touch(&root.join("DCIM/Camera/new.JPG"), 10);
        touch(&root.join("Pictures/Screenshots/mid.png"), 100);
        touch(&root.join("Pictures/notes.txt"), 1);
        touch(&root.join("Pictures/.thumbnails/hidden.jpg"), 1);
        touch(&root.join("Pictures/a/b/c/too-deep.png"), 1);

        let photos = scan(&[root.join("DCIM"), root.join("Pictures"), root.join("missing")], 10);
        let names: Vec<&str> = photos.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["new.JPG", "mid.png", "old.jpg"]);
        assert_eq!(scan(&[root.join("DCIM")], 1).len(), 1);
    }

    #[test]
    fn publish_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("staging/photo-repixel.png");
        touch(&staged, 0);
        let out = dir.path().join("Pictures/RePixel");

        let first = publish(&staged, &out).unwrap();
        fs::write(&first, b"kept").unwrap();
        let second = publish(&staged, &out).unwrap();

        assert_ne!(first, second);
        assert_eq!(fs::read(&first).unwrap(), b"kept");
        assert_eq!(fs::read(&second).unwrap(), b"x");
    }
}
