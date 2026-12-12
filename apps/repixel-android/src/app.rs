//! The phone screen: a gallery of the phone's pictures, and one photo at a time with its model, size, Enhance, the
//! comparison and Save. Every change goes through the engine's commands; the screen keeps only what it shows.

use crate::gallery::{self, Photo};
use crate::platform::{PhotoAccess, Platform};
use crate::preview::{Key, Loaded, Loader};
use crate::tr::Tr;
use egui::{Align, Button, Context, Image, Layout, ProgressBar, RichText, ScrollArea, Sense, TextStyle, TextureHandle, TextureOptions, Ui, vec2};
use repixel_core::{ExportSpec, ImageId, JobId, JobState, PhotoVersion, ScaleRequest, UpscaleModel};
use repixel_engine::{Availability, Command, DownloadModel, Engine, FileTerms, Outcome, Services};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;

/// The models offered on a phone, in order. Fine detail is left out: it is an 8 GB download that needs 16 GB of
/// memory. "Photo" runs its faster version (Real-ESRGAN x4plus) on a phone; see `MobileApp::new`.
pub const MODELS: [UpscaleModel; 5] = [UpscaleModel::General, UpscaleModel::Photo, UpscaleModel::WebPhoto, UpscaleModel::Art, UpscaleModel::Text];

/// The enlargements offered.
const FACTORS: [u32; 2] = [2, 4];

/// The most pictures the gallery lists.
const GALLERY_LIMIT: usize = 600;

/// The edge of a gallery cell, in points, before it stretches to fill the row: three or four across a phone, more on
/// a tablet.
const CELL: f32 = 112.0;

/// The width of the controls panel beside the photo on a wide screen, in points.
const SIDE_COLUMN: f32 = 360.0;

/// The narrowest screen, in points, that shows the photo beside its controls: a tablet, an unfolded Fold, or a phone
/// on its side.
const WIDE: f32 = 700.0;

/// Whether a screen of `size` shows the photo beside its controls rather than above them.
pub fn is_wide(size: egui::Vec2) -> bool {
    size.x >= WIDE && size.x > size.y * 0.9
}

/// How long the same link is not opened again (see `MobileApp::open_link`).
const LINK_ECHO: std::time::Duration = std::time::Duration::from_secs(30);

/// Room kept free at the top for Android's status bar, which the app's window lies under.
const STATUS_BAR: f32 = 28.0;

/// What a model is for, as the README's table says it.
fn blurb(model: UpscaleModel) -> &'static str {
    match model {
        UpscaleModel::General => "Slightly soft photos; small and fast",
        UpscaleModel::Photo | UpscaleModel::PhotoFast => "Fur, foliage and landscapes; noisy or compressed photos",
        UpscaleModel::WebPhoto => "Downscaled, recompressed images from the web",
        UpscaleModel::Art => "Drawings, anime and cartoons",
        UpscaleModel::Text => "Screenshots and scans",
        UpscaleModel::FineDetail => "Generative: draws new detail",
    }
}

enum Thumb {
    Loading,
    Ready(TextureHandle),
    Failed,
}

/// The photo being worked on.
struct Open {
    id: ImageId,
    name: String,
    path: PathBuf,
    source: Option<TextureHandle>,
    source_error: Option<String>,
    /// The enhancement whose result was asked of the loader.
    result_asked: Option<JobId>,
    /// That result, shrunk for the screen.
    result: Option<TextureHandle>,
    show_result: bool,
    enhance: Option<JobId>,
    export: Option<JobId>,
}

/// A download waiting for the person to accept its terms.
struct Terms {
    model: UpscaleModel,
    files: Vec<FileTerms>,
    bytes: u64,
}

/// Model files being fetched by the platform before the engine installs them.
struct Fetching {
    model: UpscaleModel,
    done: Arc<AtomicU64>,
    total: u64,
    finished: Receiver<Result<(), String>>,
}

