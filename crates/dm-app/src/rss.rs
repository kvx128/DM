//! RSS and Atom feeds of torrents, and the rules that add the matching ones.

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use serde::{Deserialize, Serialize};

/// One entry of a feed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// What it is known by from one fetch to the next: its guid (Atom: id), else its
    /// torrent, else its title and date.
    pub id: String,
    pub title: String,
    /// The torrent: a .torrent file's address or a magnet link (None: the entry has none).
    pub torrent: Option<String>,
    /// Its web page, if it has one.
    pub page: Option<String>,
    /// As the feed writes it.
    pub date: Option<String>,
    /// Bytes, and peers sharing all of it or getting it, when the feed says (search
    /// results usually do).
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub seeders: Option<u32>,
    #[serde(default)]
    pub leechers: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Feed {
    pub title: Option<String>,
    pub items: Vec<Item>,
}

/// What an entry offers, as it is read.
#[derive(Default)]
struct Raw {
    title: String,
    guid: Option<String>,
    link: Option<String>,
    magnet: Option<String>,
    /// (address, MIME type)
    enclosures: Vec<(String, Option<String>)>,
    date: Option<String>,
    comments: Option<String>,
    info_hash: Option<String>,
    size: Option<u64>,
    seeders: Option<u32>,
    leechers: Option<u32>,
    /// Torznab's "peers": seeders and leechers together.
    peers: Option<u32>,
}

impl Raw {
    fn finish(self) -> Item {
        let is_torrent_file = |u: &str| {
            let path = u.split(['?', '#']).next().unwrap_or(u);
            path.to_ascii_lowercase().ends_with(".torrent")
        };
        let bittorrent = |t: &Option<String>| t.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("application/x-bittorrent"));
        let title = self.title.trim().to_string();
        let magnet = self
            .magnet
            .clone()
            .or_else(|| self.enclosures.iter().map(|(u, _)| u).chain(&self.link).chain(&self.guid).find(|u| u.starts_with("magnet:")).cloned())
            .or_else(|| {
                // Only the info hash: a magnet link of it.
                let h = self.info_hash.as_deref()?.trim();
                let ok = (h.len() == 40 && h.chars().all(|c| c.is_ascii_hexdigit())) || (h.len() == 32 && h.chars().all(|c| c.is_ascii_alphanumeric()));
                ok.then(|| {
                    let dn: String = url::form_urlencoded::byte_serialize(title.as_bytes()).collect();
                    format!("magnet:?xt=urn:btih:{h}&dn={dn}")
                })
            });
        // A .torrent file first (its file list comes at once), then a magnet, then any
        // enclosure, then the entry's link (a page, perhaps: adding it then fails).
        let torrent = self
            .enclosures
            .iter()
            .find(|(u, t)| bittorrent(t) || is_torrent_file(u))
            .map(|(u, _)| u.clone())
            .or_else(|| self.link.clone().filter(|l| is_torrent_file(l)))
            .or(magnet)
            .or_else(|| self.enclosures.first().map(|(u, _)| u.clone()))
            .or_else(|| self.link.clone());
        let is_page = |l: &String| l.starts_with("http") && !is_torrent_file(l) && Some(l) != torrent.as_ref();
        let page = self.link.clone().filter(is_page).or_else(|| self.comments.clone().filter(is_page));
        let id = self
            .guid
            .clone()
            .filter(|g| !g.trim().is_empty())
            .or_else(|| torrent.clone())
            .unwrap_or_else(|| format!("{title} {}", self.date.as_deref().unwrap_or("")));
        // "Peers" are seeders and leechers together (Torznab), unless there are fewer
        // of them than seeders: then they can only be the leechers.
        let leechers = self.leechers.or_else(|| {
            let (p, s) = (self.peers?, self.seeders.unwrap_or(0));
            Some(if p >= s { p - s } else { p })
        });
        Item { id: id.trim().to_string(), title, torrent, page, date: self.date, size: self.size, seeders: self.seeders, leechers }
    }
}

/// A number a feed gives about an entry, by its name.
fn number(it: &mut Raw, name: &str, value: &str) {
    let count = || value.trim().replace(',', "").parse::<u32>().ok();
    match name {
        "size" | "contentlength" => {
            if let Some(n) = size_of(value) {
                it.size = Some(n)
            }
        }
        "seeders" | "seeds" => it.seeders = count().or(it.seeders),
        "leechers" => it.leechers = count().or(it.leechers),
        "peers" => it.peers = count().or(it.peers),
        "infohash" => it.info_hash = Some(value.trim().to_string()),
        "magneturl" | "magneturi" if value.trim().starts_with("magnet:") => it.magnet = Some(value.trim().to_string()),
        _ => {}
    }
}

