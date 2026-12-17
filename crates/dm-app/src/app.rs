//! The app's window, commands and (on the desktop) tray and browser bridge.

use crate::manager::{CaughtView, Manager, NewDownload, View};
use crate::schedule::WhenDone;
use crate::i18n::tr;
use dm_core::mirrors::MirrorGroup;
#[cfg(desktop)]
use dm_host::{Reply, Request};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(desktop)]
use std::time::Instant;
#[cfg(desktop)]
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
#[cfg(desktop)]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager as _, RunEvent, State, WindowEvent};

type Queue = Arc<Manager>;

/// Set once the user really quits (tray menu): the close button then closes.
static QUITTING: AtomicBool = AtomicBool::new(false);

/// Whether the main window can be seen (not hidden in the tray, not minimized).
static SHOWN: AtomicBool = AtomicBool::new(true);

/// Tell the page when the window is hidden or shown. WebView2 keeps `document.hidden`
/// false while the window is hidden to the tray, so the page can't tell by itself and
/// would keep asking for the queue's state twice a second with nobody looking.
#[cfg(desktop)]
fn note_shown(app: &AppHandle, shown: bool) {
    if SHOWN.swap(shown, Ordering::SeqCst) != shown {
        let _ = app.emit("dm://shown", shown);
    }
}

#[tauri::command]
fn window_shown() -> bool {
    SHOWN.load(Ordering::SeqCst)
}

/// Something for the window to open: a link caught in the browser, a torrent, a
/// magnet. Kept until the page takes it, so nothing is lost while it is still loading
/// (the browser may have just started the app).
#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(mobile, allow(dead_code))]
enum Intent {
    Caught(CaughtView),
    /// Caught and started at once (the "ask" setting is off).
    Added { name: String },
    Torrent { bytes: Vec<u8>, name: Option<String> },
    TorrentPath { path: String },
    Magnet { uri: String },
    /// A link to a file copied in another program.
    Copied { url: String },
}

#[derive(Default)]
struct Intents(Mutex<VecDeque<Intent>>);

fn push(app: &AppHandle, i: Intent) {
    let q = app.state::<Intents>();
    let mut g = q.0.lock().unwrap_or_else(|e| e.into_inner());
    g.push_back(i);
    // Unread ones beyond this are old news.
    while g.len() > 20 {
        g.pop_front();
    }
    drop(g);
    let _ = app.emit("dm://intent", ());
}

#[tauri::command]
fn take_intents(i: State<'_, Intents>) -> Vec<Intent> {
    i.0.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect()
}

/// Bring the window up, in front (Windows otherwise only flashes it in the taskbar
/// when another program has the focus).
#[cfg(desktop)]
fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_always_on_top(true);
        let _ = w.set_focus();
        let _ = w.set_always_on_top(false);
        note_shown(app, true);
    }
}

fn quit(app: &AppHandle) {
    QUITTING.store(true, Ordering::SeqCst);
    app.state::<Queue>().shutdown();
    app.exit(0);
}

/// The queue is done and the user asked for `w` then. Sleeping and shutting down wait
/// a minute first, with the window up to say so and a button to cancel.
#[cfg(desktop)]
fn when_done(app: &AppHandle, w: WhenDone) {
    match w {
        WhenDone::Nothing => {}
        WhenDone::Quit => quit(app),
        WhenDone::Sleep | WhenDone::ShutDown => {
            let at = Instant::now() + POWER_WARNING;
            *POWER.lock().unwrap_or_else(|e| e.into_inner()) = Some((w, at));
            let _ = app.emit("dm://power", ());
            show_main(app);
            let app = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(POWER_WARNING);
                // Unless it was cancelled (or done at once) meanwhile.
                let mut g = POWER.lock().unwrap_or_else(|e| e.into_inner());
                let due = if g.is_some_and(|(_, a)| a == at) { g.take() } else { None };
                drop(g);
                if let Some((w, _)) = due {
                    power(&app, w);
                }
            });
        }
    }
}

#[cfg(mobile)]
fn when_done(app: &AppHandle, w: WhenDone) {
    if w == WhenDone::Quit {
        quit(app)
    }
}

/// How long dm warns before it puts the computer to sleep or shuts it down.
#[cfg(desktop)]
const POWER_WARNING: Duration = Duration::from_secs(60);

/// A sleep or shutdown waiting out its warning: which, and when it happens.
#[cfg(desktop)]
static POWER: Mutex<Option<(WhenDone, Instant)>> = Mutex::new(None);

#[derive(Serialize)]
pub(crate) struct PowerView {
    action: WhenDone,
    in_secs: u64,
}

/// The sleep or shutdown coming up, if any (for the window's countdown).
#[tauri::command]
pub(crate) fn power_pending() -> Option<PowerView> {
    #[cfg(desktop)]
    {
        let g = POWER.lock().unwrap_or_else(|e| e.into_inner());
        g.map(|(action, at)| PowerView { action, in_secs: at.saturating_duration_since(Instant::now()).as_secs() })
    }
    #[cfg(mobile)]
    None
}

#[tauri::command]
pub(crate) fn cancel_power() {
    #[cfg(desktop)]
    POWER.lock().unwrap_or_else(|e| e.into_inner()).take();
}

/// Don't wait out the minute.
#[tauri::command]
fn power_now(app: AppHandle) {
    #[cfg(desktop)]
    {
        let due = POWER.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((w, _)) = due {
            std::thread::spawn(move || power(&app, w));
        }
    }
    #[cfg(mobile)]
    let _ = app;
}

/// Whether dm can put this device to sleep or shut it down (not a phone).
#[tauri::command]
pub(crate) fn can_power() -> bool {
    cfg!(desktop)
}

/// Sleep or shut down now. Shutting down quits dm too (saving the queue) once the
/// system has taken the request.
#[cfg(desktop)]
fn power(app: &AppHandle, w: WhenDone) {
    let (r, what) = match w {
        WhenDone::Sleep => (sleep_now(), "Couldn't put the computer to sleep: {error}"),
        WhenDone::ShutDown => (shut_down_now(), "Couldn't shut the computer down: {error}"),
        _ => return,
    };
    match r {
        Ok(()) if w == WhenDone::ShutDown => quit(app),
        Ok(()) => {}
        Err(e) => {
            use tauri_plugin_notification::NotificationExt;
            let lang = app.state::<Queue>().lang();
            let _ = app.notification().builder().title("dm").body(tr(lang, what, &[("error", &e)])).show();
        }
    }
}

