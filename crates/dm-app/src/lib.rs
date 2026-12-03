//! The dm desktop app's logic: the download queue behind the window.

#[cfg(windows)]
pub mod bridge;
pub mod caps;
pub mod manager;
pub mod schedule;
pub mod secret;
pub mod torrents;
