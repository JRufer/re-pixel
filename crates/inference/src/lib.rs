//! RePixel's inference adapter (L2) over the shared Craft AI layer.
//!
//! RePixel keeps no model registry, downloader or provider framework of its own: those belong to
//! `craft-ai-integrations` (the client, the engines, the catalogue and the shared model storage). This crate holds
//! the [`AiClient`], declares the role RePixel asks it for — upscaling an image, capability `image.upscale` — and
//! turns the client's answers into RePixel's terms.
//!
//! The client is built with the Candle engine registered, running `repixel-upscale-candle`'s Real-ESRGAN runner.
//! [`Inference::install_upscaler`] makes a weights file the model the role uses (through the shared `ToolDesk`,
//! as the launcher would), and [`Inference::start_tile`] runs one tile as a job of the shared client, which loads
//! the model once, runs it on a worker thread and reports progress and cancellation.

#![forbid(unsafe_code)]
// No panic path in production code: malformed input reports an error (Craft house rules).
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod card;
mod download;
mod faces;
mod feature;
mod room;
mod tile;

pub use card::Card;
pub use download::{Download, Downloadable, Downloaded, SourceFile, Terms, download_room, download_sources, download_terms};
pub use faces::FacesInstalled;
pub use feature::{
    ART_FILE, ART_LABEL, ART_WEIGHTS_FILE, FACE_DETECTOR_FILE, FACE_FILE, FACE_FOLDER, FACE_WEIGHTS_FILE, REPAIR_FILE, REPAIR_LABEL, SOURCE_BYTES, SOURCE_FILE,
    SOURCE_SHA256, TEXT_FILE, TEXT_LABEL, TEXT_WEIGHTS_FILE, WEB_PHOTO_BYTES, WEB_PHOTO_FILE, WEB_PHOTO_SHA256, WEIGHTS_FILE, WEIGHTS_FOLDER, art_feature,
    face_feature, repair_feature, text_feature, upscale_feature, web_photo_feature,
};
pub use feature::{FINE_DETAIL_LABEL, FINE_DETAIL_Q8_BYTES, FINE_DETAIL_REVISION, fine_detail_feature};
pub use repixel_core::UpscaleModel;
pub use room::{FINE_DETAIL_MIN_CARD_MEMORY, FINE_DETAIL_MIN_MEMORY, Room, UnreadCard};
pub use tile::{TileJob, TilePoll};

pub use craft_ai_client::RoleStatus;
use craft_ai_client::{AiClient, EngineRegistry, LocalEnabled, ProviderFactory, ToolDesk};
use craft_ai_core::{AppId, Binding, CapabilityId, ConsentLedger, InputRole, Payload, Request, Role, RoleId};
use craft_ai_features::Feature;
use craft_ai_native::secrets::EnvStore;
use craft_ai_native::shared::SharedStore;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

/// The id RePixel uses with the shared AI layer (`[a-z0-9-]`, also the agents' app id).
pub const APP_ID: &str = "repixel";

/// The role id of image upscaling in RePixel (the General model).
pub const UPSCALE_ROLE: &str = "upscale-image";

/// The role id of the web-photo model.
pub const WEB_PHOTO_ROLE: &str = "upscale-web-photo";
/// The role id of the photo model. Its own id since the model behind it changed (Real-ESRGAN x4plus before), so a
/// tool chosen for the earlier model does not answer for it.
pub const PHOTO_ROLE: &str = "upscale-photo-dat";
/// The role id of the photo model's faster version (Real-ESRGAN x4plus; the photo model's own id before).
pub const PHOTO_FAST_ROLE: &str = "upscale-photo";
/// The role id of the art model.
pub const ART_ROLE: &str = "upscale-art";
/// The role id of the text model.
pub const TEXT_ROLE: &str = "upscale-text";
/// The role id of compression repair.
pub const REPAIR_ROLE: &str = "repair-compression";

/// The role id of face restoration.
pub const FACE_ROLE: &str = "restore-faces";
/// The fine-detail tool's role: a generative model that draws new detail while enlarging (Kandinsky ImageSR 2.0).
pub const FINE_DETAIL_ROLE: &str = "upscale-fine-detail";
/// The fine-detail model's output tile side, in pixels.
const FINE_DETAIL_TILE: u32 = 1024;

/// The side of the aligned face the face tool takes and gives.
pub const FACE_SIDE: u32 = repixel_upscale_burn::FACE_SIDE as u32;

/// The well-known capability the upscale role asks for (craft-ai-core `capability::WELL_KNOWN`).
pub const UPSCALE_CAPABILITY: &str = "image.upscale";

/// The largest tile the runner takes, in pixels (core and context together).
pub const MAX_TILE_PIXELS: u64 = repixel_upscale_candle::MAX_INPUT_PIXELS;

/// Why the AI layer could not be set up or a model installed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum InferenceError {
    /// The shared AI layer refused a value or its store could not be opened.
    #[error("the shared AI layer could not be set up: {0}")]
    Setup(String),
    /// A model file could not be installed.
    #[error("the model could not be installed: {0}")]
    Install(String),
    /// A tile could not be started.
    #[error("{0}")]
    Run(String),
}

/// Whether RePixel can upscale right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpscaleStatus {
    /// A model is bound and can run; `model` is its label for display.
    Ready { connection: String, model: String },
    /// It cannot, with a sentence the interface can show as it is.
    Unavailable { reason: String },
}

/// How a model's tiles are cut (see [`Inference::tiling`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tiling {
    /// Pixels of context around each tile's kept part (exact models) or the overlap tiles fade across (blended).
    pub context: u32,
    /// The largest tile, in pixels, context included.
    pub max_pixels: u64,
    /// Whether tiles are blended rather than joined exactly.
    pub blends: bool,
}

/// What an install did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// Which of RePixel's models the file is.
    pub which: UpscaleModel,
    /// The model's name for people.
    pub model: String,
    /// The weights file the runner loads.
    pub weights: PathBuf,
    /// Whether the upscale role now uses it. False when another model was already chosen, which is left alone.
    pub bound: bool,
}

/// The upscale role: capability `image.upscale`, one source image in.
pub fn upscale_role() -> Result<Role, InferenceError> {
    let id = RoleId::new(UPSCALE_ROLE).map_err(|e| InferenceError::Setup(e.to_string()))?;
    let capability = CapabilityId::parse(UPSCALE_CAPABILITY).map_err(|e| InferenceError::Setup(e.to_string()))?;
    Ok(Role { id, label: "Upscale image".to_owned(), capability, inputs: vec![InputRole::Source] })
}