#[cfg(desktop)]
fn run_system(program: &str, args: &[&str]) -> Result<(), String> {
    let s = std::process::Command::new(program).args(args).status().map_err(|e| format!("{program}: {e}"))?;
    if s.success() { Ok(()) } else { Err(format!("{program} failed ({s})")) }
}

/// Windows' own programs by their full path, not whatever is first on the PATH.
#[cfg(windows)]
fn system32(exe: &str) -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    format!(r"{root}\System32\{exe}")
}

#[cfg(desktop)]
fn sleep_now() -> Result<(), String> {
    #[cfg(windows)]
    {
        // Sleep, not hibernate; programs may object. It returns once the computer wakes.
        // SAFETY: plain arguments, no pointers.
        let ok = unsafe { windows_sys::Win32::System::Power::SetSuspendState(false, false, false) };
        if ok { Ok(()) } else { Err(std::io::Error::last_os_error().to_string()) }
    }
    #[cfg(target_os = "macos")]
    return run_system("/usr/bin/pmset", &["sleepnow"]);
    #[cfg(target_os = "linux")]
    return run_system("systemctl", &["suspend"]);
}

#[cfg(desktop)]
fn shut_down_now() -> Result<(), String> {
    // Not forced: a program with unsaved work can still ask the user.
    #[cfg(windows)]
    return run_system(&system32("shutdown.exe"), &["/s", "/t", "0"]);
    #[cfg(target_os = "macos")]
    return run_system("/usr/bin/osascript", &["-e", "tell application \"System Events\" to shut down"]);
    #[cfg(target_os = "linux")]
    return run_system("systemctl", &["poweroff"]);
}

/// A system notification for a finished or failed download.
#[cfg(desktop)]
fn notify(app: &AppHandle, n: crate::manager::Notice) {
    use tauri_plugin_notification::NotificationExt;
    let lang = app.state::<Queue>().lang();
    let (title, body) = match n {
        crate::manager::Notice::Finished { name, .. } => (tr(lang, "Download finished", &[]), name),
        crate::manager::Notice::Failed { name, error, .. } => {
            (tr(lang, "Download failed", &[]), tr(lang, "{name}: {error}", &[("name", &name), ("error", &error)]))
        }
        crate::manager::Notice::Threat { name, by, .. } => {
            (tr(lang, "Virus scan: threat found", &[]), tr(lang, "{scanner} flagged {name}", &[("scanner", &by), ("name", &name)]))
        }
    };
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        eprintln!("couldn't show a notification: {e}");
    }
}

/// A message from the browser extension (through dm-host) or from a second launch.
#[cfg(desktop)]
fn on_message(app: &AppHandle, req: Request) -> Reply {
    let q = app.state::<Queue>().inner().clone();
    match req {
        Request::Ping => Reply::ok(),
        Request::Show => {
            show_main(app);
            Reply::ok()
        }
        Request::Download(c) => match q.catch(&c) {
            Err(e) => Reply::err(e),
            Ok(v) if q.browser_ask() => {
                push(app, Intent::Caught(v));
                show_main(app);
                Reply::ok()
            }
            Ok(v) => {
                let name = v.file_name.clone().or_else(|| dm_core::naming::file_name_from_url(&v.url)).unwrap_or_default();
                // A video stream the extension found on a page comes with its playlist's type.
                let stream = v.mime.as_deref().is_some_and(dm_core::stream::is_stream_mime);
                let d = NewDownload { url: v.url, browser: Some(v.token), file_name: v.file_name, stream, ..Default::default() };
                match q.add(d) {
                    Ok(_) => {
                        push(app, Intent::Added { name });
                        Reply::ok()
                    }
                    Err(e) => Reply::err(e),
                }
            }
        },
        Request::Torrent { data, name } => {
            use base64::Engine as _;
            match base64::engine::general_purpose::STANDARD.decode(data.trim()) {
                Ok(bytes) if !bytes.is_empty() => {
                    push(app, Intent::Torrent { bytes, name });
                    show_main(app);
                    Reply::ok()
                }
                _ => Reply::err("That .torrent file came through empty or damaged"),
            }
        }
        Request::Magnet { uri } if uri.trim().to_ascii_lowercase().starts_with("magnet:?") => {
            push(app, Intent::Magnet { uri: uri.trim().to_string() });
            show_main(app);
            Reply::ok()
        }
        Request::Magnet { .. } => Reply::err("That isn't a magnet link"),
        Request::Open { args } => {
            open_args(app, &args);
            // Started with the system while dm already runs: leave the window be.
            if !args.iter().any(|a| a == TRAY_ARG) {
                show_main(app);
            }
            Reply::ok()
        }
    }
}

/// A command line's .torrent files and magnet links (Windows passes them when one is
/// opened with dm).
fn open_args(app: &AppHandle, args: &[String]) {
    for a in args {
        let a = a.trim();
        if a.to_ascii_lowercase().starts_with("magnet:?") {
            push(app, Intent::Magnet { uri: a.to_string() });
        } else if a.to_ascii_lowercase().ends_with(".torrent") && std::path::Path::new(a).is_file() {
            push(app, Intent::TorrentPath { path: a.to_string() });
        }
    }
}

#[tauri::command]
fn set_browser_ask(q: State<'_, Queue>, on: bool) {
    q.set_browser_ask(on)
}

/// Remote control: on or off, its port, whether other devices may connect, and a new
/// password (None keeps the one set). Not callable from remote control itself.
#[tauri::command]
fn set_remote(q: State<'_, Queue>, on: bool, port: u16, others: bool, password: Option<String>) -> Result<(), String> {
    q.set_remote(on, port, others, password)
}

#[tauri::command]
fn set_close_to_tray(q: State<'_, Queue>, on: bool) {
    q.set_close_to_tray(on)
}

/// Started with the system: the window stays in the tray until opened.
#[cfg(desktop)]
const TRAY_ARG: &str = "--tray";

