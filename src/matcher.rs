//! Decides whether two tracks from different services are the same recording.

use std::collections::BTreeSet;

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::model::{Item, Track};

/// At or above: taken without asking.
pub const SURE: f64 = 0.85;
/// At or above (but below [`SURE`]): offered for review.
pub const LIKELY: f64 = 0.65;

/// Words that make it a different recording. Compared on both sides, so a title
/// that simply contains one ("Live Forever") still matches itself.
const VERSIONS: [&str; 17] = [
    "live", "remix", "mix", "acoustic", "instrumental", "karaoke", "cover", "demo", "edit",
    "extended", "sped", "slowed", "unplugged", "orchestral", "tribute", "nightcore", "reprise",
];

/// Extra title text that services write differently for the same recording.
const NOISE: [&str; 13] = [
    "feat", "ft", "featuring", "with", "remaster", "remastered", "version", "mono", "stereo",
    "explicit", "bonus", "deluxe", "original",
];

/// Lowercase, no accents, no punctuation, single spaces.
pub fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.nfkd().filter(|c| !is_combining_mark(*c)) {
        match c {
            '&' => out.push_str(" and "),
            '\'' | '’' | '‘' | '`' => {}
            c if c.is_alphanumeric() => out.extend(c.to_lowercase()),
            _ => out.push(' '),
        }
    }
    let out = squeeze(&out);
    // A title made of symbols only ("÷", "***") still has to equal itself.
    if out.is_empty() { text.trim().to_lowercase() } else { out }
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_extra(part: &str) -> bool {
    normalize(part)
        .split(' ')
        .any(|w| NOISE.contains(&w) || VERSIONS.contains(&w))
}

/// The title without "(feat. X)", "- 2011 Remaster" and the like.
pub fn core_title(title: &str) -> String {
    let mut kept = String::new();
    let mut rest = title;
    while let Some(open) = rest.find(['(', '[']) {
        let close = if rest[open..].starts_with('(') { ')' } else { ']' };
        let Some(end) = rest[open..].find(close).map(|i| open + i + 1) else { break };
        kept.push_str(&rest[..open]);
        if !is_extra(&rest[open..end]) {
            kept.push_str(&rest[open..end]);
        }
        rest = &rest[end..];
    }
    kept.push_str(rest);

    let mut core = kept.as_str();
    if let Some((head, tail)) = core.split_once(" - ")
        && is_extra(tail)
    {
        core = head;
    }
    let lower = core.to_ascii_lowercase(); // same byte offsets as `core`
    if let Some(i) = [" feat. ", " ft. ", " featuring "].iter().filter_map(|m| lower.find(m)).min() {
        core = &core[..i];
    }
    let core = squeeze(core);
    if core.is_empty() { title.to_string() } else { core }
}

fn versions(title: &str) -> BTreeSet<&'static str> {
    // "Original Mix" is how dance labels write "no remix".
    let title = normalize(title).replace("original mix", "");
    let mut found: BTreeSet<_> = VERSIONS
        .into_iter()
        .filter(|v| title.split(' ').any(|w| w == *v))
        .collect();
    if title.contains("taylors version") {
        found.insert("taylors version");
    }
    found
}

fn similarity(a: &str, b: &str) -> f64 {
    let wa: BTreeSet<_> = a.split(' ').collect();
    let wb: BTreeSet<_> = b.split(' ').collect();
    let dice = 2.0 * wa.intersection(&wb).count() as f64 / (wa.len() + wb.len()) as f64;
    strsim::normalized_damerau_levenshtein(a, b).max(dice)
}

/// 0.0 (unrelated) to 1.0 (same recording).
pub fn score(a: &Track, b: &Track) -> f64 {
    let title = similarity(
        &normalize(&core_title(&a.title)),
        &normalize(&core_title(&b.title)),
    );
    let artist = a
        .artists
        .iter()
        .flat_map(|x| b.artists.iter().map(move |y| (x, y)))
        .map(|(x, y)| similarity(&normalize(x), &normalize(y)))
        .fold(0.0, f64::max);
    let length = if a.duration_ms == 0 || b.duration_ms == 0 {
        0.7
    } else {
        let off = a.duration_ms.abs_diff(b.duration_ms) as f64 / 1000.0;
        (1.0 - (off - 3.0).max(0.0) / 17.0).max(0.0)
    };

    let mut score = 0.5 * title + 0.35 * artist + 0.15 * length;
    if versions(&a.title) != versions(&b.title) {
        score -= 0.25;
    }
    // Right title by the wrong artist (or the reverse) is never the same track.
    if title < 0.5 || artist < 0.5 {
        score = score.min(0.5);
    }
    score.clamp(0.0, 1.0)
}

