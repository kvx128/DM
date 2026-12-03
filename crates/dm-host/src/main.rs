//! dm's native-messaging host. A browser starts it for the dm extension; it passes
//! each message to the app over its pipe, starting the app when a download needs it.
//! See the crate docs.
//!
//! Errors go to stderr, which Chrome writes to its log (run Chrome with
//! `--enable-logging=stderr` to see them).

use dm_host::{Reply, Request, SendError, read_message, write_message};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long a started app gets to open its pipe.
const START_WAIT: Duration = Duration::from_secs(25);
/// The app answers at once (it doesn't wait for the user), so this is generous.
const ANSWER_WAIT: Duration = Duration::from_secs(20);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The host manifests sit next to dm-host.exe (the installer puts them there).
    let allowed = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(dm_host::Allowed::from_manifests))
        .unwrap_or_default();
    if !dm_host::caller_allowed_by(&args, &allowed) {
        eprintln!("dm-host: started by something other than the dm extension ({args:?}); nothing to do.");
        std::process::exit(1);
    }
    let (mut stdin, mut stdout) = (std::io::stdin().lock(), std::io::stdout().lock());
    loop {
        let msg = match read_message(&mut stdin) {
            Ok(Some(m)) => m,
            Ok(None) => return,
            Err(e) => {
                eprintln!("dm-host: bad message: {e}");
                return;
            }
        };
        let reply = match serde_json::from_value::<Request>(msg) {
            Ok(req) => handle(&req),
            Err(e) => Reply { ok: false, error: Some(format!("dm doesn't understand that message: {e}")), ..Default::default() },
        };
        if let Err(e) = write_message(&mut stdout, &reply) {
            eprintln!("dm-host: couldn't answer the browser: {e}");
            return;
        }
    }
}

fn handle(req: &Request) -> Reply {
    match dm_host::send(req, ANSWER_WAIT) {
        Ok(r) => r,
        Err(SendError::NotRunning) if req.starts_app() => match start_app() {
            Ok(()) => match dm_host::send(req, ANSWER_WAIT) {
                Ok(r) => r,
                Err(e) => not_reached(e),
            },
            Err(e) => Reply { ok: false, error: Some(e), running: false, version: None },
        },
        Err(SendError::NotRunning) => Reply { ok: true, error: None, running: false, version: None },
        Err(e) => not_reached(e),
    }
}

fn not_reached(e: SendError) -> Reply {
    Reply { ok: false, error: Some(e.to_string()), running: !matches!(e, SendError::NotRunning), version: None }
}

/// The app sits next to this program (the installer puts both in one folder).
fn app_path() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let names: &[&str] = if cfg!(windows) { &["dm-app.exe", "dm.exe"] } else { &["dm-app", "dm"] };
    names.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

/// Start the app, on its own: the browser ends this program (and, for Firefox, every
/// process in its job) once the message is answered, which mustn't take the app along.
fn start_app() -> Result<(), String> {
    let app = app_path().ok_or("dm isn't installed next to its browser helper")?;
    let spawn = |flags: u32| {
        let mut cmd = std::process::Command::new(&app);
        cmd.arg("--from-browser");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(flags);
        }
        // Its own process group, away from the browser's.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let _ = flags;
            cmd.process_group(0);
        }
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        cmd.spawn()
    };
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    // A job that doesn't allow breaking away refuses the flag: start it inside then.
    spawn(base | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(base)).map_err(|e| format!("couldn't start dm: {e}"))?;
    let t0 = Instant::now();
    while t0.elapsed() < START_WAIT {
        std::thread::sleep(Duration::from_millis(150));
        if dm_host::send(&Request::Ping, Duration::from_secs(2)).is_ok() {
            return Ok(());
        }
    }
    Err("dm was started but didn't answer".into())
}
