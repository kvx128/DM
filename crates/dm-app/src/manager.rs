//! The app's download queue. It runs downloads a few at a time over the networks the
//! user has turned on, pauses and resumes them through the engine's journal, and counts
//! each network's data use. It knows nothing about Tauri, so it is tested directly.

use dm_core::{LinkInfo, LinkProgress, Options, Progress, Summary};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

/// Lists the machine's network interfaces (`dm_core::discover`, or a stand-in in tests).
pub type Discover = Arc<dyn Fn() -> Vec<LinkInfo> + Send + Sync>;

const MAX_ACTIVE: usize = 4;
/// How long a network list is reused before asking the OS again.
const NETWORKS_FRESH: Duration = Duration::from_secs(2);
/// Data use is saved at least this often while downloads run.
const SAVE_EVERY: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Running,
    Paused,
    Done,
    Failed,
}

/// A download the user asked for.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct NewDownload {
    pub url: String,
    #[serde(default)]
    pub mirrors: Vec<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    /// Folder to save into; the app's default folder when empty.
    #[serde(default)]
    pub folder: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finished {
    pub secs: f64,
    /// Average speed of the bytes fetched in the run that finished, bits/s.
    pub bps: f64,
    /// Bytes that were already on disk from earlier runs.
    pub resumed: u64,
}

/// One network's share of a download right now.
#[derive(Clone, Debug, Serialize)]
pub struct NetLive {
    pub name: String,
    pub bps: f64,
    pub connections: usize,
    pub bytes: u64,
    /// Why it isn't helping, when it isn't: rate-limited, dropped, parked mirror.
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct JobView {
    pub id: u64,
    pub name: String,
    pub url: String,
    pub mirrors: usize,
    pub out: String,
    pub state: State,
    pub error: Option<String>,
    pub total: Option<u64>,
    pub done: u64,
    pub bps: f64,
    /// Seconds left at the current speed.
    pub eta: Option<f64>,
    pub nets: Vec<NetLive>,
    pub finished: Option<Finished>,
}

#[derive(Clone, Debug, Serialize)]
pub struct NetView {
    pub name: String,
    pub ip: Option<String>,
    pub usable: bool,
    pub reason: Option<String>,
    /// The user wants downloads to use it.
    pub on: bool,
    pub bps: f64,
    pub connections: usize,
    /// Bytes downloaded over it by the app (kept across restarts until reset).
    pub used: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct View {
    pub jobs: Vec<JobView>,
    pub networks: Vec<NetView>,
    pub max_active: usize,
    pub folder: String,
    pub bps: f64,
}

/// What survives a restart.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    jobs: Vec<SavedJob>,
    #[serde(default)]
    off: BTreeSet<String>,
    #[serde(default)]
    max_active: usize,
    #[serde(default)]
    used: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize)]
struct SavedJob {
    id: u64,
    url: String,
    mirrors: Vec<String>,
    sha256: Option<String>,
    out: PathBuf,
    state: State,
    error: Option<String>,
    total: Option<u64>,
    done: u64,
    finished: Option<Finished>,
}

struct Job {
    id: u64,
    url: String,
    mirrors: Vec<String>,
    sha256: Option<String>,
    out: PathBuf,
    state: State,
    error: Option<String>,
    total: Option<u64>,
    done: u64,
    nets: Vec<NetLive>,
    finished: Option<Finished>,
    /// Counts runs, so a late report from a stopped run is ignored.
    run: u64,
    task: Option<JoinHandle<()>>,
    /// Its last run is still shutting down; it doesn't start again until that's over,
    /// so two runs never write the same file.
    stopping: bool,
    /// Bytes each network had received so far in this run, to count data use.
    seen: HashMap<String, u64>,
}

struct Inner {
    jobs: Vec<Job>,
    next_id: u64,
    off: BTreeSet<String>,
    max_active: usize,
    used: BTreeMap<String, u64>,
    networks: Option<(Instant, Vec<LinkInfo>)>,
    saved_at: Instant,
}

/// What happens once a stopped run has really ended.
enum AfterStop {
    /// Paused: nothing more.
    Nothing,
    /// Start again (e.g. with a different set of networks).
    Restart,
    /// Removed: delete its partial files.
    DeletePartial(PathBuf),
}

