//! After a web download finishes: a virus scan, then unpacking it if it's an archive.
//!
//! Both are settings, off at first. The scan uses the system's scanner (Windows
//! Defender's command-line scanner on Windows; ClamAV's `clamscan` elsewhere, if
//! installed) or a program the user names, run on the file; a file it flags isn't
//! unpacked, and dm says so (with a notification). Unpacking (dm_core::unpack) makes a
//! folder beside the archive, and can then delete the archive. The download's
//! right-click menu runs either one at any time. Torrents aren't touched: their files
//! are still being shared.

use super::*;
use dm_core::unpack;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Which scanner checks finished files.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ScanWith {
    #[default]
    Off,
    /// The system's ([`system_scanner`]).
    System,
    /// A program the user names, with its arguments (`{file}` where the file goes; at
    /// the end if missing). It passes a file by ending with 0.
    Custom { program: String, args: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfterSettings {
    #[serde(default)]
    pub unpack: bool,
    /// Delete the archive once it has been unpacked.
    #[serde(default)]
    pub delete_archive: bool,
    #[serde(default)]
    pub scan: ScanWith,
}

/// The settings, with what this computer has.
#[derive(Clone, Debug, Serialize)]
pub struct AfterView {
    #[serde(flatten)]
    pub settings: AfterSettings,
    /// The system's scanner, by name, if there is one.
    pub system_scanner: Option<String>,
    /// The program RAR files are unpacked with, if one is installed.
    pub rar_tool: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    Scanning,
    Unpacking,
}

/// What happened to a finished download afterwards (kept with it).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct After {
    /// Running now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<Step>,
    /// How far unpacking has got, 0 to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<Scanned>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpacked: Option<UnpackedTo>,
    /// Why the scan or unpacking didn't work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scanned {
    /// The scanner's name.
    pub by: String,
    pub clean: bool,
    /// What it said, when it flagged the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Unix seconds.
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpackedTo {
    pub path: String,
    pub files: u64,
    pub bytes: u64,
    /// Entries left out (links, names that would leave the folder).
    pub skipped: u64,
    /// The archive was deleted afterwards.
    #[serde(default)]
    pub deleted: bool,
}

impl After {
    /// As loaded after a restart: what was running then didn't finish. What an unpack
    /// cut short left beside `archive` is cleared away.
    pub(super) fn interrupted(mut self, archive: &Path) -> Self {
        if self.step == Some(Step::Unpacking) {
            unpack::remove_leftovers(archive);
        }
        if let Some(step) = self.step.take() {
            self.progress = None;
            self.error = Some(match step {
                Step::Scanning => "dm was closed during the virus scan: right-click → Scan for viruses to run it again",
                Step::Unpacking => "dm was closed while unpacking: right-click → Unpack to do it again",
            }
            .into());
        }
        self
    }
}

/// A virus scanner and how to run it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scanner {
    pub name: String,
    pub program: PathBuf,
    /// `{file}` is the file.
    pub args: Vec<String>,
    /// Exit codes that mean it found something; any other but 0 is a failure to scan.
    /// Empty: anything but 0 means it found something.
    pub threat: &'static [i32],
    /// Words in its output that mean it couldn't scan, whatever its exit code.
    pub failed: &'static [&'static str],
    /// Said when it couldn't scan.
    pub hint: Option<&'static str>,
}

/// How long what was found on this computer (the system's scanner, a RAR tool) is
/// trusted before it's looked for again: Defender's updates move it, and a program
/// installed while dm runs should be noticed.
const LOOK_AGAIN: Duration = Duration::from_secs(60);

/// `find`'s answer, kept in `cache` for [`LOOK_AGAIN`] (and while `still` says it's
/// still there).
fn cached<T: Clone>(cache: &StdMutex<Option<(Instant, T)>>, still: impl Fn(&T) -> bool, find: impl FnOnce() -> T) -> T {
    let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, v)) = c.as_ref()
        && at.elapsed() < LOOK_AGAIN
        && still(v)
    {
        return v.clone();
    }
    let v = find();
    *c = Some((Instant::now(), v.clone()));
    v
}