/// How dm starts with the system: this copy of it (the AppImage, not its mount, on
/// Linux), with `--tray`, for this user only (never all users, even when run as admin).
#[cfg(desktop)]
fn launcher() -> Result<auto_launch::AutoLaunch, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    #[cfg(target_os = "linux")]
    let exe = std::env::var_os("APPIMAGE").map(std::path::PathBuf::from).unwrap_or(exe);
    #[cfg(target_os = "macos")]
    let exe = exe.canonicalize().unwrap_or(exe);
    auto_launch::AutoLaunchBuilder::new()
        .set_app_name("dm")
        .set_app_path(&exe.display().to_string())
        .set_args(&[TRAY_ARG])
        .set_windows_enable_mode(auto_launch::WindowsEnableMode::CurrentUser)
        .build()
        .map_err(|e| e.to_string())
}

/// Whether dm starts when the user signs in.
#[cfg(desktop)]
#[tauri::command]
fn autostart() -> bool {
    launcher().and_then(|l| l.is_enabled().map_err(|e| e.to_string())).unwrap_or(false)
}

#[cfg(desktop)]
#[tauri::command]
fn set_autostart(on: bool) -> Result<(), String> {
    let l = launcher()?;
    if l.is_enabled().unwrap_or(false) == on {
        return Ok(());
    }
    if on { l.enable() } else { l.disable() }.map_err(|e| format!("Couldn't change starting with the system: {e}"))
}

#[cfg(mobile)]
#[tauri::command]
fn autostart() -> bool {
    false
}

#[cfg(mobile)]
#[tauri::command]
fn set_autostart(_on: bool) -> Result<(), String> {
    Err("Not on phones".into())
}

/// Keep a login for a site; returns the site's name as dm keeps it.
#[tauri::command]
fn set_login(q: State<'_, Queue>, site: String, user: String, password: Option<String>) -> Result<String, String> {
    q.set_login(&site, &user, password)
}

#[tauri::command]
fn remove_login(q: State<'_, Queue>, site: String) {
    q.remove_login(&site)
}

#[tauri::command]
fn set_seeding(q: State<'_, Queue>, id: u64, rule: crate::torrents::SeedRule) -> Result<(), String> {
    q.set_seeding(id, rule)
}

#[tauri::command]
fn set_files(q: State<'_, Queue>, id: u64, wanted: Vec<usize>) -> Result<(), String> {
    q.set_files(id, wanted)
}

#[tauri::command]
fn set_priority(q: State<'_, Queue>, id: u64, files: Vec<usize>, priority: crate::torrents::Priority) -> Result<(), String> {
    q.set_priority(id, files, priority)
}

#[tauri::command]
fn set_trackers(q: State<'_, Queue>, id: u64, trackers: Vec<String>) -> Result<(), String> {
    q.set_trackers(id, trackers)
}

#[tauri::command]
fn move_download(q: State<'_, Queue>, id: u64, folder: String) -> Result<(), String> {
    q.move_download(id, &folder)
}

#[tauri::command]
fn recheck(q: State<'_, Queue>, id: u64) -> Result<(), String> {
    q.recheck(id)
}

#[tauri::command]
fn reannounce(q: State<'_, Queue>, id: u64) -> Result<(), String> {
    q.reannounce(id)
}

#[tauri::command]
fn set_seed_default(q: State<'_, Queue>, rule: crate::torrents::SeedRule) -> Result<(), String> {
    q.set_seed_default(rule)
}

#[tauri::command]
fn set_listen(q: State<'_, Queue>, listen: crate::torrents::Listen) -> Result<(), String> {
    q.set_listen(listen)
}

#[tauri::command]
fn set_proxy(q: State<'_, Queue>, proxy: Option<crate::manager::ProxyInput>, skip: Vec<String>) -> Result<(), String> {
    q.set_proxy(proxy, skip)
}

#[tauri::command]
fn set_clipboard(q: State<'_, Queue>, on: bool) {
    q.set_clipboard(on)
}

/// A link copied in another program: bring the window up with it, unless it was copied
/// in dm's own window (the user is busy there) or is in the list already.
#[cfg(desktop)]
fn on_copied(app: &AppHandle, o: crate::clipboard::Offer) {
    use crate::clipboard::Offer;
    if app.get_webview_window("main").is_some_and(|w| w.is_focused().unwrap_or(false)) {
        return;
    }
    let i = match o {
        Offer::Link(url) if app.state::<Queue>().duplicate(&url).is_none() => Intent::Copied { url },
        Offer::Link(_) => return,
        Offer::Magnet(uri) => Intent::Magnet { uri },
    };
    push(app, i);
    show_main(app);
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    quit(&app)
}

/// The tray menu's items and their English text (the key to their translation).
#[cfg(desktop)]
const TRAY_ITEMS: [(&str, &str); 4] = [("show", "Show dm"), ("pause_all", "Pause all"), ("resume_all", "Resume all"), ("quit", "Quit dm")];

/// The tray's icon and menu, in `lang`; its items, to change their language later.
#[cfg(desktop)]
fn tray(app: &tauri::App, lang: &str) -> tauri::Result<Vec<MenuItem<tauri::Wry>>> {
    let items = TRAY_ITEMS
        .iter()
        .map(|(id, text)| MenuItem::with_id(app, *id, tr(lang, text, &[]), true, None::<&str>))
        .collect::<tauri::Result<Vec<_>>>()?;
    let [show, pause, resume, quit_item] = &items[..] else { unreachable!() };
    let menu = Menu::with_items(
        app,
        &[show, &PredefinedMenuItem::separator(app)?, pause, resume, &PredefinedMenuItem::separator(app)?, quit_item],
    )?;
    let mut b = TrayIconBuilder::with_id("main")
        .tooltip("dm")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| match e.id.as_ref() {
            "show" => show_main(app),
            "pause_all" => app.state::<Queue>().pause_all(),
            "resume_all" => app.state::<Queue>().resume_all(),
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        b = b.icon(icon.clone());
    }
    b.build(app)?;
    Ok(items)
}

/// "41.5 Mbit/s", in `lang`.
fn speed_text(lang: &str, bps: f64) -> String {
    if bps >= 1e6 {
        tr(lang, "{n} Mbit/s", &[("n", &crate::i18n::decimal(lang, bps / 1e6, 1))])
    } else {
        tr(lang, "{n} kbit/s", &[("n", &crate::i18n::decimal(lang, bps / 1e3, 0))])
    }
}

