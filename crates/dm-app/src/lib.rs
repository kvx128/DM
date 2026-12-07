//! The dm desktop app's logic: the download queue behind the window.

#[cfg(target_os = "android")]
mod android;
mod app;
#[cfg(desktop)]
pub mod bridge;
pub mod caps;
pub mod clipboard;
pub mod manager;
pub mod maketorrent;
pub mod i18n;
pub mod natpmp;
#[cfg(desktop)]
pub mod remote;
pub mod rss;
pub mod schedule;
pub mod secret;
pub mod torrents;

pub use app::run;
