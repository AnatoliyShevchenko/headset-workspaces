//! Quest 3 client (TZ §7). M2 step 1: OpenXR session + one quad layer
//! backed by an Android Surface (`XR_KHR_android_surface_swapchain`) with
//! a test pattern drawn straight into it. Next: MediaCodec decodes into
//! that same Surface.

#[cfg(target_os = "android")]
mod app;
#[cfg(target_os = "android")]
mod arc;
#[cfg(target_os = "android")]
mod config;
#[cfg(target_os = "android")]
mod controls;
#[cfg(target_os = "android")]
mod video;