/// "2 downloading · 41.5 Mbit/s" (or just "dm"), in `lang`, for the tray's tooltip.
#[cfg(desktop)]
fn tooltip(lang: &str, running: usize, bps: f64) -> String {
    if running == 0 {
        return "dm".into();
    }
    let speed = speed_text(lang, bps);
    crate::i18n::trn(lang, running as u64, "dm · {n} downloading · {speed}", "dm · {n} downloading · {speed}", &[("speed", &speed)])
}

/// "2 downloading · 41.5 Mbit/s", in `lang`, for Android's notification while dm
/// downloads (the notification already says it is dm's); None with nothing running.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn busy_text(lang: &str, running: usize, bps: f64) -> Option<String> {
    (running > 0).then(|| {
        let speed = speed_text(lang, bps);
        crate::i18n::trn(lang, running as u64, "{n} downloading · {speed}", "{n} downloading · {speed}", &[("speed", &speed)])
    })
}

#[tauri::command]
fn state(q: State<'_, Queue>) -> View {
    q.view()
}

#[tauri::command]
fn add(q: State<'_, Queue>, download: NewDownload) -> Result<u64, String> {
    q.add(download)
}

#[tauri::command]
fn pause(q: State<'_, Queue>, id: u64) {
    q.pause(id)
}

#[tauri::command]
fn resume(q: State<'_, Queue>, id: u64) {
    q.resume(id)
}

#[tauri::command]
fn pause_all(q: State<'_, Queue>) {
    q.pause_all()
}

#[tauri::command]
fn resume_all(q: State<'_, Queue>) {
    q.resume_all()
}

#[tauri::command]
fn remove(q: State<'_, Queue>, id: u64) {
    q.remove(id)
}

#[tauri::command]
fn clear_done(q: State<'_, Queue>) {
    q.clear_done()
}

#[tauri::command]
fn history(q: State<'_, Queue>) -> Vec<crate::manager::Removed> {
    q.history()
}

#[tauri::command]
fn forget_removed(q: State<'_, Queue>, id: Option<u64>) {
    q.forget_removed(id)
}

#[tauri::command]
fn export_list(q: State<'_, Queue>) -> Result<String, String> {
    q.export_list()
}

#[tauri::command]
fn import_list(q: State<'_, Queue>, text: String) -> Result<crate::manager::ImportReport, String> {
    q.import_list(&text)
}

#[tauri::command]
fn set_network(q: State<'_, Queue>, name: String, on: bool) {
    q.set_network(&name, on)
}

#[tauri::command]
fn set_max_active(q: State<'_, Queue>, n: usize) {
    q.set_max_active(n)
}

#[tauri::command]
fn reset_usage(q: State<'_, Queue>) {
    q.reset_usage()
}

/// `limit`: bytes per `period` (None removes the cap).
#[tauri::command]
fn set_cap(q: State<'_, Queue>, name: String, limit: Option<u64>, period: crate::caps::Period) -> Result<(), String> {
    q.set_cap(&name, limit.map(|l| (l, period)))
}

#[tauri::command]
fn set_schedule(q: State<'_, Queue>, schedule: crate::schedule::Schedule) -> Result<(), String> {
    q.set_schedule(schedule)
}

/// Add and take off tags on downloads.
#[tauri::command]
fn set_tags(q: State<'_, Queue>, ids: Vec<u64>, add: Vec<String>, remove: Vec<String>) -> Result<(), String> {
    q.set_tags(&ids, add, remove)
}

/// Rename a tag everywhere, or (to None) take it off everything.
#[tauri::command]
fn rename_tag(q: State<'_, Queue>, from: String, to: Option<String>) -> Result<(), String> {
    q.rename_tag(&from, to)
}

/// Slow mode on or off (until its set times next switch it).
#[tauri::command]
fn set_slow(q: State<'_, Queue>, on: bool) {
    q.set_slow(on)
}

/// Slow mode's limits and set times.
#[tauri::command]
fn set_slow_settings(q: State<'_, Queue>, limits: crate::manager::SlowLimits, schedule: crate::schedule::Schedule) -> Result<(), String> {
    q.set_slow_settings(limits, schedule)
}

/// When torrent peer connections are encrypted: off, allow, prefer or require.
#[tauri::command]
fn set_encryption(q: State<'_, Queue>, encryption: crate::manager::DmEncryption) {
    q.set_encryption(encryption)
}

/// Whether torrents may also download over metered networks (never uploading over them).
#[tauri::command]
fn set_torrent_metered(q: State<'_, Queue>, on: bool) {
    q.set_torrent_metered(on)
}

#[tauri::command]
fn set_torrent_limits(q: State<'_, Queue>, limits: crate::torrents::SpeedLimits) -> Result<(), String> {
    q.set_torrent_limits(limits)
}

/// The IP block list for torrents: an http(s) address or a file's full path (None: none).
#[tauri::command]
fn set_blocklist(q: State<'_, Queue>, source: Option<String>) -> Result<(), String> {
    q.set_blocklist(source)
}

/// Fetch (or read) the block list again now.
#[tauri::command]
async fn update_blocklist(q: State<'_, Queue>) -> Result<(), String> {
    let q = q.inner().clone();
    q.update_blocklist().await
}

#[tauri::command]
fn set_watch_folder(q: State<'_, Queue>, folder: Option<String>) -> Result<(), String> {
    q.set_watch_folder(folder)
}

#[tauri::command]
fn feeds(q: State<'_, Queue>) -> crate::manager::FeedsView {
    q.feeds()
}

#[tauri::command]
fn add_feed(q: State<'_, Queue>, url: String) -> Result<(), String> {
    if cfg!(target_os = "android") {
        return Err("Torrents aren't available on Android yet: dm can't keep them off mobile data there".into());
    }
    q.add_feed(&url)
}

#[tauri::command]
fn remove_feed(q: State<'_, Queue>, url: String) {
    q.remove_feed(&url)
}

#[tauri::command]
fn refresh_feeds(q: State<'_, Queue>) {
    q.refresh_feeds()
}

#[tauri::command]
fn set_feed_rules(q: State<'_, Queue>, rules: Vec<crate::rss::Rule>) -> Result<(), String> {
    q.set_feed_rules(rules)
}