/// The web-photo role: capability `image.upscale`, one source image in.
pub fn web_photo_role() -> Result<Role, InferenceError> {
    let id = RoleId::new(WEB_PHOTO_ROLE).map_err(|e| InferenceError::Setup(e.to_string()))?;
    let capability = CapabilityId::parse(UPSCALE_CAPABILITY).map_err(|e| InferenceError::Setup(e.to_string()))?;
    Ok(Role { id, label: "Upscale web photo".to_owned(), capability, inputs: vec![InputRole::Source] })
}

/// The role of an upscale tool: capability `image.upscale`, one source image in.
fn upscale_tool_role(id: &str, label: &str) -> Result<Role, InferenceError> {
    let id = RoleId::new(id).map_err(|e| InferenceError::Setup(e.to_string()))?;
    let capability = CapabilityId::parse(UPSCALE_CAPABILITY).map_err(|e| InferenceError::Setup(e.to_string()))?;
    Ok(Role { id, label: label.to_owned(), capability, inputs: vec![InputRole::Source] })
}

/// The photo model's role.
pub fn photo_role() -> Result<Role, InferenceError> {
    upscale_tool_role(PHOTO_ROLE, "Upscale photo")
}

/// The faster photo model's role.
pub fn photo_fast_role() -> Result<Role, InferenceError> {
    upscale_tool_role(PHOTO_FAST_ROLE, "Upscale photo (faster)")
}

/// The art model's role.
pub fn art_role() -> Result<Role, InferenceError> {
    upscale_tool_role(ART_ROLE, "Upscale art")
}

/// The text model's role.
pub fn text_role() -> Result<Role, InferenceError> {
    upscale_tool_role(TEXT_ROLE, "Upscale text")
}

/// The fine-detail role: one tile in, the model's 1024-px tile out (at 1×, 2× or 4×).
pub fn fine_detail_role() -> Result<Role, InferenceError> {
    upscale_tool_role(FINE_DETAIL_ROLE, "Upscale with fine detail")
}

/// The compression-repair role: one picture in, the same size out.
pub fn repair_role() -> Result<Role, InferenceError> {
    upscale_tool_role(REPAIR_ROLE, "Repair compression")
}

/// The face role: capability `image.restore-face`, one aligned face in.
pub fn face_role() -> Result<Role, InferenceError> {
    let id = RoleId::new(FACE_ROLE).map_err(|e| InferenceError::Setup(e.to_string()))?;
    let capability = CapabilityId::parse(repixel_upscale_burn::FACE_CAPABILITY).map_err(|e| InferenceError::Setup(e.to_string()))?;
    Ok(Role { id, label: "Restore faces".to_owned(), capability, inputs: vec![InputRole::Source] })
}

/// RePixel's Candle, Burn and diffusion runners, found by engine and model id.
fn engines() -> EngineRegistry {
    let mut registry = EngineRegistry::new();
    for runner in repixel_upscale_candle::runners().into_iter().chain(repixel_upscale_burn::runners()).chain(repixel_upscale_diffusion::runners()) {
        registry.register_arc(runner);
    }
    registry
}

/// The provider factory: everything the shared layer builds in, plus RePixel's runners.
fn factory() -> ProviderFactory {
    let mut factory = ProviderFactory::standard();
    factory.register_engines(engines());
    factory
}

/// RePixel's handle on the shared AI client.
pub struct Inference {
    app: AppId,
    client: AiClient,
    upscale: Role,
    photo: Role,
    photo_fast: Role,
    web_photo: Role,
    art: Role,
    text: Role,
    repair: Role,
    faces: Role,
    fine_detail: Role,
    /// The shared store file, for installs.
    store: PathBuf,
    /// Where installed weights go.
    models: PathBuf,
}

impl Inference {
    /// The usual setup: the shared store at its standard per-OS location (shared with the other Craft apps and
    /// the launcher), keys from the standard secret chain, installed models in the shared models folder. Touches
    /// no network.
    pub fn standard() -> Result<Self, InferenceError> {
        let app = AppId::new(APP_ID).map_err(|e| InferenceError::Setup(e.to_string()))?;
        let store = craft_ai_native::paths::store_path().ok_or_else(|| InferenceError::Setup("this system reports no settings folder".to_owned()))?;
        let models =
            craft_ai_native::paths::suggested_models_dir().ok_or_else(|| InferenceError::Setup("this system reports no settings folder".to_owned()))?;
        let client = AiClient::standard(app.clone()).map_err(|e| InferenceError::Setup(e.to_string()))?.with_factory(factory());
        Ok(Inference {
            app,
            client,
            upscale: upscale_role()?,
            photo: photo_role()?,
            photo_fast: photo_fast_role()?,
            web_photo: web_photo_role()?,
            art: art_role()?,
            text: text_role()?,
            repair: repair_role()?,
            faces: face_role()?,
            fine_detail: fine_detail_role()?,
            store,
            models,
        })
    }

    /// Where [`Inference::with_store`] keeps installed models for the store file at `store`: a `models` folder beside
    /// it. A download's files found there, whole and correct, are installed without being fetched again.
    pub fn models_dir_for_store(store: &std::path::Path) -> PathBuf {
        models_beside(store)
    }

    /// A client over the shared store file at `store`, with secrets read only from the environment and installed
    /// models in `models` beside it: for tests, the CLI's `--ai-store` and isolated sessions.
    pub fn with_store(store: impl Into<PathBuf>) -> Result<Self, InferenceError> {
        let app = AppId::new(APP_ID).map_err(|e| InferenceError::Setup(e.to_string()))?;
        let store = store.into();
        let models = models_beside(&store);
        let client = AiClient::new(app.clone(), SharedStore::new(&store), Arc::new(EnvStore::new())).with_factory(factory());
        Ok(Inference {
            app,
            client,
            upscale: upscale_role()?,
            photo: photo_role()?,
            photo_fast: photo_fast_role()?,
            web_photo: web_photo_role()?,
            art: art_role()?,
            text: text_role()?,
            repair: repair_role()?,
            faces: face_role()?,
            fine_detail: fine_detail_role()?,
            store,
            models,
        })
    }

    /// The role of `model`.
    pub fn role(&self, model: UpscaleModel) -> &Role {
        match model {
            UpscaleModel::General => &self.upscale,
            UpscaleModel::Photo => &self.photo,
            UpscaleModel::PhotoFast => &self.photo_fast,
            UpscaleModel::WebPhoto => &self.web_photo,
            UpscaleModel::Art => &self.art,
            UpscaleModel::Text => &self.text,
            UpscaleModel::FineDetail => &self.fine_detail,
        }
    }