/// The whole app's screen.
pub struct MobileApp {
    engine: Engine,
    platform: Arc<dyn Platform>,
    tr: Tr,
    loader: Loader,
    access: PhotoAccess,
    photos: Option<Vec<Photo>>,
    thumbs: HashMap<PathBuf, Thumb>,
    open: Option<Open>,
    models: BTreeMap<UpscaleModel, Availability>,
    terms: Option<Terms>,
    downloads: Vec<JobId>,
    notice: Option<String>,
    frames: u64,
    /// The last link opened, and when.
    last_link: Option<(String, std::time::Instant)>,
    fetching: Option<Fetching>,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

impl MobileApp {
    /// The app over an engine with `services`, drawing on `ctx`, on `platform`.
    pub fn new(ctx: &Context, services: Services, platform: Arc<dyn Platform>) -> Self {
        touch_style(ctx);
        let mut engine = Engine::new(services);
        let repaint = ctx.clone();
        engine.set_waker(Arc::new(move || repaint.request_repaint()));
        let repaint_ctx = ctx.clone();
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(move || repaint_ctx.request_repaint());
        let loader = Loader::new(repaint.clone());
        let mut app = MobileApp {
            access: platform.photo_access(),
            engine,
            platform,
            tr: Tr::english(),
            loader,
            photos: None,
            thumbs: HashMap::new(),
            open: None,
            models: BTreeMap::new(),
            terms: None,
            downloads: Vec::new(),
            notice: None,
            frames: 0,
            last_link: None,
            fetching: None,
            repaint,
        };
        // A phone runs Photo's faster version: the transformer takes several times longer and more memory.
        app.run(Command::ModelsSetPhotoVersion { version: PhotoVersion::Faster });
        app.refresh_models();
        app
    }

    /// The engine, for automation and tests.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Draws one frame.
    pub fn ui(&mut self, ui: &mut Ui) {
        self.frames += 1;
        self.take_news(ui.ctx());
        ui.add_space(STATUS_BAR);
        if self.open.is_some() {
            self.photo_screen(ui);
        } else {
            self.gallery_screen(ui);
        }
        // Android can bring the app back (unlocking, returning from Settings) without asking for a frame; a slow tick
        // makes sure the screen is drawn and photo access is checked again.
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
    }

    /// Runs `command`, showing its error, if any, as the notice. Returns its outcome.
    fn run(&mut self, command: Command) -> Option<Outcome> {
        match self.engine.execute(command) {
            Ok(outcome) => Some(outcome),
            Err(e) => {
                self.notice = Some(e.to_string());
                None
            }
        }
    }

    fn refresh_models(&mut self) {
        if let Some(Outcome::ModelsStatus { models, .. }) = self.run(Command::ModelsStatus) {
            self.models = models;
        }
    }

    /// The model the open photo runs (Photo resolves to its version).
    fn current_model(&self) -> UpscaleModel {
        let state = self.engine.state();
        state.current().model.resolve(state.photo_version)
    }

    // ----- news from the engine and the loader -------------------------------------------------------------------

    fn take_news(&mut self, ctx: &Context) {
        self.engine.poll();
        for loaded in self.loader.finished() {
            self.take_loaded(ctx, loaded);
        }
        self.follow_fetching();
        self.follow_downloads();
        self.follow_photo_jobs();
        // Access is asked again now and then: the person may come back from the settings page having allowed it.
        if self.access == PhotoAccess::Denied && self.frames.is_multiple_of(2) {
            self.access = self.platform.photo_access();
            if self.access == PhotoAccess::Granted {
                self.photos = None;
            }
        }
    }

    fn take_loaded(&mut self, ctx: &Context, loaded: Loaded) {
        match loaded.key {
            Key::Thumb(path) => {
                let thumb = match loaded.image {
                    Ok(image) => Thumb::Ready(ctx.load_texture(path.to_string_lossy(), image, TextureOptions::LINEAR)),
                    Err(e) => {
                        log::warn!("no thumbnail: {e}");
                        Thumb::Failed
                    }
                };
                self.thumbs.insert(path, thumb);
            }
            Key::Source(path) => {
                let Some(open) = self.open.as_mut().filter(|o| o.path == path) else { return };
                match loaded.image {
                    Ok(image) => open.source = Some(ctx.load_texture("source", image, TextureOptions::LINEAR)),
                    Err(e) => open.source_error = Some(e),
                }
            }
            Key::Result(job) => {
                let Some(open) = self.open.as_mut() else { return };
                if open.result_asked.map(JobId::get) != Some(job) {
                    return;
                }
                match loaded.image {
                    Ok(image) => {
                        open.result = Some(ctx.load_texture("result", image, TextureOptions::LINEAR));
                        open.show_result = true;
                    }
                    Err(e) => self.notice = Some(e),
                }
            }
        }
    }

