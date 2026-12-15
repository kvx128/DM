//! dm-core: multi-network download engine.
//!
//! A file is split into byte ranges ("chunks"). Every network link opens its own
//! connections, pinned to that link's source address, and pulls chunks from a shared
//! queue, so faster links naturally take more of the work. See docs/development/plan.md for the design.

mod connect;
mod engine;
mod fileio;
pub mod dash;
pub mod ftp;
pub mod grab;
pub mod hls;
mod journal;
pub mod links;
pub mod mirrors;
pub mod naming;
#[cfg(any(target_os = "android", test))]
pub mod pinned;
mod ranged;
pub mod sftp;
pub mod unpack;
pub mod ratelimit;
pub mod stream;
#[doc(hidden)]
pub mod test_dir;
pub mod timeline;

pub use engine::{
    download, fetch, fetch_torrent, on_this_computer, proxy_on_this_computer, TorrentFile, Budget, Error, Event, EventFn, LinkHint, LinkProgress, Options, Progress, ProgressFn,
    Ask, RampMode, ServerSpeed, Summary, Unpark, DATA_CAP_REACHED,
};
pub use journal::{journal_path, part_path};
pub use links::{adapter_counters, discover, global_ipv6, Link, LinkInfo};
pub use ratelimit::RateLimit;

/// Install the TLS crypto provider dm's HTTPS uses (ring). Done before any download; call
/// it before other code in the process builds an HTTPS client on the same rustls.
pub fn install_tls() {
    engine::install_crypto();
}
