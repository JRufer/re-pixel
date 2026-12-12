//! Downloading a tool's files from their publishers: what a download fetches and on what terms, fetching each file
//! once any terms are accepted, checking it against its published size and SHA-256, and installing it.
//!
//! The files, their addresses, sizes and fingerprints are the tools' descriptions in [`crate::feature`]; the fetch
//! is the shared client's downloader. RePixel ships no model.

use crate::feature::{
    FACE_FILE, FINE_DETAIL_Q8_BYTES, art_feature, face_feature, fine_detail_feature, fine_detail_q8_file, photo_fast_feature, photo_feature, repair_feature,
    text_feature, upscale_feature, web_photo_feature,
};
use crate::{Inference, InferenceError};
use craft_ai_client::{ModelDownloadConfig, ModelDownloader, SetupPhase};
use craft_ai_features::ModelFile;
use repixel_core::UpscaleModel;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// What RePixel can download from its publishers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Downloadable {
    /// One of the upscale models.
    Upscaler(UpscaleModel),
    /// The face restorer with its face finder.
    Faces,
    /// The compression-repair model.
    Repair,
}

/// The terms one file comes with, as its publisher states them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terms {
    /// The file's name.
    pub file: String,
    /// Its size in bytes.
    pub bytes: u64,
    /// Where it comes from (the site, never more of the address than the person needs).
    pub host: String,
    /// The licence's name, as the publisher states it (or that none is stated).
    pub licence: String,
    /// Where to read it.
    pub url: Option<String>,
    /// What the person should know that the name does not say.
    pub note: Option<String>,
    /// Whether the person must accept these terms before the file is downloaded.
    pub accept_required: bool,
}

/// What a download fetches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    /// Each file and its terms.
    pub files: Vec<Terms>,
    /// The bytes to fetch in all.
    pub bytes: u64,
}

impl Download {
    /// Whether any file's terms must be accepted before the download.
    pub fn needs_acceptance(&self) -> bool {
        self.files.iter().any(|f| f.accept_required)
    }
}

/// What a download installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Downloaded {
    /// The model's name for people.
    pub model: String,
    /// Whether its tool now uses it (false when another model was already chosen, which is left alone).
    pub bound: bool,
}

/// The site a download address names.
/// One file of a download, as a host that fetches the files itself needs it: on Android the shared client's HTTPS
/// check refuses certificates that name no OCSP responder, so the app fetches with the system's own HTTP stack and
/// puts each file at `folder`/`file` under the models folder; [`Inference::download`] then finds it whole, checks its
/// fingerprint and installs it without fetching it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    /// Where the publisher serves it.
    pub url: String,
    /// The folder under the models folder it goes in.
    pub folder: String,
    /// Its file name.
    pub file: String,
    /// Its size in bytes.
    pub bytes: u64,
}

/// The files `what` downloads, and where each goes.
pub fn download_sources(what: Downloadable) -> Result<Vec<SourceFile>, InferenceError> {
    Ok(files(what)?.into_iter().map(|f| SourceFile { url: f.source.url(), folder: f.folder, file: f.filename, bytes: f.size_bytes }).collect())
}

fn host(url: &str) -> String {
    url.split_once("://").map_or(url, |(_, rest)| rest).split('/').next().unwrap_or_default().to_owned()
}

/// The files `what` downloads, from its tool's description.
pub(crate) fn files(what: Downloadable) -> Result<Vec<ModelFile>, InferenceError> {
    let feature = match what {
        Downloadable::Upscaler(UpscaleModel::General) => upscale_feature(),
        Downloadable::Upscaler(UpscaleModel::Photo) => photo_feature(),
        Downloadable::Upscaler(UpscaleModel::PhotoFast) => photo_fast_feature(),
        Downloadable::Upscaler(UpscaleModel::WebPhoto) => web_photo_feature(),
        Downloadable::Upscaler(UpscaleModel::Art) => art_feature(),
        Downloadable::Upscaler(UpscaleModel::Text) => text_feature(),
        // Its transformer, configuration and VAE; the transformer is then converted to RePixel's 8-bit file.
        Downloadable::Upscaler(UpscaleModel::FineDetail) => fine_detail_feature(),
        Downloadable::Faces => face_feature(),
        Downloadable::Repair => repair_feature(),
    }
    .map_err(InferenceError::Setup)?;
    feature.locals.into_iter().next().map(|l| l.models).ok_or_else(|| InferenceError::Setup(format!("the {} tool lists no files", feature.id)))
}