    /// Whether `model` can run now, as the shared client resolves its tool. Fine detail is unavailable where this
    /// computer does not meet its requirements, whatever the shared store holds ([`room`]).
    pub fn status(&self, model: UpscaleModel) -> UpscaleStatus {
        if let Some(reason) = refused_here(model, &self.models) {
            return UpscaleStatus::Unavailable { reason };
        }
        match self.client.status(self.role(model)) {
            RoleStatus::Ready(ready) => UpscaleStatus::Ready { connection: model_name(ready.connection_label), model: model_name(ready.model_label) },
            RoleStatus::Unavailable { reason } => UpscaleStatus::Unavailable { reason },
        }
    }

    /// Whether compression can be repaired now, as the shared client resolves its tool.
    pub fn repair_status(&self) -> UpscaleStatus {
        match self.client.status(&self.repair) {
            RoleStatus::Ready(ready) => UpscaleStatus::Ready { connection: model_name(ready.connection_label), model: model_name(ready.model_label) },
            RoleStatus::Unavailable { reason } => UpscaleStatus::Unavailable { reason },
        }
    }

    /// How the repair model's tiles are cut: blended, as the other RealPLKSR models.
    pub fn repair_tiling(&self) -> Tiling {
        Tiling { context: repixel_upscale_burn::WEB_PHOTO_OVERLAP, max_pixels: repixel_upscale_burn::WEB_PHOTO_MAX_PIXELS, blends: true }
    }

    /// Starts one tile of compression repair (`w × h` RGB8 in, the same size out) as a job of the shared client.
    pub fn start_repair_tile(&self, rgb: Vec<u8>, w: u32, h: u32) -> Result<TileJob, InferenceError> {
        if u64::from(w) * u64::from(h) > self.repair_tiling().max_pixels {
            return Err(InferenceError::Run("the tile is larger than the model takes".to_owned()));
        }
        let png = tile::encode_rgb(rgb, w, h).map_err(InferenceError::Run)?;
        let payload = Payload::inline("image/png", png).map_err(|e| InferenceError::Run(e.to_string()))?;
        let request = Request::new(self.repair.capability.clone()).with_input(InputRole::Source, payload);
        let plan = self.client.plan(&self.repair, request).map_err(|e| InferenceError::Run(e.to_string()))?;
        let job = self.client.start(&plan, &ConsentLedger::default()).map_err(|e| InferenceError::Run(e.to_string()))?;
        Ok(TileJob::new(job))
    }

    /// Installs the compression-repair model from its published file (checked against it): kept in the models folder,
    /// checked by loading it on the graphics card, and registered for its own tool.
    pub fn install_repair(&self, file: &Path) -> Result<Downloaded, InferenceError> {
        let install = |e: String| InferenceError::Install(e);
        let published = download::files(Downloadable::Repair)?.into_iter().next().ok_or_else(|| install("the repair tool lists no file".to_owned()))?;
        download::check(file, &published)?;
        if !repixel_upscale_burn::graphics_card_answers() {
            return Err(install("compression repair needs a graphics card, and none answered".to_owned()));
        }
        let folder = self.models.join(WEIGHTS_FOLDER);
        std::fs::create_dir_all(&folder).map_err(|e| install(format!("the models folder could not be made: {}", e.kind())))?;
        let weights = std::path::absolute(folder.join(REPAIR_FILE)).map_err(|e| install(e.kind().to_string()))?;
        if std::path::absolute(file).ok().as_deref() != Some(weights.as_path()) {
            let partial = weights.with_extension("safetensors.partial");
            std::fs::copy(file, &partial).map_err(|e| install(format!("the model could not be copied: {}", e.kind())))?;
            std::fs::rename(&partial, &weights).map_err(|e| install(format!("the model could not be put in place: {}", e.kind())))?;
        }
        let loaded = repixel_upscale_burn::LoadedBurn::load_as(&weights, repixel_upscale_burn::Kind::RealPlksr).map_err(|e| install(e.to_string()))?;
        if loaded.scale() != 1 {
            return Err(install("this RealPLKSR model enlarges; compression repair keeps the size".to_owned()));
        }
        let feature = repair_feature().map_err(install)?;
        let enabled = self.register(&self.repair, &feature, repixel_upscale_burn::ENGINE, &weights).map_err(install)?;
        Ok(Downloaded { model: REPAIR_LABEL.to_owned(), bound: enabled.bound })
    }

    /// Whether the fine-detail model can run now: [`Inference::status`] for it.
    pub fn fine_detail_status(&self) -> UpscaleStatus {
        self.status(UpscaleModel::FineDetail)
    }

    /// Installs the fine-detail model from a copy of the publisher's transformer file at `transformer`, with its
    /// configuration and VAE beside it under RePixel's names (`repixel_upscale_diffusion::CONFIG_FILE`, `VAE_FILE`).
    /// Each file is checked against the pinned one; the transformer is converted to RePixel's 8-bit file in the models
    /// folder, which is checked in turn, loaded once on the graphics card and registered for its own tool. A copy
    /// outside the models folder is left where it is; RePixel's own downloaded copy is deleted once converted.
    pub fn install_fine_detail(&self, transformer: &Path) -> Result<Downloaded, InferenceError> {
        self.install_fine_detail_from(transformer, false)
    }

