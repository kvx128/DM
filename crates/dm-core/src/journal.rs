//! Resume journal: which chunks of a partial download are already on disk.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Journal {
    pub version: u32,
    pub url: String,
    pub total: u64,
    pub chunk_size: u64,
    /// The URL's version (strong ETag or Last-Modified). Kept for journals written
    /// before mirrors; `validators` is what is used.
    pub validator: Option<String>,
    /// Each server's version of the file, by URL (servers rarely agree on these).
    /// Resume is only allowed from a server listed here.
    #[serde(default)]
    pub validators: BTreeMap<String, String>,
    /// Indices of chunks fully written to the part file.
    pub done: Vec<u32>,
}

impl Journal {
    pub fn new(
        url: &str,
        total: u64,
        chunk_size: u64,
        validators: BTreeMap<String, String>,
        done: Vec<u32>,
    ) -> Self {
        let validator = validators.get(url).cloned();
        Self { version: VERSION, url: url.to_string(), total, chunk_size, validator, validators, done }
    }

    pub fn load(path: &Path) -> Option<Journal> {
        let text = std::fs::read_to_string(path).ok()?;
        let mut j: Journal = serde_json::from_str(&text).ok()?;
        if j.validators.is_empty()
            && let Some(v) = &j.validator
        {
            j.validators.insert(j.url.clone(), v.clone());
        }
        (j.version == VERSION && j.chunk_size > 0).then_some(j)
    }

    /// Write atomically (temp file + rename) so a crash never leaves a torn journal.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, path)
    }
}

pub fn part_path(out: &Path) -> PathBuf {
    append_ext(out, ".dmpart")
}

pub fn journal_path(out: &Path) -> PathBuf {
    append_ext(out, ".dm.json")
}

fn append_ext(p: &Path, ext: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(ext);
    PathBuf::from(s)
}
