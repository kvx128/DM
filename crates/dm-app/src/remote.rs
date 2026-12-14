//! Remote control: dm's own page and its commands over HTTP, for a browser on this
//! computer or, if the user allows it, on another device at home. Off until turned on in
//! Settings with a password; who may connect is decided in `manager/remote.rs`.
//!
//! - `GET /` is the same page as the window's, which then calls `POST /api/<command>`
//!   with a JSON object of arguments (as the window calls the app) and an
//!   `Authorization: Bearer <token>` header. `POST /api/login` with `{"password": …}`
//!   gives the token.
//! - Only the commands in [`COMMANDS`] can be called: none that runs or shows files on
//!   this computer, quits dm, powers the computer off now, or changes remote control.
//! - Plain HTTP: the password and everything else cross the network unencrypted.

use crate::manager::{Bind, LoginError, Manager};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::{IncomingStream, Listener};
use serde::Serialize;
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

type Q = Arc<Manager>;

const INDEX: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const I18N_JS: &str = include_str!("../ui/i18n.js");
const STYLES: &str = include_str!("../ui/styles.css");
/// Tells the page it is remote (it then calls the API, and never shows sample data). In
/// the page itself, so the page can't load without it.
const REMOTE_MARK: &str = r#"<meta name="dm-remote" content="1">"#;
/// Requests up to this size (a .torrent file sent as base64 is the largest).
const MAX_BODY: usize = 32 << 20;

/// Serve remote control while it is on, wherever its settings say; for as long as dm runs.
pub async fn run(q: Q) {
    let mut rx = q.remote_bind();
    loop {
        let bind = *rx.borrow_and_update();
        let serving = async {
            match bind {
                Some(b) => serve(q.clone(), b).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = serving => {}
            changed = rx.changed() => if changed.is_err() { return },
        }
    }
}

/// Listen as `b` says until dropped (or, if the port can't be had, say why and wait).
async fn serve(q: Q, b: Bind) {
    let main = if b.others { IpAddr::V4(Ipv4Addr::UNSPECIFIED) } else { IpAddr::V4(Ipv4Addr::LOCALHOST) };
    let v4 = match tokio::net::TcpListener::bind(SocketAddr::new(main, b.port)).await {
        Ok(l) => l,
        Err(e) => {
            q.set_remote_error(Some(format!("Can't listen on port {}: {e}", b.port)));
            return std::future::pending().await;
        }
    };
    // This computer's IPv6 address too, if it has one. (Other devices reach dm over IPv4.)
    let v6 = tokio::net::TcpListener::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), b.port)).await.ok();
    q.set_remote_error(None);
    let app = router(q.clone());
    let one = |l| {
        let app = app.clone();
        let q = q.clone();
        async move {
            let _ = axum::serve(Guarded { l, q }, app.into_make_service_with_connect_info::<Peer>()).await;
        }
    };
    match v6 {
        Some(v6) => {
            tokio::join!(one(v4), one(v6));
        }
        None => one(v4).await,
    }
}

/// A listener that drops connections remote control doesn't take.
struct Guarded {
    l: tokio::net::TcpListener,
    q: Q,
}

impl Listener for Guarded {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (io, peer) = Listener::accept(&mut self.l).await;
            if io.local_addr().is_ok_and(|local| self.q.remote_allowed(local, peer)) {
                return (io, peer);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.l.local_addr()
    }
}

/// Both ends of a connection, for the check made on every request.
#[derive(Clone, Copy, Debug)]
struct Peer {
    local: SocketAddr,
    peer: SocketAddr,
}

impl axum::extract::connect_info::Connected<IncomingStream<'_, Guarded>> for Peer {
    fn connect_info(s: IncomingStream<'_, Guarded>) -> Self {
        let peer = *s.remote_addr();
        Peer { local: s.io().local_addr().unwrap_or(peer), peer }
    }
}

fn router(q: Q) -> Router {
    let names = Arc::new(own_names());
    Router::new()
        .route("/", get(|State(q): State<Q>| async move { page(index(q.lang()), "text/html") }))
        .route("/app.js", get(|| async { page(APP_JS.into(), "text/javascript") }))
        .route("/i18n.js", get(|| async { page(I18N_JS.into(), "text/javascript") }))
        .route("/i18n/{file}", get(catalogue))
        .route("/styles.css", get(|| async { page(STYLES.into(), "text/css") }))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/{cmd}", post(command))
        .layer(middleware::from_fn_with_state((q.clone(), names), guard))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
        .with_state(q)
}

/// The page, marked as remote and with the language to show (as dm shows it here, so
/// even the sign-in is in it).
fn index(lang: &str) -> String {
    INDEX.replacen("<head>", &format!("<head>\n  {REMOTE_MARK}\n  <meta name=\"dm-lang\" content=\"{lang}\">"), 1)
}

