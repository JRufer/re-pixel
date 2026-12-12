# 2026-12-12 — RePixel on Android (preview)

A first port to Android phones and tablets: `apps/repixel-android`, built into an APK by
`packaging/android/build-apk.sh`.

- **The same engine.** The app runs `repixel-engine` with the shared AI client and its Candle and Burn runners, as
  the desktop app does; every change goes through the engine's commands. Only the screen is new: plain egui on
  Android's `NativeActivity`, with bigger text and controls for touch.
- **What it does:** lists the pictures in `DCIM`, `Pictures` and `Download`, newest first, with thumbnails; opens one;
  picks a model (General, Photo, Web photo, Art, Text) and 2× or 4×; downloads a missing model after showing its
  licence; enhances with progress and Stop; compares Original and Enhanced; saves the result to
  `Pictures/RePixel` without overwriting anything.
- **Tablets and Folds:** on a wide screen (a tablet in landscape, an unfolded Fold, a phone on its side) the photo sits
  beside its controls; on a phone, above them. Turning, folding or resizing keeps the work in progress.
- **Not offered on Android:** Fine detail (an 8 GB model that needs 16 GB of memory), face restoration and the
  adjustments, crop and batch queue. Photo runs its faster version (Real-ESRGAN x4plus).
- **Photo access** is asked for on the app's settings page, which the app opens: the system's permission prompt
  needs the activity itself, which Rust reaches only through raw pointers (`unsafe`).
- **Unsafe:** the crate denies rather than forbids `unsafe_code`, because exporting `android_main` with
  `#[unsafe(no_mangle)]` is the only way NativeActivity finds the app; that item is the only exception.
- **Built and run** on a Linux PC with NDK 25.2 and build-tools 34 (Rust 1.100.0), and installed on a Galaxy Z Fold
  (Android 17), where it starts. Models have not been measured on a phone yet.
