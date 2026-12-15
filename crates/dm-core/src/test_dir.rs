//! Folders for tests, in one place under the system's temp folder.
//!
//! Each test run made its own folders (named after its process) and left them behind:
//! after a few weeks of runs they had filled the disk (about 11 000 folders, 91 GB). Now
//! they are `<temp>/dm-tests/<process>-<name>`, and the first call in a run removes the
//! folders earlier runs left more than an hour ago, so a failed run's files stay a while
//! to look at, and none pile up.

use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, SystemTime};

/// How long a run's folders are kept after it last wrote to them.
pub const KEEP: Duration = Duration::from_secs(3600);

/// Where the test folders go.
pub fn root() -> PathBuf {
    std::env::temp_dir().join("dm-tests")
}

/// The path of this run's test folder (or file) `name`, which isn't made here. The first
/// call in a run clears away what earlier runs left.
pub fn path(name: &str) -> PathBuf {
    static SWEEP: Once = Once::new();
    SWEEP.call_once(|| {
        let _ = std::fs::create_dir_all(root());
        sweep(&root(), SystemTime::now());
    });
    root().join(format!("{}-{name}", std::process::id()))
}

/// Removes what other runs left in `dir` that was last changed more than [`KEEP`]
/// before `now`. This run's own are kept, whatever their age.
fn sweep(dir: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let own = format!("{}-", std::process::id());
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with(&own) {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let old = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age > KEEP);
        if old {
            let _ = if meta.is_dir() { std::fs::remove_dir_all(e.path()) } else { std::fs::remove_file(e.path()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_folders_of_other_runs_go_and_the_rest_stay() {
        // A folder of its own stands in for the root: sweeping the real one "two hours
        // from now" would take the folders of other test runs going at the same time.
        let dir = path("sweep");
        let _ = std::fs::remove_dir_all(&dir);
        let mine = dir.join(format!("{}-mine", std::process::id()));
        std::fs::create_dir_all(mine.join("inside")).unwrap();
        // Another run's (no process has id 0 here), and a file of another run.
        let theirs = dir.join("0-theirs");
        std::fs::create_dir_all(theirs.join("inside")).unwrap();
        let theirs_file = dir.join("0-theirs.txt");
        std::fs::write(&theirs_file, "x").unwrap();

        // Half an hour on: nothing is old enough.
        sweep(&dir, SystemTime::now() + KEEP / 2);
        assert!(theirs.exists() && theirs_file.exists() && mine.exists());

        // Two hours on: the other run's go, this run's stay.
        sweep(&dir, SystemTime::now() + 2 * KEEP);
        assert!(!theirs.exists(), "another run's old folder is removed");
        assert!(!theirs_file.exists(), "and its old file");
        assert!(mine.join("inside").exists(), "this run's folder stays");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
