use super::*;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

fn page() -> Url {
    Url::parse("https://example.org/dir/index.html").unwrap()
}

fn urls(found: &[Found]) -> Vec<&str> {
    found.iter().map(|f| f.url.as_str()).collect()
}

#[test]
fn finds_links_images_and_media() {
    let html = r#"<!doctype html><html><head><title>t</title>
        <link rel="stylesheet" href="/style.css"></head><body>
        <a href="file.zip">zip</a> <A HREF='/top/Report%202024.PDF'>pdf</A>
        <a href=../up/movie.mkv>unquoted</a>
        <img src="pic.jpg" srcset="pic-2x.jpg 2x, pic-3x.jpg 3x" data-src="lazy.webp">
        <video src="clip.mp4" poster="poster.png"><source src="clip.webm" type="video/webm">
        <track src="subs.vtt"></video><audio src="https://cdn.example.net/song.mp3"></audio>
        <map><area href="area.iso"></map><object data="doc.pdf"></object><embed src="anim.swf">
        <iframe src="frame.html"></iframe><a href="sub/">folder</a>
        </body></html>"#;
    let f = links_in(html, &page());
    assert_eq!(
        urls(&f),
        [
            "https://example.org/dir/file.zip",
            "https://example.org/top/Report%202024.PDF",
            "https://example.org/up/movie.mkv",
            "https://example.org/dir/pic.jpg",
            "https://example.org/dir/lazy.webp",
            "https://example.org/dir/pic-2x.jpg",
            "https://example.org/dir/pic-3x.jpg",
            "https://example.org/dir/clip.mp4",
            "https://example.org/dir/poster.png",
            "https://example.org/dir/clip.webm",
            "https://example.org/dir/subs.vtt",
            "https://cdn.example.net/song.mp3",
            "https://example.org/dir/area.iso",
            "https://example.org/dir/doc.pdf",
            "https://example.org/dir/anim.swf",
            "https://example.org/dir/frame.html",
            "https://example.org/dir/sub/",
        ]
    );
    // Not the style sheet: a <link> isn't something to download.
    assert!(!f.iter().any(|x| x.url.ends_with("style.css")));
    let by = |u: &str| f.iter().find(|x| x.url.ends_with(u)).unwrap();
    assert_eq!(by("PDF").name, "Report 2024.PDF");
    assert_eq!(by("PDF").category, "Documents");
    assert_eq!(by("movie.mkv").category, "Video");
    assert_eq!(by("area.iso").category, "Disk images");
    assert_eq!(by("pic.jpg").category, "Pictures");
    assert!(!by("file.zip").page && by("file.zip").category == "Compressed");
    assert!(by("frame.html").page && by("sub/").page);
    assert_eq!(by("sub/").category, PAGES);
}

#[test]
fn skips_comments_scripts_and_other_schemes() {
    let html = r##"<!-- <a href="commented.zip"> -->
        <script>var s = '<a href="scripted.zip">';</script>
        <SCRIPT type="x">document.write("<img src='also.png'>")</Script>
        <style>a { background: url(<a href="styled.zip">) }</style>
        <a href="mailto:a@example.org">m</a><a href="javascript:void(0)">j</a>
        <a href="magnet:?xt=urn:btih:abc">mag</a><img src="data:image/png;base64,AAAA">
        <img srcset="data:image/png;base64,AAAA,BBBB 1x">
        <a href="#top">top</a><a href="">self</a><a href="index.html#part">self again</a>
        <a href="ftp://files.example.org/pub/a.tar.gz">ftp</a><a href="sftp://host.example/b.7z">sftp</a>
        <a href="http://[bad/x.zip">bad</a><a href="real.zip">real</a>"##;
    let f = links_in(html, &page());
    assert_eq!(urls(&f), ["ftp://files.example.org/pub/a.tar.gz", "sftp://host.example/b.7z", "https://example.org/dir/real.zip"]);
}