/// The system's scanner: Windows Defender on Windows (the newest platform's
/// `MpCmdRun.exe`), else ClamAV's `clamscan` if it's installed.
pub fn system_scanner() -> Option<Scanner> {
    static FOUND: StdMutex<Option<(Instant, Option<Scanner>)>> = StdMutex::new(None);
    cached(
        &FOUND,
        |s| s.as_ref().is_none_or(|s| s.program.is_file()),
        || {
            if cfg!(windows) {
                let defender = defender()?;
                // Exit 2: threats found, but also a scan that failed (Defender turned
                // off, say), which its output tells apart. Defender acts on threats as
                // it is set to (it may quarantine the file).
                return Some(Scanner {
                    name: "Windows Defender".into(),
                    program: defender,
                    args: ["-Scan", "-ScanType", "3", "-File", "{file}"].map(String::from).to_vec(),
                    threat: &[2],
                    failed: &["[Failed]", "Failed with hr"],
                    hint: Some("Windows Defender may be turned off, with another antivirus in charge: name that one's command-line scanner in Settings instead"),
                });
            }
            if cfg!(target_os = "android") {
                return None;
            }
            // Exit 1: a virus found; 2: an error.
            on_path("clamscan").map(|p| Scanner {
                name: "ClamAV".into(),
                program: p,
                args: ["--no-summary", "{file}"].map(String::from).to_vec(),
                threat: &[1],
                failed: &[],
                hint: None,
            })
        },
    )
}

/// The program RAR files are unpacked with, by name, if one is installed.
pub fn rar_tool() -> Option<String> {
    static FOUND: StdMutex<Option<(Instant, Option<String>)>> = StdMutex::new(None);
    cached(&FOUND, |_| true, || unpack::rar_tool().and_then(|(p, _)| p.file_stem().map(|n| n.to_string_lossy().into_owned())))
}

fn defender() -> Option<PathBuf> {
    let platform = std::env::var_os("ProgramData").map(|d| Path::new(&d).join("Microsoft").join("Windows Defender").join("Platform"));
    let newest = platform.and_then(|p| {
        let mut v: Vec<PathBuf> = std::fs::read_dir(p).ok()?.filter_map(|e| e.ok()).map(|e| e.path().join("MpCmdRun.exe")).filter(|p| p.is_file()).collect();
        // "4.18.26050.15-0": newest last when sorted by its numbers.
        v.sort_by_key(|p| {
            let v = p.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            v.split(['.', '-']).map(|n| n.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>()
        });
        v.pop()
    });
    newest.or_else(|| {
        let p = Path::new(&std::env::var_os("ProgramFiles")?).join("Windows Defender").join("MpCmdRun.exe");
        p.is_file().then_some(p)
    })
}

fn on_path(exe: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) { format!("{exe}.exe") } else { exe.to_string() };
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(&exe)).find(|p| p.is_file())
}

/// `args` split as a command line: spaces part them, "double quotes" keep spaces in.
pub fn split_args(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut any) = (false, false);
    for c in args.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The scanner the user named: its program must be there (a path, or a name on PATH).
pub fn custom_scanner(program: &str, args: &str) -> Result<Scanner, String> {
    let program = program.trim().trim_matches('"');
    if program.is_empty() {
        return Err("Name the scanner's program".into());
    }
    let p = Path::new(program);
    let found = if p.is_file() { Some(p.to_path_buf()) } else if p.components().count() == 1 { on_path(program).or_else(|| on_path(program.trim_end_matches(".exe"))) } else { None };
    let program = found.ok_or_else(|| format!("There's no program at {program}"))?;
    let name = program.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "The scanner".into());
    Ok(Scanner { name, program, args: split_args(args), threat: &[], failed: &[], hint: None })
}

/// The longest a scan may take.
const SCAN_TIME: Duration = Duration::from_secs(60 * 60);