    fn follow_downloads(&mut self) {
        let mut finished = false;
        let mut notices = Vec::new();
        self.downloads.retain(|id| match self.engine.state().job(*id).map(|j| (&j.state, j.name.clone())) {
            Some((JobState::Finished, name)) => {
                finished = true;
                notices.push(format!("{} {name}", self.tr.t("Installed")));
                false
            }
            Some((JobState::Failed { message }, _)) => {
                finished = true;
                notices.push(message.clone());
                false
            }
            Some((JobState::Cancelled, _)) | None => {
                finished = true;
                false
            }
            Some(_) => true,
        });
        if let Some(n) = notices.pop() {
            self.notice = Some(n);
        }
        if finished {
            self.refresh_models();
        }
    }

    fn follow_photo_jobs(&mut self) {
        let Some(open) = self.open.as_ref() else { return };
        let (id, enhance, export, asked) = (open.id, open.enhance, open.export, open.result_asked);
        if let Some((job, state)) = enhance.and_then(|j| self.engine.state().job(j)).map(|j| (j.id, j.state.clone())) {
            match state {
                JobState::Finished if asked != Some(job) => {
                    if let Some(result) = self.engine.result(id) {
                        self.loader.result(job.get(), result);
                    }
                    if let Some(open) = self.open.as_mut() {
                        open.result_asked = Some(job);
                    }
                }
                JobState::Failed { message } => {
                    self.notice = Some(message);
                    self.clear_enhance();
                }
                JobState::Cancelled => self.clear_enhance(),
                _ => {}
            }
        }
        if let Some(entry) = export.and_then(|j| self.engine.state().job(j)).cloned() {
            match entry.state {
                JobState::Finished => {
                    self.notice = Some(match entry.output {
                        Some(name) => self.publish(&name),
                        None => self.tr.t("Saved"),
                    });
                    self.clear_export();
                }
                JobState::Failed { message } => {
                    self.notice = Some(message);
                    self.clear_export();
                }
                JobState::Cancelled => self.clear_export(),
                _ => {}
            }
        }
    }

    fn clear_enhance(&mut self) {
        if let Some(open) = self.open.as_mut() {
            open.enhance = None;
        }
    }

    fn clear_export(&mut self) {
        if let Some(open) = self.open.as_mut() {
            open.export = None;
        }
    }

    /// Copies the export named `name` from the staging folder to the save folder, and says where it went.
    fn publish(&self, name: &str) -> String {
        let staged = self.platform.staging_folder().join(name);
        let result = gallery::publish(&staged, &self.platform.save_folder());
        // The staged copy is only a step on the way; a leftover one is harmless.
        let _ = std::fs::remove_file(&staged);
        match result {
            Ok(path) => {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                format!("{} Pictures/RePixel/{name}", self.tr.t("Saved to"))
            }
            Err(e) => format!("{} {e}", self.tr.t("Could not save:")),
        }
    }

    // ----- the gallery -------------------------------------------------------------------------------------------