#[tauri::command]
fn set_feed_interval(q: State<'_, Queue>, minutes: u32) -> Result<(), String> {
    q.set_feed_interval(minutes)
}

/// The fetched entries a rule would add, for the rule dialog.
#[tauri::command]
fn preview_rule(q: State<'_, Queue>, rule: crate::rss::Rule) -> Vec<crate::manager::Matched> {
    q.preview_rule(&rule)
}

/// Add one entry of a feed now, whatever the rules say.
#[tauri::command]
async fn add_feed_item(q: State<'_, Queue>, url: String, id: String) -> Result<(), String> {
    let q = q.inner().clone();
    q.add_feed_item(&url, &id).await
}

/// Make a torrent of the user's files, save it, and share it if asked.
#[tauri::command]
async fn create_torrent(q: State<'_, Queue>, create: crate::manager::NewCreate) -> Result<crate::manager::CreatedView, String> {
    if cfg!(target_os = "android") && create.seed {
        return Err("Torrents aren't available on Android yet: dm can't keep them off mobile data there".into());
    }
    let q = q.inner().clone();
    q.create_torrent(create).await
}

#[tauri::command]
fn creating(q: State<'_, Queue>) -> Option<crate::manager::MakingView> {
    q.creating()
}

#[tauri::command]
fn cancel_create(q: State<'_, Queue>) {
    q.cancel_create()
}

#[tauri::command]
fn search_sources(q: State<'_, Queue>) -> Vec<crate::manager::SearchSourceView> {
    q.search_sources()
}

/// Add a search source, or change the one called `old` (keeping its key if none is given).
#[tauri::command]
fn set_search_source(q: State<'_, Queue>, old: Option<String>, name: String, url: String, key: Option<String>) -> Result<(), String> {
    q.set_search_source(old.as_deref(), &name, &url, key)
}

#[tauri::command]
fn remove_search_source(q: State<'_, Queue>, name: String) {
    q.remove_search_source(&name)
}

#[tauri::command]
fn enable_search_source(q: State<'_, Queue>, name: String, on: bool) {
    q.enable_search_source(&name, on)
}

#[tauri::command]
async fn search_torrents(q: State<'_, Queue>, query: String) -> Result<crate::manager::SearchResults, String> {
    if cfg!(target_os = "android") {
        return Err("Torrents aren't available on Android yet: dm can't keep them off mobile data there".into());
    }
    let q = q.inner().clone();
    q.search(&query).await
}

/// A search result's .torrent file, or the magnet link it leads to.
#[tauri::command]
async fn fetch_result(q: State<'_, Queue>, url: String) -> Result<crate::manager::Fetched, String> {
    let q = q.inner().clone();
    q.fetch_result(&url).await
}

#[tauri::command]
fn set_super_seed(q: State<'_, Queue>, id: u64, on: bool) -> Result<(), String> {
    q.set_super_seed(id, on)
}

#[tauri::command]
fn set_torrent_nets(q: State<'_, Queue>, ids: Vec<u64>, off: Vec<String>) -> Result<(), String> {
    q.set_torrent_nets(&ids, off)
}

#[tauri::command]
fn set_torrent_limit(q: State<'_, Queue>, id: u64, limits: crate::torrents::SpeedLimits) -> Result<(), String> {
    q.set_torrent_limit(id, limits)
}

#[tauri::command]
fn duplicate(q: State<'_, Queue>, url: String) -> Option<crate::manager::JobView> {
    q.duplicate(&url)
}

#[tauri::command]
fn set_url(q: State<'_, Queue>, id: u64, url: String) -> Result<(), String> {
    q.set_url(id, &url)
}

#[tauri::command]
fn move_jobs(q: State<'_, Queue>, ids: Vec<u64>, to: crate::manager::Move) {
    q.move_jobs(&ids, to)
}

#[tauri::command]
fn set_notify(q: State<'_, Queue>, on: bool) {
    q.set_notify(on)
}

/// The page, starting: the language to show. `browser` is the languages the page's
/// browser says the user reads (for a system that doesn't say).
#[tauri::command]
fn language(q: State<'_, Queue>, browser: Vec<String>) -> crate::i18n::LanguageView {
    q.page_language(browser)
}

#[tauri::command]
fn set_language(q: State<'_, Queue>, language: String) -> Result<crate::i18n::LanguageView, String> {
    q.set_language(&language)
}

#[tauri::command]
fn set_folder(q: State<'_, Queue>, folder: Option<String>, by_category: bool) -> Result<(), String> {
    q.set_folder(folder, by_category)
}

#[tauri::command]
fn set_web_limit(q: State<'_, Queue>, limit: Option<u32>) -> Result<(), String> {
    q.set_web_limit(limit)
}

#[tauri::command]
fn set_limit(q: State<'_, Queue>, id: u64, limit: Option<u32>) -> Result<(), String> {
    q.set_limit(id, limit)
}

#[tauri::command]
fn set_when_done(q: State<'_, Queue>, when: crate::schedule::WhenDone) {
    q.set_when_done(when)
}

#[tauri::command]
fn reset_cap(q: State<'_, Queue>, name: String) {
    q.reset_cap(&name)
}

#[tauri::command]
fn add_mirrors(q: State<'_, Queue>, id: u64, urls: Vec<String>) -> Result<(), String> {
    q.add_mirrors(id, &urls)
}

#[tauri::command]
fn remove_mirror(q: State<'_, Queue>, id: u64, url: String) {
    q.remove_mirror(id, &url)
}

#[tauri::command]
fn mirror_groups(q: State<'_, Queue>) -> Vec<MirrorGroup> {
    q.groups()
}

#[tauri::command]
fn set_mirror_groups(q: State<'_, Queue>, groups: Vec<MirrorGroup>) -> Result<(), String> {
    q.set_groups(groups)
}

#[tauri::command]
fn set_lookup_network(q: State<'_, Queue>, name: Option<String>) {
    q.set_lookup_network(name)
}

/// Look for mirrors and a published SHA-256 of a link (over the lookup network).
#[tauri::command]
async fn find_mirrors(q: State<'_, Queue>, url: String, browser: Option<u64>) -> Result<Value, String> {
    let q = q.inner().clone();
    let (network, found) = q.find_mirrors(&url, browser).await?;
    Ok(json!({ "network": network, "found": found }))
}