/// Same scale as [`score`], for albums.
pub fn album_score(a: &Item, b: &Item) -> f64 {
    if a.upc.is_some() && a.upc == b.upc {
        return 1.0;
    }
    let as_track = |i: &Item| Track { title: i.name.clone(), artists: i.artists.clone(), ..Track::default() };
    let size = match a.size.abs_diff(b.size) {
        _ if a.size == 0 || b.size == 0 => 0.0,
        0 => 0.045,
        // Another edition.
        n => -0.03 * n.min(5) as f64,
    };
    // Track scores of tracks without a length stop at 0.955.
    (score(&as_track(a), &as_track(b)) + size).clamp(0.0, 1.0)
}

/// Artists have nothing but their name to go by.
pub fn same_artist(a: &Item, b: &Item) -> bool {
    normalize(&a.name) == normalize(&b.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str, artist: &str, secs: u64) -> Track {
        Track {
            title: title.into(),
            artists: vec![artist.into()],
            duration_ms: secs * 1000,
            ..Track::default()
        }
    }

    fn rate(a: (&str, &str, u64), b: (&str, &str, u64)) -> f64 {
        score(&track(a.0, a.1, a.2), &track(b.0, b.1, b.2))
    }

    #[test]
    fn same_song_written_differently() {
        for (a, b) in [
            (("Hey Jude - Remastered 2015", "The Beatles", 425), ("Hey Jude (Remastered 2015)", "The Beatles", 429)),
            (("Titi Me Preguntó", "Bad Bunny", 243), ("Tití Me Preguntó", "Bad Bunny", 243)),
            (("Umbrella (feat. JAY-Z)", "Rihanna", 275), ("Umbrella", "Rihanna", 276)),
            (("Don't Stop Me Now", "Queen", 209), ("Don’t Stop Me Now", "Queen", 210)),
            (("Rock & Roll", "Led Zeppelin", 220), ("Rock and Roll", "Led Zeppelin", 220)),
            (("Strobe - Original Mix", "deadmau5", 634), ("Strobe", "deadmau5", 634)),
        ] {
            assert!(rate(a, b) >= SURE, "{a:?} vs {b:?}: {}", rate(a, b));
        }
    }

    #[test]
    fn different_recordings_are_not_taken_silently() {
        for (a, b) in [
            (("Creep", "Radiohead", 238), ("Creep (Live)", "Radiohead", 240)),
            (("Creep", "Radiohead", 238), ("Creep (Acoustic)", "Radiohead", 239)),
            (("Blinding Lights", "The Weeknd", 200), ("Blinding Lights (Remix)", "The Weeknd", 200)),
            (("Love Story", "Taylor Swift", 235), ("Love Story (Taylor's Version)", "Taylor Swift", 235)),
            (("Hurt", "Nine Inch Nails", 373), ("Hurt", "Johnny Cash", 218)),
            (("One", "Metallica", 447), ("One", "U2", 276)),
        ] {
            assert!(rate(a, b) < SURE, "{a:?} vs {b:?}: {}", rate(a, b));
        }
    }

    #[test]
    fn title_words_that_look_like_versions() {
        assert!(rate(("Live Forever", "Oasis", 276), ("Live Forever", "Oasis", 276)) > 0.99);
        assert!(rate(("÷", "X", 100), ("÷", "X", 100)) > 0.99);
        assert!(rate(("夜に駆ける", "YOASOBI", 261), ("夜に駆ける", "YOASOBI", 261)) > 0.99);
    }

    #[test]
    fn core_titles() {
        assert_eq!(core_title("One More Time (feat. Romanthony)"), "One More Time");
        assert_eq!(core_title("(I Can't Get No) Satisfaction - Mono Version"), "(I Can't Get No) Satisfaction");
        assert_eq!(core_title("Umbrella ft. JAY-Z"), "Umbrella");
        assert_eq!(core_title("İ ft. X"), "İ");
        assert_eq!(core_title("(Live)"), "(Live)");
        assert_eq!(core_title("Broken ("), "Broken (");
    }
}