/// Run `s` on `file`: Ok with what it found, or Err if it couldn't scan. Blocking;
/// `stop` ends it early.
pub fn run_scan(s: &Scanner, file: &Path, stop: &AtomicBool) -> Result<Scanned, String> {
    let f = file.to_string_lossy();
    let mut args: Vec<String> = s.args.iter().map(|a| a.replace("{file}", &f)).collect();
    if !s.args.iter().any(|a| a.contains("{file}")) {
        args.push(f.into_owned());
    }
    let mut cmd = std::process::Command::new(&s.program);
    cmd.args(&args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| format!("Couldn't run {}: {e}", s.name))?;
    // Read its output as it comes, so a chatty scanner never blocks on a full pipe. As
    // bytes: Defender writes in the system's code page, not UTF-8.
    // Kept as it comes in, so that what was read can be used even if the pipe never
    // closes (a helper it started may hold it open).
    let read = |r: Option<Box<dyn std::io::Read + Send>>| {
        let said = Arc::new(StdMutex::new(Vec::new()));
        let keep = said.clone();
        let t = std::thread::spawn(move || {
            let Some(mut r) = r else { return };
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = r.read(&mut buf) {
                keep.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&buf[..n]);
            }
        });
        (said, t)
    };
    let out = read(child.stdout.take().map(|r| Box::new(r) as Box<dyn std::io::Read + Send>));
    let err = read(child.stderr.take().map(|r| Box::new(r) as Box<dyn std::io::Read + Send>));
    let started = Instant::now();
    let over = |stop: &AtomicBool| {
        (stop.load(Relaxed) || started.elapsed() > SCAN_TIME)
            .then(|| if stop.load(Relaxed) { "Stopped".to_string() } else { format!("{} took over an hour: stopped", s.name) })
    };
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if let Some(e) = over(stop) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // Its output, once it's all in: a few seconds at most after it ended.
    let ended = Instant::now();
    while !(out.1.is_finished() && err.1.is_finished()) && ended.elapsed() < Duration::from_secs(5) {
        if let Some(e) = over(stop) {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let text_of = |b: &Arc<StdMutex<Vec<u8>>>| String::from_utf8_lossy(&b.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    let text = format!("{}\n{}", text_of(&out.0), text_of(&err.0));
    let last = text.lines().map(str::trim).rev().find(|l| !l.is_empty()).map(String::from);
    let code = status.code();
    let at = now_secs();
    let failed = s.failed.iter().any(|w| text.contains(w));
    match code {
        _ if failed => Err(format!(
            "{} couldn't scan it{}{}",
            s.name,
            last.map(|l| format!(" ({l})")).unwrap_or_default(),
            s.hint.map(|h| format!(". {h}")).unwrap_or_default()
        )),
        Some(0) => Ok(Scanned { by: s.name.clone(), clean: true, detail: None, at }),
        Some(c) if s.threat.is_empty() || s.threat.contains(&c) => {
            // Defender's report has a "Threat    : name" line (after a "---- Threat
            // information ----" one); ClamAV's line ends in "FOUND".
            let detail = text.lines().map(str::trim).find(|l| l.starts_with("Threat ") || l.ends_with(" FOUND")).map(String::from).or(last);
            Ok(Scanned { by: s.name.clone(), clean: false, detail, at })
        }
        _ => Err(format!(
            "{} couldn't scan it ({}){}{}",
            s.name,
            code.map_or("stopped".into(), |c| format!("exit {c}")),
            last.map(|l| format!(": {l}")).unwrap_or_default(),
            s.hint.map(|h| format!(". {h}")).unwrap_or_default()
        )),
    }
}

impl Manager {
    /// The settings, with what this computer has (looked up before the lock was taken:
    /// [`system_scanner`] and [`rar_tool`] may look through folders).
    pub(super) fn after_view(g: &Inner, system_scanner: Option<Scanner>, rar_tool: Option<String>) -> AfterView {
        AfterView {
            settings: g.after.clone(),
            system_scanner: system_scanner.map(|s| s.name),
            rar_tool,
        }
    }

    pub fn set_after(&self, s: AfterSettings) -> Result<(), String> {
        match &s.scan {
            ScanWith::System if system_scanner().is_none() => {
                return Err("This computer has no virus scanner dm knows: name one's program instead".into());
            }
            ScanWith::Custom { program, args } => {
                custom_scanner(program, args)?;
            }
            _ => {}
        }
        let mut g = self.lock();
        g.after = s;
        self.save(&mut g);
        Ok(())
    }

    /// The scanner the settings choose; `system` is [`system_scanner`], looked up before
    /// the lock was taken.
    fn scanner(g: &Inner, system: Option<Scanner>) -> Result<Option<Scanner>, String> {
        match &g.after.scan {
            ScanWith::Off => Ok(None),
            ScanWith::System => system.map(Some).ok_or_else(|| "The system's virus scanner wasn't found".into()),
            ScanWith::Custom { program, args } => custom_scanner(program, args).map(Some),
        }
    }

    /// A web download has just finished: scan and unpack it, as the settings say.
    /// `system` is [`system_scanner`], looked up before the lock was taken.
    pub(super) fn after_finished(&self, g: &mut Inner, id: u64, system: Option<Scanner>) {
        let unpack = g.after.unpack;
        let scanner = Self::scanner(g, system);
        let Some(j) = g.jobs.iter_mut().find(|j| j.id == id) else { return };
        let archive = unpack && j.stream.is_none() && file_name(&j.out).is_some_and(|n| unpack::kind_of(&n).is_some());
        match scanner {
            Ok(None) if !archive => {}
            Ok(scan) => self.start_after(j, scan, archive, g.after.delete_archive),
            // No scan, so not unpacked either: the user asked for scans first.
            Err(e) => j.after = Some(After { error: Some(e), ..Default::default() }),
        }
    }

    /// Right-click → Scan for viruses.
    pub fn scan_now(&self, id: u64) -> Result<(), String> {
        let system = system_scanner();
        let mut g = self.lock();
        let scanner = Self::scanner(&g, system)?.ok_or("Choose a virus scanner in Settings first")?;
        let j = Self::finished_file(&mut g, id)?;
        self.start_after(j, Some(scanner), false, false);
        self.save(&mut g);
        Ok(())
    }

    /// Right-click → Unpack (even with unpacking off in Settings).
    pub fn unpack_now(&self, id: u64) -> Result<(), String> {
        let mut g = self.lock();
        let delete = g.after.delete_archive;
        let j = Self::finished_file(&mut g, id)?;
        let name = file_name(&j.out).unwrap_or_default();
        unpack::kind_of(&name).ok_or_else(|| format!("{name} isn't an archive dm can unpack"))?;
        self.start_after(j, None, true, delete);
        self.save(&mut g);
        Ok(())
    }

    fn finished_file(g: &mut Inner, id: u64) -> Result<&mut Job, String> {
        let j = g.jobs.iter_mut().find(|j| j.id == id).ok_or("It's no longer in the list")?;
        if j.t.is_some() || j.state != State::Done {
            return Err("Only a finished web download can be scanned or unpacked".into());
        }
        if j.after.as_ref().is_some_and(|a| a.step.is_some()) {
            return Err("It's being scanned or unpacked already".into());
        }
        if j.moving || j.move_to.is_some() {
            return Err("Its file is being moved: try again when that's done".into());
        }
        if !j.out.is_file() {
            return Err(format!("{} isn't there any more", j.out.display()));
        }
        Ok(j)
    }

    /// Scan (if `scan`), then unpack (if `unpack`, and the scan passed it), on threads
    /// of their own. The job's `after` says how it goes.
    fn start_after(&self, j: &mut Job, scan: Option<Scanner>, unpack: bool, delete: bool) {
        if scan.is_none() && !unpack {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        if let Some(old) = j.after_stop.replace(stop.clone()) {
            old.store(true, Relaxed);
        }
        let mut a = j.after.take().unwrap_or_default();
        a.step = Some(if scan.is_some() { Step::Scanning } else { Step::Unpacking });
        a.progress = None;
        a.error = None;
        if scan.is_some() {
            a.scan = None;
        }
        if unpack {
            a.unpacked = None;
        }
        j.after = Some(a);
        let (id, path, me) = (j.id, j.out.clone(), self.me.clone());
        j.after_task = Some(self.rt.spawn(async move {
            if let Some(s) = scan {
                let (p, st) = (path.clone(), stop.clone());
                let r = tokio::task::spawn_blocking(move || run_scan(&s, &p, &st)).await.unwrap_or_else(|e| Err(e.to_string()));
                let Some(m) = me.upgrade() else { return };
                if !m.after_scanned(id, &path, &stop, r, unpack) {
                    return;
                }
            }
            if unpack {
                let (p, st, m2, m3) = (path.clone(), stop.clone(), me.clone(), me.clone());
                let r = tokio::task::spawn_blocking(move || {
                    let progress = |f| {
                        if let Some(m) = m2.upgrade() {
                            m.after_progress(id, f);
                        }
                    };
                    // Names other downloads will take aren't unpacked to.
                    let taken = |q: &Path| m3.upgrade().is_some_and(|m| m.lock().jobs.iter().any(|j| j.id != id && j.out == q));
                    unpack::unpack(&p, &st, &progress, &taken)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                if let Some(m) = me.upgrade() {
                    m.after_unpacked(id, &path, &stop, r, delete);
                }
            }
        }));
    }

    /// The job this work is for, if it's still the same (not removed, not downloaded
    /// again, not started over).
    fn after_job<'a>(g: &'a mut Inner, id: u64, path: &Path, stop: &Arc<AtomicBool>) -> Option<&'a mut Job> {
        g.jobs.iter_mut().find(|j| j.id == id && j.out == path && j.state == State::Done && j.after_stop.as_ref().is_some_and(|s| Arc::ptr_eq(s, stop)))
    }

    /// The scan is over; whether to go on to unpacking.
    fn after_scanned(&self, id: u64, path: &Path, stop: &Arc<AtomicBool>, r: Result<Scanned, String>, unpack: bool) -> bool {
        let mut g = self.lock();
        let notify = g.notify;
        // Gone (removed, cleared): what it held back may now go on.
        let Some(j) = Self::after_job(&mut g, id, path, stop) else {
            self.check_done(&mut g);
            return false;
        };
        let a = j.after.get_or_insert_with(Default::default);
        let go_on = unpack && r.as_ref().is_ok_and(|s| s.clean);
        let mut threat = None;
        match r {
            Ok(s) => {
                if !s.clean {
                    threat = Some(Notice::Threat { id, name: file_name(path).unwrap_or_default(), by: s.by.clone() });
                    if unpack {
                        a.error = Some("Not unpacked: the virus scanner flagged it".into());
                    }
                }
                a.scan = Some(s);
            }
            Err(e) => {
                a.error = Some(if unpack { format!("{e}. Not unpacked: right-click → Unpack to unpack it anyway") } else { e });
            }
        }
        a.step = go_on.then_some(Step::Unpacking);
        if !go_on {
            j.after_stop = None;
        }
        if let Some(n) = threat {
            self.notice(notify, n);
        }
        self.save(&mut g);
        if !go_on {
            self.check_done(&mut g);
        }
        go_on
    }

    fn after_progress(&self, id: u64, f: f32) {
        let mut g = self.lock();
        if let Some(a) = g.jobs.iter_mut().find(|j| j.id == id).and_then(|j| j.after.as_mut()).filter(|a| a.step == Some(Step::Unpacking)) {
            a.progress = Some(f);
        }
    }

    fn after_unpacked(&self, id: u64, path: &Path, stop: &Arc<AtomicBool>, r: Result<unpack::Unpacked, String>, delete: bool) {
        let mut g = self.lock();
        let Some(j) = Self::after_job(&mut g, id, path, stop) else {
            self.check_done(&mut g);
            return;
        };
        j.after_stop = None;
        let a = j.after.get_or_insert_with(Default::default);
        a.step = None;
        a.progress = None;
        match r {
            Ok(u) => {
                // Not if anything was left out: the archive is all that has it.
                let deleted = delete && u.skipped == 0 && std::fs::remove_file(path).is_ok();
                if delete && u.skipped > 0 {
                    a.error = Some(format!("The archive was kept: {} of its entries (links and the like) weren't unpacked", u.skipped));
                }
                a.unpacked = Some(UnpackedTo { path: u.path.to_string_lossy().into_owned(), files: u.files, bytes: u.bytes, skipped: u.skipped, deleted });
            }
            Err(e) => a.error = Some(format!("Not unpacked: {e}")),
        }
        self.save(&mut g);
        self.check_done(&mut g);
    }
}

fn file_name(p: &Path) -> Option<String> {
    p.file_name().map(|n| n.to_string_lossy().into_owned())
}