/// A language's catalogue, `/i18n/<code>.js`.
async fn catalogue(axum::extract::Path(file): axum::extract::Path<String>) -> Response {
    let found = file.strip_suffix(".js").and_then(|code| crate::i18n::LANGUAGES.iter().find(|l| l.code == code));
    match found {
        Some(l) => page(l.catalogue.into(), "text/javascript"),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn page(body: String, kind: &'static str) -> Response {
    ([(header::CONTENT_TYPE, HeaderValue::from_static(kind))], body).into_response()
}

/// Every request: still allowed from where it comes, to a name that is this computer's
/// (a page elsewhere that points its own name at this computer gets nothing), and, if
/// a browser says where it was sent from, from dm's own page.
async fn guard(State((q, names)): State<(Q, Arc<Vec<String>>)>, ConnectInfo(p): ConnectInfo<Peer>, req: Request, next: Next) -> Response {
    let bind = *q.remote_bind().borrow();
    if bind.is_none_or(|b| b.port != p.local.port()) || !q.remote_allowed(p.local, p.peer) {
        return fail(StatusCode::FORBIDDEN, "Remote control doesn't take connections from there");
    }
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    if !host_ok(host, &names) {
        return fail(StatusCode::FORBIDDEN, "Open dm by this computer's address or name");
    }
    if let Some(origin) = req.headers().get(header::ORIGIN)
        && origin.to_str().ok().and_then(|o| o.split_once("://")).map(|(_, h)| h) != Some(host)
    {
        return fail(StatusCode::FORBIDDEN, "Not from dm's own page");
    }
    let mut r = next.run(req).await;
    let h = r.headers_mut();
    for (k, v) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'; form-action 'self'",
        ),
    ] {
        h.insert(k, HeaderValue::from_static(v));
    }
    r
}

/// The computer's own names (besides its addresses and `localhost`), lower case.
fn own_names() -> Vec<String> {
    let me = gethostname::gethostname().to_string_lossy().to_lowercase();
    if me.is_empty() {
        return Vec::new();
    }
    std::iter::once(me.clone())
        .chain([".local", ".lan", ".home", ".home.arpa", ".internal"].iter().map(|s| format!("{me}{s}")))
        .collect()
}

/// `host` (a Host header) is an address, `localhost`, or one of this computer's names.
fn host_ok(host: &str, names: &[String]) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => return v6.split_once(']').is_some_and(|(a, port)| a.parse::<Ipv6Addr>().is_ok() && (port.is_empty() || port.starts_with(':'))),
        None => host.rsplit_once(':').map_or(host, |(h, _)| h),
    };
    let name = name.trim_end_matches('.').to_lowercase();
    !name.is_empty() && (name.parse::<Ipv4Addr>().is_ok() || name == "localhost" || names.contains(&name))
}

fn fail(code: StatusCode, msg: &str) -> Response {
    (code, axum::Json(json!({ "error": msg }))).into_response()
}

fn token(h: &HeaderMap) -> Option<&str> {
    h.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

#[derive(serde::Deserialize)]
struct Login {
    password: String,
}

async fn login(State(q): State<Q>, axum::Json(l): axum::Json<Login>) -> Response {
    let q2 = q.clone();
    // PBKDF2 takes a while: not on a thread that serves other requests.
    match tokio::task::spawn_blocking(move || q2.remote_login(&l.password)).await {
        Ok(Ok(token)) => axum::Json(json!({ "token": token })).into_response(),
        Ok(Err(LoginError::Wrong)) => fail(StatusCode::UNAUTHORIZED, "Wrong password"),
        Ok(Err(LoginError::Wait(s))) => fail(StatusCode::TOO_MANY_REQUESTS, &format!("Too many tries: wait {s} s")),
        Ok(Err(LoginError::Off)) | Err(_) => fail(StatusCode::SERVICE_UNAVAILABLE, "Remote control is off"),
    }
}

async fn logout(State(q): State<Q>, h: HeaderMap) -> StatusCode {
    if let Some(t) = token(&h) {
        q.remote_logout(t);
    }
    StatusCode::NO_CONTENT
}

async fn command(State(q): State<Q>, Path(cmd): Path<String>, h: HeaderMap, body: Bytes) -> Response {
    if !token(&h).is_some_and(|t| q.remote_token_ok(t)) {
        return fail(StatusCode::UNAUTHORIZED, "Log in first");
    }
    let args: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(Value::Null) => json!({}),
            Ok(v) => v,
            Err(e) => return fail(StatusCode::BAD_REQUEST, &format!("Not JSON: {e}")),
        }
    };
    match dispatch(&q, &cmd, args).await {
        Ok(v) => axum::Json(v).into_response(),
        Err(Fail::NotFound) => fail(StatusCode::NOT_FOUND, "No such command here"),
        Err(Fail::Bad(e)) => fail(StatusCode::BAD_REQUEST, &e),
    }
}