    fn gallery_screen(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("RePixel");
        });
        self.notice_line(ui);
        if self.access == PhotoAccess::Denied {
            ui.add_space(24.0);
            ui.label(self.tr.t("RePixel lists the pictures on this phone so you can pick one to enhance. Allow it to read your photos in the app's settings, under Permissions."));
            ui.add_space(12.0);
            if ui.add(Button::new(self.tr.t("Open settings")).min_size(vec2(ui.available_width(), 48.0))).clicked()
                && let Err(e) = self.platform.open_app_settings()
            {
                self.notice = Some(e);
            }
            return;
        }
        let photos = self.photos.get_or_insert_with(|| gallery::scan(&self.platform.photo_folders(), GALLERY_LIMIT));
        if photos.is_empty() {
            ui.add_space(24.0);
            ui.label(self.tr.t("No pictures found in DCIM, Pictures or Download."));
            if ui.button(self.tr.t("Look again")).clicked() {
                self.photos = None;
            }
            return;
        }
        let photos = photos.clone();
        let width = ui.available_width();
        let columns = ((width / CELL).floor() as usize).max(3);
        let gap = ui.spacing().item_spacing.x;
        let cell = (width - gap * (columns as f32 - 1.0)) / columns as f32;
        let rows = photos.len().div_ceil(columns);
        let mut picked = None;
        ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, cell, rows, |ui, range| {
            for row in range {
                ui.horizontal(|ui| {
                    for photo in photos.iter().skip(row * columns).take(columns) {
                        if self.thumb_cell(ui, photo, cell) {
                            picked = Some(photo.path.clone());
                        }
                    }
                });
            }
        });
        if let Some(path) = picked {
            self.open_photo(path);
        }
    }

    /// One gallery cell; returns whether it was tapped.
    fn thumb_cell(&mut self, ui: &mut Ui, photo: &Photo, cell: f32) -> bool {
        let size = vec2(cell, cell);
        match self.thumbs.get(&photo.path) {
            Some(Thumb::Ready(tex)) => {
                let image = Image::new(tex).fit_to_exact_size(size).maintain_aspect_ratio(false).alt_text(&photo.name).sense(Sense::click());
                ui.add(image).clicked()
            }
            state => {
                if state.is_none() {
                    self.thumbs.insert(photo.path.clone(), Thumb::Loading);
                    self.loader.thumb(photo.path.clone());
                }
                let label = RichText::new(&photo.name).small();
                ui.add_sized(size, Button::new(label).wrap()).clicked()
            }
        }
    }

    fn open_photo(&mut self, path: PathBuf) {
        // One photo at a time: the one before leaves the engine's queue with its result.
        if let Some(open) = self.open.take() {
            self.run(Command::ImageRemove { id: open.id });
        }
        let Some(Outcome::Opened { images, skipped }) = self.run(Command::FileOpen { paths: vec![path.clone()] }) else { return };
        let Some(image) = images.first() else {
            self.notice = Some(skipped.first().map_or_else(|| self.tr.t("This picture could not be opened."), |s| s.reason.clone()));
            return;
        };
        let id = image.id;
        self.run(Command::ImageSelect { id });
        self.notice = None;
        self.loader.source(path.clone());
        self.open = Some(Open {
            id,
            name: image.name.clone(),
            path,
            source: None,
            source_error: None,
            result_asked: None,
            result: None,
            show_result: false,
            enhance: None,
            export: None,
        });
    }

    fn close_photo(&mut self) {
        if let Some(open) = self.open.take() {
            if let Some(job) = open.enhance.filter(|j| self.engine.state().job(*j).is_some_and(|e| !e.state.is_final())) {
                self.run(Command::JobCancel { id: job });
            }
            self.run(Command::ImageRemove { id: open.id });
        }
        self.notice = None;
    }

    // ----- one photo -----------------------------------------------------------------------------------------------

    fn photo_screen(&mut self, ui: &mut Ui) {
        let Some(name) = self.open.as_ref().map(|o| o.name.clone()) else { return };
        ui.horizontal(|ui| {
            if ui.add(Button::new(format!("‹ {}", self.tr.t("Photos"))).min_size(vec2(0.0, 44.0))).clicked() {
                self.close_photo();
            }
            ui.add(egui::Label::new(RichText::new(name).strong()).truncate());
        });
        if self.open.is_none() {
            return;
        }
        // The controls take a panel of their own, beside the photo on a wide screen (a tablet, an unfolded Fold, a
        // phone on its side) and under it on a phone, so they never run off the screen; the photo takes the rest.
        let panel = if is_wide(ui.available_size()) {
            egui::Panel::right("controls").exact_size(SIDE_COLUMN.min(ui.available_width() * 0.4))
        } else {
            egui::Panel::bottom("controls").exact_size(330.0_f32.min(ui.available_height() * 0.55))
        };
        panel.resizable(false).show(ui, |ui| {
            ScrollArea::vertical().id_salt("controls").auto_shrink([false, false]).show(ui, |ui| self.controls(ui));
        });
        egui::CentralPanel::default().show(ui, |ui| {
            let size = ui.available_size();
            self.viewer(ui, size);
        });
    }

    fn viewer(&mut self, ui: &mut Ui, size: egui::Vec2) {
        let Some(open) = self.open.as_ref() else { return };
        let shown = if open.show_result { open.result.as_ref() } else { None }.or(open.source.as_ref());
        ui.allocate_ui_with_layout(size, Layout::centered_and_justified(egui::Direction::TopDown), |ui| match (shown, &open.source_error) {
            (Some(tex), _) => {
                let label = if open.show_result { self.tr.t("Enhanced") } else { self.tr.t("Original") };
                ui.add(Image::new(tex).max_size(size).maintain_aspect_ratio(true).alt_text(label));
            }
            (None, Some(e)) => {
                ui.label(e);
            }
            (None, None) => {
                ui.spinner();
            }
        });
    }

    fn controls(&mut self, ui: &mut Ui) {
        ui.add_space(6.0);
        self.notice_line(ui);
        // A download's terms come first, where they are seen without scrolling.
        self.terms_sheet(ui);
        self.comparison_row(ui);
        self.model_row(ui);
        self.size_row(ui);
        ui.add_space(8.0);
        self.action_row(ui);
    }

    fn notice_line(&mut self, ui: &mut Ui) {
        if let Some(notice) = self.notice.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(notice).strong());
                if ui.small_button(self.tr.t("Dismiss")).clicked() {
                    self.notice = None;
                }
            });
        }
    }

    fn comparison_row(&mut self, ui: &mut Ui) {
        let Some(open) = self.open.as_mut() else { return };
        if open.result.is_none() {
            return;
        }
        ui.horizontal(|ui| {
            if ui.selectable_label(!open.show_result, self.tr.t("Original")).clicked() {
                open.show_result = false;
            }
            if ui.selectable_label(open.show_result, self.tr.t("Enhanced")).clicked() {
                open.show_result = true;
            }
        });
    }

    fn model_row(&mut self, ui: &mut Ui) {
        ui.label(RichText::new(self.tr.t("Model")).text_style(TextStyle::Small));
        let chosen = self.engine.state().current().model;
        let mut pick = None;
        ui.horizontal_wrapped(|ui| {
            for model in MODELS {
                if ui.add(Button::selectable(chosen == model, self.tr.t(model.label())).min_size(vec2(0.0, 40.0))).clicked() {
                    pick = Some(model);
                }
            }
        });
        if let Some(model) = pick {
            self.run(Command::EnhanceSetModel { model });
        }
        let running = self.current_model();
        ui.label(RichText::new(self.tr.t(blurb(running))).weak());
        let downloading = self
            .downloads
            .iter()
            .find_map(|id| self.engine.state().job(*id).filter(|j| j.name.contains(DownloadModel::upscaler(running).label())).map(|j| j.state.fraction()));
        let downloading = downloading
            .or_else(|| self.fetching.as_ref().filter(|f| f.model == running).map(|f| Some(f.done.load(Ordering::Relaxed) as f32 / f.total.max(1) as f32)));
        match (self.models.get(&running), downloading) {
            (_, Some(fraction)) => {
                ui.add(ProgressBar::new(fraction.unwrap_or(0.0)).text(self.tr.t("Downloading the model…")));
            }
            (Some(Availability::Ready { .. }), None) => {}
            (Some(Availability::Unavailable { reason }), None) => {
                // The client's reason when nothing is installed names its internal role; say it plainly instead.
                let reason = if reason.contains("no model is chosen") { self.tr.t("This model is not on this device yet.") } else { reason.clone() };
                ui.label(RichText::new(reason).weak());
                if ui.add(Button::new(self.tr.t("Download model")).min_size(vec2(0.0, 44.0))).clicked() {
                    self.ask_terms(running);
                }
            }
            (None, None) => {
                ui.label(RichText::new(self.tr.t("The AI models could not be set up on this phone.")).weak());
            }
        }
    }

    fn size_row(&mut self, ui: &mut Ui) {
        ui.label(RichText::new(self.tr.t("Size")).text_style(TextStyle::Small));
        let current = self.engine.state().current().scale;
        let mut pick = None;
        ui.horizontal(|ui| {
            for factor in FACTORS {
                let on = matches!(current, ScaleRequest::Factor { factor: f } if f == f64::from(factor));
                if ui.add(Button::selectable(on, format!("{factor}×")).min_size(vec2(64.0, 40.0))).clicked() {
                    pick = Some(factor);
                }
            }
        });
        if let Ok(Outcome::OutputSize { source, target }) = self.engine.execute(Command::EnhanceOutputSize) {
            // No arrow: the bundled fonts have none.
            let to = self.tr.t("to");
            ui.label(RichText::new(format!("{} × {} {to} {} × {}", source.width(), source.height(), target.width(), target.height())).weak());
        }
        if let Some(factor) = pick {
            self.run(Command::EnhanceSetScale { request: ScaleRequest::Factor { factor: f64::from(factor) } });
        }
    }

    fn action_row(&mut self, ui: &mut Ui) {
        let Some(open) = self.open.as_ref() else { return };
        let (id, enhance, export) = (open.id, open.enhance, open.export);
        let full = vec2(ui.available_width(), 52.0);
        let running = enhance.and_then(|j| self.engine.state().job(j)).filter(|j| !j.state.is_final()).cloned();
        if let Some(job) = running {
            let text = match job.seconds_left {
                Some(s) if s >= 1.0 => format!("{} ({} s)", self.tr.t("Enhancing…"), s.round()),
                _ => self.tr.t("Enhancing…"),
            };
            ui.add(ProgressBar::new(job.state.fraction().unwrap_or(0.0)).text(text));
            if ui.add(Button::new(self.tr.t("Stop")).min_size(full)).clicked() {
                self.run(Command::JobCancel { id: job.id });
            }
            return;
        }
        let ready = matches!(self.models.get(&self.current_model()), Some(Availability::Ready { .. }));
        if ui.add_enabled(ready, Button::new(RichText::new(self.tr.t("Enhance")).strong()).min_size(full)).clicked()
            && let Some(Outcome::Started { job }) = self.run(Command::EnhanceRun { id: Some(id), save: None })
            && let Some(open) = self.open.as_mut()
        {
            open.enhance = Some(job.id);
            open.result_asked = None;
            open.result = None;
            open.show_result = false;
            self.notice = None;
        }
        let finished = enhance.and_then(|j| self.engine.state().job(j)).is_some_and(|j| j.state == JobState::Finished);
        if !finished {
            return;
        }
        if export.is_some() {
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spinner();
                ui.label(self.tr.t("Saving…"));
            });
        } else if ui.add(Button::new(self.tr.t("Save to Photos")).min_size(full)).clicked() {
            let folder = self.platform.staging_folder();
            if let Err(e) = std::fs::create_dir_all(&folder) {
                self.notice = Some(format!("{} {e}", self.tr.t("Could not save:")));
                return;
            }
            let spec = ExportSpec::default();
            if let Some(Outcome::Started { job }) = self.run(Command::ExportRun { id: Some(id), spec, folder: Some(folder) })
                && let Some(open) = self.open.as_mut()
            {
                open.export = Some(job.id);
            }
        }
    }

    // ----- model downloads -----------------------------------------------------------------------------------------

    /// Opens `url` in the system's browser, once. Coming back from the browser, Android can hand the tap that left
    /// the app to the screen again; the same link within a short while is that echo, not a new tap.
    fn open_link(&mut self, url: String) {
        let now = std::time::Instant::now();
        if let Some((last, at)) = &self.last_link
            && *last == url
            && now.duration_since(*at) < LINK_ECHO
        {
            return;
        }
        if let Err(e) = self.platform.open_url(&url) {
            self.notice = Some(e);
        }
        self.last_link = Some((url, now));
    }

    /// Downloads `model`, its terms accepted. Where the platform fetches files itself (Android, whose HTTPS check
    /// in the shared client refuses some publishers' certificates), it puts them in the models folder first and the
    /// engine's download then checks and installs them without fetching again.
    fn start_download(&mut self, model: UpscaleModel) {
        let Some(models) = self.platform.models_folder() else {
            self.engine_download(model);
            return;
        };
        let sources = match repixel_inference::download_sources(repixel_inference::Downloadable::Upscaler(model)) {
            Ok(sources) => sources,
            Err(e) => {
                self.notice = Some(e.to_string());
                return;
            }
        };
        let done = Arc::new(AtomicU64::new(0));
        let total = sources.iter().map(|s| s.bytes).sum();
        let (tx, finished) = std::sync::mpsc::channel();
        let (platform, repaint, counter) = (self.platform.clone(), self.repaint.clone(), done.clone());
        let spawned = std::thread::Builder::new().name("repixel-fetch".to_owned()).spawn(move || {
            let result = fetch_all(platform.as_ref(), &models, &sources, &counter, repaint.as_ref());
            let _ = tx.send(result);
            repaint();
        });
        match spawned {
            Ok(_) => self.fetching = Some(Fetching { model, done, total, finished }),
            Err(e) => self.notice = Some(e.to_string()),
        }
    }

    fn engine_download(&mut self, model: UpscaleModel) {
        let command = Command::ModelsDownload { model: DownloadModel::upscaler(model), accept_terms: true, accept_unread_card: false };
        if let Some(Outcome::Started { job }) = self.run(command) {
            self.downloads.push(job.id);
        }
    }

    fn follow_fetching(&mut self) {
        let Some(fetching) = self.fetching.as_ref() else { return };
        let Ok(result) = fetching.finished.try_recv() else { return };
        let model = fetching.model;
        self.fetching = None;
        match result {
            Ok(()) => self.engine_download(model),
            Err(e) => self.notice = Some(e),
        }
    }

    fn ask_terms(&mut self, model: UpscaleModel) {
        if let Some(Outcome::Terms { files, bytes, .. }) = self.run(Command::ModelsTerms { model: DownloadModel::upscaler(model) }) {
            self.terms = Some(Terms { model, files, bytes });
        }
    }

    fn terms_sheet(&mut self, ui: &mut Ui) {
        let Some(terms) = self.terms.as_ref() else { return };
        let mut answer = None;
        let mut open_url = None;
        ui.group(|ui| {
            let mb = terms.bytes.div_ceil(1_000_000);
            ui.label(RichText::new(format!("{} {} ({mb} MB)", self.tr.t("Download"), self.tr.t(terms.model.label()))).strong());
            ui.label(self.tr.t("The model downloads from its publisher, under the licence below. Downloading accepts it."));
            // The buttons come before the details, so they are on screen without scrolling.
            ui.horizontal(|ui| {
                if ui.add(Button::new(self.tr.t("Download")).min_size(vec2(120.0, 44.0))).clicked() {
                    answer = Some(true);
                }
                if ui.add(Button::new(self.tr.t("Cancel")).min_size(vec2(120.0, 44.0))).clicked() {
                    answer = Some(false);
                }
            });
            // Files from one host under one licence (a model and its variant) are listed together.
            let mut shown: Vec<(&str, &str)> = Vec::new();
            for file in &terms.files {
                if shown.contains(&(file.host.as_str(), file.licence.as_str())) {
                    continue;
                }
                shown.push((file.host.as_str(), file.licence.as_str()));
                let names: Vec<&str> = terms.files.iter().filter(|f| f.host == file.host && f.licence == file.licence).map(|f| f.file.as_str()).collect();
                ui.label(RichText::new(format!("{} · {} · {}", names.join(", "), file.host, file.licence)).small());
                // egui opens no links on Android; the system's browser does.
                if let Some(url) = &file.url
                    && ui.link(url).clicked()
                {
                    open_url = Some(url.clone());
                }
                if let Some(note) = &file.note {
                    ui.label(RichText::new(note).small().weak());
                }
            }
        });
        let model = terms.model;
        if let Some(url) = open_url {
            self.open_link(url);
        }
        match answer {
            Some(true) => {
                self.terms = None;
                self.start_download(model);
            }
            Some(false) => self.terms = None,
            None => {}
        }
    }
}

