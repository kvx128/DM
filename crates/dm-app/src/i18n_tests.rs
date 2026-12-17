use super::*;

/// The languages planned, to test matching without their catalogues.
const CODES: &[&str] = &["es", "pt-BR", "fr", "de", "zh-CN", "ru", "id"];

#[test]
fn catalogue_files_are_read_and_others_are_not() {
    let (code, m) = parse("dmCatalogue(\"de\", {\"Pause\": \"Pausieren\", \"{n} files\": {\"one\": \"{n} Datei\", \"other\": \"{n} Dateien\"}});\n").unwrap();
    assert_eq!(code, "de");
    assert_eq!(m["Pause"], "Pausieren");
    assert_eq!(m["{n} files"]["other"], "{n} Dateien");
    // Commas inside the entries don't matter; the code is the first argument.
    assert_eq!(parse("dmCatalogue( \"fr\" , {\"a, b\": \"c, d\"} ) ;").unwrap().1["a, b"], "c, d");
    for bad in [
        "",
        "dmCatalogue(\"de\", {});x",
        "catalogue(\"de\", {});",
        "dmCatalogue(\"de\", []);",
        "dmCatalogue(de, {});",
        "dmCatalogue(\"de\", {\"a\": });",
        "dmCatalogue(\"de\" {});",
    ] {
        assert!(parse(bad).is_none(), "{bad}");
    }
}

#[test]
fn text_is_filled_and_english_where_there_is_no_translation() {
    assert_eq!(tr("en", "{scanner} flagged {name}", &[("scanner", "ClamAV"), ("name", "a.zip")]), "ClamAV flagged a.zip");
    // A language dm doesn't have: English.
    assert_eq!(tr("xx", "Pause all", &[]), "Pause all");
    // Only the names given are filled: other braces stay as they are.
    assert_eq!(fill("{a} {b} {{a}}", &[("a", "1")]), "1 {b} {1}");
    // What is filled in isn't filled again: a file may be named so.
    assert_eq!(tr("en", "{name}: {error}", &[("name", "a{error}.zip"), ("error", "HTTP 404")]), "a{error}.zip: HTTP 404");
    assert_eq!(fill("{scanner} flagged {name}", &[("scanner", "x{name}"), ("name", "f")]), "x{name} flagged f");
    assert_eq!(fill("{a}{b}{", &[("a", "{b}"), ("b", "}")]), "{b}}{");
    assert_eq!(fill("ü {a} ü", &[("a", "ß")]), "ü ß ü");
    // Counts: English's two forms, {n} given.
    assert_eq!(trn("en", 1, "{n} file in {d}", "{n} files in {d}", &[("d", "x")]), "1 file in x");
    assert_eq!(trn("en", 0, "{n} file in {d}", "{n} files in {d}", &[("d", "x")]), "0 files in x");
    assert_eq!(trn("xx", 21, "One file", "{n} files", &[]), "21 files");
    assert_eq!(decimal("en", 41.56, 1), "41.6");
    assert_eq!(decimal("en", 999.6, 0), "1000");
    assert_eq!(decimal("xx", 2.25, 2), "2.25");
}

#[test]
fn a_users_language_finds_the_catalogue_that_suits_it() {
    let s = |tag| suited_in(CODES, tag);
    // As systems and browsers write them.
    assert_eq!(s("de"), Some("de"));
    assert_eq!(s("de-AT"), Some("de"));
    assert_eq!(s("de_AT.UTF-8"), Some("de"));
    assert_eq!(s("fr_CA@euro"), Some("fr"));
    assert_eq!(s("PT-br"), Some("pt-BR"));
    // Another Portuguese: Brazil's rather than none.
    assert_eq!(s("pt-PT"), Some("pt-BR"));
    assert_eq!(s("pt"), Some("pt-BR"));
    assert_eq!(s("zh"), Some("zh-CN"));
    assert_eq!(s("zh-CN"), Some("zh-CN"));
    assert_eq!(s("zh-Hans-CN"), Some("zh-CN"));
    assert_eq!(s("zh_SG"), Some("zh-CN"));
    for t in ["zh-Hans-HK", "zh-Hans-TW", "zh_Hans_MO"] {
        assert_eq!(s(t), Some("zh-CN"), "{t}");
    }
    // Chinese in traditional characters: not the simplified catalogue.
    for t in ["zh-TW", "zh-HK", "zh_MO", "zh-Hant", "zh-Hant-TW"] {
        assert_eq!(s(t), None, "{t}");
    }
    assert_eq!(s("en-GB"), Some("en"));
    assert_eq!(s("en"), Some("en"));
    for t in ["ja-JP", "C", "C.UTF-8", "POSIX", "", "-", "sr@latin", "ind"] {
        assert_eq!(s(t), None, "{t}");
    }
    // Among none (the catalogues not yet there), only English.
    assert_eq!(suited_in(&[], "de-DE"), None);
    assert_eq!(suited_in(&[], "en-US"), Some("en"));
}

#[test]
fn the_language_chosen_comes_first_then_the_users_own() {
    let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let r = |setting, wanted: &[&str]| resolve_in(CODES, setting, &w(wanted));
    assert_eq!(r("fr", &["de"]), "fr");
    assert_eq!(r("en", &["de"]), "en");
    // As the system (or browser) says, in its order: the first dm has.
    assert_eq!(r("", &["ja-JP", "ru-RU", "de"]), "ru");
    assert_eq!(r("", &["en-US", "de"]), "en");
    assert_eq!(r("", &["zh-TW", "zh-CN"]), "zh-CN");
    assert_eq!(r("", &["ja"]), "en");
    assert_eq!(r("", &[]), "en");
    // A setting dm no longer has: as if none.
    assert_eq!(r("nl", &["id-ID"]), "id");
    assert_eq!(resolve_in(&[], "de", &w(&["de"])), "en");
}

#[test]
fn the_plural_form_is_the_one_each_language_uses() {
    // As Intl.PluralRules gives them (Node 22), for these counts.
    let counts = [0u64, 1, 2, 3, 4, 5, 11, 12, 14, 21, 22, 25, 101, 111, 112, 1_000_000, 2_000_000, 1_000_001, 21_000_000];
    let o = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
    let other = "other ".repeat(counts.len());
    for (code, want) in [
        ("en", "other one other other other other other other other other other other other other other other other other other"),
        ("de", "other one other other other other other other other other other other other other other other other other other"),
        ("es", "other one other other other other other other other other other other other other other many many other many"),
        ("fr", "one one other other other other other other other other other other other other other many many other many"),
        ("pt-BR", "one one other other other other other other other other other other other other other many many other many"),
        ("ru", "many one few few few many many many many one few many one many many many many one many"),
        ("zh-CN", other.trim()),
        ("id", other.trim()),
    ] {
        let got: Vec<String> = counts.iter().map(|&n| plural(code, n).to_string()).collect();
        assert_eq!(got, o(want), "{code}");
    }
    // Each planned language's rule gives only the forms its catalogue has, and all of them
    // but "other" where that is for fractions alone (Russian).
    for code in CODES {
        let forms: BTreeSet<&str> = plural_forms(code).iter().copied().collect();
        let used: BTreeSet<&str> = (0..2_000u64).chain(counts).map(|n| plural(code, n)).collect();
        assert!(used.is_subset(&forms), "{code}: {used:?}");
        assert!(forms.difference(&used).all(|f| *f == "other"), "{code}: {used:?}");
    }
}

#[test]
fn the_systems_languages_are_read_as_gettext_reads_them() {
    let env = |vars: &[(&str, &str)]| {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        env_languages(move |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
    };
    assert_eq!(env(&[]), Vec::<String>::new());
    assert_eq!(env(&[("LANG", "de_DE.UTF-8")]), ["de_DE.UTF-8"]);
    assert_eq!(env(&[("LANGUAGE", "fr:de::"), ("LANG", "de_DE.UTF-8")]), ["fr", "de", "de_DE.UTF-8"]);
    // The first that is set is the locale; one set but empty doesn't count.
    assert_eq!(env(&[("LC_ALL", "ru_RU"), ("LANG", "de_DE")]), ["ru_RU"]);
    assert_eq!(env(&[("LC_ALL", ""), ("LC_MESSAGES", "es_ES"), ("LANG", "de_DE")]), ["es_ES"]);
    assert_eq!(env(&[("LANGUAGE", "id")]), ["id"]);
    // The C locale is English, whatever else is set.
    for c in ["C", "POSIX", "C.UTF-8", "C@x"] {
        assert_eq!(env(&[("LC_ALL", c), ("LANGUAGE", "de"), ("LANG", "de_DE.UTF-8")]), ["en"], "{c}");
    }
    assert_eq!(env(&[("LANG", "C"), ("LANGUAGE", "de")]), ["en"]);
}

// ---------------------------------------------------------------------------------------
// The catalogues against the page: every key one has is text dm shows, with the same
// {names}, and the plural forms its language has; and the page shows no English that
// doesn't go through a translation.
// ---------------------------------------------------------------------------------------

use std::collections::{BTreeMap, BTreeSet, HashSet};

const APP_JS: &str = include_str!("../ui/app.js");
const INDEX: &str = include_str!("../ui/index.html");
const APP_RS: &str = include_str!("app.rs");

/// The plural forms each language has (as Intl.PluralRules gives them for whole numbers).
fn plural_forms(code: &str) -> &'static [&'static str] {
    match code {
        "es" | "fr" | "pt-BR" => &["many", "one", "other"],
        "en" | "de" => &["one", "other"],
        "ru" => &["few", "many", "one", "other"],
        "zh-CN" | "id" => &["other"],
        _ => panic!("say which plural forms {code} has"),
    }
}

/// A JavaScript token, as far as these checks need one.
#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// A string literal's text; for a template literal, a piece of its text between `${}`.
    /// (`after`: the piece that follows an interpolation.)
    Str { text: String, template: bool, after: bool, line: usize },
    Ident(String),
    Punct(char),
    /// The `${` that opens an interpolation (its `}` is taken by the string after it).
    Interp,
}

