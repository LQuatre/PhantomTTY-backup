//! URLs and file paths in the output, found under the mouse when ctrl is held.

use std::ops::Range;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Candidate {
    Url(String),
    /// A path as written; [`resolve_path`] checks it against the file system.
    Path(String),
    /// A web address without its scheme (`example.com/a/b`): the file or folder of that name when there is one, else
    /// `https://` and the address.
    Web(String),
}

/// Endings a bare address with no path after it must have to be taken for one ("example.com" is a site, "Cargo.toml"
/// and "main.rs" are files). Country codes that are also common file extensions (rs, sh, py, md, ps, pl...) are left out.
const BARE_TLDS: [&str; 44] = [
    "com", "net", "org", "io", "dev", "app", "co", "ai", "me", "tv", "info", "biz", "xyz", "site", "online", "store",
    "shop", "tech", "cloud", "gg", "so", "to", "ly", "tr", "de", "uk", "us", "eu", "fr", "it", "es", "nl", "ru", "jp",
    "cn", "in", "br", "ca", "au", "ch", "se", "edu", "gov", "page",
];

/// `example.com/x`, `shop.example.com.tr`, `localhost:3000/x`: the host (with an optional port) and what follows.
/// `None` for anything that is no web address.
fn bare_address(s: &str) -> Option<&str> {
    if s.contains(['@', '\\']) || s.starts_with(['.', '/', '~', '-']) {
        return None;
    }
    let host_end = s.find('/').unwrap_or(s.len());
    let (host, port) = match s[..host_end].split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (&s[..host_end], None),
    };
    if port.is_some_and(|p| p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let has_more = host_end < s.len() || port.is_some();
    if host.eq_ignore_ascii_case("localhost") {
        return has_more.then_some(s);
    }
    let labels: Vec<&str> = host.split('.').collect();
    let label_ok = |l: &str| {
        !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if labels.len() < 2 || !labels.iter().all(|l| label_ok(l)) {
        return None;
    }
    let tld = labels.last()?.to_ascii_lowercase();
    let tld_ok = (2..=24).contains(&tld.len()) && (tld.bytes().all(|b| b.is_ascii_alphabetic()) || tld.starts_with("xn--"));
    // with a path or a port any real ending will do; alone, only the common ones
    (tld_ok && (has_more || BARE_TLDS.contains(&tld.as_str()))).then_some(s)
}

const SCHEMES: [&str; 6] = ["https://", "http://", "file://", "ftp://", "mailto:", "ssh://"];

fn is_delimiter(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | '|' | '│' | '{' | '}' | '\0')
}

/// The link around character `at` of a line, with the range of characters it covers.
pub fn find(line: &[char], at: usize) -> Option<(Candidate, Range<usize>)> {
    if at >= line.len() || is_delimiter(line[at]) {
        return None;
    }
    let mut start = at;
    while start > 0 && !is_delimiter(line[start - 1]) {
        start -= 1;
    }
    let mut end = at + 1;
    while end < line.len() && !is_delimiter(line[end]) {
        end += 1;
    }
    let token: String = line[start..end].iter().collect();

    // a URL may sit inside the token: "(see https://x.y/z)."
    for scheme in SCHEMES {
        if let Some(pos) = token.find(scheme) {
            let s = start + token[..pos].chars().count();
            let url = trim_trailing(&token[pos..]);
            let e = s + url.chars().count();
            if at < s || at >= e || url.len() <= scheme.len() {
                continue;
            }
            return Some((Candidate::Url(url.to_string()), s..e));
        }
    }
    // a bare www. address
    if let Some(pos) = token.find("www.") {
        let s = start + token[..pos].chars().count();
        let url = trim_trailing(&token[pos..]);
        let e = s + url.chars().count();
        if at >= s && at < e && url.len() > 6 {
            return Some((Candidate::Url(format!("https://{url}")), s..e));
        }
    }

    // a path: strip brackets around it and a compiler's line:column after it
    let lead = token.chars().take_while(|c| matches!(c, '(' | '[' | ',' | ';')).count();
    let body: String = token.chars().skip(lead).collect();
    let body = trim_trailing(&body);
    // a web address written without its scheme (a file of that name still wins, see `Candidate::Web`)
    if let Some(addr) = bare_address(body) {
        let s = start + lead;
        let e = s + addr.chars().count();
        return (at >= s && at < e).then(|| (Candidate::Web(addr.to_string()), s..e));
    }
    let body = strip_location(body);
    if body.is_empty() || !looks_like_path(body) {
        return None;
    }
    let s = start + lead;
    let e = s + body.chars().count();
    (at >= s && at < e).then(|| (Candidate::Path(body.to_string()), s..e))
}