/// Scanning and unpacking finished downloads.
#[tauri::command]
fn set_after(q: State<'_, Queue>, after: crate::manager::AfterSettings) -> Result<(), String> {
    q.set_after(after)
}

/// Right-click → Scan for viruses.
#[tauri::command]
fn scan_now(q: State<'_, Queue>, id: u64) -> Result<(), String> {
    q.scan_now(id)
}

/// Right-click → Unpack.
#[tauri::command]
fn unpack_now(q: State<'_, Queue>, id: u64) -> Result<(), String> {
    q.unpack_now(id)
}

/// The links of a web page, for the site grabber (over the lookup network).
#[tauri::command]
async fn grab_page(q: State<'_, Queue>, url: String, deeper: bool) -> Result<Value, String> {
    let q = q.inner().clone();
    let (network, grabbed) = q.grab_page(&url, deeper).await?;
    Ok(json!({ "network": network, "grabbed": grabbed }))
}

/// A video stream's qualities and length, and whether dm can download it (over the
/// lookup network).
#[tauri::command]
async fn inspect_stream(q: State<'_, Queue>, url: String, browser: Option<u64>) -> Result<Value, String> {
    let q = q.inner().clone();
    let (network, info) = q.inspect_stream(&url, browser).await?;
    Ok(json!({ "network": network, "info": info }))
}

/// Try servers: same file? how fast? (256 KiB each, over the lookup network).
#[tauri::command]
async fn test_mirrors(
    q: State<'_, Queue>,
    urls: Vec<String>,
    size: Option<u64>,
    browser: Option<u64>,
) -> Result<Value, String> {
    let q = q.inner().clone();
    let (network, results) = q.test_mirrors(&urls, size, browser).await?;
    Ok(json!({ "network": network, "results": results }))
}

/// A torrent's name, size and files (from a .torrent file or a magnet link), read
/// without starting it.
#[tauri::command]
fn torrent_info(q: State<'_, Queue>, source: crate::torrents::Source) -> Result<crate::torrents::Info, String> {
    if cfg!(target_os = "android") {
        return Err("Torrents aren't available on Android yet: dm can't keep them off mobile data there".into());
    }
    q.torrent_info(&source)
}

#[tauri::command]
fn add_torrent(q: State<'_, Queue>, torrent: crate::torrents::NewTorrent) -> Result<u64, String> {
    // Android gives an app no way to keep the torrent library's own sockets on Wi-Fi,
    // and torrents must never use mobile data.
    if cfg!(target_os = "android") {
        return Err("Torrents aren't available on Android yet: dm can't keep them off mobile data there".into());
    }
    q.add_torrent(torrent)
}

/// Open a finished download with its default app.
#[cfg(mobile)]
#[tauri::command]
fn open_file(_q: State<'_, Queue>, _id: u64) -> Result<(), String> {
    Err("Open it from the phone's Files app (Downloads)".into())
}

#[cfg(mobile)]
#[tauri::command]
fn reveal(_q: State<'_, Queue>, _id: u64) -> Result<(), String> {
    Err("It is in the phone's Downloads folder".into())
}

/// Open a finished download with its default app.
#[cfg(desktop)]
#[tauri::command]
fn open_file(q: State<'_, Queue>, id: u64) -> Result<(), String> {
    let (path, exists) = q.location(id).ok_or("No such download")?;
    if !exists {
        return Err("The file isn't there (moved or deleted?)".into());
    }
    // Explorer opens a file with its default app. (Not `cmd /c start`: cmd would
    // expand %...% in a file name taken from a URL.)
    let mut cmd = std::process::Command::new(opener());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.raw_arg(format!("\"{}\"", path.display()));
    }
    #[cfg(not(windows))]
    cmd.arg(&path);
    cmd.spawn().map(|_| ()).map_err(|e| format!("Couldn't open it: {e}"))
}

/// Show a download in Explorer: the file selected when it's finished, else its folder.
#[cfg(desktop)]
#[tauri::command]
fn reveal(q: State<'_, Queue>, id: u64) -> Result<(), String> {
    let (path, exists) = q.location(id).ok_or("No such download")?;
    let mut cmd = std::process::Command::new(opener());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if exists {
            cmd.raw_arg(format!("/select,\"{}\"", path.display()));
        } else if let Some(dir) = path.parent() {
            cmd.raw_arg(format!("\"{}\"", dir.display()));
        }
    }
    // Finder selects the file; Linux file managers get its folder.
    #[cfg(target_os = "macos")]
    if exists {
        cmd.arg("-R").arg(&path);
    } else {
        cmd.arg(path.parent().unwrap_or(&path));
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = exists;
        cmd.arg(path.parent().unwrap_or(&path));
    }
    cmd.spawn().map(|_| ()).map_err(|e| format!("Couldn't open the folder: {e}"))
}

/// The system's "open this" program.
#[cfg(desktop)]
fn opener() -> &'static str {
    if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    }
}

/// A portable copy has `portable.txt` next to the program: dm then keeps its queue,
/// settings and torrent state in `data` beside it, not in the user's app-data folder.
#[cfg(desktop)]
fn portable_data() -> Option<std::path::PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    dir.join("portable.txt").is_file().then(|| dir.join("data"))
}