/// `js` as tokens (comments dropped), and the lines that say `// i18n: literal`.
fn tokens(js: &str) -> (Vec<Tok>, HashSet<usize>) {
    let c: Vec<char> = js.chars().collect();
    let (mut out, mut literal_lines) = (Vec::new(), HashSet::new());
    let (mut i, mut line) = (0, 1);
    // Open template literals: the brace depth at which each resumes.
    let mut templates: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    let mut last: Option<Tok> = None;
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            line += 1;
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '/' && c.get(i + 1) == Some(&'/') {
            let end = c[i..].iter().position(|&x| x == '\n').map_or(c.len(), |p| i + p);
            if c[i..end].iter().collect::<String>().contains("i18n: literal") {
                literal_lines.insert(line);
            }
            i = end;
            continue;
        }
        if ch == '/' && c.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < c.len() && !(c[i] == '*' && c[i + 1] == '/') {
                if c[i] == '\n' {
                    line += 1;
                }
                i += 1;
            }
            assert!(i + 1 < c.len(), "line {line}: a comment that never ends");
            i += 2;
            continue;
        }
        // A regular expression: where an operand would start.
        if ch == '/' {
            let operand = match &last {
                None | Some(Tok::Interp) => true,
                // After `x++` or `x--`: a division.
                Some(Tok::Punct(p @ ('+' | '-'))) if out.len() >= 2 && out[out.len() - 2] == Tok::Punct(*p) => false,
                Some(Tok::Punct(p)) => !matches!(p, ')' | ']' | '}'),
                Some(Tok::Ident(w)) => matches!(
                    w.as_str(),
                    "return" | "typeof" | "case" | "of" | "in" | "await" | "throw" | "else" | "void" | "delete" | "yield" | "do" | "new" | "instanceof"
                ),
                Some(Tok::Str { .. }) => false,
            };
            if operand {
                let mut class = false;
                i += 1;
                while i < c.len() {
                    match c[i] {
                        '\\' => i += 1,
                        '[' => class = true,
                        ']' => class = false,
                        '/' if !class => break,
                        // A regular expression is on one line: this was a division.
                        '\n' => panic!("line {line}: a regular expression that doesn't end (a division read as one?)"),
                        _ => {}
                    }
                    i += 1;
                }
                assert!(i < c.len(), "line {line}: a regular expression that never ends");
                i += 1;
                while i < c.len() && c[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let t = Tok::Str { text: String::new(), template: false, after: false, line };
                last = Some(t.clone());
                out.push(t);
                continue;
            }
        }
        let start_line = line;
        if ch == '"' || ch == '\'' || ch == '`' || (ch == '}' && templates.last() == Some(&depth)) {
            // A string, or the rest of a template literal after an interpolation.
            let template = ch == '`' || ch == '}';
            if ch == '}' {
                templates.pop();
            }
            let close = if template { '`' } else { ch };
            let mut s = String::new();
            i += 1;
            let mut opened = false;
            while i < c.len() && c[i] != close {
                if template && c[i] == '$' && c.get(i + 1) == Some(&'{') {
                    opened = true;
                    break;
                }
                if c[i] == '\\' {
                    i += 1;
                    match c.get(i) {
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some('r') => s.push('\r'),
                        Some('0') => s.push('\0'),
                        Some('x') => {
                            let hex: String = c[i + 1..i + 3].iter().collect();
                            s.push(char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap());
                            i += 2;
                        }
                        // A line continued: nothing.
                        Some('\r') if c.get(i + 1) == Some(&'\n') => {
                            line += 1;
                            i += 1;
                        }
                        Some('u') if c.get(i + 1) == Some(&'{') => {
                            let end = i + c[i..].iter().position(|&x| x == '}').unwrap();
                            let hex: String = c[i + 2..end].iter().collect();
                            s.push(char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap());
                            i = end;
                        }
                        Some('u') => {
                            let hex: String = c[i + 1..i + 5].iter().collect();
                            s.push(char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap());
                            i += 4;
                        }
                        Some('\n') => line += 1,
                        Some(&x) => s.push(x),
                        None => {}
                    }
                } else if template && c[i] == '\r' && c.get(i + 1) == Some(&'\n') {
                    // A template's line ends are "\n" as JavaScript reads them, CRLF or not.
                } else {
                    if c[i] == '\n' {
                        assert!(template, "line {line}: a string that doesn't end on its line");
                        line += 1;
                    }
                    s.push(c[i]);
                }
                i += 1;
            }
            assert!(i < c.len(), "line {start_line}: a string that never ends");
            // A template literal with interpolations is never a plain key.
            let t = Tok::Str { text: s, template: template && (opened || ch == '}'), after: ch == '}', line: start_line };
            out.push(t.clone());
            if opened {
                templates.push(depth);
                out.push(Tok::Interp);
                last = Some(Tok::Interp);
                i += 2;
            } else {
                last = Some(t);
                i += 1;
            }
            continue;
        }
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            let start = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '$') {
                i += 1;
            }
            let t = Tok::Ident(c[start..i].iter().collect());
            last = Some(t.clone());
            out.push(t);
            continue;
        }
        if ch == '{' {
            depth += 1;
        }
        if ch == '}' {
            depth = depth.saturating_sub(1);
        }
        let t = Tok::Punct(ch);
        last = Some(t.clone());
        out.push(t);
        i += 1;
    }
    (out, literal_lines)
}

/// The arguments of the call whose `(` is at `open`, each as its tokens.
fn call_args(toks: &[Tok], open: usize) -> Vec<&[Tok]> {
    let (mut args, mut depth, mut start) = (Vec::new(), 0i32, open + 1);
    for (k, t) in toks.iter().enumerate().skip(open) {
        match t {
            Tok::Punct('(' | '[' | '{') => depth += 1,
            Tok::Punct(')' | ']' | '}') => {
                depth -= 1;
                if depth == 0 {
                    if k > start {
                        args.push(&toks[start..k]);
                    }
                    return args;
                }
            }
            Tok::Punct(',') if depth == 1 => {
                args.push(&toks[start..k]);
                start = k + 1;
            }
            _ => {}
        }
    }
    args
}

/// A call of one of `names` (not a method of something) at `k`.
fn is_call(toks: &[Tok], k: usize, names: &[&str]) -> bool {
    matches!(&toks[k], Tok::Ident(n) if names.contains(&n.as_str()))
        && toks.get(k + 1) == Some(&Tok::Punct('('))
        && !matches!(k.checked_sub(1).map(|p| &toks[p]), Some(Tok::Punct('.')))
        && !matches!(k.checked_sub(1).map(|p| &toks[p]), Some(Tok::Ident(w)) if w == "function")
}

/// The plain string an argument is, if it is one.
fn literal(arg: &[Tok]) -> Option<&str> {
    match arg {
        [Tok::Str { text, template: false, .. }] => Some(text),
        _ => None,
    }
}

/// The names an object literal `{ a, b: 1, "c": 2 }` gives, or None if it can't be told
/// (`...spread`, a computed name, not an object literal).
fn object_names(arg: &[Tok]) -> Option<BTreeSet<String>> {
    let [Tok::Punct('{'), inner @ .., Tok::Punct('}')] = arg else { return None };
    let mut out = BTreeSet::new();
    let (mut depth, mut start) = (0i32, 0);
    for k in 0..=inner.len() {
        let end = k == inner.len();
        if !end {
            match &inner[k] {
                Tok::Punct('(' | '[' | '{') => depth += 1,
                Tok::Punct(')' | ']' | '}') => depth -= 1,
                _ => {}
            }
        }
        if end || (depth == 0 && inner[k] == Tok::Punct(',')) {
            match &inner[start..k] {
                [] => {}
                [Tok::Ident(n)] | [Tok::Ident(n), Tok::Punct(':'), ..] => {
                    out.insert(n.clone());
                }
                [Tok::Str { text, template: false, .. }, Tok::Punct(':'), ..] => {
                    out.insert(text.clone());
                }
                _ => return None,
            }
            start = k + 1;
        }
    }
    Some(out)
}

/// The labels the key `arg` of the call at `at` can be: those marked in it (`N_("…")`,
/// `NC_("…", "…")`) and in the tables it indexes (`u[i]`: the nearest `const u = …` before).
fn label_keys(toks: &[Tok], at: usize, arg: &[Tok]) -> Vec<String> {
    fn marked(part: &[Tok], out: &mut Vec<String>) {
        for j in 0..part.len() {
            if is_call(part, j, &["N_"])
                && let Some(s) = literal(call_args(part, j + 1)[0])
            {
                out.push(s.to_string());
            }
            if is_call(part, j, &["NC_"]) {
                let a = call_args(part, j + 1);
                if let (Some(c), Some(s)) = (literal(a[0]), a.get(1).and_then(|a| literal(a))) {
                    out.push(format!("{c}\u{4}{s}"));
                }
            }
        }
    }
    let mut out = Vec::new();
    marked(arg, &mut out);
    for (j, tk) in arg.iter().enumerate() {
        let declared = |d: usize| {
            matches!(&toks[d], Tok::Ident(w) if ["const", "let", "var"].contains(&w.as_str()))
                && toks.get(d + 1) == Some(tk)
                && toks.get(d + 2) == Some(&Tok::Punct('='))
        };
        if matches!(tk, Tok::Ident(_))
            && arg.get(j + 1) == Some(&Tok::Punct('['))
            && let Some(d) = (0..at).rev().find(|&d| declared(d))
        {
            // The table: to the end of its statement.
            let mut depth = 0i32;
            let end = (d + 3..toks.len())
                .find(|&e| {
                    match &toks[e] {
                        Tok::Punct('(' | '[' | '{') => depth += 1,
                        Tok::Punct(')' | ']' | '}') => depth -= 1,
                        _ => {}
                    }
                    depth < 0 || (depth == 0 && toks[e] == Tok::Punct(';'))
                })
                .unwrap_or(toks.len());
            marked(&toks[d + 3..end], &mut out);
        }
    }
    out
}