    /// [`Inference::install_fine_detail`]; `checked`: the files were checked as they were downloaded.
    pub(crate) fn install_fine_detail_from(&self, transformer: &Path, checked: bool) -> Result<Downloaded, InferenceError> {
        use repixel_upscale_diffusion::{QUANTIZED_FILE, TRANSFORMER_FILE};
        let install = |e: String| InferenceError::Install(e);
        let folder = self.models.join(WEIGHTS_FOLDER);
        std::fs::create_dir_all(&folder).map_err(|e| install(format!("the models folder could not be made: {}", e.kind())))?;
        let q8 = std::path::absolute(folder.join(QUANTIZED_FILE)).map_err(|e| install(e.kind().to_string()))?;
        let converted = download::check(&q8, &feature::fine_detail_q8_file()).is_ok();
        let writes = if converted { 0 } else { FINE_DETAIL_Q8_BYTES };
        room::fine_detail_fits(&room::Computer::this_one(Some(&self.models)), room::free_disk(&folder), writes).map_err(install)?;
        if !repixel_upscale_diffusion::graphics_card_answers() {
            let card = if cfg!(target_os = "macos") { "a Mac's graphics card" } else { "a graphics card" };
            return Err(install(format!("Fine detail needs {card}, and none answered")));
        }
        let published = download::files(Downloadable::Upscaler(UpscaleModel::FineDetail))?;
        for file in published.iter().filter(|f| f.filename != TRANSFORMER_FILE) {
            let from = transformer.with_file_name(&file.filename);
            let to = folder.join(&file.filename);
            if !checked {
                download::check(&from, file)?;
            }
            if std::path::absolute(&from).ok().as_deref() != std::path::absolute(&to).ok().as_deref() {
                let partial = to.with_extension("partial");
                std::fs::copy(&from, &partial).map_err(|e| install(format!("{} could not be copied: {}", file.filename, e.kind())))?;
                std::fs::rename(&partial, &to).map_err(|e| install(format!("{} could not be put in place: {}", file.filename, e.kind())))?;
            }
        }
        if !converted {
            if !checked {
                let publisher = published.iter().find(|f| f.filename == TRANSFORMER_FILE).ok_or_else(|| install("the tool lists no transformer".to_owned()))?;
                download::check(transformer, publisher)?;
            }
            let partial = q8.with_extension("safetensors.partial");
            repixel_upscale_diffusion::quantize_transformer(transformer, &partial).map_err(|e| install(e.to_string()))?;
            if let Err(e) = download::check(&partial, &feature::fine_detail_q8_file()) {
                let _ = std::fs::remove_file(&partial);
                return Err(install(format!("the 8-bit file did not come out as this model's always does, so nothing was installed ({e})")));
            }
            std::fs::rename(&partial, &q8).map_err(|e| install(format!("the 8-bit file could not be put in place: {}", e.kind())))?;
        }
        drop(repixel_upscale_diffusion::LoadedDiffusion::load(&q8).map_err(|e| install(e.to_string()))?);
        // Only RePixel's own downloaded copy goes; a file the person pointed at stays theirs.
        let own = std::path::absolute(folder.join(TRANSFORMER_FILE)).ok();
        if own.is_some() && std::path::absolute(transformer).ok() == own && transformer.is_file() {
            std::fs::remove_file(transformer).map_err(|e| install(format!("the 7.9 GB original could not be deleted: {}", e.kind())))?;
        }
        let feature = fine_detail_feature().map_err(install)?;
        let desk_client = AiClient::new(self.app.clone(), SharedStore::new(&self.store), Arc::new(EnvStore::new()));
        let desk = ToolDesk::new(desk_client, SharedStore::new(&self.store), None);
        let enabled = desk.enable_native_with(&feature, repixel_upscale_diffusion::ENGINE, &q8).map_err(|e| install(e.to_string()))?;
        Ok(Downloaded { model: FINE_DETAIL_LABEL.to_owned(), bound: enabled.bound })
    }

    /// Whether faces can be restored now, as the shared client resolves the face tool.
    pub fn face_status(&self) -> UpscaleStatus {
        match self.client.status(&self.faces) {
            RoleStatus::Ready(ready) => UpscaleStatus::Ready { connection: model_name(ready.connection_label), model: model_name(ready.model_label) },
            RoleStatus::Unavailable { reason } => UpscaleStatus::Unavailable { reason },
        }
    }

    /// Starts restoring one aligned face — [`FACE_SIDE`] square RGB8 pixels — as a job of the shared client.
    pub fn start_face(&self, rgb: Vec<u8>) -> Result<TileJob, InferenceError> {
        let png = tile::encode_rgb(rgb, FACE_SIDE, FACE_SIDE).map_err(InferenceError::Run)?;
        let payload = Payload::inline("image/png", png).map_err(|e| InferenceError::Run(e.to_string()))?;
        let request = Request::new(self.faces.capability.clone()).with_input(InputRole::Source, payload);
        let plan = self.client.plan(&self.faces, request).map_err(|e| InferenceError::Run(e.to_string()))?;
        let job = self.client.start(&plan, &ConsentLedger::default()).map_err(|e| InferenceError::Run(e.to_string()))?;
        Ok(TileJob::new(job))
    }

    /// Where `model` runs on this computer, in a few words ("Metal GPU").
    pub fn devices_for(&self, model: UpscaleModel) -> Option<String> {
        self.devices_of(self.role(model))
    }

    /// Whether the General model's weak-denoise weights sit beside its installed file, so its denoise strength can
    /// change.
    pub fn denoise_available(&self) -> bool {
        [repixel_upscale_burn::ENGINE, repixel_upscale_candle::ENGINE].iter().any(|engine| {
            self.client
                .local_file_for(&self.upscale, engine)
                .ok()
                .flatten()
                .is_some_and(|weights| weights.with_file_name(repixel_upscale_candle::WEAK_DENOISE_WEIGHTS).is_file())
        })
    }

    /// Where the face tool runs on this computer, in a few words ("Metal GPU").
    pub fn face_devices(&self) -> Option<String> {
        self.devices_of(&self.faces)
    }

    /// Where `role`'s chosen route runs.
    fn devices_of(&self, role: &Role) -> Option<String> {
        let route = self.client.local_route_for(role).ok().flatten()?;
        match route.provider.as_str() {
            p if p == repixel_upscale_burn::ENGINE => Some(if cfg!(target_os = "macos") { "Metal GPU" } else { "graphics card" }.to_owned()),
            p if p == repixel_upscale_candle::ENGINE => Some(repixel_upscale_candle::devices_label(&repixel_upscale_candle::devices())),
            p if p == repixel_upscale_diffusion::ENGINE => Some(if cfg!(target_os = "macos") { "Metal GPU" } else { "graphics card" }.to_owned()),
            _ => None,
        }
    }

    /// How tiles of `model` are cut: the context around each (exact for General, the blend overlap for the web-photo
    /// model), the largest tile, and whether tiles are blended (the web-photo model normalises over the whole tile).
    pub fn tiling(&self, model: UpscaleModel) -> Tiling {
        match model {
            // The art model is the same network with half the layers: the General model's context covers it.
            UpscaleModel::General | UpscaleModel::Art => {
                Tiling { context: repixel_upscale_candle::RECEPTIVE_RADIUS, max_pixels: MAX_TILE_PIXELS, blends: false }
            }
            UpscaleModel::WebPhoto | UpscaleModel::Text => {
                Tiling { context: repixel_upscale_burn::WEB_PHOTO_OVERLAP, max_pixels: repixel_upscale_burn::WEB_PHOTO_MAX_PIXELS, blends: true }
            }
            // Its receptive field is far wider than any tile's context: tiles are blended across their overlap.
            // The channel attention sees the whole tile: tiles are blended across their overlap.
            UpscaleModel::Photo => Tiling { context: repixel_upscale_burn::PHOTO_OVERLAP, max_pixels: repixel_upscale_burn::PHOTO_MAX_PIXELS, blends: true },
            // Its receptive field is far wider than any tile's context: tiles are blended across their overlap.
            UpscaleModel::PhotoFast => Tiling { context: repixel_upscale_burn::PHOTO_OVERLAP, max_pixels: repixel_upscale_burn::RRDB_MAX_PIXELS, blends: true },
            // Fixed windows ([`Inference::windows`]), blended; the largest is the 1× window.
            UpscaleModel::FineDetail => Tiling { context: 0, max_pixels: u64::from(FINE_DETAIL_TILE * FINE_DETAIL_TILE), blends: true },
        }
    }

