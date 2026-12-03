//! The app's end of the browser bridge (see the `dm_host` crate): a named pipe on
//! Windows, a Unix socket elsewhere, that `dm-host` (for the browser extension) and
//! second launches of the app talk to, one JSON line each way. Owning it is what makes
//! the app single-instance.

use dm_host::{MAX_MESSAGE, Reply, Request};
use std::io;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

pub type Handler = Arc<dyn Fn(Request) -> Reply + Send + Sync>;

/// The claimed pipe, waiting for clients.
#[cfg(windows)]
pub type Server = NamedPipeServer;
#[cfg(unix)]
pub type Server = tokio::net::UnixListener;

/// Claim the pipe for this app. Fails if another dm already has it: that one is the
/// app, and this launch should hand it its command line and exit. Must be called on
/// a tokio runtime.
#[cfg(windows)]
pub fn claim(name: &str) -> io::Result<Server> {
    ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(name)
}

/// Claim the socket for this app (see the Windows version). A socket file nobody
/// answers on is left from a dm that has gone, and is replaced. Only this user can
/// connect to the new one.
#[cfg(unix)]
pub fn claim(name: &str) -> io::Result<Server> {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    if std::os::unix::net::UnixStream::connect(name).is_ok() {
        return Err(io::Error::new(io::ErrorKind::AddrInUse, "dm is already running"));
    }
    let path = Path::new(name);
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Answer requests on the pipe with `handler` (run off the runtime's threads), for as
/// long as the runtime lives.
#[cfg(windows)]
pub async fn serve(name: String, mut server: Server, handler: Handler) {
    loop {
        let connected = server.connect().await;
        // The next client gets a fresh instance; this one serves the client that came.
        let next = loop {
            match ServerOptions::new().reject_remote_clients(true).create(&name) {
                Ok(s) => break s,
                Err(e) => {
                    eprintln!("dm: couldn't reopen the browser pipe: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        };
        let conn = std::mem::replace(&mut server, next);
        if connected.is_ok() {
            spawn_answer(conn, handler.clone());
        }
    }
}

/// Answer requests on the socket with `handler`, for as long as the runtime lives.
#[cfg(unix)]
pub async fn serve(_name: String, server: Server, handler: Handler) {
    loop {
        match server.accept().await {
            Ok((conn, _)) => spawn_answer(conn, handler.clone()),
            Err(e) => {
                eprintln!("dm: browser socket: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

fn spawn_answer<C: AsyncRead + AsyncWrite + Send + 'static>(conn: C, handler: Handler) {
    tokio::spawn(async move {
        if let Err(e) = answer(conn, handler).await {
            eprintln!("dm: browser pipe: {e}");
        }
    });
}

async fn answer<C: AsyncRead + AsyncWrite>(conn: C, handler: Handler) -> io::Result<()> {
    let (r, mut w) = tokio::io::split(conn);
    let mut line = String::new();
    BufReader::new(r.take(MAX_MESSAGE as u64)).read_line(&mut line).await?;
    let reply = match serde_json::from_str::<Request>(line.trim()) {
        Ok(req) => tokio::task::spawn_blocking(move || handler(req)).await.unwrap_or_else(|_| Reply::err("dm failed on that")),
        Err(e) => Reply::err(format!("dm doesn't understand that message: {e}")),
    };
    let mut out = serde_json::to_string(&reply).map_err(io::Error::other)?;
    out.push('\n');
    w.write_all(out.as_bytes()).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use dm_host::{Caught, SendError};
    use std::time::Duration;

    #[cfg(windows)]
    fn pipe(tag: &str) -> String {
        format!(r"\\.\pipe\dm-test-{}-{tag}", std::process::id())
    }

    #[cfg(unix)]
    fn pipe(tag: &str) -> String {
        std::env::temp_dir().join(format!("dm-test-{}-{tag}.sock", std::process::id())).to_string_lossy().into_owned()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn answers_and_is_single_instance() {
        let name = pipe("bridge");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let handler: Handler = Arc::new(move |r: Request| {
            s2.lock().unwrap().push(r.clone());
            match r {
                Request::Download(c) if c.url.starts_with("https://") => Reply::ok(),
                Request::Download(_) => Reply::err("only https here"),
                _ => Reply::ok(),
            }
        });
        let server = claim(&name).unwrap();
        tokio::spawn(serve(name.clone(), server, handler));
        // A second app can't claim it.
        assert!(claim(&name).is_err(), "a second instance must not get the pipe");

        // Several clients at once, as from a few browser downloads in a row.
        let mut tasks = Vec::new();
        for i in 0..6 {
            let name = name.clone();
            tasks.push(tokio::task::spawn_blocking(move || {
                let c = Caught { url: format!("https://x.test/{i}.bin"), size: Some(i), ..Default::default() };
                dm_host::send_to(&name, &Request::Download(c), Duration::from_secs(5))
            }));
        }
        for t in tasks {
            assert!(t.await.unwrap().unwrap().ok);
        }
        let n = name.clone();
        let bad = tokio::task::spawn_blocking(move || {
            dm_host::send_to(&n, &Request::Download(Caught { url: "ftp://x".into(), ..Default::default() }), Duration::from_secs(5))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!((bad.ok, bad.error.as_deref()), (false, Some("only https here")));
        assert_eq!(seen.lock().unwrap().len(), 7);

        let gone = tokio::task::spawn_blocking(|| dm_host::send_to(&pipe("nobody"), &Request::Ping, Duration::from_secs(1)))
            .await
            .unwrap();
        assert!(matches!(gone, Err(SendError::NotRunning)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn garbage_gets_an_error_not_a_hang() {
        let name = pipe("garbage");
        let server = claim(&name).unwrap();
        tokio::spawn(serve(name.clone(), server, Arc::new(|_| Reply::ok())));
        let reply = tokio::task::spawn_blocking(move || {
            use std::io::{BufRead, Write};
            #[cfg(windows)]
            let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&name).unwrap();
            #[cfg(unix)]
            let mut f = std::os::unix::net::UnixStream::connect(&name).unwrap();
            f.write_all(b"{not json\n").unwrap();
            let mut line = String::new();
            std::io::BufReader::new(&f).read_line(&mut line).unwrap();
            line
        })
        .await
        .unwrap();
        let r: Reply = serde_json::from_str(reply.trim()).unwrap();
        assert!(!r.ok && r.error.unwrap().contains("doesn't understand"));
    }
}
