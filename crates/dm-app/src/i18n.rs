//! The interface's languages: which one to show, and the few words dm's Rust side shows
//! itself (the tray's menu and tooltip, system notifications), from the same catalogues
//! as the page (`ui/i18n/<code>.js`, a JSON object handed to `dmCatalogue`). The English
//! text is the key; what a catalogue lacks shows in English. See `ui/i18n.js`.

use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

/// A language dm has a catalogue for.
pub struct Language {
    /// As the page and the catalogue's file name have it ("pt-BR").
    pub code: &'static str,
    /// In itself ("Português (Brasil)").
    pub name: &'static str,
    /// The catalogue file.
    pub catalogue: &'static str,
    /// What separates whole numbers from their decimals ("2,5").
    pub decimal: char,
}

/// The languages besides English (which needs no catalogue: it is the keys).
pub const LANGUAGES: &[Language] = &[
    Language { code: "es", name: "Español", catalogue: include_str!("../ui/i18n/es.js"), decimal: ',' },
    Language { code: "pt-BR", name: "Português (Brasil)", catalogue: include_str!("../ui/i18n/pt-BR.js"), decimal: ',' },
    Language { code: "fr", name: "Français", catalogue: include_str!("../ui/i18n/fr.js"), decimal: ',' },
    Language { code: "de", name: "Deutsch", catalogue: include_str!("../ui/i18n/de.js"), decimal: ',' },
    Language { code: "zh-CN", name: "简体中文", catalogue: include_str!("../ui/i18n/zh-CN.js"), decimal: '.' },
    Language { code: "ru", name: "Русский", catalogue: include_str!("../ui/i18n/ru.js"), decimal: ',' },
    Language { code: "id", name: "Bahasa Indonesia", catalogue: include_str!("../ui/i18n/id.js"), decimal: ',' },
];

/// The languages to choose from, English first, as (code, name).
pub fn available() -> Vec<(&'static str, &'static str)> {
    std::iter::once(("en", "English")).chain(LANGUAGES.iter().map(|l| (l.code, l.name))).collect()
}

/// A catalogue file's entries, or None if it isn't one: `dmCatalogue("code", {...});`.
pub fn parse(js: &str) -> Option<(String, Map<String, Value>)> {
    let rest = js.trim().strip_prefix("dmCatalogue(")?.strip_suffix(';')?.trim_end().strip_suffix(')')?;
    let (code, rest) = rest.split_once(',')?;
    let code: String = serde_json::from_str(code.trim()).ok()?;
    match serde_json::from_str(rest.trim()).ok()? {
        Value::Object(m) => Some((code, m)),
        _ => None,
    }
}

fn catalogue(code: &str) -> Option<&'static Map<String, Value>> {
    static ALL: OnceLock<HashMap<&'static str, Map<String, Value>>> = OnceLock::new();
    ALL.get_or_init(|| LANGUAGES.iter().filter_map(|l| parse(l.catalogue).map(|(_, m)| (l.code, m))).collect()).get(code)
}

/// `text` in the language `code`, with each `{name}` in `args` filled in.
pub fn tr(code: &str, text: &str, args: &[(&str, &str)]) -> String {
    let found = catalogue(code).and_then(|c| c.get(text)).and_then(Value::as_str).unwrap_or(text);
    fill(found, args)
}

/// A sentence about `n` things in the language `code`: `one` or `other` in English, the
/// form the language's rule picks from the catalogue's (keyed by `other`), with `{n}` and
/// `args` filled in. As the page's `tn`.
pub fn trn(code: &str, n: u64, one: &str, other: &str, args: &[(&str, &str)]) -> String {
    let found = match catalogue(code).and_then(|c| c.get(other)) {
        Some(Value::Object(forms)) => forms.get(plural(code, n)).or_else(|| forms.get("other")).and_then(Value::as_str),
        _ => None,
    };
    let text = found.unwrap_or(if n == 1 { one } else { other });
    let count = n.to_string();
    let mut all = vec![("n", count.as_str())];
    all.extend_from_slice(args);
    fill(text, &all)
}

/// The plural form the language `code` uses for `n` things (as `Intl.PluralRules` says
/// for whole numbers).
pub fn plural(code: &str, n: u64) -> &'static str {
    let millions = n != 0 && n.is_multiple_of(1_000_000);
    match code {
        "zh-CN" | "id" => "other",
        "ru" => match (n % 10, n % 100) {
            (1, h) if h != 11 => "one",
            (2..=4, h) if !(12..=14).contains(&h) => "few",
            _ => "many",
        },
        "fr" | "pt-BR" if n <= 1 => "one",
        "es" if n == 1 => "one",
        "fr" | "pt-BR" | "es" if millions => "many",
        "fr" | "pt-BR" | "es" => "other",
        _ if n == 1 => "one",
        _ => "other",
    }
}

