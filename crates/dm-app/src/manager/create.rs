//! Making a torrent of the user's own files (see `maketorrent`), saving it, and sharing
//! it at once if asked: added like any torrent, its files already in place, so it only
//! checks them and then shares (on the torrents' network, as long as its rule says).

use super::*;
use crate::maketorrent::{self, CreateOptions};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// One torrent being made.
pub(super) struct Making {
    total: u64,
    hashed: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NewCreate {
    #[serde(flatten)]
    pub options: CreateOptions,
    /// Where the .torrent file goes (it isn't overwritten).
    pub save_to: String,
    /// Share it now, until this ratio (and for at most `seed_time` seconds).
    #[serde(default)]
    pub seed: bool,
    #[serde(default)]
    pub seed_ratio: f64,
    #[serde(default)]
    pub seed_time: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CreatedView {
    pub path: String,
    pub name: String,
    pub info_hash: String,
    pub magnet: String,
    pub total: u64,
    pub piece_length: u32,
    pub pieces: usize,
    /// The torrent sharing it, if asked to.
    pub id: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MakingView {
    pub hashed: u64,
    pub total: u64,
}

impl Manager {
    /// Make a torrent of `n.options.path`, save it to `n.save_to`, and share it if asked.
    pub async fn create_torrent(&self, n: NewCreate) -> Result<CreatedView, String> {
        let save_to = PathBuf::from(n.save_to.trim());
        if !save_to.is_absolute() {
            return Err("Choose where to save the .torrent file".into());
        }
        if save_to.exists() {
            return Err(format!("{} already exists: choose another name", save_to.display()));
        }
        if n.seed {
            SeedRule { ratio: n.seed_ratio, time: n.seed_time }.check()?;
        }
        let source = PathBuf::from(n.options.path.trim());
        let total = size_of(&source);
        let hashed = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut m = self.making.lock().unwrap_or_else(|e| e.into_inner());
            if m.is_some() {
                return Err("A torrent is already being made: wait for it, or cancel it".into());
            }
            *m = Some(Making { total, hashed: hashed.clone(), cancel: cancel.clone() });
        }
        // Whoever asked may go away (a remote client hanging up drops this future): the
        // reading then stops, and another torrent can be made.
        let done = Done(self, cancel.clone());
        let options = n.options.clone();
        let made = tokio::task::spawn_blocking(move || maketorrent::create(&options, &hashed, &cancel)).await;
        drop(done);
        let c = made.map_err(|e| format!("Making the torrent failed: {e}"))??;

        if let Some(dir) = save_to.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("Can't save to {}: {e}", dir.display()))?;
        }
        // Not over a file that appeared meanwhile.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&save_to)
                .map_err(|e| format!("Can't save {}: {e}", save_to.display()))?;
            f.write_all(&c.bytes).map_err(|e| format!("Can't save {}: {e}", save_to.display()))?;
        }

        let mut id = None;
        if n.seed {
            // Shared from where the files are: the folder they're in, under the name
            // dm gives the torrent's folder (or file), which must be theirs.
            let parent = source.parent().ok_or("The files have no folder to be shared from")?;
            let name = torrents::safe_name(&c.name);
            // (A single file is saved as `parent/name`, a folder's files under it.)
            if parent.join(&name) != source {
                return Err(format!(
                    "The torrent is saved, but can't be shared from where its files are: dm would name it {name}. Rename {} and add the torrent.",
                    source.display()
                ));
            }
            id = Some(self.add_torrent(NewTorrent {
                source: torrents::Source { bytes: Some(c.bytes.clone()), ..Default::default() },
                folder: Some(parent.display().to_string()),
                only_files: None,
                seed_ratio: n.seed_ratio,
                seed_time: n.seed_time,
                paused: false,
            })?);
        }
        Ok(CreatedView {
            path: save_to.display().to_string(),
            name: c.name,
            info_hash: c.info_hash,
            magnet: c.magnet,
            total: c.total,
            piece_length: c.piece_length,
            pieces: c.pieces,
            id,
        })
    }

    /// How far the torrent being made is, if one is.
    pub fn creating(&self) -> Option<MakingView> {
        let m = self.making.lock().unwrap_or_else(|e| e.into_inner());
        m.as_ref().map(|m| MakingView { hashed: m.hashed.load(Ordering::Relaxed), total: m.total })
    }

    pub fn cancel_create(&self) {
        if let Some(m) = self.making.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            m.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Clears the torrent being made, and stops its reading, when dropped.
struct Done<'a>(&'a Manager, Arc<AtomicBool>);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.1.store(true, Ordering::Relaxed);
        *self.0.making.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Bytes in a file or folder (for the progress bar; links not followed).
fn size_of(p: &Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_file() => m.len(),
        Ok(m) if m.is_dir() => std::fs::read_dir(p).map(|d| d.flatten().map(|e| size_of(&e.path())).sum()).unwrap_or(0),
        _ => 0,
    }
}