/// Whether dm can create files in `dir`.
#[cfg(mobile)]
fn writable(dir: &std::path::Path) -> bool {
    let probe = dir.join(".dm-write-test");
    let ok = std::fs::create_dir_all(dir).is_ok() && std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// The app: `main` on the desktop, the entry point on Android.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Downloads run on their own runtime, which lives as long as the process.
    let rt: &'static tokio::runtime::Runtime = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("dm-download")
            .build()
            .expect("tokio runtime"),
    ));

    // One dm per user: if another already has the pipe, hand it this launch's command
    // line (a .torrent or magnet link Windows opened with dm) and leave.
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(desktop)]
    let pipe = dm_host::pipe_name();
    #[cfg(desktop)]
    let server = {
        let claimed = {
            let _rt = rt.enter();
            crate::bridge::claim(&pipe)
        };
        match claimed {
            Ok(s) => s,
            Err(e) => {
                let open = Request::Open { args: args.clone() };
                for _ in 0..20 {
                    if dm_host::send(&open, Duration::from_secs(5)).is_ok() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                eprintln!("dm is already running but didn't answer ({e})");
                return;
            }
        }
    };

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            #[cfg(desktop)]
            let folder = app.path().download_dir().unwrap_or_else(|_| std::env::temp_dir());
            // Android: the shared Downloads folder if dm may write there, else the app's
            // own folder (the temporary folder isn't writable for apps).
            #[cfg(mobile)]
            let folder = {
                let own = app.path().app_local_data_dir().map(|d| d.join("Downloads")).unwrap_or_else(|_| std::env::temp_dir());
                let _ = std::fs::create_dir_all(&own);
                app.path().download_dir().ok().filter(|d| writable(d)).unwrap_or(own)
            };
            // A portable copy keeps everything next to itself; an installed one in the
            // user's app-data folder.
            #[cfg(desktop)]
            let portable = portable_data();
            #[cfg(mobile)]
            let portable: Option<std::path::PathBuf> = None;
            let data = portable.clone().or_else(|| app.path().app_local_data_dir().ok());
            let store = data.as_ref().map(|d| d.join("queue.json"));
            // SFTP servers' host keys, learned the first time and checked after.
            let base = dm_core::Options { known_hosts: data.as_ref().map(|d| d.join("known_hosts")), ..Default::default() };
            // The window is made here rather than from tauri.conf.json, so a portable copy
            // can keep the web view's own files (cache, local storage) next to it too.
            let window = app.config().app.windows.first().cloned().ok_or("no window in tauri.conf.json")?;
            #[cfg_attr(mobile, allow(unused_mut))]
            let mut window = tauri::WebviewWindowBuilder::from_config(app.handle(), &window)?;
            #[cfg(desktop)]
            if let Some(d) = &portable {
                window = window.data_directory(d.join("webview"));
            }
            #[cfg(desktop)]
            let in_tray = args.iter().any(|a| a == TRAY_ARG);
            #[cfg(desktop)]
            if in_tray {
                window = window.visible(false);
            }
            window.build()?;
            #[cfg(desktop)]
            if in_tray {
                note_shown(app.handle(), false);
            }
            #[cfg(not(target_os = "android"))]
            let discover: crate::manager::Discover = Arc::new(dm_core::discover);
            #[cfg(target_os = "android")]
            let discover: crate::manager::Discover = Arc::new(crate::android::discover);
            let q = Manager::new(rt.handle().clone(), discover, store, folder, base);
            app.manage(q.clone());
            app.manage(Intents::default());
            let handle = app.handle().clone();
            q.on_done(Arc::new(move |w| when_done(&handle, w)));
            open_args(app.handle(), &args);

            #[cfg(desktop)]
            {
            let handle = app.handle().clone();
            rt.spawn(crate::bridge::serve(pipe, server, Arc::new(move |req| on_message(&handle, req))));
            rt.spawn(crate::remote::run(q.clone()));

            let mut lang = q.lang();
            let items = tray(app, lang)?;
            let handle = app.handle().clone();
            q.on_notice(Arc::new(move |n| notify(&handle, n)));
            let (handle, watching) = (app.handle().clone(), q.clone());
            crate::clipboard::watch(move || watching.clipboard(), move |o| on_copied(&handle, o));
            let handle = app.handle().clone();
            rt.spawn(async move {
                let mut last = String::new();
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    // The language changed (chosen, or first known as the page starts).
                    if q.lang() != lang {
                        lang = q.lang();
                        for (item, (_, text)) in items.iter().zip(TRAY_ITEMS) {
                            let _ = item.set_text(tr(lang, text, &[]));
                        }
                        last.clear();
                    }
                    let (n, bps) = q.activity();
                    let tip = tooltip(lang, n, bps);
                    if tip != last
                        && let Some(t) = handle.tray_by_id("main")
                    {
                        let _ = t.set_tooltip(Some(&tip));
                        last = tip;
                    }
                }
            });
            }

            // Android pauses an app it can't see, and may end it: while something
            // downloads, a foreground service (DownloadService.kt) keeps dm running, with
            // a notification saying what it is doing.
            #[cfg(target_os = "android")]
            rt.spawn(async move {
                let mut last: Option<String> = None;
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    let lang = q.lang();
                    let (n, bps) = q.activity();
                    let text = busy_text(lang, n, bps);
                    if text != last {
                        let channel = tr(lang, "Downloads", &[]);
                        let t = text.clone();
                        match tokio::task::spawn_blocking(move || crate::android::keep_running(t.as_deref(), &channel)).await {
                            Ok(Err(e)) => eprintln!("dm: couldn't update the download notification: {e}"),
                            Err(e) => eprintln!("dm: couldn't update the download notification: {e}"),
                            Ok(Ok(())) => {}
                        }
                        last = text;
                    }
                }
            });
            Ok(())
        });
    #[cfg(desktop)]
    let app = app.on_window_event(|w, e| {
            if w.label() != "main" {
                return;
            }
            match e {
                // The close button hides the window; dm keeps downloading in the tray.
                WindowEvent::CloseRequested { api, .. }
                    if !QUITTING.load(Ordering::SeqCst)
                        && w.app_handle().state::<Queue>().close_to_tray() =>
                {
                    api.prevent_close();
                    let _ = w.hide();
                    note_shown(w.app_handle(), false);
                }
                // Minimizing and restoring arrive as resizes.
                WindowEvent::Resized(_) | WindowEvent::Focused(true) => {
                    let shown = w.is_visible().unwrap_or(true) && !w.is_minimized().unwrap_or(false);
                    note_shown(w.app_handle(), shown);
                }
                _ => {}
            }
        });
    let app = app
        .invoke_handler(tauri::generate_handler![
            state,
            window_shown,
            add,
            pause,
            resume,
            pause_all,
            resume_all,
            remove,
            clear_done,
            history,
            forget_removed,
            export_list,
            import_list,
            set_network,
            set_cap,
            reset_cap,
            set_schedule,
            set_when_done,
            power_pending,
            cancel_power,
            power_now,
            can_power,
            set_torrent_limits,
            set_encryption,
            set_torrent_metered,
            set_slow,
            set_tags,
            rename_tag,
            set_slow_settings,
            set_web_limit,
            set_limit,
            set_folder,
            set_notify,
            language,
            set_language,
            move_jobs,
            duplicate,
            set_url,
            set_max_active,
            reset_usage,
            reveal,
            open_file,
            add_mirrors,
            remove_mirror,
            mirror_groups,
            set_mirror_groups,
            set_lookup_network,
            find_mirrors,
            grab_page,
            set_after,
            scan_now,
            unpack_now,
            inspect_stream,
            test_mirrors,
            torrent_info,
            add_torrent,
            take_intents,
            set_browser_ask,
            set_close_to_tray,
            set_remote,
            set_clipboard,
            set_proxy,
            set_listen,
            set_seeding,
            set_seed_default,
            recheck,
            reannounce,
            set_files,
            set_priority,
            set_trackers,
            move_download,
            set_torrent_limit,
            set_super_seed,
            set_torrent_nets,
            set_watch_folder,
            set_blocklist,
            update_blocklist,
            feeds,
            add_feed,
            remove_feed,
            refresh_feeds,
            set_feed_rules,
            set_feed_interval,
            preview_rule,
            add_feed_item,
            create_torrent,
            creating,
            cancel_create,
            search_sources,
            set_search_source,
            remove_search_source,
            enable_search_source,
            search_torrents,
            fetch_result,
            set_login,
            remove_login,
            autostart,
            set_autostart,
            quit_app
        ])
        .build(tauri::generate_context!())
        .expect("failed to start the app");

    app.run(|app, event| match event {
        // The window really closing (quitting, or close-to-tray off) ends the app.
        // Downloads stop here, with their journals saved, rather than only on the exit
        // event: once a test left the process running windowless, still downloading,
        // after the window had closed.
        RunEvent::WindowEvent { label, event: WindowEvent::Destroyed, .. } if label == "main" => {
            app.state::<Queue>().shutdown();
            app.exit(0);
        }
        RunEvent::Exit => app.state::<Queue>().shutdown(),
        _ => {}
    });
}