pub struct Manager {
    inner: Mutex<Inner>,
    rt: Handle,
    discover: Discover,
    store: Option<PathBuf>,
    folder: PathBuf,
    /// Engine settings every download starts from.
    base: Options,
    me: Weak<Manager>,
}

impl Manager {
    /// `store`: file the queue is kept in across restarts. Downloads that were running
    /// or waiting when the app closed come back paused, so nothing uses data (perhaps
    /// mobile data) until the user says so.
    pub fn new(rt: Handle, discover: Discover, store: Option<PathBuf>, folder: PathBuf, base: Options) -> Arc<Self> {
        let saved: Saved = store
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let jobs: Vec<Job> = saved
            .jobs
            .into_iter()
            .map(|s| Job {
                id: s.id,
                url: s.url,
                mirrors: s.mirrors,
                sha256: s.sha256,
                out: s.out,
                state: match s.state {
                    State::Running | State::Queued => State::Paused,
                    st => st,
                },
                error: s.error,
                total: s.total,
                done: s.done,
                nets: Vec::new(),
                finished: s.finished,
                run: 0,
                task: None,
                stopping: false,
                seen: HashMap::new(),
            })
            .collect();
        let next_id = jobs.iter().map(|j| j.id + 1).max().unwrap_or(1);
        Arc::new_cyclic(|me| Manager {
            inner: Mutex::new(Inner {
                jobs,
                next_id,
                off: saved.off,
                max_active: saved.max_active.clamp(1, MAX_ACTIVE),
                used: saved.used,
                networks: None,
                saved_at: Instant::now(),
            }),
            rt,
            discover,
            store,
            folder,
            base,
            me: me.clone(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue a download. Returns its id, or why it can't be added.
    pub fn add(&self, d: NewDownload) -> Result<u64, String> {
        let url = d.url.trim().to_string();
        let name = dm_core::naming::file_name_from_url(&url).ok_or("The address must start with http:// or https://")?;
        let mut mirrors = Vec::new();
        for m in d.mirrors.iter().map(|m| m.trim()).filter(|m| !m.is_empty()) {
            dm_core::naming::file_name_from_url(m).ok_or(format!("Mirror {m:?} must start with http:// or https://"))?;
            if m != url && !mirrors.iter().any(|x: &String| x == m) {
                mirrors.push(m.to_string());
            }
        }
        let sha256 = match d.sha256.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) => Some(s.to_ascii_lowercase()),
            Some(_) => return Err("SHA-256 must be 64 hexadecimal characters".into()),
        };
        let folder = match d.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(f) => PathBuf::from(f),
            None => self.folder.clone(),
        };
        std::fs::create_dir_all(&folder).map_err(|e| format!("Can't use folder {}: {e}", folder.display()))?;

        let mut g = self.lock();
        let out =
            dm_core::naming::free_path_avoiding(&folder.join(name), |p| g.jobs.iter().any(|j| j.out == p));
        let id = g.next_id;
        g.next_id += 1;
        g.jobs.push(Job {
            id,
            url,
            mirrors,
            sha256,
            out,
            state: State::Queued,
            error: None,
            total: None,
            done: 0,
            nets: Vec::new(),
            finished: None,
            run: 0,
            task: None,
            stopping: false,
            seen: HashMap::new(),
        });
        self.pump(&mut g);
        self.save(&mut g);
        Ok(id)
    }

    pub fn pause(&self, id: u64) {
        let mut g = self.lock();
        let Some(i) = g.jobs.iter().position(|j| j.id == id) else { return };
        match g.jobs[i].state {
            State::Running => {
                g.jobs[i].state = State::Paused;
                self.stop(&mut g.jobs[i], AfterStop::Nothing);
            }
            State::Queued => g.jobs[i].state = State::Paused,
            _ => return,
        }
        self.pump(&mut g);
        self.save(&mut g);
    }

    /// Resume a paused download, or retry a failed one (from where it got to).
    pub fn resume(&self, id: u64) {
        let mut g = self.lock();
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return };
        if matches!(j.state, State::Paused | State::Failed) {
            j.state = State::Queued;
            j.error = None;
            self.pump(&mut g);
            self.save(&mut g);
        }
    }