#[derive(Debug)]
enum Fail {
    NotFound,
    Bad(String),
}

fn ok<T>(t: T) -> Result<T, String> {
    Ok(t)
}

fn reply<T: Serialize>(r: Result<T, String>) -> Result<Value, Fail> {
    r.map_err(Fail::Bad).and_then(|t| serde_json::to_value(t).map_err(|e| Fail::Bad(e.to_string())))
}

/// The commands, with their arguments named as the page sends them (camelCase, as Tauri
/// takes them), and the list of their names.
macro_rules! commands {
    ($q:ident; $( $cmd:ident ( $($a:ident : $t:ty),* ) => $body:expr ; )*) => {
        /// The commands remote control answers.
        pub const COMMANDS: &[&str] = &[$(stringify!($cmd)),*];

        // (Commands that answer nothing give `ok(())`.)
        #[allow(clippy::unit_arg)]
        async fn dispatch($q: &Q, cmd: &str, args: Value) -> Result<Value, Fail> {
            match cmd {
                $( stringify!($cmd) => {
                    #[derive(serde::Deserialize)]
                    #[serde(rename_all = "camelCase")]
                    struct Args { $($a: $t),* }
                    let Args { $($a),* } = serde_json::from_value(args)
                        .map_err(|e| Fail::Bad(format!("Wrong arguments for {cmd}: {e}")))?;
                    reply($body)
                } )*
                _ => Err(Fail::NotFound),
            }
        }
    };
}

use crate::manager as m;
use crate::torrents as t;