/// Punctuation a sentence puts after a link, and a closing bracket that has no opening one in the link.
fn trim_trailing(s: &str) -> &str {
    let mut s = s;
    loop {
        let Some(last) = s.chars().last() else { return s };
        let drop = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' => true,
            ')' => s.matches('(').count() < s.matches(')').count(),
            ']' => s.matches('[').count() < s.matches(']').count(),
            _ => false,
        };
        if !drop {
            return s;
        }
        s = &s[..s.len() - last.len_utf8()];
    }
}

/// `src/main.rs:12:5` and `file.cs(12,5)` without the location.
fn strip_location(s: &str) -> &str {
    let mut s = s;
    if let Some(open) = s.rfind('(')
        && s.ends_with(')')
        && s[open + 1..s.len() - 1].chars().all(|c| c.is_ascii_digit() || c == ',')
    {
        s = &s[..open];
    }
    // up to two ":number" at the end (a drive's "C:" is never followed by digits only)
    for _ in 0..2 {
        if let Some(colon) = s.rfind(':') {
            let tail = &s[colon + 1..];
            if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
                s = &s[..colon];
            }
        }
    }
    s
}

fn looks_like_path(s: &str) -> bool {
    let b = s.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    drive
        || s.starts_with("\\\\")
        || s.starts_with("~/")
        || s.starts_with("./")
        || s.starts_with(".\\")
        || s.starts_with("../")
        || s.starts_with("..\\")
        || s.contains('/')
        || s.contains('\\')
        // a bare file name with an extension ("Cargo.toml"); checked against the folder before it is shown
        || (s.contains('.') && !s.starts_with('.') && !s.ends_with('.') && s.chars().any(|c| c.is_alphabetic()))
}

/// The file or folder a path candidate names, if it exists: relative paths are taken from `cwd`.
pub fn resolve_path(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let text = &expand_env(text);
    let expanded = if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(text)
    };
    let full = if expanded.is_absolute() { expanded } else { cwd?.join(expanded) };
    // a network path is not looked up: an unreachable server would hold the UI for seconds
    let s = full.as_os_str().to_string_lossy();
    if s.starts_with("\\\\") || s.starts_with("//") {
        return (full.components().count() > 2).then_some(full);
    }
    full.exists().then_some(full)
}