    /// The side, in input pixels, of the fixed windows `model` takes at `scale`, for a model that takes only one tile
    /// size (the fine-detail model's 1024-px output tile, divided by the scale); `None` for the others.
    pub fn windows(&self, model: UpscaleModel, scale: u32) -> Option<u32> {
        (model == UpscaleModel::FineDetail && self.native_scales(model).contains(&scale)).then(|| FINE_DETAIL_TILE / scale)
    }

    /// The scales `model` runs at natively: the fine-detail model's 1×, 2× and 4×, one for every other model.
    pub fn native_scales(&self, model: UpscaleModel) -> Vec<u32> {
        match model {
            UpscaleModel::FineDetail => repixel_upscale_diffusion::SCALES.to_vec(),
            other => vec![self.native_scale(other)],
        }
    }

    /// How many times larger `model` makes a picture.
    pub fn native_scale(&self, model: UpscaleModel) -> u32 {
        match model {
            UpscaleModel::Text => 2,
            // Its largest; [`Inference::native_scales`] lists them all.
            UpscaleModel::FineDetail => 4,
            UpscaleModel::General | UpscaleModel::Photo | UpscaleModel::PhotoFast | UpscaleModel::WebPhoto | UpscaleModel::Art => 4,
        }
    }

    /// The role RePixel asks the client for.
    pub fn upscale_role(&self) -> &Role {
        &self.upscale
    }

    /// The shared client's own answer for the upscale role, for the shared `craft-ai-egui` widgets.
    pub fn role_status(&self) -> RoleStatus {
        self.client.status(&self.upscale)
    }

    /// Whether upscaling can run now, as the shared client resolves it.
    pub fn upscale_status(&self) -> UpscaleStatus {
        match self.role_status() {
            RoleStatus::Ready(ready) => UpscaleStatus::Ready { connection: model_name(ready.connection_label), model: model_name(ready.model_label) },
            RoleStatus::Unavailable { reason } => UpscaleStatus::Unavailable { reason },
        }
    }

    /// Where the General model runs on this computer, in a few words ("Metal GPU", "Metal GPU + CPU").
    pub fn devices_label(&self) -> Option<String> {
        self.devices_for(UpscaleModel::General)
    }

    /// Whether installs make the graphics-card route RePixel's choice: where it was measured (macOS) and a card
    /// answers now. Elsewhere it is registered as a choice but not preferred until it is measured there.
    fn prefers_gpu() -> bool {
        cfg!(target_os = "macos") && repixel_upscale_burn::graphics_card_answers()
    }

    /// How many pixels of real context a tile needs around the part it keeps, so tiles join without seams.
    pub fn tile_context(&self) -> u32 {
        repixel_upscale_candle::RECEPTIVE_RADIUS
    }

    /// Registers `feature`'s `engine` route, reading `weights`, for `role` through the shared tool desk. A choice that
    /// names this route under another model id follows it to the id it has now, so it still resolves: version 0.2.1
    /// and earlier registered the art, text and repair routes under the id of the model whose network they share.
    fn register(&self, role: &Role, feature: &Feature, engine: &str, weights: &Path) -> Result<LocalEnabled, String> {
        // A second client over the same store: the desk takes its client, and this one keeps serving.
        let desk_client = AiClient::new(self.app.clone(), SharedStore::new(&self.store), Arc::new(EnvStore::new()));
        let desk = ToolDesk::new(desk_client, SharedStore::new(&self.store), None);
        let enabled = desk.enable_native_with(feature, engine, weights).map_err(|e| e.to_string())?;
        let store = SharedStore::new(&self.store).load().map_err(|e| e.to_string())?;
        let stale = |b: &Binding| b.role == role.id && b.connection == enabled.connection && b.model != enabled.model;
        if store.defaults.iter().any(stale) {
            desk.choose(role, &enabled.connection, &enabled.model).map_err(|e| e.to_string())?;
        }
        if store.apps.get(&self.app).is_some_and(|app| app.overrides.iter().any(stale)) {
            self.client.bind(role, &enabled.connection, &enabled.model).map_err(|e| e.to_string())?;
        }
        Ok(enabled)
    }

    /// Carries the art, text and compression-repair routes that version 0.2.1 and earlier registered under another
    /// model's id (the General and web-photo models', whose networks they share) over to their own ids, with the same
    /// files, and the tools' choices with them, so the shared request log names the model that runs. Such a route is
    /// told by its engine, the old id and the route's own name; one whose file is gone is left as it is. Writes
    /// nothing when there is nothing to carry over.
    pub fn carry_over_model_ids(&self) -> Result<(), InferenceError> {
        let setup = |e: String| InferenceError::Setup(e);
        let store = SharedStore::new(&self.store).load().map_err(|e| setup(e.to_string()))?;
        let earlier = [
            (&self.art, art_feature(), repixel_upscale_burn::ENGINE, repixel_upscale_burn::MODEL_ID),
            (&self.art, art_feature(), repixel_upscale_candle::ENGINE, repixel_upscale_candle::MODEL_ID),
            (&self.text, text_feature(), repixel_upscale_burn::ENGINE, repixel_upscale_burn::WEB_PHOTO_MODEL_ID),
            (&self.repair, repair_feature(), repixel_upscale_burn::ENGINE, repixel_upscale_burn::WEB_PHOTO_MODEL_ID),
        ];
        for (role, feature, engine, old) in earlier {
            let feature = feature.map_err(setup)?;
            let Some(route) = feature.engine_recipe(engine).and_then(|r| r.native.iter().find(|n| n.provider == engine)) else {
                continue;
            };
            let file = store
                .connections
                .iter()
                .filter(|c| c.provider == engine)
                .flat_map(|c| &c.models)
                .find(|m| m.id.as_str() == old && m.label == route.label)
                .and_then(|m| m.local_file.as_deref())
                .map(PathBuf::from)
                .filter(|f| f.is_file());
            if let Some(file) = file {
                self.register(role, &feature, engine, &file).map_err(setup)?;
            }
        }
        Ok(())
    }