    pub fn pause_all(&self) {
        let ids: Vec<u64> =
            self.lock().jobs.iter().filter(|j| matches!(j.state, State::Running | State::Queued)).map(|j| j.id).collect();
        ids.into_iter().for_each(|id| self.pause(id));
    }

    pub fn resume_all(&self) {
        let ids: Vec<u64> = self.lock().jobs.iter().filter(|j| j.state == State::Paused).map(|j| j.id).collect();
        ids.into_iter().for_each(|id| self.resume(id));
    }

    /// Take a download off the list. An unfinished one's partial files are deleted; a
    /// finished file is kept.
    pub fn remove(&self, id: u64) {
        let mut g = self.lock();
        let Some(i) = g.jobs.iter().position(|j| j.id == id) else { return };
        let mut job = g.jobs.remove(i);
        if job.state != State::Done {
            let out = job.out.clone();
            if job.task.is_some() || job.stopping {
                self.stop(&mut job, AfterStop::DeletePartial(out));
            } else {
                delete_partial(&out);
            }
        }
        self.pump(&mut g);
        self.save(&mut g);
    }

    /// Clear finished downloads from the list (their files stay).
    pub fn clear_done(&self) {
        let mut g = self.lock();
        g.jobs.retain(|j| j.state != State::Done);
        self.save(&mut g);
    }

    /// Turn a network on or off for downloads. Running downloads restart at once on the
    /// new set of networks, resuming from their journal.
    pub fn set_network(&self, name: &str, on: bool) {
        let mut g = self.lock();
        let changed = if on { g.off.remove(name) } else { g.off.insert(name.to_string()) };
        if !changed {
            return;
        }
        for j in g.jobs.iter_mut().filter(|j| j.state == State::Running) {
            j.state = State::Queued;
            self.stop(j, AfterStop::Restart);
        }
        self.pump(&mut g);
        self.save(&mut g);
    }

    pub fn set_max_active(&self, n: usize) {
        let mut g = self.lock();
        g.max_active = n.clamp(1, MAX_ACTIVE);
        self.pump(&mut g);
        self.save(&mut g);
    }

    pub fn reset_usage(&self) {
        let mut g = self.lock();
        g.used.clear();
        self.save(&mut g);
    }

    /// The downloaded file, or the partial one's folder, for "show in folder".
    pub fn location(&self, id: u64) -> Option<(PathBuf, bool)> {
        let g = self.lock();
        let j = g.jobs.iter().find(|j| j.id == id)?;
        Some((j.out.clone(), j.state == State::Done && j.out.exists()))
    }

    /// Stop every download (the app is closing) and wait briefly for them to save their
    /// journals. They come back paused next time.
    pub fn shutdown(&self) {
        let tasks: Vec<JoinHandle<()>> = {
            let mut g = self.lock();
            let tasks = g
                .jobs
                .iter_mut()
                .filter_map(|j| {
                    j.run += 1;
                    j.task.take()
                })
                .collect::<Vec<_>>();
            self.save(&mut g);
            tasks
        };
        for t in &tasks {
            t.abort();
        }
        let wait = async move {
            for t in tasks {
                let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
            }
        };
        if Handle::try_current().is_ok() {
            // Can't block inside the runtime; the journals save as the tasks drop.
            return;
        }
        self.rt.block_on(wait);
    }