/// `%NAME%` replaced by that environment variable (`%LOCALAPPDATA%\rustyfiles`, as Windows' own dialogs and many
/// tools print paths). A name that is not set stays as written.
fn expand_env(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('%') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('%') {
            Some(close) if close > 0 && !after[..close].contains(['\\', '/', ' ']) => {
                match std::env::var(&after[..close]) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => out.push_str(&rest[open..open + close + 2]),
                }
                rest = &after[close + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// How many folders a search below the terminal's folder looks into at most.
pub const SEARCH_BUDGET: usize = 20_000;

/// Whether a path that is not in the terminal's folder is looked for in the folders below it: a relative path of
/// two parts or more (`out\bench.png`). A bare name ("Cargo.toml") would match a file in many folders.
pub fn worth_searching_below(text: &str) -> bool {
    let p = Path::new(text);
    !p.is_absolute()
        && !text.starts_with('~')
        && !text.starts_with('%')
        && !text.starts_with("..")
        && !text.starts_with("\\")
        && p.components().filter(|c| matches!(c, std::path::Component::Normal(_))).count() >= 2
}

/// The nearest folder below `cwd` (breadth first) that holds `rel`, looking into at most `budget` folders. Hidden
/// folders and build output (`.git`, `target`, `node_modules`) are left out: they are large and hold copies.
pub fn find_below(cwd: &Path, rel: &str, budget: usize) -> Option<PathBuf> {
    let rel = rel.strip_prefix(".\\").or_else(|| rel.strip_prefix("./")).unwrap_or(rel);
    let mut queue = std::collections::VecDeque::from([cwd.to_path_buf()]);
    let mut seen = 0;
    while let Some(dir) = queue.pop_front() {
        seen += 1;
        if seen > budget {
            return None;
        }
        if seen > 1 {
            let candidate = dir.join(rel);
            if candidate.exists() {
                return Some(candidate);
            }
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            // (a junction or link to a folder is not followed: it can lead back up)
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                queue.push_back(entry.path());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{Candidate, expand_env, find, find_below, resolve_path, worth_searching_below};

    #[test]
    fn environment_variables_in_a_path() {
        let local = std::env::var("LOCALAPPDATA").unwrap();
        assert_eq!(expand_env("%LOCALAPPDATA%\\rustyfiles"), format!("{local}\\rustyfiles"));
        assert_eq!(expand_env("%NOT_SET_HERE_X%\\a"), "%NOT_SET_HERE_X%\\a");
        assert_eq!(expand_env("100% sure"), "100% sure");
        assert_eq!(resolve_path("%LOCALAPPDATA%", None), Some(std::path::PathBuf::from(&local)));
    }

    #[test]
    fn a_relative_path_is_found_in_a_folder_below() {
        let root = std::env::temp_dir().join(format!("inal-links-{}", std::process::id()));
        let deep = root.join("notes").join("marketing").join("out");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir_all(root.join(".git").join("out")).unwrap();
        std::fs::write(root.join(".git").join("out").join("bench.png"), b"").unwrap();
        std::fs::write(deep.join("bench.png"), b"").unwrap();
        assert_eq!(find_below(&root, "out\\bench.png", 100), Some(deep.join("bench.png")));
        assert_eq!(find_below(&root, "out/missing.png", 100), None);
        assert_eq!(find_below(&root, "out\\bench.png", 2), None, "the budget ends the walk");
        let _ = std::fs::remove_dir_all(&root);
        assert!(worth_searching_below("threads-1.3\\out\\bench.png"));
        assert!(!worth_searching_below("Cargo.toml"));
        assert!(!worth_searching_below("C:\\x\\y.txt"));
        assert!(!worth_searching_below("..\\x\\y.txt"));
    }

    fn at(line: &str, needle: &str) -> Option<(Candidate, String)> {
        let chars: Vec<char> = line.chars().collect();
        let i = line[..line.find(needle).unwrap()].chars().count();
        find(&chars, i).map(|(c, r)| (c, chars[r].iter().collect()))
    }

    #[test]
    fn urls_without_the_sentence_around_them() {
        let (c, text) = at("see (https://example.com/a_(b)) now.", "example").unwrap();
        assert_eq!(c, Candidate::Url("https://example.com/a_(b)".into()));
        assert_eq!(text, "https://example.com/a_(b)");
        let (c, _) = at("docs at https://x.io/p?q=1.", "x.io").unwrap();
        assert_eq!(c, Candidate::Url("https://x.io/p?q=1".into()));
        let (c, _) = at("go to www.rust-lang.org", "rust").unwrap();
        assert_eq!(c, Candidate::Url("https://www.rust-lang.org".into()));
    }

    #[test]
    fn addresses_without_a_scheme() {
        let (c, text) = at("bak: buharlounge.net/urun/vozol-rave-56000-pro-cherry-lime.", "urun").unwrap();
        assert_eq!(c, Candidate::Web("buharlounge.net/urun/vozol-rave-56000-pro-cherry-lime".into()));
        assert_eq!(text, "buharlounge.net/urun/vozol-rave-56000-pro-cherry-lime");
        assert_eq!(at("(github.com/gelenmedya/inalterm)", "github").unwrap().0, Candidate::Web("github.com/gelenmedya/inalterm".into()));
        assert_eq!(at("open example.com.tr now", "example").unwrap().0, Candidate::Web("example.com.tr".into()));
        assert_eq!(at("on localhost:3000/api", "local").unwrap().0, Candidate::Web("localhost:3000/api".into()));
        assert_eq!(at("see docs.rs/serde", "docs").unwrap().0, Candidate::Web("docs.rs/serde".into()));
        // files stay files
        assert_eq!(at("edit main.rs", "main").unwrap().0, Candidate::Path("main.rs".into()));
        assert_eq!(at("edit Cargo.toml", "Cargo").unwrap().0, Candidate::Path("Cargo.toml".into()));
        assert_eq!(at("run install.sh", "install").unwrap().0, Candidate::Path("install.sh".into()));
        assert_eq!(at("  --> src/main.rs:12:5", "main").unwrap().0, Candidate::Path("src/main.rs".into()));
        assert_eq!(at("v1.2.3/notes", "notes").unwrap().0, Candidate::Path("v1.2.3/notes".into()));
        assert_eq!(at("mail a@b.com", "b.com").map(|x| x.0), Some(Candidate::Path("a@b.com".into())));
    }

    #[test]
    fn paths_with_compiler_locations() {
        let (c, text) = at("  --> src\\main.rs:12:5", "main").unwrap();
        assert_eq!(c, Candidate::Path("src\\main.rs".into()));
        assert_eq!(text, "src\\main.rs");
        let (c, _) = at("error in C:\\x\\y.cs(10,4): bad", "y.cs").unwrap();
        assert_eq!(c, Candidate::Path("C:\\x\\y.cs".into()));
        let (c, _) = at("edit Cargo.toml please", "Cargo").unwrap();
        assert_eq!(c, Candidate::Path("Cargo.toml".into()));
    }

    #[test]
    fn plain_words_are_not_links() {
        assert_eq!(at("hello world", "world"), None);
        assert_eq!(at("a  b", " b").map(|x| x.0), None);
    }

    #[test]
    fn only_existing_paths_resolve() {
        let here = std::env::current_dir().unwrap();
        assert!(resolve_path("Cargo.toml", Some(&here)).is_some());
        assert!(resolve_path("no-such-file-here.txt", Some(&here)).is_none());
    }
}