/// What downloading `what` fetches, and on what terms.
pub fn download_terms(what: Downloadable) -> Result<Download, InferenceError> {
    let files = files(what)?;
    let bytes = files.iter().map(|f| f.size_bytes).sum();
    let files = files
        .into_iter()
        .map(|f| Terms {
            host: host(&f.source.url()),
            file: f.filename,
            bytes: f.size_bytes,
            licence: f.licence.name,
            url: f.licence.url,
            note: f.licence.note,
            accept_required: f.licence.accept_required,
        })
        .collect();
    Ok(Download { files, bytes })
}

/// What installing `what` needs of this computer where the models folder is not known: every file fetched, and the
/// free disk not read. [`Inference::download_room`] knows the folder.
pub fn download_room(what: Downloadable) -> Result<Option<crate::Room>, InferenceError> {
    room_in(what, None)
}

/// [`download_room`] for the models folder `models` when known: the files already there are not counted.
fn room_in(what: Downloadable, models: Option<&Path>) -> Result<Option<crate::Room>, InferenceError> {
    if what != Downloadable::Upscaler(UpscaleModel::FineDetail) {
        return Ok(None);
    }
    // Sizes only, so asking is quick: the download itself checks every file's SHA-256.
    let there =
        |file: &ModelFile| models.is_some_and(|m| std::fs::metadata(m.join(&file.folder).join(&file.filename)).is_ok_and(|f| f.len() == file.size_bytes));
    let converted = there(&fine_detail_q8_file());
    let fetched = |f: &&ModelFile| !(converted && f.filename == repixel_upscale_diffusion::TRANSFORMER_FILE) && !there(f);
    let writes = files(what)?.iter().filter(fetched).map(|f| f.size_bytes).sum::<u64>() + if converted { 0 } else { FINE_DETAIL_Q8_BYTES };
    let free = models.and_then(crate::room::free_disk);
    Ok(Some(crate::room::fine_detail_room(&crate::room::Computer::this_one(models), free, writes)))
}

/// The upscale model whose download fetches the file at `path` as its main file (the same size and SHA-256), if any.
pub(crate) fn pinned_upscaler(path: &Path) -> Option<UpscaleModel> {
    let len = std::fs::metadata(path).ok()?.len();
    let mut digest = None;
    for model in UpscaleModel::EVERY {
        // The first file is the model; any after it (the General model's weak-denoise sibling) go with it.
        if let Some(file) = files(Downloadable::Upscaler(model)).ok()?.into_iter().next() {
            if file.size_bytes != len {
                continue;
            }
            if digest.is_none() {
                digest = sha256(path).ok();
            }
            if digest.as_deref() == Some(file.sha256.as_str()) {
                return Some(model);
            }
        }
    }
    None
}

/// The SHA-256 of the file at `path`, lowercase hex.
fn sha256(path: &Path) -> Result<String, InferenceError> {
    let mut file = std::fs::File::open(path).map_err(|e| InferenceError::Install(format!("{} could not be read: {}", file_name(path), e.kind())))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buffer).map_err(|e| InferenceError::Install(format!("{} could not be read: {}", file_name(path), e.kind())))?;
        if n == 0 {
            break;
        }
        hasher.update(buffer.get(..n).unwrap_or_default());
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// Checks `path` against `file`'s size and SHA-256.
pub(crate) fn check(path: &Path, file: &ModelFile) -> Result<(), InferenceError> {
    let len = std::fs::metadata(path).map_err(|_| InferenceError::Install(format!("{} is missing", file.filename)))?.len();
    if len != file.size_bytes {
        return Err(InferenceError::Install(format!("{} is {len} bytes, not the {} its publisher released", file.filename, file.size_bytes)));
    }
    if sha256(path)? != file.sha256 {
        return Err(InferenceError::Install(format!("{} is not the file its publisher released (its fingerprint differs)", file.filename)));
    }
    Ok(())
}

impl Inference {
    /// What installing `what` needs of this computer, for a model that needs more than room for its files: the
    /// fine-detail model's free disk while it converts, its memory and, on a PC, its graphics card's. `None` for the
    /// others.
    pub fn download_room(&self, what: Downloadable) -> Result<Option<crate::Room>, InferenceError> {
        room_in(what, Some(&self.models))
    }

    /// Accepts, at the person's own risk, installing and running the fine-detail model on this PC's graphics card
    /// although how much memory it has of its own could not be read ([`crate::UnreadCard`]). It is recorded beside the
    /// model's files for this card by name, so another card is asked about again. Refused where there is nothing to
    /// accept: on a Mac or Linux, where no card answered, and where the card's memory was read (too little is refused
    /// outright).
    pub fn accept_unread_card(&self) -> Result<(), InferenceError> {
        let computer = crate::room::Computer::this_one(Some(&self.models));
        let Some(name) = computer.unread_card() else {
            let why = match &computer.card {
                _ if computer.system != crate::room::System::Windows => "it is asked only on a Windows PC".to_owned(),
                Some(crate::Card { name, .. }) => format!("how much memory {name} has of its own was read"),
                None => "no graphics card answered".to_owned(),
            };
            return Err(InferenceError::Install(format!("there is no unread graphics card to accept: {why}")));
        };
        crate::card::set_accepted_card(&self.models, Some(name))
            .map_err(|e| InferenceError::Install(format!("the acceptance could not be recorded: {}", e.kind())))
    }