/// `v` with `digits` decimals, as the language `code` writes it (for the few numbers the
/// Rust side shows: the tray's speed).
pub fn decimal(code: &str, v: f64, digits: usize) -> String {
    let s = format!("{v:.digits$}");
    match LANGUAGES.iter().find(|l| l.code == code) {
        Some(l) if l.decimal != '.' => s.replace('.', &l.decimal.to_string()),
        _ => s,
    }
}

/// `text` with each `{name}` in `args` filled in, in one pass: what is filled in isn't
/// looked at again (a file named "a{error}.zip" stays so), and names not given stay.
fn fill(text: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let value = after.find('}').and_then(|e| args.iter().find(|(k, _)| *k == &after[..e]).map(|(_, v)| (e, v)));
        match value {
            Some((e, v)) => {
                out.push_str(v);
                rest = &after[e + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The code dm has a catalogue for that suits the language tag `tag` ("pt-PT", "de_AT.UTF-8",
/// "zh-Hans-CN"), if any. A language written another way than its catalogue (Chinese in
/// traditional characters) has none.
pub fn suited(tag: &str) -> Option<&'static str> {
    suited_in(&codes(), tag)
}

fn codes() -> Vec<&'static str> {
    LANGUAGES.iter().map(|l| l.code).collect()
}

/// [`suited`], among `codes`.
fn suited_in(codes: &[&'static str], tag: &str) -> Option<&'static str> {
    let tag = tag.split(['.', '@']).next()?.replace('_', "-");
    let lower = tag.to_ascii_lowercase();
    let mut parts = lower.split('-');
    let base = parts.next().filter(|b| !b.is_empty())?;
    let rest: Vec<&str> = parts.collect();
    if base == "en" {
        return Some("en");
    }
    // The script says how Chinese is written; without one, the region does (Taiwan, Hong
    // Kong and Macau write traditional characters).
    if base == "zh"
        && !rest.contains(&"hans")
        && rest.iter().any(|p| matches!(*p, "hant" | "tw" | "hk" | "mo"))
    {
        return None;
    }
    codes
        .iter()
        .find(|c| c.eq_ignore_ascii_case(&tag))
        .or_else(|| codes.iter().find(|c| c.split('-').next().is_some_and(|b| b.eq_ignore_ascii_case(base))))
        .copied()
}

/// The language to show: `setting` if it is one dm has, else the first of `wanted` (the
/// user's languages, in order) that dm has, else English.
pub fn resolve(setting: &str, wanted: &[String]) -> &'static str {
    resolve_in(&codes(), setting, wanted)
}

/// [`resolve`], among `codes`.
fn resolve_in(codes: &[&'static str], setting: &str, wanted: &[String]) -> &'static str {
    if setting == "en" {
        return "en";
    }
    if let Some(c) = codes.iter().find(|c| **c == setting) {
        return c;
    }
    wanted.iter().find_map(|w| suited_in(codes, w)).unwrap_or("en")
}

/// The user's languages as the system says, in order (none if it doesn't say).
pub fn system_languages() -> &'static [String] {
    static FOUND: OnceLock<Vec<String>> = OnceLock::new();
    FOUND.get_or_init(read_system_languages)
}

#[cfg(windows)]
fn read_system_languages() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let (mut count, mut len) = (0u32, 0u32);
    // SAFETY: first asking the size (null buffer), then filling a buffer of that size.
    unsafe {
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, std::ptr::null_mut(), &mut len) == 0 || len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u16; len as usize];
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len) == 0 {
            return Vec::new();
        }
        // A list of names, each ending in a NUL, the list in another.
        buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    }
}

#[cfg(not(windows))]
fn read_system_languages() -> Vec<String> {
    env_languages(|k| std::env::var(k).ok())
}

/// The user's languages from the environment `var`, as gettext reads them: the locale is
/// the first of LC_ALL, LC_MESSAGES and LANG that is set; under the C locale everything is
/// English (LANGUAGE too is passed over), otherwise LANGUAGE's list comes first, then the
/// locale. With no locale set, LANGUAGE alone.
#[cfg_attr(windows, allow(dead_code))]
fn env_languages(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let set = |k: &str| var(k).filter(|s| !s.is_empty());
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| set(k));
    if let Some(l) = &locale
        && (l == "C" || l == "POSIX" || l.starts_with("C.") || l.starts_with("C@"))
    {
        return vec!["en".into()];
    }
    let mut v: Vec<String> = set("LANGUAGE").map(|list| list.split(':').filter(|s| !s.is_empty()).map(String::from).collect()).unwrap_or_default();
    v.extend(locale);
    v
}

/// The language setting and what it comes to, for the page.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct LanguageView {
    /// As chosen: a code, or "" for the system's.
    pub setting: String,
    /// The language shown.
    pub lang: String,
    /// Those to choose from, as (code, name).
    pub languages: Vec<(String, String)>,
}

#[cfg(test)]
#[path = "i18n_tests.rs"]
mod tests;