    pub fn view(&self) -> View {
        let mut g = self.lock();
        let networks = self.networks(&mut g);
        let mut live: HashMap<&str, (f64, usize)> = HashMap::new();
        for j in g.jobs.iter().filter(|j| j.state == State::Running) {
            for n in &j.nets {
                let e = live.entry(n.name.as_str()).or_default();
                e.0 += n.bps;
                e.1 += n.connections;
            }
        }
        let mut nets: Vec<NetView> = networks
            .iter()
            .map(|n| {
                let (bps, connections) = live.get(n.name.as_str()).copied().unwrap_or_default();
                NetView {
                    name: n.name.clone(),
                    ip: n.ipv4.map(|ip| ip.to_string()),
                    usable: n.usable,
                    reason: n.reason.clone(),
                    on: !g.off.contains(&n.name),
                    bps,
                    connections,
                    used: g.used.get(&n.name).copied().unwrap_or(0),
                }
            })
            .collect();
        // Networks used before but not present now (tether unplugged) keep their count.
        for (name, used) in &g.used {
            if !nets.iter().any(|n| &n.name == name) {
                nets.push(NetView {
                    name: name.clone(),
                    ip: None,
                    usable: false,
                    reason: Some("not connected".into()),
                    on: !g.off.contains(name),
                    bps: 0.0,
                    connections: 0,
                    used: *used,
                });
            }
        }
        let jobs: Vec<JobView> = g
            .jobs
            .iter()
            .map(|j| {
                let running = j.state == State::Running;
                let bps: f64 = if running { j.nets.iter().map(|n| n.bps).sum() } else { 0.0 };
                let eta = j.total.filter(|_| running && bps > 1.0).map(|t| t.saturating_sub(j.done) as f64 * 8.0 / bps);
                JobView {
                    id: j.id,
                    name: j.out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    url: j.url.clone(),
                    mirrors: j.mirrors.len(),
                    out: j.out.display().to_string(),
                    state: j.state,
                    error: j.error.clone(),
                    total: j.total,
                    done: j.done,
                    bps,
                    eta,
                    nets: j.nets.clone(),
                    finished: j.finished.clone(),
                }
            })
            .collect();
        View {
            bps: jobs.iter().map(|j| j.bps).sum(),
            jobs,
            networks: nets,
            max_active: g.max_active,
            folder: self.folder.display().to_string(),
        }
    }

    fn networks(&self, g: &mut Inner) -> Vec<LinkInfo> {
        match &g.networks {
            Some((at, list)) if at.elapsed() < NETWORKS_FRESH => list.clone(),
            _ => {
                let list = (self.discover)();
                g.networks = Some((Instant::now(), list.clone()));
                list
            }
        }
    }

    /// Start waiting downloads while there is room.
    fn pump(&self, g: &mut Inner) {
        // A run that is still shutting down keeps its place until it has.
        let mut active = g.jobs.iter().filter(|j| j.state == State::Running || j.stopping).count();
        let links: Vec<dm_core::Link> = {
            let nets = self.networks(g);
            nets.iter().filter(|n| n.usable && !g.off.contains(&n.name)).filter_map(LinkInfo::link).collect()
        };
        for j in g.jobs.iter_mut().filter(|j| j.state == State::Queued && !j.stopping) {
            if active >= g.max_active {
                break;
            }
            if links.is_empty() {
                j.error = Some("Waiting for a network: none is turned on and connected".into());
                continue;
            }
            self.start(j, links.clone());
            active += 1;
        }
    }

    fn start(&self, j: &mut Job, links: Vec<dm_core::Link>) {
        j.state = State::Running;
        j.error = None;
        j.run += 1;
        j.seen.clear();
        j.nets.clear();
        j.finished = None;
        let (id, run) = (j.id, j.run);
        let me = self.me.clone();
        let opts = Options {
            mirrors: j.mirrors.clone(),
            expected_sha256: j.sha256.clone(),
            progress: Some(Arc::new(move |p: &Progress| {
                if let Some(m) = me.upgrade() {
                    m.on_progress(id, run, p);
                }
            })),
            ..self.base.clone()
        };
        let (url, out, me) = (j.url.clone(), j.out.clone(), self.me.clone());
        j.task = Some(self.rt.spawn(async move {
            let r = dm_core::download(&url, &out, &links, opts).await;
            if let Some(m) = me.upgrade() {
                m.on_finished(id, run, r);
            }
        }));
    }

