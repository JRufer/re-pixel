//! The Android entry point, and the few calls into Android's runtime the screen needs (through JNI, on the
//! application's context; no `unsafe` beyond exporting the entry point).

use crate::app::MobileApp;
use crate::platform::{PhotoAccess, Platform};
use jni::objects::{JObject, JValue};
use jni::{Env, JavaVM, jni_sig, jni_str};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use winit::platform::android::activity::AndroidApp;

/// The app's package, as `AndroidManifest.xml` names it.
const PACKAGE: &str = "io.github.juansebsol.repixel";

/// The phone's shared storage for its main user, where the camera, screenshots and downloads are.
const SHARED: &str = "/storage/emulated/0";

/// How much of a download is copied from Java to Rust at a time.
const CHUNK: usize = 64 * 1024;

/// `Intent.FLAG_ACTIVITY_NEW_TASK`: needed to start an activity from the application's context.
const FLAG_ACTIVITY_NEW_TASK: i32 = 0x1000_0000;

/// The permissions that let the app read pictures: Android 13 and later, the partial access of Android 14 and later,
/// and earlier Androids'.
const READ_PERMISSIONS: [&str; 3] =
    ["android.permission.READ_MEDIA_IMAGES", "android.permission.READ_MEDIA_VISUAL_USER_SELECTED", "android.permission.READ_EXTERNAL_STORAGE"];

/// Where NativeActivity starts the app, on its own thread, once the library is loaded.
// SAFETY: `no_mangle` exports `android_main` under its plain name, which android-activity's glue calls; no other
// symbol in the program has that name, and the signature is the one the glue expects.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    android_logger::init_once(android_logger::Config::default().with_max_level(log::LevelFilter::Info).with_tag("repixel"));
    if let Err(e) = start(app) {
        log::error!("{e}");
    }
    // The activity is gone. Android may start a new one in this same process, but winit's event loop can be made
    // only once per process, so that start would fail and leave a blank window. Ending the process here makes
    // Android start the next activity in a fresh one.
    log::info!("RePixel's activity ended; leaving the process");
    std::process::exit(0);
}

fn start(app: AndroidApp) -> Result<(), String> {
    log::info!("RePixel {} starting", env!("CARGO_PKG_VERSION"));
    let internal = app.internal_data_path().ok_or("Android gave the app no data folder")?;
    let external = app.external_data_path().unwrap_or_else(|| internal.clone());
    // Model downloads go through the shared HTTPS client, which checks certificates with Android's own verifier;
    // it needs the app's context first. Without it, everything but downloads still works.
    if let Err(e) = with_context(|env, context| rustls_platform_verifier::android::init_with_env(env, context)) {
        log::error!("model downloads will fail: {e}");
    }
    let store = internal.join("ai").join("store.json");
    let models = repixel_inference::Inference::models_dir_for_store(&store);
    let platform: Arc<dyn Platform> = Arc::new(AndroidPlatform { staging: external.join("staging"), models });
    let inference = match repixel_inference::Inference::with_store(store) {
        Ok(inference) => Some(inference),
        Err(e) => {
            log::error!("{e}");
            None
        }
    };
    let services = repixel_engine::Services::standard(inference);
    let options = eframe::NativeOptions { android_app: Some(app), ..Default::default() };
    eframe::run_native("RePixel", options, Box::new(move |cc| Ok(Box::new(EframeApp { app: MobileApp::new(&cc.egui_ctx, services, platform) }))))
        .map_err(|e| e.to_string())
}

/// eframe's side of the app.
struct EframeApp {
    app: MobileApp,
}

impl eframe::App for EframeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| self.app.ui(ui));
    }
}

/// Android, through its runtime.
struct AndroidPlatform {
    staging: PathBuf,
    models: PathBuf,
}

impl Platform for AndroidPlatform {
    fn photo_access(&self) -> PhotoAccess {
        let granted = with_context(|env, context| {
            for permission in READ_PERMISSIONS {
                let name = env.new_string(permission)?;
                let answer = env.call_method(&context, jni_str!("checkSelfPermission"), jni_sig!("(Ljava/lang/String;)I"), &[JValue::from(&name)])?.i()?;
                // PackageManager.PERMISSION_GRANTED
                if answer == 0 {
                    return Ok(true);
                }
            }
            Ok(false)
        });
        match granted {
            Ok(true) => PhotoAccess::Granted,
            Ok(false) => PhotoAccess::Denied,
            Err(e) => {
                log::error!("could not ask about photo access: {e}");
                PhotoAccess::Denied
            }
        }
    }