/// Fetches each of `sources` into its folder under `models`, skipping a file already there at its full size, through
/// a `.part` file so a broken fetch never looks whole. `done` counts the bytes over every file.
fn fetch_all(
    platform: &dyn Platform,
    models: &std::path::Path,
    sources: &[repixel_inference::SourceFile],
    done: &AtomicU64,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<(), String> {
    let mut before = 0u64;
    for source in sources {
        let folder = models.join(&source.folder);
        std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
        let dest = folder.join(&source.file);
        if !std::fs::metadata(&dest).is_ok_and(|m| m.len() == source.bytes) {
            let part = folder.join(format!("{}.part", source.file));
            platform.fetch(&source.url, &part, &mut |n| {
                done.store(before + n.min(source.bytes), Ordering::Relaxed);
                repaint();
            })?;
            std::fs::rename(&part, &dest).map_err(|e| e.to_string())?;
        }
        before += source.bytes;
        done.store(before, Ordering::Relaxed);
    }
    Ok(())
}

/// Bigger text and controls for fingers, keeping the theme's colours.
fn touch_style(ctx: &Context) {
    ctx.global_style_mut(|style| {
        for (text_style, font) in style.text_styles.iter_mut() {
            font.size = match text_style {
                TextStyle::Heading => 26.0,
                TextStyle::Small => 13.0,
                _ => 17.0,
            };
        }
        style.spacing.interact_size.y = 40.0;
        style.spacing.button_padding = vec2(14.0, 8.0);
        style.spacing.item_spacing = vec2(8.0, 10.0);
        style.spacing.scroll.bar_width = 6.0;
    });
}
