//! Interface language: English (the source texts), Turkish and Simplified Chinese.
//!
//! Code writes English: `t!("New terminal")` returns the text in the active language. Turkish texts live in tables
//! keyed by the English text; each crate adds its own with `i18n::add_turkish(&[("New terminal", "Yeni terminal")])`
//! at start (inal-ui's are added by `init`). A text without a translation shows in English.
//!
//! The language comes from inalterm's "language" setting, else `--lang` (rustyfiles passes "system", "tr", "en" or a
//! locale such as "tr-TR"), else Windows' UI language. Chinese texts are one table for every crate (`i18n_zh`).
//! Anything but Turkish and Chinese is English.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LazyLock, RwLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Tr,
    Zh,
}

static LANG: AtomicU8 = AtomicU8::new(0);
static TURKISH: LazyLock<RwLock<HashMap<&'static str, &'static str>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

/// The language for a tag ("tr", "tr-TR", "en-US", "system"); `None` for "system", empty and "inherit".
pub fn parse_tag(tag: &str) -> Option<Lang> {
    let t = tag.trim().to_ascii_lowercase();
    if t.is_empty() || t == "system" || t == "inherit" {
        return None;
    }
    Some(match t.split(['-', '_']).next() {
        Some("tr") => Lang::Tr,
        Some("zh") => Lang::Zh,
        _ => Lang::En,
    })
}

/// Sets the language from inalterm's setting (`setting`) and rustyfiles' `--lang` (`arg`), in that order, falling back
/// to Windows' UI language. Adds inal-ui's own Turkish texts. Call once at start; `set_lang` changes it later.
pub fn init(setting: Option<&str>, arg: Option<&str>) {
    add_turkish(crate::i18n_tr::TR);
    let lang = setting
        .and_then(parse_tag)
        .or_else(|| arg.and_then(parse_tag))
        .or_else(|| system_tag().as_deref().and_then(parse_tag))
        .unwrap_or(Lang::En);
    set_lang(lang);
}

pub fn set_lang(lang: Lang) {
    LANG.store(lang as u8, Ordering::Relaxed);
}

pub fn lang() -> Lang {
    match LANG.load(Ordering::Relaxed) {
        v if v == Lang::Tr as u8 => Lang::Tr,
        v if v == Lang::Zh as u8 => Lang::Zh,
        _ => Lang::En,
    }
}

/// Adds Turkish texts (English text, Turkish text). Later entries win.
pub fn add_turkish(table: &'static [(&'static str, &'static str)]) {
    let mut map = TURKISH.write().unwrap_or_else(|e| e.into_inner());
    map.extend(table.iter().copied());
}

/// The text of `key` (an English text) in the active language.
pub fn tr(key: &'static str) -> &'static str {
    match lang() {
        Lang::En => key,
        Lang::Tr => TURKISH.read().ok().and_then(|m| m.get(key).copied()).unwrap_or(key),
        Lang::Zh => CHINESE.get(key).copied().unwrap_or(key),
    }
}

static CHINESE: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| crate::i18n_zh::ZH.iter().copied().collect());

/// Puts values into a text's `{name}` placeholders.
pub fn fill(text: &str, args: &[(&str, &str)]) -> String {
    args.iter().fold(text.to_string(), |s, (name, value)| s.replace(&format!("{{{name}}}"), value))
}

/// `t!("English text")`: the text in the active language.
#[macro_export]
macro_rules! t {
    ($s:literal) => {
        $crate::i18n::tr($s)
    };
}

#[cfg(windows)]
fn system_tag() -> Option<String> {
    use windows::Win32::Globalization::{GetUserDefaultUILanguage, LCIDToLocaleName};
    let mut buf = [0u16; 85];
    // SAFETY: the buffer is LOCALE_NAME_MAX_LENGTH wide, as the call asks.
    let n = unsafe { LCIDToLocaleName(GetUserDefaultUILanguage() as u32, Some(&mut buf), 0) };
    (n > 1).then(|| String::from_utf16_lossy(&buf[..n as usize - 1]))
}

#[cfg(not(windows))]
fn system_tag() -> Option<String> {
    std::env::var("LANG").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        assert_eq!(parse_tag("zh-CN"), Some(Lang::Zh));
        assert_eq!(parse_tag("zh_Hans"), Some(Lang::Zh));
        assert_eq!(parse_tag("tr"), Some(Lang::Tr));
        assert_eq!(parse_tag("tr-TR"), Some(Lang::Tr));
        assert_eq!(parse_tag("en-US"), Some(Lang::En));
        assert_eq!(parse_tag("ru-RU"), Some(Lang::En));
        assert_eq!(parse_tag("system"), None);
        assert_eq!(parse_tag("inherit"), None);
    }

    #[test]
    fn turkish_and_fallback() {
        static T: &[(&str, &str)] = &[("Close", "Kapat")];
        add_turkish(T);
        set_lang(Lang::Tr);
        assert_eq!(tr("Close"), "Kapat");
        assert_eq!(tr("Not translated"), "Not translated");
        set_lang(Lang::En);
        assert_eq!(tr("Close"), "Close");
    }

    #[test]
    fn every_turkish_text_keeps_the_placeholders() {
        for (en, tr) in crate::i18n_tr::TR {
            let ph = |s: &str| {
                let mut v: Vec<String> = s.split('{').skip(1).filter_map(|p| p.split('}').next()).map(String::from).collect();
                v.sort();
                v
            };
            assert_eq!(ph(en), ph(tr), "{en}");
        }
    }

    #[test]
    fn placeholders_are_filled() {
        assert_eq!(fill("Open {name}", &[("name", "x")]), "Open x");
    }
}