/// "123456", "1.2 GiB", "700 MB", "1,024 KiB".
pub fn size_of(s: &str) -> Option<u64> {
    let s = s.trim().replace(',', "");
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let unit = unit.trim().to_ascii_lowercase();
    let mult: f64 = match unit.trim_end_matches('s') {
        "" | "b" | "byte" => 1.0,
        "kb" | "kib" | "k" => 1024.0,
        "mb" | "mib" | "m" => 1024.0 * 1024.0,
        "gb" | "gib" | "g" => 1024.0 * 1024.0 * 1024.0,
        "tb" | "tib" | "t" => 1024.0f64.powi(4),
        _ => return None,
    };
    Some((n * mult).round() as u64)
}

fn local(e: &BytesStart) -> String {
    e.local_name().as_ref().to_ascii_lowercase()
}

fn attr(e: &BytesStart, name: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref().eq_ignore_ascii_case(name))
        .and_then(|a| a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok().map(|v| v.trim().to_string()))
}

fn handle_start(e: &BytesStart, name: &str, item: &mut Option<Raw>, is_feed: &mut bool) {
    if matches!(name, "rss" | "feed" | "rdf" | "channel") {
        *is_feed = true;
    }
    if matches!(name, "item" | "entry") {
        *item = Some(Raw::default());
        return;
    }
    let Some(it) = item.as_mut() else { return };
    match name {
        "enclosure" => {
            if let Some(u) = attr(e, "url") {
                it.enclosures.push((u, attr(e, "type")));
            }
            if it.size.is_none() {
                it.size = attr(e, "length").and_then(|l| l.parse().ok()).filter(|&n| n > 0);
            }
        }
        // Torznab and Newznab: <torznab:attr name="seeders" value="12"/>.
        "attr" => {
            if let (Some(n), Some(v)) = (attr(e, "name"), attr(e, "value")) {
                number(it, &n.to_ascii_lowercase(), &v);
            }
        }
        // Atom's links are attributes; RSS's are text (read at the end tag).
        "link" => {
            if let Some(href) = attr(e, "href") {
                match attr(e, "rel").as_deref() {
                    Some("enclosure") => it.enclosures.push((href, attr(e, "type"))),
                    None | Some("alternate") if it.link.is_none() => it.link = Some(href),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Read an RSS 2.0 (or 0.9x, 1.0) or Atom feed.
pub fn parse(bytes: &[u8]) -> Result<Feed, String> {
    let mut r = Reader::from_reader(bytes);
    let mut buf = Vec::new();
    let mut depth_names: Vec<String> = Vec::new();
    let mut text = String::new();
    let mut feed = Feed::default();
    let mut item: Option<Raw> = None;
    let mut is_feed = false;
    loop {
        let ev = r.read_event_into(&mut buf).map_err(|e| format!("not a feed: {e}"))?;
        match ev {
            Event::Start(e) => {
                let name = local(&e);
                handle_start(&e, &name, &mut item, &mut is_feed);
                depth_names.push(name);
                text.clear();
            }
            Event::Empty(e) => {
                let name = local(&e);
                handle_start(&e, &name, &mut item, &mut is_feed);
            }
            Event::Text(t) => text.push_str(&t.xml10_content()),
            Event::CData(t) => text.push_str(&t.into_inner()),
            Event::GeneralRef(g) => match g.resolve_char_ref() {
                Ok(Some(c)) => text.push(c),
                _ => text.push_str(match g.xml10_content().as_ref() {
                    "amp" => "&",
                    "lt" => "<",
                    "gt" => ">",
                    "quot" => "\"",
                    "apos" => "'",
                    _ => "",
                }),
            },
            Event::End(_) => {
                let Some(name) = depth_names.pop() else { continue };
                let value = std::mem::take(&mut text).trim().to_string();
                let parent = depth_names.last().map(String::as_str);
                if matches!(name.as_str(), "item" | "entry") {
                    if let Some(raw) = item.take() {
                        feed.items.push(raw.finish());
                    }
                    continue;
                }
                match item.as_mut() {
                    // Fields of the entry itself (not of something nested in it).
                    Some(it) if matches!(parent, Some("item" | "entry")) => match name.as_str() {
                        "title" => it.title = value,
                        "guid" | "id" => it.guid = Some(value).filter(|v| !v.is_empty()),
                        "link" if !value.is_empty() && it.link.is_none() => it.link = Some(value),
                        "magneturi" => it.magnet = Some(value).filter(|v| v.starts_with("magnet:")),
                        "pubdate" | "published" | "updated" | "date" if it.date.is_none() => it.date = Some(value),
                        "comments" => it.comments = Some(value).filter(|v| !v.is_empty()),
                        // ezRSS (torrent:contentLength, torrent:seeds…), Nyaa (nyaa:size,
                        // nyaa:seeders…) and the like.
                        other => number(it, other, &value),
                    },
                    // Deeper (ezRSS keeps its numbers in a <torrent> element).
                    Some(it) => number(it, &name, &value),
                    None if name == "title" && feed.title.is_none() && matches!(parent, Some("channel" | "feed")) => {
                        feed.title = Some(value).filter(|v| !v.is_empty())
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    if !is_feed {
        return Err("not an RSS or Atom feed".into());
    }
    Ok(feed)
}

/// Adds the entries whose titles match, from the feeds it's for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Words the title must all have (any case), separated by spaces.
    #[serde(default)]
    pub must: String,
    /// Words it must have none of.
    #[serde(default)]
    pub not: String,
    /// The feeds (their addresses) it looks at; empty: all of them.
    #[serde(default)]
    pub feeds: Vec<String>,
    /// Where the torrents go; None: the download folder.
    #[serde(default)]
    pub folder: Option<String>,
}

fn yes() -> bool {
    true
}

impl Rule {
    pub fn matches(&self, feed: &str, title: &str) -> bool {
        if !self.enabled || !(self.feeds.is_empty() || self.feeds.iter().any(|f| f == feed)) {
            return false;
        }
        let t = title.to_lowercase();
        self.must.split_whitespace().all(|w| t.contains(&w.to_lowercase()))
            && !self.not.split_whitespace().any(|w| t.contains(&w.to_lowercase()))
    }

    pub fn check(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("Give the rule a name".into());
        }
        if self.must.trim().is_empty() {
            return Err("Give at least one word the titles must have".into());
        }
        if let Some(f) = self.folder.as_deref().map(str::trim).filter(|f| !f.is_empty())
            && !std::path::Path::new(f).is_absolute()
        {
            return Err("Give the folder's full path".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_entries_give_their_torrents() {
        let xml = br#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torrent="http://xmlns.ezrss.it/0.1/">
<channel><title>Shows &amp; films</title>
<item><title><![CDATA[Show S01E01 <1080p>]]></title>
  <link>https://example.org/view/1</link>
  <guid isPermaLink="false">g-1</guid>
  <enclosure url="https://example.org/dl/1.torrent?key=a&amp;b=c" length="1" type="application/x-bittorrent"/>
  <pubDate>Mon, 30 Nov 2026 10:00:00 GMT</pubDate></item>
<item><title>Show S01E02</title>
  <torrent:magnetURI><![CDATA[magnet:?xt=urn:btih:abc&tr=udp://t.example:1]]></torrent:magnetURI></item>
<item><title>Film &#38; more</title><link>magnet:?xt=urn:btih:def&amp;dn=film</link></item>
<item><title>Page only</title><link>https://example.org/view/4</link></item>
</channel></rss>"#;
        let f = parse(xml).unwrap();
        assert_eq!(f.title.as_deref(), Some("Shows & films"));
        let t: Vec<(&str, Option<&str>, &str)> = f.items.iter().map(|i| (i.title.as_str(), i.torrent.as_deref(), i.id.as_str())).collect();
        assert_eq!(
            t,
            [
                ("Show S01E01 <1080p>", Some("https://example.org/dl/1.torrent?key=a&b=c"), "g-1"),
                ("Show S01E02", Some("magnet:?xt=urn:btih:abc&tr=udp://t.example:1"), "magnet:?xt=urn:btih:abc&tr=udp://t.example:1"),
                ("Film & more", Some("magnet:?xt=urn:btih:def&dn=film"), "magnet:?xt=urn:btih:def&dn=film"),
                ("Page only", Some("https://example.org/view/4"), "https://example.org/view/4"),
            ]
        );
        assert_eq!(f.items[0].page.as_deref(), Some("https://example.org/view/1"));
        assert_eq!(f.items[0].date.as_deref(), Some("Mon, 30 Nov 2026 10:00:00 GMT"));
    }

    #[test]
    fn atom_entries_give_their_torrents() {
        let xml = br#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"><title>Releases</title>
<entry><title type="text">Distro 24.04</title><id>urn:x:1</id>
  <link rel="alternate" href="https://example.org/r/1"/>
  <link rel="enclosure" type="application/x-bittorrent" href="https://example.org/r/1.torrent"/>
  <updated>2026-11-30T10:00:00Z</updated></entry>
</feed>"#;
        let f = parse(xml).unwrap();
        assert_eq!(f.title.as_deref(), Some("Releases"));
        assert_eq!(
            f.items,
            [Item {
                id: "urn:x:1".into(),
                title: "Distro 24.04".into(),
                torrent: Some("https://example.org/r/1.torrent".into()),
                page: Some("https://example.org/r/1".into()),
                date: Some("2026-11-30T10:00:00Z".into()),
                ..Default::default()
            }]
        );
    }

    #[test]
    fn search_results_give_sizes_and_peers() {
        // Torznab (Jackett, Prowlarr), ezRSS, Nyaa-style.
        let xml = br#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed" xmlns:nyaa="https://nyaa.si/xmlns/nyaa">
<channel><title>Results</title>
<item><title>Distro A</title><guid>https://idx.example/details/1</guid>
  <link>https://idx.example/dl/1?apikey=k&amp;file=Distro+A</link>
  <comments>https://idx.example/details/1</comments><size>1073741824</size>
  <enclosure url="https://idx.example/dl/1?apikey=k&amp;file=Distro+A" length="1073741824" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="12"/><torznab:attr name="peers" value="15"/>
  <torznab:attr name="infohash" value="0123456789abcdef0123456789abcdef01234567"/></item>
<item><title>Distro B</title>
  <torrent xmlns="http://xmlns.ezrss.it/0.1/"><contentLength>5000</contentLength>
  <infoHash>89abcdef0123456789abcdef0123456789abcdef</infoHash><seeds>3</seeds><peers>4</peers></torrent></item>
<item><title>Distro C</title><link>https://nyaa.example/download/3.torrent</link>
  <guid isPermaLink="true">https://nyaa.example/view/3</guid>
  <nyaa:seeders>1,204</nyaa:seeders><nyaa:leechers>7</nyaa:leechers><nyaa:size>1.5 GiB</nyaa:size></item>
</channel></rss>"#;
        let f = parse(xml).unwrap();
        let got: Vec<_> = f.items.iter().map(|i| (i.torrent.as_deref().unwrap(), i.size, i.seeders, i.leechers, i.page.as_deref())).collect();
        assert_eq!(
            got,
            [
                ("https://idx.example/dl/1?apikey=k&file=Distro+A", Some(1 << 30), Some(12), Some(3), Some("https://idx.example/details/1")),
                ("magnet:?xt=urn:btih:89abcdef0123456789abcdef0123456789abcdef&dn=Distro+B", Some(5000), Some(3), Some(1), None),
                ("https://nyaa.example/download/3.torrent", Some(1610612736), Some(1204), Some(7), None),
            ]
        );
        assert_eq!(size_of("700 MB"), Some(700 << 20));
        assert_eq!(size_of("12 parsecs"), None);
    }

    #[test]
    fn a_page_that_isnt_a_feed_is_refused() {
        assert!(parse(b"<html><body>hi</body></html>").is_err());
        assert!(parse(b"not xml at all <<<").is_err() || parse(b"not xml at all <<<").unwrap().items.is_empty());
    }

    #[test]
    fn rules_match_words_in_any_case() {
        let r = Rule { name: "s".into(), enabled: true, must: "show 1080P".into(), not: "cam".into(), feeds: vec![], folder: None };
        assert!(r.matches("f", "Show S01E01 1080p"));
        assert!(!r.matches("f", "Show S01E01 720p"));
        assert!(!r.matches("f", "Show S01E01 1080p CAM"));
        let only = Rule { feeds: vec!["a".into()], ..r.clone() };
        assert!(!only.matches("b", "Show 1080p"));
        assert!(!Rule { enabled: false, ..r }.matches("f", "Show 1080p"));
    }
}