    /// Makes `file` the upscale model: the publisher's `.pth` checkpoint (converted to safetensors in the models
    /// folder, without executing it) or an already converted `.safetensors`. Checks that it is the network before
    /// registering it with the shared client. The role is bound to it only if nothing else was chosen.
    pub fn install_upscaler(&self, file: &Path) -> Result<Installed, InferenceError> {
        let extension = file.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
        if download::files(Downloadable::Repair)?.first().is_some_and(|f| download::check(file, f).is_ok()) {
            return Err(InferenceError::Install(
                "this is the compression-repair model: download it with Compression repair's Download, or `repixel-cli models download compression`".to_owned(),
            ));
        }
        // A file a model's download fetches is that model; any other is told apart by what it holds.
        match download::pinned_upscaler(file) {
            Some(UpscaleModel::WebPhoto) => return self.install_web_photo(file),
            Some(UpscaleModel::Text) => return self.install_text(file),
            Some(UpscaleModel::Photo) => return self.install_photo(file),
            Some(UpscaleModel::PhotoFast) => return self.install_photo_fast(file),
            Some(UpscaleModel::Art) => return self.install_srvgg(UpscaleModel::Art, file),
            Some(UpscaleModel::General) => return self.install_srvgg(UpscaleModel::General, file),
            Some(UpscaleModel::FineDetail) => {
                let done = self.install_fine_detail(file)?;
                let weights = self.models.join(WEIGHTS_FOLDER).join(repixel_upscale_diffusion::QUANTIZED_FILE);
                return Ok(Installed { which: UpscaleModel::FineDetail, model: done.model, weights, bound: done.bound });
            }
            None => {}
        }
        if extension.as_deref() == Some("safetensors") && repixel_upscale_burn::Kind::of_file(file) == Some(repixel_upscale_burn::Kind::Dat) {
            return self.install_photo(file);
        }
        if extension.as_deref() == Some("safetensors") && repixel_upscale_burn::Kind::of_file(file) == Some(repixel_upscale_burn::Kind::RealPlksr) {
            return self.install_web_photo(file);
        }
        self.install_srvgg(UpscaleModel::General, file)
    }

    /// Installs a compact Real-ESRGAN network (the General or the art model) from its checkpoint (converted into the
    /// models folder without executing it) or a converted safetensors file, on both routes.
    fn install_srvgg(&self, which: UpscaleModel, file: &Path) -> Result<Installed, InferenceError> {
        let install = |e: String| InferenceError::Install(e);
        let extension = file.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
        let (weights_file, label, feature) = match which {
            UpscaleModel::Art => (ART_WEIGHTS_FILE, ART_LABEL, art_feature()),
            _ => (WEIGHTS_FILE, repixel_upscale_candle::MODEL_LABEL, upscale_feature()),
        };
        let weights = match extension.as_deref() {
            Some("pth") => {
                let folder = self.models.join(WEIGHTS_FOLDER);
                std::fs::create_dir_all(&folder).map_err(|e| install(format!("the models folder could not be made: {}", e.kind())))?;
                let out = folder.join(weights_file);
                repixel_upscale_candle::pth_to_safetensors(file, &out).map_err(|e| install(e.to_string()))?;
                out
            }
            Some("safetensors") => {
                // The runner refuses anything that is not this network; check now rather than at the first run.
                repixel_upscale_candle::check_weights(file).map_err(|e| install(e.to_string()))?;
                file.to_path_buf()
            }
            _ => return Err(install("choose the model's .pth or .safetensors file".to_owned())),
        };
        let weights = std::path::absolute(&weights).map_err(|e| install(e.kind().to_string()))?;
        if which == UpscaleModel::General {
            self.install_weak_denoise(file, &weights)?;
        }
        let feature = feature.map_err(install)?;
        // Both routes read the same file. The preferred one is registered first, so it is the one bound when the tool
        // had no choice yet.
        let gpu = Inference::prefers_gpu();
        let card = repixel_upscale_burn::graphics_card_answers();
        let mut engines = vec![repixel_upscale_candle::ENGINE];
        if card {
            engines.insert(usize::from(!gpu), repixel_upscale_burn::ENGINE);
        }
        let mut bound = false;
        let mut connections = Vec::new();
        for engine in engines {
            let enabled = self.register(self.role(which), &feature, engine, &weights).map_err(install)?;
            bound |= enabled.bound;
            connections.push((engine, enabled.connection, enabled.model));
        }
        // An earlier install may have left this model on its processor route as the tool's choice. Where the graphics
        // card is preferred, RePixel's own choice moves to it; a model chosen elsewhere is never replaced.
        if gpu {
            let current = self.client.local_route_for(self.role(which)).ok().flatten();
            let ours = |engine: &str| connections.iter().find(|(e, ..)| *e == engine).map(|(_, c, m)| (c.clone(), m.clone()));
            if let (Some(route), Some((cpu, _)), Some((card_connection, model))) =
                (current, ours(repixel_upscale_candle::ENGINE), ours(repixel_upscale_burn::ENGINE))
                && route.connection == cpu
            {
                self.client.bind(self.role(which), &card_connection, &model).map_err(|e| install(e.to_string()))?;
                bound = true;
            }
        }
        Ok(Installed { which, model: label.to_owned(), weights, bound })
    }

    /// Converts the General model's weak-denoise sibling beside its installed `weights` when its published checkpoint
    /// is beside the `source` file or already in the models folder (the download fetches both). Without it the denoise
    /// strength stays at the model as published.
    fn install_weak_denoise(&self, source: &Path, weights: &Path) -> Result<(), InferenceError> {
        let install = |e: String| InferenceError::Install(e);
        let Some(file) = download::files(Downloadable::Upscaler(UpscaleModel::General))?.into_iter().find(|f| f.filename == feature::WEAK_DENOISE_FILE) else {
            return Ok(());
        };
        let candidates = [source.with_file_name(&file.filename), self.models.join(&file.folder).join(&file.filename)];
        let Some(pth) = candidates.into_iter().find(|p| download::check(p, &file).is_ok()) else { return Ok(()) };
        let out = weights.with_file_name(repixel_upscale_candle::WEAK_DENOISE_WEIGHTS);
        repixel_upscale_candle::pth_to_safetensors(&pth, &out).map_err(|e| install(format!("{}: {e}", file.filename)))?;
        Ok(())
    }