    /// Stop a job's run; `then` happens once it has really ended.
    fn stop(&self, j: &mut Job, then: AfterStop) {
        j.run += 1;
        j.nets.iter_mut().for_each(|n| {
            n.bps = 0.0;
            n.connections = 0;
        });
        let Some(task) = j.task.take() else {
            if let AfterStop::DeletePartial(out) = then {
                delete_partial(&out);
            }
            return;
        };
        task.abort();
        j.stopping = true;
        let (id, me) = (j.id, self.me.clone());
        self.rt.spawn(async move {
            let _ = task.await;
            match then {
                AfterStop::DeletePartial(out) => delete_partial(&out),
                AfterStop::Nothing | AfterStop::Restart => {}
            }
            if let Some(m) = me.upgrade() {
                let mut g = m.lock();
                if let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) {
                    j.stopping = false;
                }
                m.pump(&mut g);
            }
        });
    }

    fn on_progress(&self, id: u64, run: u64, p: &Progress) {
        let mut g = self.lock();
        let Inner { jobs, used, .. } = &mut *g;
        let Some(j) = jobs.iter_mut().find(|j| j.id == id && j.run == run && j.state == State::Running) else {
            return;
        };
        j.total = p.total;
        j.done = p.done_bytes;
        j.nets = per_network(&p.links);
        for n in &j.nets {
            let seen = j.seen.entry(n.name.clone()).or_insert(0);
            *used.entry(n.name.clone()).or_insert(0) += n.bytes.saturating_sub(*seen);
            *seen = (*seen).max(n.bytes);
        }
        if g.saved_at.elapsed() >= SAVE_EVERY {
            self.save(&mut g);
        }
    }

    fn on_finished(&self, id: u64, run: u64, r: Result<Summary, dm_core::Error>) {
        let mut g = self.lock();
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return };
        // A run that was stopped (paused, restarted) as it ended: its failure doesn't
        // count, but a finished file does, or resuming would find it already there.
        if j.run != run && r.is_err() {
            return;
        }
        if j.run == run {
            j.task = None;
        }
        match r {
            Ok(s) => {
                let secs = s.elapsed.as_secs_f64().max(1e-3);
                j.state = State::Done;
                j.total = Some(s.bytes);
                j.done = s.bytes;
                j.nets = per_network(&s.links);
                j.finished = Some(Finished {
                    secs,
                    bps: (s.bytes - s.resumed_bytes) as f64 * 8.0 / secs,
                    resumed: s.resumed_bytes,
                });
            }
            Err(e) => {
                j.state = State::Failed;
                j.error = Some(e.to_string());
                j.nets.iter_mut().for_each(|n| {
                    n.bps = 0.0;
                    n.connections = 0;
                });
            }
        }
        self.pump(&mut g);
        self.save(&mut g);
    }

    fn save(&self, g: &mut Inner) {
        g.saved_at = Instant::now();
        let Some(path) = &self.store else { return };
        let saved = Saved {
            jobs: g
                .jobs
                .iter()
                .map(|j| SavedJob {
                    id: j.id,
                    url: j.url.clone(),
                    mirrors: j.mirrors.clone(),
                    sha256: j.sha256.clone(),
                    out: j.out.clone(),
                    state: j.state,
                    error: j.error.clone(),
                    total: j.total,
                    done: j.done,
                    finished: j.finished.clone(),
                })
                .collect(),
            off: g.off.clone(),
            max_active: g.max_active,
            used: g.used.clone(),
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&saved) else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn delete_partial(out: &Path) {
    let _ = std::fs::remove_file(dm_core::part_path(out));
    let _ = std::fs::remove_file(dm_core::journal_path(out));
}

/// One entry per network: with mirrors the engine reports each (network, server)
/// pair, added up here.
fn per_network(links: &[LinkProgress]) -> Vec<NetLive> {
    let mut out: Vec<NetLive> = Vec::new();
    for l in links {
        let i = match out.iter().position(|n| n.name == l.name) {
            Some(i) => i,
            None => {
                out.push(NetLive { name: l.name.clone(), bps: 0.0, connections: 0, bytes: 0, note: None });
                out.len() - 1
            }
        };
        let n = &mut out[i];
        n.bytes += l.bytes;
        if l.disabled.is_none() {
            n.bps += l.bps;
            n.connections += l.connections;
        }
        if l.throttled {
            n.note = Some("server rate-limited it".into());
        }
    }
    for n in &mut out {
        let mine: Vec<&LinkProgress> = links.iter().filter(|l| l.name == n.name).collect();
        if let Some(why) = mine.iter().all(|l| l.disabled.is_some()).then(|| mine[0].disabled.clone()).flatten() {
            n.note = Some(format!("dropped: {why}"));
        }
    }
    out
}

#[cfg(test)]
mod tests;
