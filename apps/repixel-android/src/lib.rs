//! RePixel for Android phones and tablets.
//!
//! The same engine, models and pipeline as the desktop app, behind a touch-first screen: pick a photo from the
//! phone's gallery, choose a model and a size, enhance it on the phone, compare it with the original and save it to
//! `Pictures/RePixel`. Every change goes through the engine's registered commands, as the desktop interface's do.
//!
//! The screen ([`app::MobileApp`]) and the gallery ([`gallery`]) are plain Rust and egui and build on every system;
//! `android.rs` is the Android entry point (`android_main`) and the few calls into the Android runtime that the
//! screen needs ([`platform::Platform`]).

// The one exception is the exported entry point in `android.rs` (see Cargo.toml's `[lints.rust]`).
#![deny(unsafe_code)]
// No panic path in production code: malformed input reports an error (Craft house rules).
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod app;
pub mod gallery;
pub mod platform;
mod preview;
mod tr;

#[cfg(target_os = "android")]
mod android;