    fn open_app_settings(&self) -> Result<(), String> {
        with_context(|env, context| {
            let action = env.new_string("android.settings.APPLICATION_DETAILS_SETTINGS")?;
            let scheme = env.new_string("package")?;
            let package = env.new_string(PACKAGE)?;
            let null = JObject::null();
            let uri = env
                .call_static_method(
                    jni_str!("android/net/Uri"),
                    jni_str!("fromParts"),
                    jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Landroid/net/Uri;"),
                    &[JValue::from(&scheme), JValue::from(&package), JValue::Object(&null)],
                )?
                .l()?;
            let intent = env.new_object(
                jni_str!("android/content/Intent"),
                jni_sig!("(Ljava/lang/String;Landroid/net/Uri;)V"),
                &[JValue::from(&action), JValue::Object(&uri)],
            )?;
            env.call_method(&intent, jni_str!("addFlags"), jni_sig!("(I)Landroid/content/Intent;"), &[JValue::Int(FLAG_ACTIVITY_NEW_TASK)])?;
            env.call_method(&context, jni_str!("startActivity"), jni_sig!("(Landroid/content/Intent;)V"), &[JValue::Object(&intent)])?;
            Ok(())
        })
        .map_err(|e| format!("The settings page did not open: {e}"))
    }

    fn open_url(&self, url: &str) -> Result<(), String> {
        with_context(|env, context| {
            let action = env.new_string("android.intent.action.VIEW")?;
            let text = env.new_string(url)?;
            let uri = env
                .call_static_method(jni_str!("android/net/Uri"), jni_str!("parse"), jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"), &[JValue::from(&text)])?
                .l()?;
            let intent = env.new_object(
                jni_str!("android/content/Intent"),
                jni_sig!("(Ljava/lang/String;Landroid/net/Uri;)V"),
                &[JValue::from(&action), JValue::Object(&uri)],
            )?;
            env.call_method(&intent, jni_str!("addFlags"), jni_sig!("(I)Landroid/content/Intent;"), &[JValue::Int(FLAG_ACTIVITY_NEW_TASK)])?;
            env.call_method(&context, jni_str!("startActivity"), jni_sig!("(Landroid/content/Intent;)V"), &[JValue::Object(&intent)])?;
            Ok(())
        })
        .map_err(|e| format!("No browser opened {url}: {e}"))
    }

    fn photo_folders(&self) -> Vec<PathBuf> {
        let shared = Path::new(SHARED);
        vec![shared.join("DCIM"), shared.join("Pictures"), shared.join("Download")]
    }

    fn models_folder(&self) -> Option<PathBuf> {
        Some(self.models.clone())
    }

    fn fetch(&self, url: &str, dest: &Path, progress: &mut dyn FnMut(u64)) -> Result<(), String> {
        let mut out = std::fs::File::create(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        with_context(|env, _context| {
            let text = env.new_string(url)?;
            let link = env.new_object(jni_str!("java/net/URL"), jni_sig!("(Ljava/lang/String;)V"), &[JValue::from(&text)])?;
            let connection = env.call_method(&link, jni_str!("openConnection"), jni_sig!("()Ljava/net/URLConnection;"), &[])?.l()?;
            let input = env.call_method(&connection, jni_str!("getInputStream"), jni_sig!("()Ljava/io/InputStream;"), &[])?.l()?;
            let chunk = env.new_byte_array(CHUNK)?;
            let mut buf = vec![0i8; CHUNK];
            let mut written = 0u64;
            let result = loop {
                let n = env.call_method(&input, jni_str!("read"), jni_sig!("([B)I"), &[JValue::Object(&chunk)])?.i()?;
                let Ok(n) = usize::try_from(n) else { break Ok(()) };
                let n = n.min(CHUNK);
                chunk.get_region(env, 0, &mut buf[..n])?;
                let bytes: Vec<u8> = buf[..n].iter().map(|b| b.to_ne_bytes()[0]).collect();
                if let Err(e) = std::io::Write::write_all(&mut out, &bytes) {
                    break Err(e);
                }
                written += n as u64;
                progress(written);
            };
            env.call_method(&input, jni_str!("close"), jni_sig!("()V"), &[])?;
            Ok(result)
        })
        .map_err(|e| format!("Could not fetch {url}: {e}"))?
        .map_err(|e| format!("{}: {e}", dest.display()))?;
        out.sync_all().map_err(|e| format!("{}: {e}", dest.display()))
    }

    fn save_folder(&self) -> PathBuf {
        Path::new(SHARED).join("Pictures").join("RePixel")
    }

    fn staging_folder(&self) -> PathBuf {
        self.staging.clone()
    }
}

/// Runs `f` with this thread attached to the Java VM and the application's context (`Application`, from
/// `ActivityThread.currentApplication()`), which serves everything here without the activity's raw pointer.
fn with_context<T>(f: impl FnOnce(&mut Env, JObject) -> jni::errors::Result<T>) -> Result<T, String> {
    let vm = JavaVM::singleton().map_err(|e| e.to_string())?;
    vm.attach_current_thread(|env| -> jni::errors::Result<T> {
        let context = env
            .call_static_method(jni_str!("android/app/ActivityThread"), jni_str!("currentApplication"), jni_sig!("()Landroid/app/Application;"), &[])?
            .l()?;
        f(env, context)
    })
    .map_err(|e| e.to_string())
}