#[test]
fn base_entities_duplicates_and_fragments() {
    let html = r#"<a href="early.zip">before base</a>
        <base href="https://files.example.com/pub/"><base href="/ignored/">
        <a href="a.zip?x=1&amp;y=2">amp</a><a href="a.zip?x=1&y=2">same</a>
        <a href="b&#46;zip#frag">numeric</a><a href="&#x63;.zip">hex</a>
        <a href="b.zip">dup</a><a href = " spaced.zip " >spaces</a><a href="d&unknown;.zip">unknown</a>"#;
    let f = links_in(html, &page());
    assert_eq!(
        urls(&f),
        [
            // <base> applies to the whole page, links before it too; only the first counts.
            "https://files.example.com/pub/early.zip",
            "https://files.example.com/pub/a.zip?x=1&y=2",
            "https://files.example.com/pub/b.zip",
            "https://files.example.com/pub/c.zip",
            "https://files.example.com/pub/spaced.zip",
            "https://files.example.com/pub/d&unknown;.zip",
        ]
    );
}

#[test]
fn broken_html_does_not_stop_the_scan() {
    for html in ["<a href=\"x.zip", "<a href=", "<", "<a", "<!--", "<script>", "<a href='y.zip'", "<<<a href=z.zip>", "<a\u{e9} href=é.zip>", "<é<a href=w.zip>"] {
        let _ = links_in(html, &page());
    }
    assert_eq!(urls(&links_in("<<<a href=z.zip>", &page())), ["https://example.org/dir/z.zip"]);
    assert_eq!(urls(&links_in("<p>é</p><a href=\"ü/ä.zip\">", &page())), ["https://example.org/dir/%C3%BC/%C3%A4.zip"]);
}

#[test]
fn pages_and_files() {
    let page = |u: &str| is_page(&Url::parse(u).unwrap());
    for u in ["https://a.example/", "https://a.example/docs/", "https://a.example/about", "https://a.example/x.html", "https://a.example/get.php?id=4", "https://a.example/A.ASPX"] {
        assert!(page(u), "{u}");
    }
    for u in ["https://a.example/f.zip", "https://a.example/v.mp4?t=1", "https://a.example/s.tar.gz", "https://a.example/x.css"] {
        assert!(!page(u), "{u}");
    }
}

#[test]
fn at_most_max_links() {
    let html: String = (0..MAX_LINKS + 10).map(|i| format!("<a href=f{i}.zip>")).collect();
    let f = links_in(&html, &page());
    assert_eq!(f.len(), MAX_LINKS);
    assert_eq!(f.last().unwrap().url, format!("https://example.org/dir/f{}.zip", MAX_LINKS - 1));
}

// Over the network: a site on this computer.

#[derive(Default)]
struct Site {
    /// Requests: path and Authorization header.
    asked: Mutex<Vec<(String, Option<String>)>>,
}

fn html(body: String) -> Response {
    ([("content-type", "text/html; charset=utf-8")], body).into_response()
}

