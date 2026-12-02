//! dm-core: multi-network download engine.
//!
//! A file is split into byte ranges ("chunks"). Every network link opens its own
//! connections, pinned to that link's source address, and pulls chunks from a shared
//! queue, so faster links naturally take more of the work. See PLAN.md for the design.

mod engine;
mod fileio;
mod journal;
pub mod links;
pub mod naming;

pub use engine::{
    download, Error, Event, EventFn, LinkHint, LinkProgress, Options, Progress, ProgressFn, RampMode, ServerSpeed, Summary,
};
pub use journal::{journal_path, part_path};
pub use links::{discover, Link, LinkInfo};