/// Every key app.js looks up — t("…"), tn(n, "…", "…") (its second form), tc("…", "…"),
/// N_("…"), NC_("…", "…"), rich(node, "…") — and the plural keys among them. A key must
/// be plain text, and a call must give the {names} its key has (when its arguments are an
/// object literal: a variable's can't be told), a table's labels too (`t(u[i], { n })`):
/// a label with {names} must be seen filled so.
fn app_keys(js: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let (toks, _) = tokens(js);
    let (mut keys, mut plurals, mut plain) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    // Labels with {names} (N_, NC_), and the keys seen given their names.
    let (mut labels, mut filled) = (BTreeSet::new(), BTreeSet::new());
    for k in 0..toks.len() {
        if !is_call(&toks, k, &["t", "tn", "tc", "N_", "NC_", "rich"]) {
            continue;
        }
        let Tok::Ident(name) = &toks[k] else { unreachable!() };
        let args = call_args(&toks, k + 1);
        let arg = |i: usize| *args.get(i).unwrap_or_else(|| panic!("{name}() with too few arguments: {:?}", &toks[k..k + 6]));
        let key = |i: usize| {
            let a = arg(i);
            if literal(a).is_none() {
                // t(label): a table's label, marked where the table is. Text in it outside a
                // call (N_(...)) or an index would be no key at all.
                let mut nested: Vec<bool> = Vec::new();
                for (j, tk) in a.iter().enumerate() {
                    match tk {
                        Tok::Punct('(') => nested.push(matches!(j.checked_sub(1).map(|p| &a[p]), Some(Tok::Ident(_)))),
                        Tok::Punct('[') => nested.push(true),
                        Tok::Punct(')' | ']') => {
                            nested.pop();
                        }
                        Tok::Str { text, .. } if !nested.contains(&true) && !compared(a, j) && text.chars().any(char::is_alphabetic) => {
                            panic!("{name}() of text built at run time: its key must be plain text with {{names}}, or each piece marked with N_ ({a:?})")
                        }
                        _ => {}
                    }
                }
            }
            literal(a).map(String::from)
        };
        // The {names} given: none if no arguments, those of an object literal.
        let given = |i: usize| match args.get(i) {
            None => Some(BTreeSet::new()),
            Some(a) => object_names(a),
        };
        let check = |key: &str, given: Option<BTreeSet<String>>| {
            if let Some(given) = given {
                assert_eq!(names(key), given, "{name}({key:?}, ...) gives other {{names}} than its text has");
            }
        };
        match name.as_str() {
            "t" | "rich" => {
                let i = if name == "t" { 0 } else { 1 };
                if let Some(text) = key(i) {
                    if given(i + 1).is_some() {
                        filled.insert(text.clone());
                    }
                    check(&text, given(i + 1));
                    plain.insert(text.clone());
                    keys.insert(text);
                } else if let Some(given) = given(i + 1) {
                    // t(u[i], { n }): each label the key can be has the names given.
                    for label in label_keys(&toks, k, arg(i)) {
                        let text = label.rsplit('\u{4}').next().unwrap();
                        assert_eq!(names(text), given, "{name}({label:?} from a table, ...) gives other {{names}} than its text has");
                        filled.insert(label);
                    }
                }
            }
            "N_" => {
                let text = key(0).expect("N_ of plain text");
                if !names(&text).is_empty() {
                    labels.insert(text.clone());
                }
                plain.insert(text.clone());
                keys.insert(text);
            }
            "tc" | "NC_" => {
                let (ctx, text) = (key(0).expect("a context is plain text"), key(1).unwrap_or_else(|| panic!("{name} of plain text")));
                let full = format!("{ctx}\u{4}{text}");
                if name == "tc" {
                    check(&text, given(2));
                } else if !names(&text).is_empty() {
                    labels.insert(full.clone());
                }
                keys.insert(full);
            }
            "tn" => {
                let (one, other) = (key(1).expect("tn's forms are plain text"), key(2).expect("tn's forms are plain text"));
                assert!(names(&one).is_subset(&names(&other)), "{one:?} has {{names}} {other:?} hasn't");
                // tn gives {n} itself.
                if let Some(mut given) = given(3) {
                    given.insert("n".into());
                    let mut want = names(&other);
                    want.insert("n".into());
                    assert_eq!(want, given, "tn(n, {one:?}, {other:?}, ...) gives other {{names}} than its text has");
                }
                keys.insert(other.clone());
                plurals.insert(other);
            }
            _ => unreachable!(),
        }
    }
    // A label with {names} is shown by a call seen to give them: t(table[i], { … }).
    let unfilled: Vec<_> = labels.difference(&filled).collect();
    assert!(unfilled.is_empty(), "labels with {{names}} no call is seen to fill (t(table[i], {{ names }})): {unfilled:?}");
    // A key is a count or not: t() can't show a count's forms, nor tn() a plain text.
    let both: Vec<_> = plurals.intersection(&plain).collect();
    assert!(both.is_empty(), "keys both counted (tn) and not: {both:?}");
    (keys, plurals)
}

/// The {names} in `text`.
fn names(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = text;
    while let Some(p) = rest.find('{') {
        rest = &rest[p + 1..];
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
        if end > 0 && rest[end..].starts_with('}') && !rest.starts_with(|c: char| c.is_ascii_digit()) {
            out.insert(rest[..end].to_string());
        }
    }
    out
}