#[cfg(all(test, desktop))]
mod tests {
    /// Android's notification while dm downloads, in the user's language; none once
    /// nothing runs (the service then stops).
    #[test]
    fn androids_notification_says_what_downloads_and_goes_with_nothing_running() {
        assert_eq!(super::busy_text("en", 0, 0.0), None);
        assert_eq!(super::busy_text("en", 1, 41_500_000.0).as_deref(), Some("1 downloading · 41.5 Mbit/s"));
        assert_eq!(super::busy_text("de", 2, 800_000.0).as_deref(), Some("2 Downloads laufen · 800 kbit/s"));
        assert_eq!(super::busy_text("ru", 3, 2_000_000.0).as_deref(), Some("Загружаются 3 · 2,0 Мбит/с"));
    }

    /// Each platform's config, laid over tauri.conf.json the way Tauri does (RFC 7396:
    /// a list is replaced whole), still says not to make the window: setup makes `main`,
    /// and a second one by Tauri stops the app at start ("a webview with label `main`
    /// already exists"), which is what Android's own window list once did.
    #[test]
    fn no_platform_config_makes_the_window_twice() {
        fn merge(base: &mut serde_json::Value, patch: &serde_json::Value) {
            match (base, patch) {
                (serde_json::Value::Object(b), serde_json::Value::Object(p)) => {
                    for (k, v) in p {
                        if v.is_null() {
                            b.remove(k);
                        } else {
                            merge(b.entry(k.clone()).or_insert(serde_json::Value::Null), v);
                        }
                    }
                }
                (b, p) => *b = p.clone(),
            }
        }
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |name: &str| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(dir.join(name)).unwrap()).unwrap()
        };
        let mut configs = vec![("tauri.conf.json".to_string(), read("tauri.conf.json"))];
        for e in std::fs::read_dir(dir).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            if name.starts_with("tauri.") && name.ends_with(".conf.json") {
                let mut c = read("tauri.conf.json");
                merge(&mut c, &read(&name));
                configs.push((name, c));
            }
        }
        assert!(configs.iter().any(|(n, _)| n == "tauri.android.conf.json"), "Android's config wasn't found");
        for (name, c) in configs {
            let windows = c["app"]["windows"].as_array().unwrap_or_else(|| panic!("{name}: no window list"));
            assert_eq!(windows.len(), 1, "{name}: setup makes only the first window");
            let w = &windows[0];
            assert_eq!(w["label"], "main", "{name}: the window isn't labelled main");
            assert_eq!(w["create"], false, "{name}: Tauri would make the window as well as setup");
        }
    }

    /// Starting with the system, turned on and off for real: on CI only, since it
    /// changes the user's sign-in programs.
    #[test]
    fn starting_with_the_system_is_turned_on_and_off() {
        if std::env::var_os("GITHUB_ACTIONS").is_none() {
            eprintln!("skipped: changes this user's sign-in programs (runs on CI)");
            return;
        }
        let entry = || -> String {
            #[cfg(windows)]
            {
                let o = std::process::Command::new("reg")
                    .args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "dm"])
                    .output()
                    .unwrap();
                String::from_utf8_lossy(&o.stdout).into_owned()
            }
            #[cfg(target_os = "macos")]
            {
                let home = std::env::var("HOME").unwrap();
                std::fs::read_to_string(format!("{home}/Library/LaunchAgents/dm.plist")).unwrap_or_default()
            }
            #[cfg(target_os = "linux")]
            {
                let home = std::env::var("HOME").unwrap();
                std::fs::read_to_string(format!("{home}/.config/autostart/dm.desktop")).unwrap_or_default()
            }
        };
        let exe = std::env::current_exe().unwrap();
        let exe_name = exe.file_name().unwrap().to_str().unwrap();

        super::set_autostart(true).unwrap();
        assert!(super::autostart());
        let e = entry();
        println!("{e}");
        assert!(e.contains(exe_name) && e.contains(super::TRAY_ARG), "{e}");
        // Turning it on again changes nothing.
        super::set_autostart(true).unwrap();

        super::set_autostart(false).unwrap();
        assert!(!super::autostart());
        assert!(!entry().contains(exe_name));
        super::set_autostart(false).unwrap();
    }
}