commands! { q;
    state() => ok(q.view());
    add(download: m::NewDownload) => q.add(download);
    pause(id: u64) => ok(q.pause(id));
    resume(id: u64) => ok(q.resume(id));
    pause_all() => ok(q.pause_all());
    resume_all() => ok(q.resume_all());
    remove(id: u64) => ok(q.remove(id));
    clear_done() => ok(q.clear_done());
    set_network(name: String, on: bool) => ok(q.set_network(&name, on));
    set_max_active(n: usize) => ok(q.set_max_active(n));
    reset_usage() => ok(q.reset_usage());
    set_cap(name: String, limit: Option<u64>, period: crate::caps::Period) => q.set_cap(&name, limit.map(|l| (l, period)));
    set_schedule(schedule: crate::schedule::Schedule) => q.set_schedule(schedule);
    set_torrent_limits(limits: t::SpeedLimits) => q.set_torrent_limits(limits);
    set_encryption(encryption: crate::manager::DmEncryption) => ok(q.set_encryption(encryption));
    set_torrent_metered(on: bool) => ok(q.set_torrent_metered(on));
    set_slow(on: bool) => ok(q.set_slow(on));
    set_tags(ids: Vec<u64>, add: Vec<String>, remove: Vec<String>) => q.set_tags(&ids, add, remove);
    rename_tag(from: String, to: Option<String>) => q.rename_tag(&from, to);
    set_slow_settings(limits: crate::manager::SlowLimits, schedule: crate::schedule::Schedule) => q.set_slow_settings(limits, schedule);
    set_watch_folder(folder: Option<String>) => q.set_watch_folder(folder);
    set_blocklist(source: Option<String>) => q.set_blocklist(source);
    update_blocklist() => q.update_blocklist().await;
    feeds() => ok(q.feeds());
    add_feed(url: String) => q.add_feed(&url);
    remove_feed(url: String) => ok(q.remove_feed(&url));
    refresh_feeds() => ok(q.refresh_feeds());
    set_feed_rules(rules: Vec<crate::rss::Rule>) => q.set_feed_rules(rules);
    set_feed_interval(minutes: u32) => q.set_feed_interval(minutes);
    preview_rule(rule: crate::rss::Rule) => ok(q.preview_rule(&rule));
    add_feed_item(url: String, id: String) => q.add_feed_item(&url, &id).await;
    create_torrent(create: m::NewCreate) => q.create_torrent(create).await;
    creating() => ok(q.creating());
    cancel_create() => ok(q.cancel_create());
    search_sources() => ok(q.search_sources());
    set_search_source(old: Option<String>, name: String, url: String, key: Option<String>) => q.set_search_source(old.as_deref(), &name, &url, key);
    remove_search_source(name: String) => ok(q.remove_search_source(&name));
    enable_search_source(name: String, on: bool) => ok(q.enable_search_source(&name, on));
    search_torrents(query: String) => q.search(&query).await;
    fetch_result(url: String) => q.fetch_result(&url).await;
    set_torrent_limit(id: u64, limits: t::SpeedLimits) => q.set_torrent_limit(id, limits);
    set_super_seed(id: u64, on: bool) => q.set_super_seed(id, on);
    set_torrent_nets(ids: Vec<u64>, off: Vec<String>) => q.set_torrent_nets(&ids, off);
    duplicate(url: String) => ok(q.duplicate(&url));
    set_url(id: u64, url: String) => q.set_url(id, &url);
    move_jobs(ids: Vec<u64>, to: m::Move) => ok(q.move_jobs(&ids, to));
    set_notify(on: bool) => ok(q.set_notify(on));
    set_language(language: String) => q.set_language(&language);
    set_folder(folder: Option<String>, by_category: bool) => q.set_folder(folder, by_category);
    set_web_limit(limit: Option<u32>) => q.set_web_limit(limit);
    set_limit(id: u64, limit: Option<u32>) => q.set_limit(id, limit);
    set_when_done(when: crate::schedule::WhenDone) => ok(q.set_when_done(when));
    reset_cap(name: String) => ok(q.reset_cap(&name));
    add_mirrors(id: u64, urls: Vec<String>) => q.add_mirrors(id, &urls);
    remove_mirror(id: u64, url: String) => ok(q.remove_mirror(id, &url));
    mirror_groups() => ok(q.groups());
    set_mirror_groups(groups: Vec<dm_core::mirrors::MirrorGroup>) => q.set_groups(groups);
    set_lookup_network(name: Option<String>) => ok(q.set_lookup_network(name));
    find_mirrors(url: String, browser: Option<u64>) =>
        q.find_mirrors(&url, browser).await.map(|(network, found)| json!({ "network": network, "found": found }));
    scan_now(id: u64) => q.scan_now(id);
    unpack_now(id: u64) => q.unpack_now(id);
    grab_page(url: String, deeper: bool) =>
        q.grab_page(&url, deeper).await.map(|(network, grabbed)| json!({ "network": network, "grabbed": grabbed }));
    inspect_stream(url: String, browser: Option<u64>) =>
        q.inspect_stream(&url, browser).await.map(|(network, info)| json!({ "network": network, "info": info }));
    test_mirrors(urls: Vec<String>, size: Option<u64>, browser: Option<u64>) =>
        q.test_mirrors(&urls, size, browser).await.map(|(network, results)| json!({ "network": network, "results": results }));
    torrent_info(source: t::Source) => q.torrent_info(&source);
    add_torrent(torrent: t::NewTorrent) => q.add_torrent(torrent);
    set_browser_ask(on: bool) => ok(q.set_browser_ask(on));
    set_login(site: String, user: String, password: Option<String>) => q.set_login(&site, &user, password);
    remove_login(site: String) => ok(q.remove_login(&site));
    set_seeding(id: u64, rule: t::SeedRule) => q.set_seeding(id, rule);
    set_files(id: u64, wanted: Vec<usize>) => q.set_files(id, wanted);
    set_priority(id: u64, files: Vec<usize>, priority: t::Priority) => q.set_priority(id, files, priority);
    set_trackers(id: u64, trackers: Vec<String>) => q.set_trackers(id, trackers);
    move_download(id: u64, folder: String) => q.move_download(id, &folder);
    recheck(id: u64) => q.recheck(id);
    reannounce(id: u64) => q.reannounce(id);
    set_seed_default(rule: t::SeedRule) => q.set_seed_default(rule);
    set_listen(listen: t::Listen) => q.set_listen(listen);
    set_proxy(proxy: Option<m::ProxyInput>, skip: Vec<String>) => q.set_proxy(proxy, skip);
    power_pending() => ok(crate::app::power_pending());
    cancel_power() => ok(crate::app::cancel_power());
    can_power() => ok(crate::app::can_power());
}

/// The window's commands remote control doesn't answer: they open or show files on this
/// computer, belong to its window or desktop, power it off now, or change remote control.
pub const DESKTOP_ONLY: &[&str] = &[
    "window_shown",
    // The remote page is told the language in the page itself.
    "language",
    "take_intents",
    "open_file",
    "reveal",
    "set_close_to_tray",
    "set_clipboard",
    "autostart",
    "set_autostart",
    "quit_app",
    "power_now",
    "set_remote",
    // It names a program to run on this computer: never set from afar.
    "set_after",
    // The history and the list's file: on the computer only (they name its files).
    "history",
    "forget_removed",
    "export_list",
    "import_list",
];

#[cfg(test)]
mod tests;
