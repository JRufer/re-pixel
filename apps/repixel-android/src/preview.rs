//! Decoding pictures for the screen, off the UI thread: gallery thumbnails one after another on one worker, and the
//! open photo and its result each on a thread of their own. Everything is shrunk to fit a phone's textures.

use egui::ColorImage;
use repixel_image_io::{DisplayImage, ImportLimits, load_display, thumbnail};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

/// The longest edge of a gallery thumbnail, in pixels.
pub const THUMB_EDGE: u32 = 256;

/// The longest edge of a picture shown full screen. Phones' GPUs take 4096-px textures; half that is sharp on a
/// phone's screen and keeps memory down.
pub const VIEW_EDGE: u32 = 2048;

/// What a decoded picture is for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    /// The gallery's thumbnail of this file.
    Thumb(PathBuf),
    /// The open photo.
    Source(PathBuf),
    /// The enhanced result of the open photo, by the engine's result generation.
    Result(u64),
}

/// A finished decode.
pub struct Loaded {
    /// What it is for.
    pub key: Key,
    /// The picture, or why it could not be read.
    pub image: Result<ColorImage, String>,
}

/// Decodes pictures in the background and hands them back to the UI thread.
pub struct Loader {
    thumbs: Sender<PathBuf>,
    done_tx: Sender<Loaded>,
    done: Receiver<Loaded>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Loader {
    /// A loader that calls `wake` whenever a picture is ready.
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (thumbs, queue) = channel::<PathBuf>();
        let (done_tx, done) = channel();
        let worker_tx = done_tx.clone();
        let worker_wake = wake.clone();
        // The worker ends when the loader (the only sender of `thumbs`) is dropped.
        let spawned = thread::Builder::new().name("repixel-thumbnails".to_owned()).spawn(move || {
            for path in queue {
                let image = decode(&path, THUMB_EDGE);
                if worker_tx.send(Loaded { key: Key::Thumb(path), image }).is_err() {
                    break;
                }
                worker_wake();
            }
        });
        if let Err(e) = spawned {
            log::error!("thumbnails will not load: {e}");
        }
        Loader { thumbs, done_tx, done, wake }
    }

    /// Asks for `path`'s thumbnail. Requests are served in order.
    pub fn thumb(&self, path: PathBuf) {
        // A send fails only when the worker could not start, which was logged.
        let _ = self.thumbs.send(path);
    }

    /// Decodes the photo at `path` for full-screen viewing.
    pub fn source(&self, path: PathBuf) {
        let key = Key::Source(path.clone());
        self.spawn(key, move || decode(&path, VIEW_EDGE));
    }

    /// Shrinks the engine's result for full-screen viewing.
    pub fn result(&self, generation: u64, result: Arc<DisplayImage>) {
        self.spawn(Key::Result(generation), move || Ok(to_color_image(&fit(&result, VIEW_EDGE))));
    }

    /// The decodes finished since the last call.
    pub fn finished(&self) -> Vec<Loaded> {
        self.done.try_iter().collect()
    }

    fn spawn(&self, key: Key, work: impl FnOnce() -> Result<ColorImage, String> + Send + 'static) {
        let tx = self.done_tx.clone();
        let wake = self.wake.clone();
        let failed_key = key.clone();
        let spawned = thread::Builder::new().name("repixel-preview".to_owned()).spawn(move || {
            let image = work();
            if tx.send(Loaded { key, image }).is_ok() {
                wake();
            }
        });
        if let Err(e) = spawned {
            let _ = self.done_tx.send(Loaded { key: failed_key, image: Err(e.to_string()) });
        }
    }
}

fn decode(path: &std::path::Path, edge: u32) -> Result<ColorImage, String> {
    let image = load_display(path, &ImportLimits::default()).map_err(|e| e.to_string())?;
    Ok(to_color_image(&fit(&image, edge)))
}

/// `image` shrunk so its longest edge is at most `edge`; a smaller one is kept as it is.
fn fit(image: &DisplayImage, edge: u32) -> std::borrow::Cow<'_, DisplayImage> {
    let d = image.dimensions;
    if d.width().max(d.height()) <= edge { std::borrow::Cow::Borrowed(image) } else { std::borrow::Cow::Owned(thumbnail(image, edge)) }
}

fn to_color_image(image: &DisplayImage) -> ColorImage {
    let size = [image.dimensions.width() as usize, image.dimensions.height() as usize];
    ColorImage::from_rgba_unmultiplied(size, &image.rgba)
}