/// Text as translatePage keys it: runs of white space as one space, none at the ends.
fn norm(s: &str) -> String {
    s.split(char::is_whitespace).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

fn unescape_html(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let end = rest.find(';').filter(|&e| e < 10);
        let ch = match end.map(|e| &rest[1..e]) {
            Some("amp") => Some('&'),
            Some("lt") => Some('<'),
            Some("gt") => Some('>'),
            Some("quot") => Some('"'),
            Some("apos") => Some('\''),
            Some("nbsp") => Some('\u{a0}'),
            Some(n) if n.starts_with("#x") => u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32),
            Some(n) if n.starts_with('#') => n[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match (ch, end) {
            (Some(c), Some(e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

/// A tag's attributes, as (name, value).
fn attributes(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let c: Vec<char> = s.chars().collect();
    let mut i = 0;
    loop {
        while i < c.len() && (c[i].is_whitespace() || c[i] == '/') {
            i += 1;
        }
        let start = i;
        while i < c.len() && !c[i].is_whitespace() && c[i] != '=' && c[i] != '/' {
            i += 1;
        }
        if start == i {
            return out;
        }
        let name = c[start..i].iter().collect::<String>().to_ascii_lowercase();
        let mut value = String::new();
        if c.get(i) == Some(&'=') {
            i += 1;
            if let Some(&q) = c.get(i).filter(|&&q| q == '"' || q == '\'') {
                i += 1;
                while i < c.len() && c[i] != q {
                    value.push(c[i]);
                    i += 1;
                }
                i += 1;
            } else {
                while i < c.len() && !c[i].is_whitespace() {
                    value.push(c[i]);
                    i += 1;
                }
            }
        }
        out.push((name, unescape_html(&value)));
    }
}

/// Every key index.html's body gives, as translatePage (ui/i18n.js) computes them.
fn page_keys(html: &str) -> BTreeSet<String> {
    const VOID: &[&str] = &["input", "br", "img", "meta", "link", "hr", "source", "wbr", "col", "area"];
    const INLINE: &[&str] = &["b", "code", "kbd", "i", "em", "strong", "br"];
    struct Frame {
        tag: String,
        /// Not translated (translate="no", a script).
        skip: bool,
        /// Translated whole ("html" or "slots"): the key so far.
        whole: Option<(String, String)>,
        /// An inline tag inside a whole "html" sentence: its text is the sentence's.
        inline: bool,
        /// Its meaning (data-i18n-ctx), its own or its parent's.
        ctx: Option<String>,
    }
    let letter = |s: &str| s.chars().any(char::is_alphabetic);
    let mut keys = BTreeSet::new();
    let mut add = |ctx: &Option<String>, s: &str| {
        let k = norm(s);
        if letter(&k) {
            keys.insert(match ctx {
                Some(c) => format!("{c}\u{4}{k}"),
                None => k,
            });
        }
    };
    let mut stack = vec![Frame { tag: "body".into(), skip: false, whole: None, inline: false, ctx: None }];
    let mut rest = html.split_once("<body>").expect("a body").1;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = &after[after.find("-->").expect("a comment's end") + 3..];
            continue;
        }
        if !rest.starts_with('<') {
            let end = rest.find('<').unwrap_or(rest.len());
            let text = unescape_html(&rest[..end]);
            rest = &rest[end..];
            let top = stack.last().unwrap();
            if top.skip {
                continue;
            }
            let ctx = top.ctx.clone();
            // The innermost whole sentence this text is in, if any (through inline tags).
            let whole = stack.iter_mut().rev().take_while(|f| f.whole.is_some() || f.inline).find_map(|f| f.whole.as_mut());
            match whole {
                Some((_, key)) => key.push_str(&text),
                None => add(&ctx, &text),
            }
            continue;
        }
        let end = rest.find('>').expect("a tag's end");
        let inner = &rest[1..end];
        rest = &rest[end + 1..];
        if let Some(name) = inner.strip_prefix('/') {
            let name = name.trim().to_ascii_lowercase();
            let f = stack.pop().unwrap_or_else(|| panic!("</{name}> closes nothing"));
            assert_eq!(f.tag, name, "tags out of order");
            if let Some((_, key)) = f.whole {
                add(&f.ctx, &key);
            }
            if f.inline
                && let Some((_, key)) = stack.iter_mut().rev().find_map(|f| f.whole.as_mut())
            {
                key.push_str(&format!("</{name}>"));
            }
            if name == "body" {
                break;
            }
            continue;
        }
        let (name, attrs) = inner.split_once(char::is_whitespace).unwrap_or((inner, ""));
        let name = name.trim_end_matches('/').to_ascii_lowercase();
        let attrs = attributes(attrs);
        let attr = |a: &str| attrs.iter().find(|(n, _)| n == a).map(|(_, v)| v.as_str());
        let parent = stack.last_mut().unwrap();
        let ctx = attr("data-i18n-ctx").map(String::from).or_else(|| parent.ctx.clone());
        let mut f = Frame { tag: name.clone(), skip: parent.skip, whole: None, inline: false, ctx };
        let void = VOID.contains(&name.as_str()) || inner.ends_with('/');
        if !parent.skip {
            let html_parent = parent.inline || matches!(&parent.whole, Some((m, _)) if m == "html");
            if html_parent {
                // In a whole sentence: a tag of its own, not walked.
                assert!(INLINE.contains(&name.as_str()), "<{name}> in a data-i18n=\"html\" sentence");
                let key = &mut stack.iter_mut().rev().find_map(|f| f.whole.as_mut()).unwrap().1;
                key.push_str(&format!("<{name}>"));
                f.inline = name != "br";
                if !void {
                    stack.push(f);
                }
                continue;
            }
            if let Some((_, key)) = &mut parent.whole {
                // A sentence with controls: each is a {slot}, its own text translated apart.
                let slot = attr("data-slot").unwrap_or_else(|| panic!("<{name}> in a data-i18n=\"slots\" sentence has no data-slot"));
                key.push_str(&format!("{{{slot}}}"));
            }
        }
        if name == "script" || name == "style" || name == "template" || attr("translate") == Some("no") {
            f.skip = true;
        } else if !f.skip {
            for a in ["title", "placeholder", "aria-label"] {
                if let Some(v) = attr(a) {
                    add(&f.ctx, v);
                }
            }
            match attr("data-i18n") {
                Some(m @ ("html" | "slots")) => f.whole = Some((m.into(), String::new())),
                Some(m) => panic!("data-i18n=\"{m}\""),
                None => {}
            }
        }
        if !void {
            stack.push(f);
        }
    }
    keys
}

/// The calls of `name(...)` in the Rust `src` (not its definition), each as its arguments.
fn rust_calls<'a>(src: &'a str, name: &str) -> Vec<Vec<&'a str>> {
    let b = src.as_bytes();
    let pat = format!("{name}(");
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(p) = src[from..].find(&pat) {
        let at = from + p;
        from = at + pat.len();
        if src[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') || src[..at].ends_with("fn ") {
            continue;
        }
        let (mut depth, mut i, mut start, mut args) = (1, from, from, Vec::new());
        while depth > 0 {
            match b[i] {
                b'"' => {
                    i += 1;
                    while b[i] != b'"' {
                        i += if b[i] == b'\\' { 2 } else { 1 };
                    }
                }
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 && !src[start..i].trim().is_empty() {
                        args.push(src[start..i].trim());
                    }
                }
                b',' if depth == 1 => {
                    args.push(src[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        out.push(args);
    }
    out
}

/// The text of a Rust string literal argument, if it is one.
fn rust_str(arg: &str) -> Option<String> {
    let inner = arg.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.contains('"') && !inner.contains('\\')).then(|| inner.to_string())
}

/// The names `&[("a", ...), ("b", ...)]` gives.
fn rust_arg_names(arg: &str) -> BTreeSet<String> {
    let inner = arg.strip_prefix("&[").and_then(|a| a.strip_suffix(']')).unwrap_or_else(|| panic!("arguments as &[(\"name\", value), ...]: {arg}"));
    inner.split("(\"").skip(1).map(|p| p.split_once('"').unwrap().0.to_string()).collect()
}

/// The keys dm's Rust side looks up in `src` (app.rs) — tr(lang, "…", &[...]), trn(lang, n,
/// "…", "…", &[...]), the tray's items and the power messages through a variable — and the
/// plural ones among them. A call must give the {names} its key has.
fn rust_keys_in(src: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut keys, mut plurals) = (BTreeSet::new(), BTreeSet::new());
    // The keys some variables hold: [("show", "Show dm"), ...] each pair's second; the power
    // messages, `(sleep_now(), "Couldn't …")`.
    let held = |var: &str| -> Vec<String> {
        match var {
            "text" => {
                let tray = src.split_once("TRAY_ITEMS: ").unwrap().1.split_once("= [").unwrap().1.split_once("];").unwrap().0;
                tray.split("), (").map(|pair| pair.split('"').nth(3).expect("a tray item's text").to_string()).collect()
            }
            "what" => src.split("(), \"Couldn't ").skip(1).map(|p| format!("Couldn't {}", p.split_once('"').unwrap().0)).collect(),
            v => panic!("tr(lang, {v}, ...): say which keys {v} holds"),
        }
    };
    for args in rust_calls(src, "tr") {
        assert_eq!(args.len(), 3, "tr(lang, text, &[...]): {args:?}");
        let given = rust_arg_names(args[2]);
        for text in rust_str(args[1]).map_or_else(|| held(args[1]), |k| vec![k]) {
            assert_eq!(names(&text), given, "tr(lang, {text:?}, {}) gives other {{names}} than its text has", args[2]);
            keys.insert(text);
        }
    }
    for args in rust_calls(src, "trn") {
        assert_eq!(args.len(), 5, "trn(lang, n, one, other, &[...]): {args:?}");
        let (one, other) = (rust_str(args[2]).expect("trn's forms are plain text"), rust_str(args[3]).expect("trn's forms are plain text"));
        let mut given = rust_arg_names(args[4]);
        assert!(!given.contains("n"), "trn gives {{n}} itself");
        given.insert("n".into());
        let mut want = names(&other);
        want.insert("n".into());
        assert!(names(&one).is_subset(&names(&other)), "{one:?} has {{names}} {other:?} hasn't");
        assert_eq!(want, given, "trn(lang, n, {one:?}, {other:?}, {}) gives other {{names}} than its text has", args[4]);
        keys.insert(other.clone());
        plurals.insert(other);
    }
    (keys, plurals)
}

fn rust_keys() -> (BTreeSet<String>, BTreeSet<String>) {
    rust_keys_in(APP_RS)
}

#[test]
fn every_key_is_found_where_dm_uses_it() {
    let (js, plurals) = app_keys(APP_JS);
    let page = page_keys(INDEX);
    let (rust, rust_plurals) = rust_keys();
    // The checks find what they should.
    assert!(js.len() > 300 && page.len() > 200, "{} keys in app.js, {} in the page", js.len(), page.len());
    assert!(plurals.len() > 10, "{plurals:?}");
    assert!(page.contains("Language"), "the language choice is in Settings");
    assert!(page.contains("days\u{4}On") && page.contains("On"), "the weekdays' On apart from on/off's");
    assert_eq!(rust_plurals.into_iter().collect::<Vec<_>>(), ["dm · {n} downloading · {speed}", "{n} downloading · {speed}"]);
    // As many keys as the calls in app.js, at least (none lost to the tokenizer).
    let calls = ["t(\"", "N_(\"", "NC_(\"", "tc(\""].iter().map(|c| APP_JS.matches(c).count()).sum::<usize>();
    assert!(js.len() * 2 > calls, "{} keys for {calls} calls", js.len());
    // A count's key is nothing else's.
    let (all_plurals, rust_plain): (BTreeSet<String>, BTreeSet<String>) =
        (plurals.iter().chain(&rust_keys().1).cloned().collect(), rust.difference(&rust_keys().1).cloned().collect());
    let js_plain: BTreeSet<String> = js.difference(&plurals).cloned().collect();
    let clash: Vec<_> = all_plurals.iter().filter(|k| page.contains(*k) || rust_plain.contains(*k) || js_plain.contains(*k)).collect();
    assert!(clash.is_empty(), "keys both counted and not: {clash:?}");
    let want = [
        "Show dm",
        "Pause all",
        "Resume all",
        "Quit dm",
        "dm · {n} downloading · {speed}",
        // Android's notification while dm downloads, and its channel's name.
        "{n} downloading · {speed}",
        "Downloads",
        "{n} Mbit/s",
        "{n} kbit/s",
        "Download finished",
        "Download failed",
        "{name}: {error}",
        "Virus scan: threat found",
        "{scanner} flagged {name}",
        "Couldn't put the computer to sleep: {error}",
        "Couldn't shut the computer down: {error}",
    ];
    assert_eq!(rust, want.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>());
}

/// What's wrong with the catalogue `entries` for the language `code`, given every key dm
/// has (`all`) and the plural ones among them.
fn catalogue_problems(code: &str, entries: &Map<String, Value>, all: &BTreeSet<String>, plurals: &BTreeSet<String>) -> Vec<String> {
    let forms = plural_forms(code);
    let mut bad = Vec::new();
    for (key, value) in entries {
        if !all.contains(key) {
            bad.push(format!("{code}: {key:?} isn't text dm shows"));
            continue;
        }
        let want = names(key);
        match value {
            Value::String(v) => {
                if plurals.contains(key) {
                    bad.push(format!("{code}: {key:?} needs its plural forms"));
                }
                if names(v) != want {
                    bad.push(format!("{code}: {key:?} → {v:?}: not the same {{names}}"));
                }
                if !same_markup(key, v) {
                    bad.push(format!("{code}: {key:?} → {v:?}: not the same markup"));
                }
                if v.trim().is_empty() {
                    bad.push(format!("{code}: {key:?} is empty"));
                }
            }
            Value::Object(m) => {
                if !plurals.contains(key) {
                    bad.push(format!("{code}: {key:?} has plural forms but isn't a count"));
                }
                let mut got: Vec<&str> = m.keys().map(String::as_str).collect();
                got.sort();
                if got != forms {
                    bad.push(format!("{code}: {key:?} has the plural forms {got:?}, not {forms:?}"));
                }
                for (form, v) in m {
                    let Some(v) = v.as_str() else {
                        bad.push(format!("{code}: {key:?}.{form} isn't text"));
                        continue;
                    };
                    let (mut have, mut want) = (names(v), want.clone());
                    // tn gives {n}: a form may show it where the English doesn't.
                    if !want.contains("n") {
                        have.remove("n");
                    }
                    // Where "one" is 1 alone, its form may say "one" rather than {n} (not where
                    // it is also 21, or 0).
                    if form == "one" && matches!(code, "en" | "de" | "es") {
                        have.insert("n".into());
                        want.insert("n".into());
                    }
                    if have != want {
                        bad.push(format!("{code}: {key:?}.{form} → {v:?}: not the same {{names}}"));
                    }
                    if !same_markup(key, v) {
                        bad.push(format!("{code}: {key:?}.{form} → {v:?}: not the same markup"));
                    }
                    if v.trim().is_empty() {
                        bad.push(format!("{code}: {key:?}.{form} is empty"));
                    }
                }
            }
            _ => bad.push(format!("{code}: {key:?} is neither text nor plural forms")),
        }
    }
    bad
}

/// The tags in `s` (`<b>`, `</code>`, any `<word>`), in order.
fn tags_in(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(p) = rest.find('<') {
        rest = &rest[p..];
        let name = rest[1..].strip_prefix('/').unwrap_or(&rest[1..]);
        let len = name.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(name.len());
        if len > 0 && name[len..].starts_with('>') {
            let end = rest.find('>').unwrap() + 1;
            out.push(&rest[..end]);
            rest = &rest[end..];
        } else {
            rest = &rest[1..];
        }
    }
    out
}

/// Whether the translation `v` has the tags `key` has (any order a language needs), each
/// closed where it opened.
fn same_markup(key: &str, v: &str) -> bool {
    let (mut a, mut b) = (tags_in(key), tags_in(v));
    let mut open: Vec<&str> = Vec::new();
    for t in &b {
        match t.strip_prefix("</") {
            Some(name) => {
                if open.pop() != Some(name.trim_end_matches('>')) {
                    return false;
                }
            }
            None if *t != "<br>" => open.push(&t[1..t.len() - 1]),
            None => {}
        }
    }
    a.sort();
    b.sort();
    a == b && open.is_empty()
}

fn all_keys() -> (BTreeSet<String>, BTreeSet<String>) {
    let (js, plurals) = app_keys(APP_JS);
    let (rust, rust_plurals) = rust_keys();
    (js.into_iter().chain(page_keys(INDEX)).chain(rust).collect(), plurals.into_iter().chain(rust_plurals).collect())
}

#[test]
fn catalogues_have_only_dms_keys_with_their_names_and_forms() {
    let (all, plurals) = all_keys();
    for l in LANGUAGES {
        let (code, entries) = parse(l.catalogue).unwrap_or_else(|| panic!("{}'s catalogue reads", l.code));
        assert_eq!(code, l.code);
        assert!(!entries.is_empty());
        let bad = catalogue_problems(l.code, &entries, &all, &plurals);
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }
}

#[test]
fn every_catalogue_is_listed_and_used() {
    let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/i18n");
    let mut files: Vec<String> = std::fs::read_dir(&ui).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    files.sort();
    let mut listed: Vec<String> = LANGUAGES.iter().map(|l| format!("{}.js", l.code)).collect();
    listed.sort();
    assert_eq!(files, listed, "ui/i18n/ and LANGUAGES");
    // The languages planned for, and each reaches its own catalogue from the Rust side.
    assert_eq!(codes(), CODES);
    for l in LANGUAGES {
        assert_ne!(tr(l.code, "Resume all", &[]), "Resume all", "{}: the tray's menu is translated", l.code);
        assert!(!l.name.is_empty() && l.name != "English");
    }
    assert_eq!(tr("de", "Pause all", &[]), "Alle anhalten");
    assert_eq!(tr("fr", "{name}: {error}", &[("name", "a.zip"), ("error", "HTTP 404")]), "a.zip\u{a0}: HTTP 404");
    // The tooltip's count, in the form each language's rule picks.
    let tip = |code, n| trn(code, n, "dm · {n} downloading · {speed}", "dm · {n} downloading · {speed}", &[("speed", "x")]);
    assert_eq!(tip("de", 1), "dm · 1 Download läuft · x");
    assert_eq!(tip("de", 2), "dm · 2 Downloads laufen · x");
    assert_eq!(tip("ru", 21), "dm · загружается 21 · x");
    assert_eq!(tip("ru", 5), "dm · загружаются 5 · x");
    assert_eq!((decimal("de", 2.5, 1), decimal("zh-CN", 2.5, 1)), ("2,5".to_string(), "2.5".to_string()));
    assert_eq!(resolve("", &["pt-PT".to_string()]), "pt-BR");
}

#[test]
fn a_catalogues_mistakes_are_found() {
    let (all, plurals) = all_keys();
    let plural = plurals.iter().find(|k| k.contains("{n}")).unwrap().clone();
    let named = "Failed: {error}";
    let marked = "Paste a link (Ctrl+V), click <b>Add link</b>, or drop a <b>.torrent</b> file on the window.";
    for k in [named, marked, "Pause all"] {
        assert!(all.contains(k), "{k}");
    }
    let good = serde_json::json!({
        "Pause all": "Alles pausieren",
        named: "Fehlgeschlagen: {error}",
        marked: "Link einfügen (Strg+V), <b>Link hinzufügen</b> klicken oder eine <b>.torrent</b>-Datei ins Fenster ziehen.",
        plural.clone(): { "one": "ein (1)", "other": plural.clone() },
    });
    let good = good.as_object().unwrap();
    assert_eq!(catalogue_problems("de", good, &all, &plurals), Vec::<String>::new());
    let cases: Vec<(serde_json::Value, &str)> = vec![
        (serde_json::json!({ "Not a key dm has": "x" }), "isn't text dm shows"),
        (serde_json::json!({ named: "Fehlgeschlagen: {fehler}" }), "{names}"),
        (serde_json::json!({ named: "Fehlgeschlagen" }), "{names}"),
        (serde_json::json!({ marked: "Link einfügen, <b>Link hinzufügen</b> klicken." }), "markup"),
        (serde_json::json!({ "Pause all": " " }), "empty"),
        (serde_json::json!({ "Pause all": { "one": "a", "other": "b" } }), "isn't a count"),
        (serde_json::json!({ plural.clone(): plural.clone() }), "needs its plural forms"),
        (serde_json::json!({ plural.clone(): { "other": plural.clone() } }), "plural forms"),
        (serde_json::json!({ plural.clone(): { "one": "x", "few": "{n} y", "other": plural.clone() } }), "plural forms"),
        (serde_json::json!({ plural.clone(): { "one": "x {zahl}", "other": plural.clone() } }), "{names}"),
        (serde_json::json!({ plural.clone(): { "one": 1, "other": plural.clone() } }), "isn't text"),
        (serde_json::json!({ "Pause all": 3 }), "neither text"),
        // Markup: other tags, one not closed, one more, out of order, in a count.
        (serde_json::json!({ marked: "Link einfügen (Strg+V), <i>Link hinzufügen</i> klicken oder eine <b>.torrent</b>-Datei ziehen." }), "markup"),
        (serde_json::json!({ marked: "Link einfügen (Strg+V), <b>Link hinzufügen</b></b> klicken oder eine <b>.torrent-Datei ziehen." }), "markup"),
        (serde_json::json!({ marked: "<b>a</b><style><br>*{display:none}</style> <b>.torrent</b>" }), "markup"),
        (serde_json::json!({ marked: "Link </b>einfügen<b>, <b>.torrent</b>" }), "markup"),
        (serde_json::json!({ plural.clone(): { "one": "ein (1)", "other": format!("<b>{plural}</b>") } }), "markup"),
        // A count's form without the count, where the language can't do without it.
        (serde_json::json!({ plural.clone(): { "one": "ein (1)", "other": "viele" } }), "{names}"),
    ];
    for (bad, why) in cases {
        let got = catalogue_problems("de", bad.as_object().unwrap(), &all, &plurals);
        assert!(got.len() == 1 && got[0].contains(why), "{why}: {bad} → {got:?}");
    }
    // Russian has more forms; Chinese one.
    let ru = serde_json::json!({ plural.clone(): { "one": "{n} a", "few": "{n} b", "many": "{n} c", "other": plural.clone() } });
    assert_eq!(catalogue_problems("ru", ru.as_object().unwrap(), &all, &plurals), Vec::<String>::new());
    let zh = serde_json::json!({ plural.clone(): { "other": plural.clone() } });
    assert_eq!(catalogue_problems("zh-CN", zh.as_object().unwrap(), &all, &plurals), Vec::<String>::new());
    // Russian's "one" is also 21; French's also 0; Chinese's "other" is every count: each
    // must show {n}.
    for (code, forms) in [
        ("ru", serde_json::json!({ "one": "одна", "few": "{n} b", "many": "{n} c", "other": plural.clone() })),
        ("fr", serde_json::json!({ "one": "un", "many": "{n} b", "other": plural.clone() })),
        ("pt-BR", serde_json::json!({ "one": "um", "many": "{n} b", "other": plural.clone() })),
        ("zh-CN", serde_json::json!({ "other": "多" })),
    ] {
        let bad = serde_json::json!({ plural.clone(): forms });
        let got = catalogue_problems(code, bad.as_object().unwrap(), &all, &plurals);
        assert!(got.len() == 1 && got[0].contains("{names}"), "{code}: {got:?}");
    }
    // A key whose English has no {n} may show it in a form.
    if let Some(k) = plurals.iter().find(|k| !k.contains("{n}")) {
        let ok = serde_json::json!({ k.clone(): { "one": "x", "other": "{n} y" } });
        assert_eq!(catalogue_problems("de", ok.as_object().unwrap(), &all, &plurals), Vec::<String>::new());
    }
}

/// Whether the string at `k` is one side of `==`, `===`, `!=` or `!==`.
fn compared(expr: &[Tok], k: usize) -> bool {
    let p = |i: usize| expr.get(i).cloned();
    let before = k >= 2 && p(k - 1) == Some(Tok::Punct('=')) && matches!(p(k - 2), Some(Tok::Punct('=' | '!')));
    let after = p(k + 1).is_some_and(|t| matches!(t, Tok::Punct('=' | '!'))) && p(k + 2) == Some(Tok::Punct('='));
    before || after
}

/// English the page shows without a translation: a string with a letter in it straight
/// into el(), setText(), toast(), showErr(), confirmBox(), linkBtn(), rowNote(),
/// setHeads(), filterItem(), opt(), a menu's items, an element's append() (and the like) or
/// a text node; assigned (or added) to .textContent, .title or .placeholder; set as an
/// aria-label, title or placeholder; or as text or such an attribute in .innerHTML's markup
/// (unless its line says `// i18n: literal`).
fn untranslated(js: &str) -> Vec<String> {
    let (toks, literal_lines) = tokens(js);
    let marked = |line: usize, text: &str| (line..=line + text.matches('\n').count()).any(|l| literal_lines.contains(&l));
    let mut found = Vec::new();
    let shown_at = shown_texts(&toks);
    // A string at the top of the expression is shown; one in a call's arguments isn't
    // (that call makes what's shown: t(), fmtBytes(), ...).
    let mut check = |expr: &[Tok], what: &str| {
        // (Where expr is among toks: a template's markup is read whole.)
        let base = expr.as_ptr().addr().wrapping_sub(toks.as_ptr().addr()) / std::mem::size_of::<Tok>();
        let mut calls: Vec<bool> = Vec::new();
        for (k, t) in expr.iter().enumerate() {
            match t {
                Tok::Punct('(') => {
                    let callee = k.checked_sub(1).map(|p| &expr[p]);
                    let keyword = matches!(callee, Some(Tok::Ident(w)) if ["return", "typeof", "in", "of"].contains(&w.as_str()));
                    calls.push(matches!(callee, Some(Tok::Ident(_)) | Some(Tok::Punct(')'))) && !keyword);
                }
                Tok::Punct(')') => {
                    calls.pop();
                }
                // (The mark may be on any line a string spans.) A string compared isn't shown.
                Tok::Str { text, line, .. }
                    if !calls.contains(&true) && !compared(expr, k) && text.chars().any(char::is_alphabetic) && !marked(*line, text) =>
                {
                    // Markup: its text and its shown attributes.
                    let shown = if what == "innerHTML" { shown_at[base + k].clone().map_or_else(String::new, |s| s.1) } else { text.clone() };
                    if shown.chars().any(char::is_alphabetic) {
                        found.push(format!("line {line}: {what}: {text:?}"));
                    }
                }
                _ => {}
            }
        }
    };
    let sinks: &[(&str, &[usize])] = &[
        ("el", &[2]),
        ("setText", &[1]),
        ("toast", &[0]),
        ("showErr", &[1]),
        ("confirmBox", &[0, 1, 2]),
        ("linkBtn", &[0]),
        ("rowNote", &[1]),
        ("setHeads", &[1]),
        ("filterItem", &[2]),
        ("opt", &[1]),
    ];
    // Methods that put what they're given on the page.
    const METHODS: &[&str] = &["append", "prepend", "replaceChildren", "before", "after", "replaceWith", "createTextNode"];
    for k in 0..toks.len() {
        for (name, which) in sinks {
            if is_call(&toks, k, &[name]) {
                let args = call_args(&toks, k + 1);
                for &i in *which {
                    if let Some(a) = args.get(i) {
                        check(a, name);
                    }
                }
            }
        }
        if let (Some(Tok::Punct('.')), Tok::Ident(m), Some(Tok::Punct('('))) = (k.checked_sub(1).map(|p| &toks[p]), &toks[k], toks.get(k + 1))
            && METHODS.contains(&m.as_str())
        {
            for a in call_args(&toks, k + 1) {
                check(a, m);
            }
        }
        // A menu's items: [label, key, enabled, action], both texts shown.
        if let (Tok::Ident(n), Some(Tok::Punct('=')), Some(Tok::Punct('['))) = (&toks[k], toks.get(k + 1), toks.get(k + 2))
            && n == "items"
        {
            for item in call_args(&toks, k + 2) {
                if item.first() == Some(&Tok::Punct('[')) {
                    for a in call_args(item, 0).into_iter().take(2) {
                        check(a, "a menu item");
                    }
                }
            }
        }
        if matches!(&toks[k], Tok::Ident(n) if n == "setAttribute") && toks.get(k + 1) == Some(&Tok::Punct('(')) {
            let args = call_args(&toks, k + 1);
            if args.len() == 2 && matches!(literal(args[0]), Some("aria-label" | "title" | "placeholder")) {
                check(args[1], "setAttribute");
            }
        }
        // `.title = ...`, `.textContent += ...`
        let assigned = match (toks.get(k + 2), toks.get(k + 3)) {
            (Some(Tok::Punct('=')), next) if next != Some(&Tok::Punct('=')) => Some(k + 3),
            (Some(Tok::Punct('+')), Some(Tok::Punct('='))) => Some(k + 4),
            _ => None,
        };
        if let (Tok::Punct('.'), Some(Tok::Ident(p)), Some(from)) = (&toks[k], toks.get(k + 1), assigned)
            && ["textContent", "title", "placeholder", "innerHTML"].contains(&p.as_str())
        {
            // To the end of the statement.
            let mut depth = 0i32;
            let end = (from..toks.len())
                .find(|&j| {
                    match &toks[j] {
                        Tok::Punct('(' | '[' | '{') => depth += 1,
                        Tok::Punct(')' | ']' | '}') => depth -= 1,
                        _ => {}
                    }
                    depth < 0 || (depth == 0 && matches!(toks[j], Tok::Punct(';' | ',')))
                })
                .unwrap_or(toks.len());
            check(&toks[from..end], p);
        }
    }
    // Anywhere else (a table, an object, a variable, a function's body): text with a capital
    // letter, or markup with text. Left alone only right in a call's arguments (that call
    // makes what's shown: t(), fmtBytes(), ...), not one's that only keeps it (push(), new
    // Set(), ...). (Lower-case words are ids, classes and such.)
    const KEYWORDS: &[&str] = &["if", "while", "for", "switch", "return", "typeof", "in", "of", "catch", "await"];
    const KEEPS: &[&str] = &["push", "unshift", "concat", "splice", "Set", "Map", "set", "add", "from", "resolve", "fill"];
    // For each open bracket, whether a string right in it is left to a call; where an arrow
    // function's body (an expression, to its `,` or bracket) is open.
    let (mut open, mut arrows): (Vec<bool>, Vec<usize>) = (Vec::new(), Vec::new());
    for (k, tk) in toks.iter().enumerate() {
        let before = k.checked_sub(1).map(|p| &toks[p]);
        let in_call = open.last() == Some(&true) && arrows.last() != Some(&open.len());
        match tk {
            Tok::Punct('(') => open.push(match before {
                Some(Tok::Ident(w)) if KEYWORDS.contains(&w.as_str()) => false,
                Some(Tok::Ident(w)) => !KEEPS.contains(&w.as_str()),
                Some(Tok::Punct(')')) => true,
                // Grouping: as around it.
                _ => in_call,
            }),
            Tok::Punct('[' | '{') => open.push(false),
            Tok::Punct(')' | ']' | '}') => {
                open.pop();
                while arrows.last().is_some_and(|&d| d > open.len()) {
                    arrows.pop();
                }
            }
            Tok::Punct('>') if before == Some(&Tok::Punct('=')) && toks.get(k + 1) != Some(&Tok::Punct('{')) => arrows.push(open.len()),
            Tok::Punct(',' | ';') if arrows.last() == Some(&open.len()) => {
                arrows.pop();
            }
            Tok::Str { text, line, .. }
                if !in_call
                    && !compared(&toks, k)
                    && !marked(*line, text)
                    // (An object's key: `{ "Disk images": ... }`.)
                    && !(toks.get(k + 1) == Some(&Tok::Punct(':')) && matches!(before, Some(Tok::Punct('{' | ','))))
                    && !matches!(before, Some(Tok::Ident(w)) if w == "case") =>
            {
                let (markup, shown) = shown_at[k].clone().unwrap();
                if (markup && shown.chars().any(char::is_alphabetic)) || shown.chars().any(char::is_uppercase) {
                    found.push(format!("line {line}: shown later?: {text:?}"));
                }
            }
            _ => {}
        }
    }
    found
}

/// Where a reading of markup is: in text; in a tag (the attribute name read so far); after
/// an attribute's `=` (whether its value is shown); in a value (ended by its quote, or a
/// space if it has none).
#[derive(Debug, Clone)]
enum Markup {
    Text,
    Tag(String),
    Equals(bool),
    Value { quote: Option<char>, shown: bool },
}

/// Where a piece of markup read on its own starts: in a tag begun before it, if a `>` comes
/// before any `<`.
fn markup_start(s: &str) -> Markup {
    match (s.find('>'), s.find('<')) {
        (Some(gt), lt) if lt.is_none_or(|lt| gt < lt) => Markup::Tag(String::new()),
        _ => Markup::Text,
    }
}

/// Reads `s` from `at` (left where `s` ends), adding what it shows to `out`: its text, and
/// its title, placeholder and aria-label values.
fn markup_read(s: &str, at: &mut Markup, out: &mut String) {
    for c in s.chars() {
        *at = match std::mem::replace(at, Markup::Text) {
            Markup::Text if c == '<' => Markup::Tag(String::new()),
            Markup::Text => {
                out.push(c);
                Markup::Text
            }
            Markup::Tag(_) if c == '>' => Markup::Text,
            Markup::Tag(name) if c == '=' => Markup::Equals(["title", "placeholder", "aria-label"].contains(&name.as_str())),
            // (A quote here ends a value an interpolation split.)
            Markup::Tag(_) if c.is_whitespace() || matches!(c, '/' | '"' | '\'') => Markup::Tag(String::new()),
            Markup::Tag(mut name) => {
                name.push(c.to_ascii_lowercase());
                Markup::Tag(name)
            }
            Markup::Equals(shown) if c.is_whitespace() => Markup::Equals(shown),
            Markup::Equals(_) if c == '>' => Markup::Text,
            Markup::Equals(shown) => {
                if shown {
                    out.push(' ');
                }
                if c == '"' || c == '\'' {
                    Markup::Value { quote: Some(c), shown }
                } else {
                    if shown {
                        out.push(c);
                    }
                    Markup::Value { quote: None, shown }
                }
            }
            Markup::Value { quote: None, .. } if c == '>' => Markup::Text,
            Markup::Value { quote, .. } if Some(c) == quote || (quote.is_none() && c.is_whitespace()) => Markup::Tag(String::new()),
            Markup::Value { quote, shown } => {
                if shown {
                    out.push(c);
                }
                Markup::Value { quote, shown }
            }
        };
    }
}

/// `s` without its entities (`&amp;` is no word).
fn without_entities(s: &str) -> String {
    let mut words = String::new();
    for (i, part) in s.split('&').enumerate() {
        words.push_str(if i == 0 { part } else { part.split_once(';').filter(|(e, _)| e.len() < 10 && !e.contains(' ')).map_or(part, |(_, r)| r) });
    }
    words
}

/// What a piece of markup shows, read on its own: its text, and its title, placeholder and
/// aria-label attributes (it may begin or end inside a tag).
fn markup_text(s: &str) -> String {
    let (mut at, mut out) = (markup_start(s), String::new());
    markup_read(s, &mut at, &mut out);
    without_entities(&out)
}

/// For each string among `toks`: whether it is markup, and what it shows. A template's pieces
/// are read as one, so a tag or a value an interpolation splits is read whole.
fn shown_texts(toks: &[Tok]) -> Vec<Option<(bool, String)>> {
    let mut out = vec![None; toks.len()];
    // The templates whose interpolation is being read: where each was.
    let mut open: Vec<Markup> = Vec::new();
    for (k, tk) in toks.iter().enumerate() {
        let Tok::Str { text, after, .. } = tk else { continue };
        let mut at = if *after { open.pop().unwrap_or(Markup::Text) } else { markup_start(text) };
        let markup = text.contains(['<', '>']) || !matches!(at, Markup::Text);
        let mut s = String::new();
        if *after {
            s.push(' ');
        }
        markup_read(text, &mut at, &mut s);
        if toks.get(k + 1) == Some(&Tok::Interp) {
            open.push(at);
        }
        out[k] = Some((markup, without_entities(&s)));
    }
    out
}

#[test]
fn the_page_shows_no_english_outside_a_translation() {
    // (Not the sample data shown when the page is opened on its own, for developing it.)
    let js = APP_JS.split("\nfunction previewBackend()").next().unwrap();
    assert!(js.len() < APP_JS.len() && js.len() > APP_JS.len() / 2);
    let found = untranslated(js);
    assert!(found.is_empty(), "{} untranslated:\n{}", found.len(), found.join("\n"));
}

#[test]
fn the_checks_catch_what_they_look_for() {
    // Untranslated text, however it gets there.
    for (bad, why) in [
        ("el(\"span\", \"muted\", \"Hello\");", "el"),
        ("setText(e, `${n} files`);", "template"),
        ("setText(e, ok ? t(\"Yes\") : \"No\");", "ternary"),
        ("toast((\"Saved\"));", "group"),
        ("x.title = \"Pause\";", "title"),
        ("x.textContent = n + \" files\";", "concatenated"),
        ("e.setAttribute(\"aria-label\", \"Close\");", "aria-label"),
        ("showErr(\"x-error\", `Can't ${what}`);", "showErr"),
        ("linkBtn(\"Undo\", f);", "linkBtn"),
        ("confirmBox(\"Remove?\", t(\"Sure?\"), t(\"OK\"));", "confirmBox"),
        ("setText(e, `${n} ${n === 1 ? \"file\" : \"files\"}`);", "inside an interpolation"),
        ("const r = /a\"b/.test(s); setText(e, \"A\");", "after a regular expression"),
        ("setText(e, a === b ? \"Done\" : \"\");", "beside a comparison"),
        ("function f() { return el(\"b\", null, \"Hi\"); }", "returned"),
        ("x.innerHTML = `<p>
  Hello</p>`;
// i18n: literal", "a mark on the line after"),
        ("x.innerHTML = `<p class=\"a\">Hello</p>`;", "text in markup"),
        ("x.innerHTML = `<p class=\"${c}\">Hello ${n}</p>`;", "text in markup, after an interpolation"),
        ("x.innerHTML = `<input placeholder=\"Find\">`;", "a placeholder in markup"),
        ("l.append(c, \"Monday\");", "append"),
        ("x.append(document.createTextNode(\" All feeds\"));", "a text node"),
        ("b.replaceChildren(el(\"span\", \"spin\"), \" reading…\");", "replaceChildren"),
        ("rowNote(6, \"No peers yet.\");", "rowNote"),
        ("setHeads(box, [t(\"Peer\"), \"Client\"]);", "setHeads"),
        ("filterItem(list, key, \"All\", icon);", "filterItem"),
        ("x.textContent += \" more\";", "added to"),
        ("const items = [[t(\"Open\"), \"Enter\", true, f], null, [\"Pause\", \"\", true, g]];", "a menu item"),
        ("const LABELS = [N_(\"Open\"), \"Close\"];", "a table without N_"),
        ("const S = { done: \"Finished\", running: N_(\"Downloading\") };", "a table's value without N_"),
        ("let msg = ok ? \"Saved\" : t(\"Failed\");", "a variable"),
        ("const T = `<div class=\"a\">Hello</div>`;", "markup with text, kept for later"),
        ("list.push([\"peers\", \"Peers\", 1]);", "a table pushed"),
        ("pairs.push([N_(\"Time left\"), j.eta ? f(j.eta) : \"Unknown\"]);", "a table's value pushed"),
        ("bits.push(t(done), \"Paused\");", "pushed"),
        ("x.addEventListener(\"click\", () => { let msg = ok ? \"Saved\" : t(\"Failed\"); });", "in a function's body"),
        ("const f = (x) => x ? \"Yes\" : t(\"No\");", "an arrow function's value"),
        ("list.map((x) => \"Item\");", "an arrow function's value, in a call"),
        ("x.innerHTML = `<div class=\"bar ${k}\" title=\"Progress\"></div>`;", "an attribute after an interpolation"),
        ("x.innerHTML = `<div title=\"Progress of ${name}\"></div>`;", "an attribute an interpolation splits"),
    ] {
        let got = untranslated(bad);
        assert!(!got.is_empty(), "{why}: {bad}");
    }
    for good in [
        "el(\"span\", \"muted\", t(\"Hello\"));",
        "setText(e, tn(n, \"{n} file\", \"{n} files\"));",
        "setText(e, fmtBytes(5) + \" · \" + x);",
        "x.title = t(\"Pause\");",
        "toast(t(\"Saved {name}\", { name: \"a\" }));",
        "el(\"span\", \"brand\", \"dm\"); // i18n: literal",
        "x.textContent = \"–\";",
        "if (a.title == \"x\") y();",
        "x.title = \"\";",
        "el(\"td\", \"\", STATE[s] ? t(STATE[s]) : s);",
        "setText(e, (ok ? t(\"Yes\") : t(\"No\")));",
        "setText(e, j.state === \"done\" ? t(\"Done\") : \"\");",
        "setText(e, \"done\" !== s ? x : y);",
        "x.innerHTML = `<p class=\"a\">
  <b></b></p>`; // i18n: literal",
        "x.innerHTML = `<div class=\"x\"><span hidden></span>&nbsp;</div>`;",
        "x.innerHTML = `<p class=\"${c}\">${n}</p>`;",
        "l.append(c, t(d)); x.append(el(\"span\", \"spin\"), \" \" + t(\"Reading…\")); s.replaceChildren();",
        "x.append(document.createTextNode(\" \" + label));",
        "rowNote(6, t(\"No peers yet.\")); setHeads(box, [t(\"Peer\"), N_(\"x\")].map(t));",
        "const items = [[t(\"Open\"), t(\"Enter\"), true, f], null, [t(\"Pause\"), \"\", true, g]];",
        "a++ / 2; const r = /\"/.test(s);",
        "const M = { \"Disk images\": \"iso img\", Video: \"mp4\" }; const c = \"wrap full\"; \"use strict\";",
        "switch (e.key) { case \"Enter\": go(); } if (k === \"Escape\") stop(); const L = [N_(\"Open\"), NC_(\"f\", \"All\")];",
        "return \"Other\"; // i18n: literal (an id)",
        "const T = `<div class=\"a\"><b></b></div>`;",
        "x.innerHTML = `<div class=\"a ${k}\" title=\"${t(\"Progress\")}\"><b>${n}</b></div>`;",
        "const s = new Set([\"a\", \"b\"]); x.classList.add(\"on\"); call(\"set_language\", { language: v }); list.map((x) => t(x));",
        "f(() => go(\"Fine\"), \"x\"); const g = (a) => a; h(\"Fine\");",
    ] {
        assert_eq!(untranslated(good), Vec::<String>::new(), "{good}");
    }
    // Keys, wherever they are.
    let (keys, plurals) = app_keys(
        "t(\"A {x}\", { x }); tn(n, \"{n} file\", \"{n} files\"); tc(\"menu\", \"Open\"); const L = [N_(\"Queued\")]; \
         rich(e, \"Press <kbd>Ctrl</kbd>\"); t(L[0]); x.t(\"no\"); function t(text) {} t(`plain`); \
         function f() { return t(\"Returned\"); } const F = [NC_(\"filter\", \"All\")]; t(M[\"key\"] || N_(\"Else\")); \
         t(\"{a} of {b}\", { a: 1, \"b\": f(x, y) }); t(\"{a}\", { ...o }); t(\"{a}\", args); tn(n, \"{n} in {d}\", \"{n}s in {d}\", { d }); \
         const S = [N_(\"{n} B\")]; t(S[i], { n: 1 }); const C = { a: NC_(\"cap\", \"{x} y\") }; t(C[p] || N_(\"{x} z\"), { x });",
    );
    let want: BTreeSet<String> =
        ["A {x}", "{n} files", "menu\u{4}Open", "Queued", "Press <kbd>Ctrl</kbd>", "plain", "Returned", "filter\u{4}All", "Else", "{a} of {b}", "{a}", "{n}s in {d}", "{n} B", "cap\u{4}{x} y", "{x} z"]
            .iter()
            .map(|s| s.to_string())
            .collect();
    assert_eq!(keys, want);
    assert_eq!(plurals.into_iter().collect::<Vec<_>>(), ["{n} files", "{n}s in {d}"]);
    for (bad, why) in [
        ("t(`${n} files`);", "a key built at run time"),
        ("t(\"a\" + b);", "a key built at run time"),
        ("t(b + \" files\");", "a key built at run time"),
        ("t(ok ? \"Yes\" : \"No\");", "a key chosen at run time"),
        ("t(x || \"Unknown\");", "a key chosen at run time"),
        ("rich(e, ok ? \"<b>A</b>\" : \"B\");", "a key chosen at run time"),
        ("t(\"A {x}\", { y });", "another name"),
        ("t(\"B {q}\");", "a name not given"),
        ("t(\"Saved\", { name });", "a name the text hasn't"),
        ("tn(n, \"{n} file in {d}\", \"{n} files in {d}\");", "a count's name not given"),
        ("rich(e, \"<b>{a}</b>\", { b });", "rich's names"),
        ("tc(\"menu\", \"Open {x}\", {});", "tc's names"),
        ("tn(n, \"{n} file\", \"{n} files\"); t(\"{n} files\", { n });", "a count's key as plain text"),
        ("const u = [N_(\"{n} B\")]; t(u[0], { size });", "a table's label given other names"),
        ("const D = { a: N_(\"{name} x\") }; t(D[s], o);", "a label with names no call is seen to fill"),
        ("const D = { a: NC_(\"c\", \"{name} x\") }; t(D[s]);", "a context label not given its names"),
        ("const s = \"never ends;", "a string that doesn't end"),
        ("/* a comment that doesn't end", "a comment that doesn't end"),
        ("x = a / b; y = c / d;\n", "a division read as a regular expression"),
    ] {
        let r = std::panic::catch_unwind(|| app_keys(bad));
        // (A division only fools the tokenizer when it's read as a regular expression.)
        if why.starts_with("a division") {
            assert!(r.is_ok(), "{why}: {bad}");
        } else {
            assert!(r.is_err(), "{why}: {bad}");
        }
    }
    assert!(std::panic::catch_unwind(|| app_keys("if (x) throw /a\"b/; t(\"A\");")).is_ok(), "a regular expression after throw");
    assert!(std::panic::catch_unwind(|| app_keys("x = a++ / 2; t(\"x\"); y = b / c;")).is_ok(), "a division after ++");
    // Rust's: tr's and trn's names checked against their texts.
    let rs = "fn tr(c: &str) {} let a = tr(lang, \"{a} at {b}\", &[(\"a\", &x), (\"b\", &f(1, 2))]); \
              let b = crate::i18n::trn(lang, n as u64, \"{n} file\", \"{n} files in {d}\", &[(\"d\", &d)]); let c = str(\"x\");";
    let (k, p) = rust_keys_in(rs);
    assert_eq!(k.into_iter().collect::<Vec<_>>(), ["{a} at {b}", "{n} files in {d}"]);
    assert_eq!(p.into_iter().collect::<Vec<_>>(), ["{n} files in {d}"]);
    for bad in [
        "tr(lang, \"{a} at {b}\", &[(\"a\", &x)])",
        "tr(lang, \"Done\", &[(\"a\", &x)])",
        "tr(lang, other, &[])",
        "trn(lang, n, \"{n} file\", \"{n} files in {d}\", &[])",
        "trn(lang, n, \"a\", \"{n} b\", &[(\"n\", &n)])",
    ] {
        assert!(std::panic::catch_unwind(|| rust_keys_in(bad)).is_err(), "{bad}");
    }
    // The page's keys, as translatePage makes them.
    let page = page_keys(
        "<head><title>x</title></head><body><p>Hello,\n   world</p><button title=\"Close it\" aria-label=\"Close\">×</button>\
         <p data-i18n=\"html\">Drop a <b>.torrent</b>&nbsp;file<br>here</p>\
         <label data-i18n=\"slots\">Stop after <input data-slot=\"n\"> per <select data-slot=\"period\"><option value=\"d\">day</option></select></label>\
         <code translate=\"no\">{file} <b>x</b></code><script>let x = \"<b>no</b>\";</script><input placeholder=\"Find\"><p>–</p>\
         <div data-i18n-ctx=\"days\"><span title=\"Every\">On</span></div><p>On</p></body>",
    );
    let want: BTreeSet<String> =
        ["Hello, world", "Close it", "Close", "Drop a <b>.torrent</b> file<br>here", "Stop after {n} per {period}", "day", "Find", "days\u{4}Every", "days\u{4}On", "On"]
            .iter()
            .map(|s| s.to_string())
            .collect();
    assert_eq!(page, want);
    assert!(std::panic::catch_unwind(|| page_keys("<body><p data-i18n=\"slots\">a <b>b</b></p></body>")).is_err(), "a slot without a name");
    assert!(std::panic::catch_unwind(|| page_keys("<body><p data-i18n=\"html\">a <span>b</span></p></body>")).is_err(), "a tag translations can't keep");
    assert_eq!(names("{a} {b_2} {1} {} {c d} {{e}}"), ["a", "b_2", "e"].iter().map(|s| s.to_string()).collect());
    // Markup, as richInto keeps it.
    assert_eq!(tags_in("a <b>b</b> <1 s <br> <x y> </code>"), ["<b>", "</b>", "<br>", "</code>"]);
    assert!(same_markup("<b>a</b> <kbd>b</kbd>", "<kbd>B</kbd> und <b>A</b>"));
    assert!(same_markup("<1 s", "< 1 s"));
    assert!(!same_markup("<b>a</b>", "<b>a<b>"));
    assert!(!same_markup("<b>a</b>", "</b>a<b>"));
    assert_eq!(markup_text("<p class=\"a\" title=\"Hi\">x &amp; y</p>"), " Hix  y");
    assert_eq!(markup_text("\">tail <b>"), "tail ");
    assert_eq!(markup_text("\" title=\"Hi\" class=x>a"), " Hia");
}

/// The extension's text: _locales/<folder>/messages.json for each language, the names the
/// extension asks for, and each translation like English in what it must keep.
#[test]
fn the_extensions_messages_are_all_there_and_alike() {
    const POPUP_JS: &str = include_str!("../../../extension/popup.js");
    const BACKGROUND_JS: &str = include_str!("../../../extension/background.js");
    const POPUP_HTML: &str = include_str!("../../../extension/popup.html");
    const MANIFEST: &str = include_str!("../../../extension/manifest.json");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extension/_locales");
    let read = |folder: &str| -> Map<String, Value> {
        let text = std::fs::read_to_string(dir.join(folder).join("messages.json")).unwrap();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{folder}: {e}"))
    };
    let en = read("en");
    let text = |m: &Map<String, Value>, name: &str| m[name]["message"].as_str().unwrap_or_else(|| panic!("{name}'s message")).to_string();
    let dollars = |s: &str| -> BTreeSet<String> {
        s.split('$').skip(1).step_by(2).filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).map(|p| p.to_ascii_lowercase()).collect()
    };

    // The names asked for: msg("…"), msgN(n, "…") (its forms), the kinds of lastError_…,
    // data-msg and data-msg-title, __MSG_…__; and strings the scripts hold that are names.
    let (mut asked, mut held) = (BTreeSet::new(), BTreeSet::new());
    for js in [POPUP_JS, BACKGROUND_JS] {
        let (toks, _) = tokens(js);
        for k in 0..toks.len() {
            if let Tok::Str { text, template: false, .. } = &toks[k] {
                held.insert(text.clone());
            }
            // The text helpers are msg and msgN: a parameter or variable of that name hides one.
            if let Tok::Ident(n) = &toks[k]
                && (n == "msg" || n == "msgN")
            {
                let before = k.checked_sub(1).map(|p| &toks[p]);
                let defined = matches!(before, Some(Tok::Ident(w)) if w == "const" || w == "function") || before == Some(&Tok::Punct('.'));
                assert!(defined || toks.get(k + 1) == Some(&Tok::Punct('(')), "{n} used as something other than the text helper: {:?}", &toks[k.saturating_sub(3)..k + 3]);
            }
            if is_call(&toks, k, &["msg"]) {
                let a = call_args(&toks, k + 1)[0];
                match a {
                    _ if literal(a).is_some() => {
                        asked.insert(literal(a).unwrap().to_string());
                    }
                    // msg(u[i]): the names in the list `const u = [...]` (the nearest before).
                    [Tok::Ident(x), Tok::Punct('['), ..] => {
                        let d = (0..k)
                            .rev()
                            .find(|&d| toks[d] == Tok::Ident("const".into()) && toks.get(d + 1) == Some(&a[0]) && toks.get(d + 2) == Some(&Tok::Punct('=')))
                            .unwrap_or_else(|| panic!("msg({x}[…]) of a list the check can't find"));
                        let list = call_args(&toks, d + 3);
                        assert!(!list.is_empty() && list.iter().all(|e| literal(e).is_some()), "msg({x}[…]): {x} is a list of names");
                        asked.extend(list.iter().map(|e| literal(e).unwrap().to_string()));
                    }
                    // msg(e.dataset.msg): popup.html's names, read below.
                    [Tok::Ident(_), Tok::Punct('.'), Tok::Ident(d), Tok::Punct('.'), Tok::Ident(_)] if d == "dataset" => {}
                    // msg(`lastError_${what}`): the kinds report() is given, above.
                    [Tok::Str { text, template: true, .. }, Tok::Interp, Tok::Ident(_), Tok::Str { text: end, after: true, .. }] if text == "lastError_" && end.is_empty() => {}
                    // msgN's own `${name}_${form}`: its callers' names.
                    [Tok::Str { template: true, .. }, Tok::Interp, Tok::Ident(n), ..] if n == "name" => {}
                    _ => panic!("msg() of a name the check can't follow: {a:?}"),
                }
            }
            if is_call(&toks, k, &["msgN"]) {
                let name = literal(call_args(&toks, k + 1)[1]).expect("msgN of a name").to_string();
                asked.insert(format!("{name}_other"));
                held.insert(format!("{name}_one"));
            }
            // report(r, "torrent"), report(r, x ? "video" : "stream"): lastError_<kind>.
            if is_call(&toks, k, &["report"])
                && let Some(a) = call_args(&toks, k + 1).get(1)
            {
                for (j, t) in a.iter().enumerate() {
                    if let Tok::Str { text, .. } = t
                        && !compared(a, j)
                    {
                        asked.insert(format!("lastError_{text}"));
                    }
                }
            }
        }
    }
    for attr in ["data-msg=\"", "data-msg-title=\""] {
        for part in POPUP_HTML.split(attr).skip(1) {
            asked.insert(part.split_once('"').unwrap().0.to_string());
        }
    }
    for part in MANIFEST.split("__MSG_").skip(1) {
        asked.insert(part.split_once("__").unwrap().0.to_string());
    }
    let missing: Vec<_> = asked.iter().filter(|n| !en.contains_key(*n)).collect();
    assert!(missing.is_empty(), "asked for but not in en/messages.json: {missing:?}");
    let unused: Vec<_> = en.keys().filter(|n| !asked.contains(*n) && !held.contains(*n)).collect();
    assert!(unused.is_empty(), "in en/messages.json but never asked for: {unused:?}");
    assert!(asked.len() > 40 && asked.contains("lastError_torrent") && asked.contains("qualities_other"), "{asked:?}");
    // A sentence with a control in it (popup.html): the control's {slot} is in its text.
    for line in POPUP_HTML.lines().filter(|l| l.contains("data-msg=\"")) {
        let name = line.split("data-msg=\"").nth(1).unwrap().split_once('"').unwrap().0;
        let slots: BTreeSet<String> = line.split("data-slot=\"").skip(1).map(|p| p.split_once('"').unwrap().0.to_string()).collect();
        assert_eq!(names(&text(&en, name)), slots, "{name}");
    }
    for (name, m) in &en {
        let placeholders: BTreeSet<String> = m.get("placeholders").and_then(Value::as_object).map(|p| p.keys().map(|k| k.to_ascii_lowercase()).collect()).unwrap_or_default();
        assert_eq!(dollars(&text(&en, name)), placeholders, "en: {name}'s $NAMES$ and its placeholders");
    }

    // The extension speaks the languages dm does.
    let mut folders: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    folders.sort();
    let mut want: Vec<String> = LANGUAGES.iter().map(|l| l.code.replace('-', "_")).chain(["en".to_string()]).collect();
    want.sort();
    assert_eq!(folders, want, "_locales and dm's languages");
    // Every language: only English's names, its own code, and what English keeps kept.
    for folder in folders {
        let m = read(&folder);
        // (The stores' limit for an extension's description.)
        let description = text(&m, "extDescription").chars().count();
        assert!(description <= 132, "{folder}: extDescription is {description} characters");
        let code = text(&m, "locale");
        assert_eq!(code, folder.replace('_', "-"), "{folder}: \"locale\" is its folder's code, with a hyphen");
        let base = |n: &str| n.rsplit_once('_').filter(|(_, f)| ["zero", "one", "two", "few", "many", "other"].contains(f)).map(|(b, _)| b.to_string());
        for name in m.keys() {
            let known = match base(name) {
                Some(b) => en.contains_key(&format!("{b}_other")),
                None => en.contains_key(name),
            };
            assert!(known, "{folder}: {name} isn't one of English's");
        }
        let families: BTreeSet<String> = en.keys().filter_map(|n| base(n)).collect();
        for f in &families {
            let got: Vec<&str> = plural_forms(&code).iter().copied().filter(|form| m.contains_key(&format!("{f}_{form}"))).collect();
            // Every family whole: msgN picks the form by this language's rules, and the browser
            // gives English's text for a form missing here ("21 quality" in Russian).
            assert_eq!(got, plural_forms(&code), "{folder}: {f}'s plural forms");
        }
        for name in m.keys() {
            let english = en.get(name).or_else(|| base(name).and_then(|b| en.get(&format!("{b}_other")))).unwrap();
            let theirs = text(&m, name);
            let mine = english["message"].as_str().unwrap();
            assert_eq!(names(&theirs), names(mine), "{folder}: {name} keeps English's {{slots}}");
            let placeholders: BTreeSet<String> = m[name].get("placeholders").and_then(Value::as_object).map(|p| p.keys().map(|k| k.to_ascii_lowercase()).collect()).unwrap_or_default();
            assert_eq!(dollars(&theirs), placeholders, "{folder}: {name}'s $NAMES$ and its placeholders");
            // Each placeholder takes the argument English's does.
            let content = |v: &Value| -> BTreeMap<String, String> {
                v.get("placeholders")
                    .and_then(Value::as_object)
                    .map(|p| p.iter().map(|(k, v)| (k.to_ascii_lowercase(), v["content"].as_str().unwrap_or("").to_string())).collect())
                    .unwrap_or_default()
            };
            let english_content = content(english);
            for (p, c) in content(&m[name.as_str()]) {
                if let Some(e) = english_content.get(&p) {
                    assert_eq!(&c, e, "{folder}: {name}'s ${p}$ takes English's argument");
                }
            }
            // (The _one of a family may say "one" rather than its number.)
            let mut want = dollars(mine);
            let mut have = dollars(&theirs);
            if name.ends_with("_one") {
                want.remove("n");
                have.remove("n");
            }
            assert_eq!(have, want, "{folder}: {name} keeps English's $NAMES$");
        }
    }
}

/// For writing a catalogue: every key dm has, and which are plural, as JSON in the file
/// `DM_I18N_KEYS` names (`cargo test -p dm-app --lib -- --ignored write_keys`).
#[test]
#[ignore]
fn write_keys() {
    let (keys, plurals) = all_keys();
    let path = std::env::var("DM_I18N_KEYS").expect("DM_I18N_KEYS: where to write them");
    std::fs::write(path, serde_json::to_string_pretty(&serde_json::json!({ "keys": keys, "plurals": plurals })).unwrap()).unwrap();
}