    /// Installs the text model from its checkpoint: converted into the models folder (without executing it), checked
    /// by loading it on the graphics card, and registered for its own tool.
    fn install_text(&self, file: &Path) -> Result<Installed, InferenceError> {
        let install = |e: String| InferenceError::Install(e);
        if !repixel_upscale_burn::graphics_card_answers() {
            return Err(install("the text model needs a graphics card, and none answered".to_owned()));
        }
        let folder = self.models.join(WEIGHTS_FOLDER);
        std::fs::create_dir_all(&folder).map_err(|e| install(format!("the models folder could not be made: {}", e.kind())))?;
        let weights = std::path::absolute(folder.join(TEXT_WEIGHTS_FILE)).map_err(|e| install(e.kind().to_string()))?;
        // The converter writes the checkpoint's tensors as they are; the runner checks every name and shape on load.
        repixel_upscale_candle::face_pth_to_safetensors(file, &weights).map_err(|e| install(e.to_string()))?;
        repixel_upscale_burn::LoadedBurn::load_as(&weights, repixel_upscale_burn::Kind::RealPlksr).map_err(|e| install(e.to_string()))?;
        let feature = text_feature().map_err(install)?;
        let enabled = self.register(&self.text, &feature, repixel_upscale_burn::ENGINE, &weights).map_err(install)?;
        Ok(Installed { which: UpscaleModel::Text, model: TEXT_LABEL.to_owned(), weights, bound: enabled.bound })
    }

    /// Installs the faster photo model from its checkpoint: converted into the models folder (without executing it),
    /// checked by loading it on the graphics card, and registered for its own tool.
    fn install_photo_fast(&self, file: &Path) -> Result<Installed, InferenceError> {
        let install = |e: String| InferenceError::Install(e);
        if !repixel_upscale_burn::graphics_card_answers() {
            return Err(install("the photo model needs a graphics card, and none answered".to_owned()));
        }
        let folder = self.models.join(WEIGHTS_FOLDER);
        std::fs::create_dir_all(&folder).map_err(|e| install(format!("the models folder could not be made: {}", e.kind())))?;
        let weights = std::path::absolute(folder.join(feature::PHOTO_FAST_WEIGHTS_FILE)).map_err(|e| install(e.kind().to_string()))?;
        // The converter writes the checkpoint's tensors as they are; the runner checks every name and shape on load.
        repixel_upscale_candle::face_pth_to_safetensors(file, &weights).map_err(|e| install(e.to_string()))?;
        repixel_upscale_burn::LoadedBurn::load_as(&weights, repixel_upscale_burn::Kind::Rrdb).map_err(|e| install(e.to_string()))?;
        let feature = feature::photo_fast_feature().map_err(install)?;
        let desk_client = AiClient::new(self.app.clone(), SharedStore::new(&self.store), Arc::new(EnvStore::new()));
        let desk = ToolDesk::new(desk_client, SharedStore::new(&self.store), None);
        let enabled = desk.enable_native_with(&feature, repixel_upscale_burn::ENGINE, &weights).map_err(|e| install(e.to_string()))?;
        Ok(Installed { which: UpscaleModel::PhotoFast, model: repixel_upscale_burn::RRDB_LABEL.to_owned(), weights, bound: enabled.bound })
    }

    /// Installs a DAT safetensors file as the photo model: checked by loading it on the graphics card, copied into
    /// the shared models folder and registered for its own tool.
    fn install_photo(&self, file: &Path) -> Result<Installed, InferenceError> {
        let install = |e: String| InferenceError::Install(e);
        if !repixel_upscale_burn::graphics_card_answers() {
            return Err(install("the photo model needs a graphics card, and none answered".to_owned()));
        }
        repixel_upscale_burn::LoadedBurn::load_as(file, repixel_upscale_burn::Kind::Dat).map_err(|e| install(e.to_string()))?;
        let folder = self.models.join(WEIGHTS_FOLDER);
        std::fs::create_dir_all(&folder).map_err(|e| install(format!("the models folder could not be made: {}", e.kind())))?;
        let weights = std::path::absolute(folder.join(feature::PHOTO_FILE)).map_err(|e| install(e.kind().to_string()))?;
        if std::path::absolute(file).ok().as_deref() != Some(weights.as_path()) {
            let partial = weights.with_extension("safetensors.partial");
            std::fs::copy(file, &partial).map_err(|e| install(format!("the model could not be copied: {}", e.kind())))?;
            std::fs::rename(&partial, &weights).map_err(|e| install(format!("the model could not be put in place: {}", e.kind())))?;
        }
        let feature = feature::photo_feature().map_err(install)?;
        let desk_client = AiClient::new(self.app.clone(), SharedStore::new(&self.store), Arc::new(EnvStore::new()));
        let desk = ToolDesk::new(desk_client, SharedStore::new(&self.store), None);
        let enabled = desk.enable_native_with(&feature, repixel_upscale_burn::ENGINE, &weights).map_err(|e| install(e.to_string()))?;
        Ok(Installed { which: UpscaleModel::Photo, model: repixel_upscale_burn::PHOTO_LABEL.to_owned(), weights, bound: enabled.bound })
    }

    /// Installs a RealPLKSR safetensors file as the web-photo model: checked by loading it on the graphics card,
    /// copied into the shared models folder (beside the General model) and registered for its own tool.
    fn install_web_photo(&self, file: &Path) -> Result<Installed, InferenceError> {
        let install = |e: String| InferenceError::Install(e);
        if !repixel_upscale_burn::graphics_card_answers() {
            return Err(install("the web-photo model needs a graphics card, and none answered".to_owned()));
        }
        repixel_upscale_burn::LoadedBurn::load_as(file, repixel_upscale_burn::Kind::RealPlksr).map_err(|e| install(e.to_string()))?;
        let folder = self.models.join(WEIGHTS_FOLDER);
        std::fs::create_dir_all(&folder).map_err(|e| install(format!("the models folder could not be made: {}", e.kind())))?;
        let weights = std::path::absolute(folder.join(WEB_PHOTO_FILE)).map_err(|e| install(e.kind().to_string()))?;
        if std::path::absolute(file).ok().as_deref() != Some(weights.as_path()) {
            let partial = weights.with_extension("safetensors.partial");
            std::fs::copy(file, &partial).map_err(|e| install(format!("the model could not be copied: {}", e.kind())))?;
            std::fs::rename(&partial, &weights).map_err(|e| install(format!("the model could not be put in place: {}", e.kind())))?;
        }
        let feature = web_photo_feature().map_err(install)?;
        let desk_client = AiClient::new(self.app.clone(), SharedStore::new(&self.store), Arc::new(EnvStore::new()));
        let desk = ToolDesk::new(desk_client, SharedStore::new(&self.store), None);
        let enabled = desk.enable_native_with(&feature, repixel_upscale_burn::ENGINE, &weights).map_err(|e| install(e.to_string()))?;
        Ok(Installed { which: UpscaleModel::WebPhoto, model: repixel_upscale_burn::WEB_PHOTO_LABEL.to_owned(), weights, bound: enabled.bound })
    }

