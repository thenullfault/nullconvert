//! What appears on screen, in the language of the user.
//!
//! The English text is the key. Anything without a translation stays English, like
//! the `--help` pages do.

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::OnceLock;

/// Blocks of the English text and a line per language, with an empty line in between.
const TEXTS: &str = include_str!("lang.txt");
#[cfg(test)]
const LANGUAGES: [&str; 4] = ["nl", "de", "fr", "es"];

type Table = HashMap<String, String>;

static TABLE: OnceLock<Table> = OnceLock::new();

/// Text with `{}` (or `{2}`, to change the order) filled in.
#[macro_export]
macro_rules! t {
    ($text:literal $(, $value:expr)* $(,)?) => {
        $crate::lang::fill($crate::lang::tr($text), &[$(&$value as &dyn std::fmt::Display),*])
    };
}

pub fn init() {
    let wanted = std::env::var("NULLCONVERT_LANG").ok().filter(|l| !l.is_empty()).or_else(system);
    let _ = TABLE.set(wanted.map(|l| table(&l)).unwrap_or_default());
}

/// Like "nl_NL.UTF-8" or "nl-BE".
fn system() -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()))
        .or_else(from_settings)
}

#[cfg(windows)]
fn from_settings() -> Option<String> {
    sys_locale::get_locale()
}

#[cfg(target_os = "macos")]
fn from_settings() -> Option<String> {
    let said = std::process::Command::new("/usr/bin/defaults").args(["read", "-g", "AppleLocale"]).output().ok()?;
    String::from_utf8(said.stdout).ok()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn from_settings() -> Option<String> {
    None
}

fn table(wanted: &str) -> Table {
    let short = wanted.split(['_', '-', '.', '@']).next().unwrap_or_default().to_lowercase();
    let start = format!("{short}: ");
    let plain = |s: &str| s.replace("\\n", "\n").replace("\\\"", "\"");
    blocks().filter_map(|(key, lines)| Some((plain(key), plain(lines.clone().find_map(|l| l.strip_prefix(&start))?)))).collect()
}

fn blocks() -> impl Iterator<Item = (&'static str, std::str::Lines<'static>)> {
    TEXTS.split("\n\n").filter_map(|block| {
        let mut lines = block.trim_start_matches('\n').lines();
        Some((lines.next().filter(|k| !k.is_empty())?, lines))
    })
}

/// For keys that are put together.
pub fn find(key: &str) -> Option<&'static str> {
    TABLE.get()?.get(key).map(String::as_str)
}

pub fn tr(text: &'static str) -> &'static str {
    let Some(table) = TABLE.get() else { return text };
    // Spaces around a text are about layout.
    let bare = text.trim_matches(' ');
    match table.get(text) {
        Some(found) => found,
        None if bare.len() < text.len() && table.contains_key(bare) => {
            // Only a handful of these exist, each kept once.
            static SPACED: OnceLock<std::sync::Mutex<HashMap<&'static str, &'static str>>> = OnceLock::new();
            let mut known = SPACED.get_or_init(Default::default).lock().unwrap();
            known.entry(text).or_insert_with(|| Box::leak(text.replace(bare, &table[bare]).into_boxed_str()))
        }
        None => text,
    }
}

pub fn fill(text: &str, values: &[&dyn std::fmt::Display]) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let mut next = 0;
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}').map(|i| open + i) else { break };
        out.push_str(&rest[..open]);
        let at = match &rest[open + 1..close] {
            "" => {
                next += 1;
                next
            }
            n => n.parse::<usize>().unwrap_or(0),
        };
        if let Some(value) = at.checked_sub(1).and_then(|i| values.get(i)) {
            let _ = write!(out, "{value}");
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The blanks in a text, by number.
    fn blanks(text: &str) -> Vec<usize> {
        let mut next = 0;
        let mut found: Vec<usize> = text
            .split('{')
            .skip(1)
            .map(|part| match part.split('}').next().unwrap() {
                "" => {
                    next += 1;
                    next
                }
                n => n.parse().unwrap(),
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn translations_fit() {
        let sources: Vec<String> = std::fs::read_dir("src")
            .unwrap()
            .map(|f| f.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "rs"))
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect();
        let nouns = ["track", "song", "playlist", "album", "artist", "podcast", "duplicate", "minute", "hour", "day"];
        let mut seen = std::collections::HashSet::new();
        for (key, lines) in blocks() {
            assert!(seen.insert(key), "twice: {key}");
            let lines: Vec<&str> = lines.collect();
            for language in LANGUAGES {
                let start = format!("{language}: ");
                let line = lines.iter().find_map(|l| l.strip_prefix(&start)).unwrap_or_else(|| panic!("no {language} for {key}"));
                assert_eq!(blanks(key), blanks(line), "{line}");
            }
            assert_eq!(lines.len(), LANGUAGES.len(), "{key}");
            let counted = nouns.iter().any(|n| key == format!("1 {n}") || key == format!("{{}} {n}s"));
            let used = |s: &String| [format!("\"{key}\""), format!("\"{key} "), format!(" {key}\""), format!("\" {key} ")].iter().any(|k| s.contains(k));
            assert!(counted || sources.iter().any(used), "not used any more: {key}");
        }
    }

    #[test]
    fn choosing_and_filling() {
        assert_eq!(table("nl_NL.UTF-8")["{} tracks"], "{} nummers");
        assert_eq!(table("de-AT")["Just now"], "Gerade eben");
        assert!(table("en_US").is_empty() && table("C").is_empty() && table("").is_empty());
        assert_eq!(fill("{} of {}", &[&1, &"{}"]), "1 of {}");
        assert_eq!(fill("{2} of {1}, {x", &[&1, &2]), "2 of 1, {x");
    }
}
