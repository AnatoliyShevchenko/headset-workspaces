//! Quest 3 client (TZ §7): OpenXR session, one Surface-backed layer per VR
//! monitor that MediaCodec decodes into, and a control panel under them.

#[cfg(target_os = "android")]
mod app;
#[cfg(target_os = "android")]
mod arc;
#[cfg(target_os = "android")]
mod config;
#[cfg(target_os = "android")]
mod controls;
#[cfg(target_os = "android")]
mod filelog;
#[cfg(target_os = "android")]
mod mic;
#[cfg(target_os = "android")]
mod pairing;
#[cfg(target_os = "android")]
mod panel;
#[cfg(target_os = "android")]
mod passthrough;
#[cfg(target_os = "android")]
mod peripherals;
#[cfg(target_os = "android")]
mod raymouse;
#[cfg(target_os = "android")]
mod scenery;
#[cfg(target_os = "android")]
mod speaker;
#[cfg(target_os = "android")]
mod text;
#[cfg(target_os = "android")]
mod video;