    /// Starts one tile — `w × h` RGB8 pixels — as a job of the shared client. The tile must be at most
    /// [`MAX_TILE_PIXELS`]; poll the returned job until it is done.
    pub fn start_tile(&self, rgb: Vec<u8>, w: u32, h: u32) -> Result<TileJob, InferenceError> {
        self.start_tile_for(UpscaleModel::General, rgb, w, h)
    }

    /// Starts one tile of `model`, as [`Inference::start_tile`] does for the General model.
    pub fn start_tile_for(&self, model: UpscaleModel, rgb: Vec<u8>, w: u32, h: u32) -> Result<TileJob, InferenceError> {
        self.start_tile_with(model, rgb, w, h, None, None)
    }

    /// Starts one tile of `model` with the General model's denoise strength `denoise` (0 to 1; `None` or another
    /// model: as published) and the fine-detail model's strength `creativity` (0 to 8; `None`: its default).
    pub fn start_tile_with(
        &self,
        model: UpscaleModel,
        rgb: Vec<u8>,
        w: u32,
        h: u32,
        denoise: Option<f32>,
        creativity: Option<u32>,
    ) -> Result<TileJob, InferenceError> {
        if let Some(reason) = refused_here(model, &self.models) {
            return Err(InferenceError::Run(reason));
        }
        if u64::from(w) * u64::from(h) > self.tiling(model).max_pixels {
            return Err(InferenceError::Run("the tile is larger than the model takes".to_owned()));
        }
        let role = self.role(model);
        let png = tile::encode_rgb(rgb, w, h).map_err(InferenceError::Run)?;
        let payload = Payload::inline("image/png", png).map_err(|e| InferenceError::Run(e.to_string()))?;
        let mut request = Request::new(role.capability.clone()).with_input(InputRole::Source, payload);
        if let Some(strength) = denoise.filter(|_| model == UpscaleModel::General) {
            request = request.with_param(repixel_upscale_candle::DENOISE_PARAM, serde_json::json!(f64::from(strength.clamp(0.0, 1.0))));
        }
        if let Some(level) = creativity.filter(|_| model == UpscaleModel::FineDetail) {
            request = request.with_param(repixel_upscale_diffusion::CREATIVITY_PARAM, serde_json::json!(level));
        }
        let plan = self.client.plan(role, request).map_err(|e| InferenceError::Run(e.to_string()))?;
        // A local model sends nothing anywhere; the default ledger is enough for it (a remote route would need the
        // person's agreement, which this adapter never assumes).
        let job = self.client.start(&plan, &ConsentLedger::default()).map_err(|e| InferenceError::Run(e.to_string()))?;
        Ok(TileJob::new(job))
    }
}

/// Why `model` cannot run on this computer whatever is installed: Fine detail where this computer does not meet its
/// requirements ([`room`]), with what was accepted in the models folder `models`.
fn refused_here(model: UpscaleModel, models: &Path) -> Option<String> {
    if model == UpscaleModel::FineDetail { room::fine_detail_offered(&room::Computer::this_one(Some(models))).err() } else { None }
}

/// A route's label as people see the model: its name without where it runs (", graphics card", ", processor"),
/// which the shared store's route labels (and a local connection's label, the same) carry and RePixel reports apart,
/// as the devices a model runs on.
fn model_name(label: String) -> String {
    match label.strip_suffix(", graphics card").or_else(|| label.strip_suffix(", processor")) {
        Some(name) => name.to_owned(),
        None => label,
    }
}

/// The `models` folder beside the store file at `store`.
fn models_beside(store: &std::path::Path) -> PathBuf {
    store.parent().map_or_else(|| PathBuf::from("models"), |p| p.join("models"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_role_asks_for_the_well_known_upscale_capability() {
        let role = upscale_role().unwrap();
        assert_eq!(role.capability.to_string(), UPSCALE_CAPABILITY);
        assert_eq!(role.inputs, vec![InputRole::Source]);
    }

    /// With an empty shared store nothing is bound: the client must say the role cannot run, never report it
    /// ready.
    #[test]
    fn an_empty_store_reports_upscaling_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let inference = Inference::with_store(dir.path().join("connections.json")).unwrap();
        match inference.upscale_status() {
            UpscaleStatus::Unavailable { reason } => assert!(!reason.is_empty()),
            ready => panic!("nothing is installed, got {ready:?}"),
        }
    }

    /// Each tool's routes name a model of that tool alone, so the shared request log names the model that ran, and a
    /// runner answers for every route (without one a route fails only when its model first runs).
    #[test]
    fn every_route_names_its_own_tools_model_and_a_runner_answers_for_it() {
        let registry = engines();
        let tools = [
            upscale_feature(),
            feature::photo_feature(),
            feature::photo_fast_feature(),
            web_photo_feature(),
            art_feature(),
            text_feature(),
            repair_feature(),
            fine_detail_feature(),
            face_feature(),
        ];
        let mut tool_of = std::collections::HashMap::new();
        for tool in tools {
            let tool = tool.unwrap();
            for route in tool.locals.iter().flat_map(|recipe| &recipe.native) {
                assert!(registry.find(&route.provider, &route.model).is_some(), "no {} runner for {}'s {}", route.provider, tool.id, route.model);
                let first = tool_of.entry(route.model.clone()).or_insert_with(|| tool.id.clone());
                assert_eq!(*first, tool.id, "{first} and {} would both be logged as {}", tool.id, route.model);
            }
        }
    }

    #[test]
    fn files_that_are_not_the_model_are_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let inference = Inference::with_store(dir.path().join("connections.json")).unwrap();
        let junk = dir.path().join("junk.pth");
        std::fs::write(&junk, b"not a checkpoint").unwrap();
        assert!(inference.install_upscaler(&junk).is_err());
        assert!(inference.install_upscaler(&dir.path().join("model.onnx")).is_err());
        assert!(matches!(inference.upscale_status(), UpscaleStatus::Unavailable { .. }), "nothing was registered");
    }
}