    /// Whether `what` is the fine-detail model and RePixel's 8-bit file is already in place and correct.
    fn fine_detail_converted(&self, what: Downloadable) -> bool {
        let q8 = fine_detail_q8_file();
        what == Downloadable::Upscaler(UpscaleModel::FineDetail) && check(&self.models.join(&q8.folder).join(&q8.filename), &q8).is_ok()
    }

    /// Downloads `what`'s files from their publishers into the models folder, checks each against its size and
    /// SHA-256, and installs the model (as [`Inference::install_upscaler`] or [`Inference::install_faces_from`]).
    /// Refused unless `accepted` when a file's terms must be accepted (the face model's). Files already there and
    /// correct are not fetched again. `progress(done, total)` is in bytes over every file.
    pub fn download(&self, what: Downloadable, accepted: bool, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u64)) -> Result<Downloaded, InferenceError> {
        let files = files(what)?;
        if files.iter().any(|f| f.licence.accept_required) && !accepted {
            return Err(InferenceError::Install("accept the model's terms before downloading it".to_owned()));
        }
        if let Some(refusal) = self.download_room(what)?.and_then(|room| room.refusal) {
            return Err(InferenceError::Install(refusal));
        }
        // Fine detail: once RePixel's 8-bit file is in place the 7.9 GB original is not needed (nor kept) again.
        let converted = self.fine_detail_converted(what);
        let skip = |file: &ModelFile| converted && file.filename == repixel_upscale_diffusion::TRANSFORMER_FILE;
        let total: u64 = files.iter().filter(|f| !skip(f)).map(|f| f.size_bytes).sum();
        let downloader = ModelDownloader::new(ModelDownloadConfig::default());
        let mut before = 0u64;
        let mut first = None;
        for file in &files {
            let folder = self.models.join(&file.folder);
            std::fs::create_dir_all(&folder).map_err(|e| InferenceError::Install(format!("the models folder could not be made: {}", e.kind())))?;
            let path = folder.join(&file.filename);
            if !skip(file) && check(&path, file).is_err() {
                // A wrong file of the right size would be taken as it is; it goes first.
                if path.is_file() {
                    std::fs::remove_file(&path).map_err(|e| InferenceError::Install(format!("{} could not be replaced: {}", file.filename, e.kind())))?;
                }
                let mut report = |p: craft_ai_client::SetupProgress| {
                    if p.phase == SetupPhase::Downloading {
                        progress(before + p.done.min(file.size_bytes), total);
                    }
                };
                downloader.fetch(file, &folder, None, cancel, &mut report).map_err(|e| InferenceError::Install(format!("{}: {e}", file.filename)))?;
                check(&path, file)?;
            }
            if !skip(file) {
                before += file.size_bytes;
            }
            progress(before, total);
            first.get_or_insert(path);
        }
        let first = first.ok_or_else(|| InferenceError::Setup("the download lists no files".to_owned()))?;
        match what {
            Downloadable::Faces => {
                let face = first.with_file_name(FACE_FILE);
                self.install_faces_from(&face).map(|i| Downloaded { model: i.model, bound: i.bound })
            }
            // Refused before anything is fetched on a computer with too little memory or disk (above).
            Downloadable::Upscaler(UpscaleModel::FineDetail) => self.install_fine_detail_from(&first, true),
            Downloadable::Upscaler(_) => self.install_upscaler(&first).map(|i| Downloaded { model: i.model, bound: i.bound }),
            Downloadable::Repair => self.install_repair(&first),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_model_has_its_publishers_files_and_only_the_face_model_asks_for_terms() {
        for what in UpscaleModel::EVERY.map(Downloadable::Upscaler).into_iter().chain([Downloadable::Faces, Downloadable::Repair]) {
            let download = download_terms(what).unwrap();
            assert!(!download.files.is_empty() && download.bytes > 0, "{what:?} fetches something");
            assert!(download.files.iter().all(|f| !f.host.is_empty() && !f.host.contains('/')), "{what:?} names only the site");
            assert_eq!(download.needs_acceptance(), what == Downloadable::Faces, "{what:?}");
        }
    }
}
