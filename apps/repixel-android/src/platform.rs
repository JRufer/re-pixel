//! What the screen needs from the system it runs on: where photos are, whether it may read them, and where a saved
//! result goes. Android answers through its runtime (`android.rs`); [`Folders`] answers from fixed folders, for
//! running the screen elsewhere and for tests.

use std::path::{Path, PathBuf};

/// Whether the app may read the phone's photos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhotoAccess {
    /// It may.
    Granted,
    /// It may not until the person allows it in the system's settings for the app.
    Denied,
}

/// The system the screen runs on.
pub trait Platform: Send + Sync {
    /// Whether the app may read the phone's photos now. Asked again when the app comes back to the front.
    fn photo_access(&self) -> PhotoAccess;

    /// Opens the system's settings page for this app, where the person can allow access to photos. An error is a
    /// sentence the screen can show.
    fn open_app_settings(&self) -> Result<(), String>;

    /// Opens `url` in the system's browser. An error is a sentence the screen can show.
    fn open_url(&self, url: &str) -> Result<(), String>;

    /// The folders whose pictures the gallery lists, most likely first.
    fn photo_folders(&self) -> Vec<PathBuf>;

    /// Where the AI client keeps installed models, when this platform fetches model files itself with
    /// [`Self::fetch`]; `None` when the shared client downloads them.
    fn models_folder(&self) -> Option<PathBuf> {
        None
    }

    /// Fetches `url` into the file `dest` with the system's own HTTP stack, calling `progress` with the bytes written
    /// so far. Only asked of a platform that names a [`Self::models_folder`].
    fn fetch(&self, url: &str, dest: &Path, progress: &mut dyn FnMut(u64)) -> Result<(), String> {
        let _ = (dest, progress);
        Err(format!("This system does not fetch {url} itself."))
    }

    /// Where saved results go, made when the first one is saved.
    fn save_folder(&self) -> PathBuf;

    /// A folder private to the app where the engine writes a result before it is copied to [`Self::save_folder`].
    fn staging_folder(&self) -> PathBuf;
}

/// A platform of fixed folders that may always be read.
#[derive(Debug, Clone)]
pub struct Folders {
    /// The folders the gallery lists.
    pub photos: Vec<PathBuf>,
    /// Where results are saved.
    pub save: PathBuf,
    /// Where results are written first.
    pub staging: PathBuf,
}

impl Folders {
    /// Photos from `photos`, results saved to `save`, written first under `staging`.
    pub fn new(photos: Vec<PathBuf>, save: impl AsRef<Path>, staging: impl AsRef<Path>) -> Self {
        Folders { photos, save: save.as_ref().to_path_buf(), staging: staging.as_ref().to_path_buf() }
    }
}

impl Platform for Folders {
    fn photo_access(&self) -> PhotoAccess {
        PhotoAccess::Granted
    }

    fn open_app_settings(&self) -> Result<(), String> {
        Err("This system has no settings page for the app.".to_owned())
    }

    fn open_url(&self, url: &str) -> Result<(), String> {
        Err(format!("Open {url} in a browser to read it."))
    }

    fn photo_folders(&self) -> Vec<PathBuf> {
        self.photos.clone()
    }

    fn save_folder(&self) -> PathBuf {
        self.save.clone()
    }

    fn staging_folder(&self) -> PathBuf {
        self.staging.clone()
    }
}