async fn serve(State(s): State<Arc<Site>>, uri: axum::http::Uri, h: HeaderMap) -> Response {
    let auth = h.get("authorization").map(|v| v.to_str().unwrap().to_string());
    s.asked.lock().unwrap().push((uri.path().to_string(), auth));
    match uri.path() {
        "/start" => Redirect::temporary("/site/index.html").into_response(),
        "/site/index.html" => html(
            r#"<a href="one.zip">1</a><a href="two/">two</a><a href="three.html">3</a><a href="missing.html">gone</a>
               <a href="http://elsewhere.invalid/page.html">off site</a><img src="logo.png">"#
                .into(),
        ),
        "/site/two/" => html(r#"<a href="deep.iso">d</a><a href="../one.zip">again</a><a href="four.html">a page</a>"#.into()),
        "/site/three.html" => html(r#"<a href="/site/song.mp3">s</a>"#.into()),
        "/big.html" => html("<a href=x.zip>".repeat(MAX_PAGE / 10)),
        "/file.zip" => ([("content-type", "application/zip")], "PK").into_response(),
        "/plain" => "text, <a href=bare.zip>".into_response(),
        "/untyped" => Response::new(axum::body::Body::from("no type at all, <a href=bare.zip>")),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn site() -> (String, Arc<Site>) {
    let s = Arc::new(Site::default());
    let app = Router::new().fallback(get(serve)).with_state(s.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), s)
}

fn lo() -> Link {
    Link::new("lo", IpAddr::V4(Ipv4Addr::LOCALHOST))
}

#[tokio::test]
async fn grabs_a_page_after_its_redirect() {
    let (u, site) = site().await;
    let g = grab(&format!("{u}/start"), &lo(), &[], false).await.unwrap();
    assert_eq!(g.page, format!("{u}/site/index.html"));
    assert_eq!(
        urls(&g.found),
        [
            format!("{u}/site/one.zip"),
            format!("{u}/site/two/"),
            format!("{u}/site/three.html"),
            format!("{u}/site/missing.html"),
            "http://elsewhere.invalid/page.html".to_string(),
            format!("{u}/site/logo.png"),
        ]
    );
    assert_eq!((g.deeper, g.failed.len(), g.cut), (0, 0, false));
    // Not deeper: only the page itself was asked for.
    let asked: Vec<String> = site.asked.lock().unwrap().iter().map(|a| a.0.clone()).collect();
    assert_eq!(asked, ["/start", "/site/index.html"]);
}

#[tokio::test]
async fn deeper_reads_the_sites_own_pages_for_files() {
    let (u, site) = site().await;
    let login = vec![("Authorization".to_string(), "Basic dXNlcjpwYXNz".to_string())];
    let g = grab(&format!("{u}/site/index.html"), &lo(), &login, true).await.unwrap();
    let files: Vec<&str> = g.found.iter().filter(|f| !f.page).map(|f| f.url.as_str()).collect();
    // The first page's files, then the deeper pages' new files (not again, not pages).
    assert_eq!(files, [format!("{u}/site/one.zip"), format!("{u}/site/logo.png"), format!("{u}/site/two/deep.iso"), format!("{u}/site/song.mp3")]);
    assert!(!g.found.iter().any(|f| f.url.ends_with("four.html")), "pages of deeper pages aren't listed");
    assert_eq!(g.deeper, 2);
    assert_eq!(g.failed.len(), 1);
    assert!(g.failed[0].0.ends_with("/site/missing.html") && g.failed[0].1.contains("404"), "{:?}", g.failed);
    let asked = site.asked.lock().unwrap().clone();
    // Never the other site; the login went with every request to this one.
    assert_eq!(asked.len(), 4, "{asked:?}");
    assert!(asked.iter().all(|a| a.1.as_deref() == Some("Basic dXNlcjpwYXNz")), "{asked:?}");
}

#[tokio::test]
async fn refuses_files_errors_big_pages_and_other_schemes() {
    let (u, _) = site().await;
    let e = grab(&format!("{u}/file.zip"), &lo(), &[], false).await.unwrap_err().to_string();
    assert!(e.contains("is a file (application/zip)"), "{e}");
    let e = grab(&format!("{u}/nothing"), &lo(), &[], false).await.unwrap_err().to_string();
    assert!(e.contains("404"), "{e}");
    let e = grab(&format!("{u}/big.html"), &lo(), &[], false).await.unwrap_err().to_string();
    assert!(e.contains("larger than"), "{e}");
    let e = grab("ftp://example.org/", &lo(), &[], false).await.unwrap_err().to_string();
    assert!(e.contains("http:// or https://"), "{e}");
    let e = grab("not an address", &lo(), &[], false).await.unwrap_err().to_string();
    assert!(e.contains("Not a web address"), "{e}");
    let e = grab(&format!("{u}/plain"), &lo(), &[], false).await.unwrap_err().to_string();
    assert!(e.contains("is a file (text/plain)"), "{e}");
    // No content type at all: read as a page.
    let g = grab(&format!("{u}/untyped"), &lo(), &[], false).await.unwrap();
    assert_eq!(urls(&g.found), [format!("{u}/bare.zip")]);
}
