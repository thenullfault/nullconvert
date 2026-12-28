//! Playlists that fill themselves by rules, and are brought up to date with every sync.

use std::collections::HashSet;
use std::str::FromStr;

use anyhow::{Result, bail};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use crate::dates::year_of;
use crate::history::{Change, count};
use crate::lang::tr;
use crate::matcher::normalize;
use crate::model::{Playlist, Service, Track};
use crate::net::unix;
use crate::provider::Provider;
use crate::store::Store;
use crate::sync::Went;
use crate::tools::{Tools, duplicates};

/// "1997", "1990-1999", "90s" or "2020+".
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Years(pub u16, pub u16);

impl FromStr for Years {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, String> {
        let year = |t: &str| t.trim().parse::<u16>().ok().filter(|y| (1000..=9999).contains(y));
        let parsed = if let Some(from) = text.strip_suffix('+') {
            year(from).map(|y| Years(y, u16::MAX))
        } else if let Some(decade) = text.strip_suffix('s') {
            let short = decade.parse::<u16>().ok().filter(|_| decade.len() == 2);
            let start = short.map(|d| if d < 30 { 2000 + d } else { 1900 + d }).or_else(|| year(decade));
            start.filter(|y| y % 10 == 0).map(|y| Years(y, y + 9))
        } else if let Some((a, b)) = text.split_once('-') {
            year(a).zip(year(b)).filter(|(a, b)| a <= b).map(|(a, b)| Years(a, b))
        } else {
            year(text).map(|y| Years(y, y))
        };
        parsed.ok_or_else(|| tr("write years like 1997, 1990-1999, 90s or 2020+").into())
    }
}

impl Years {
    fn has(self, year: u16) -> bool {
        (self.0..=self.1).contains(&year)
    }
}

/// "30d", "8w", "6m", "1y", or years.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum When {
    Days(u32),
    Years(Years),
}

impl FromStr for When {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, String> {
        for (unit, days) in [('d', 1), ('w', 7), ('m', 30), ('y', 365)] {
            if let Some(n) = text.strip_suffix(unit).and_then(|n| n.parse::<u32>().ok()).filter(|n| (1..=36_500).contains(n)) {
                return Ok(When::Days(n * days));
            }
        }
        text.parse().map(When::Years).map_err(|_: String| tr("write it like 30d, 8w, 6m, 1y or 2026").into())
    }
}

impl When {
    fn has(self, moment: u64, now: u64) -> bool {
        match self {
            When::Days(days) => moment + u64::from(days) * 86_400 >= now,
            When::Years(years) => years.has(year_of(moment)),
        }
    }
}

/// "4m", "3:30", "240s" or "240".
pub fn length(text: &str) -> Result<u64, String> {
    let number = |t: &str| t.parse::<u64>().ok().filter(|n| *n < 100_000);
    let seconds = if let Some((m, s)) = text.split_once(':') {
        number(m).zip(number(s).filter(|s| *s < 60)).map(|(m, s)| m * 60 + s)
    } else if let Some(m) = text.strip_suffix('m') {
        number(m).map(|m| m * 60)
    } else {
        number(text.strip_suffix('s').unwrap_or(text))
    };
    seconds.map(|s| s * 1000).ok_or_else(|| tr("write a length like 4m or 3:30").into())
}

#[derive(Clone, Copy, Debug, PartialEq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pick {
    /// The ones added last
    Newest,
    /// The ones added first
    Oldest,
    /// Other ones every time
    Random,
}

/// What songs must be like. Everything that's set has to fit.
#[derive(Clone, Debug, Default, PartialEq, clap::Args, Serialize, Deserialize)]
#[serde(default)]
pub struct Rules {
    /// By this artist (more than one is fine)
    #[arg(long, value_name = "NAME")]
    pub artist: Vec<String>,
    /// Not by this artist
    #[arg(long, value_name = "NAME")]
    pub not_artist: Vec<String>,
    /// With this in the title
    #[arg(long, value_name = "TEXT")]
    pub title: Vec<String>,
    /// Without this in the title, like "live" or "remix"
    #[arg(long, value_name = "TEXT")]
    pub not_title: Vec<String>,
    /// Released in: 1997, 1990-1999, 90s or 2020+
    #[arg(long, value_name = "YEARS")]
    pub released: Option<Years>,
    /// Added in the last 30d, 8w, 6m or 1y, or in a year like 2026
    #[arg(long, value_name = "WHEN")]
    pub added: Option<When>,
    /// At most this long, like 4m or 3:30
    #[arg(long, value_name = "LENGTH", value_parser = length)]
    pub shorter: Option<u64>,
    /// At least this long
    #[arg(long, value_name = "LENGTH", value_parser = length)]
    pub longer: Option<u64>,
    /// No more songs than this
    #[arg(long, value_name = "SONGS", value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    pub limit: Option<usize>,
    /// Which ones to take when there are more
    #[arg(long, value_enum, requires = "limit")]
    pub pick: Option<Pick>,
}

impl Rules {
    fn fit(&self, t: &Track, now: u64) -> bool {
        let by = |names: &[String]| {
            let names: Vec<String> = names.iter().map(|n| normalize(n)).collect();
            t.artists.iter().any(|a| names.contains(&normalize(a)))
        };
        // Whole words: "live" isn't in "Oliver".
        let title = format!(" {} ", normalize(&t.title));
        let says = |text: &String| title.contains(&format!(" {} ", normalize(text)));
        (self.artist.is_empty() || by(&self.artist))
            && !by(&self.not_artist)
            && (self.title.is_empty() || self.title.iter().any(says))
            && !self.not_title.iter().any(says)
            && self.released.is_none_or(|r| t.year.is_some_and(|y| r.has(y)))
            && self.added.is_none_or(|a| t.added.is_some_and(|m| a.has(m, now)))
            && self.shorter.is_none_or(|ms| t.duration_ms > 0 && t.duration_ms <= ms)
            && self.longer.is_none_or(|ms| t.duration_ms >= ms)
    }

    /// The songs for the playlist, each once.
    pub fn choose(&self, mut tracks: Vec<Track>, now: u64) -> Vec<Track> {
        tracks.retain(|t| !t.id.is_empty() && !t.gone && self.fit(t, now));
        let repeats: HashSet<usize> = duplicates(&tracks).into_iter().map(|(_, i)| i).collect();
        let mut chosen: Vec<Track> = tracks.into_iter().enumerate().filter(|(i, _)| !repeats.contains(i)).map(|(_, t)| t).collect();
        if let Some(limit) = self.limit {
            match self.pick {
                Some(Pick::Random) => chosen.shuffle(&mut rand::rng()),
                Some(Pick::Oldest) => chosen.sort_by_key(|t| t.added.unwrap_or(u64::MAX)),
                Some(Pick::Newest) | None => chosen.sort_by_key(|t| std::cmp::Reverse(t.added)),
            }
            chosen.truncate(limit);
        }
        chosen
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Smart {
    pub service: Service,
    /// Empty until it's made.
    pub id: String,
    pub name: String,
    /// Playlists to take songs from: id and name.
    pub sources: Vec<(String, String)>,
    pub liked: bool,
    /// All own playlists, also ones made later.
    pub all: bool,
    pub public: bool,
    pub rules: Rules,
    /// The songs nullconvert put in. Others were added by hand and stay.
    pub known: Vec<String>,
    pub last: u64,
    pub note: String,
    pub outcome: Went,
}

impl Smart {
    /// Bring it up to date. `others` are the smart playlists, which aren't sources of each other by accident.
    pub async fn run(&mut self, on: &dyn Provider, others: &HashSet<String>, store: &Store, dry_run: bool) -> Result<String> {
        if !on.removes() {
            bail!("{}", t!("{} doesn't let other apps remove songs, so a smart playlist can't be kept up to date there", on.service()));
        }
        let mine = on.playlists().await?;
        if !self.id.is_empty() && !mine.iter().any(|p| p.id == self.id) {
            bail!("{}", t!("this playlist is gone. Forget it with `nullconvert smart remove`"));
        }
        let mut sources = Vec::new();
        if self.liked {
            sources.push(Playlist::liked());
        }
        for (id, name) in &self.sources {
            sources.push(Playlist { name: name.clone(), ..Playlist::with_id(id) });
        }
        if self.all {
            let named: HashSet<String> = sources.iter().map(|p| p.id.clone()).collect();
            sources.extend(mine.iter().filter(|p| p.owned && p.id != self.id && !others.contains(&p.id) && !named.contains(&p.id)).cloned());
        }
        let mut tracks = Vec::new();
        for source in &sources {
            tracks.extend(on.tracks(source).await?.tracks);
        }
        if tracks.is_empty() {
            // More likely a hiccup than an emptied library, so leave everything as it is.
            bail!("{}", t!("there are no songs to choose from"));
        }
        if self.rules.added.is_some() && tracks.iter().all(|t| t.added.is_none()) {
            bail!("{}", t!("{} doesn't say when songs were added", on.service()));
        }
        if self.rules.released.is_some() && tracks.iter().all(|t| t.year.is_none()) {
            bail!("{}", t!("{} doesn't say when songs were released", on.service()));
        }
        let mut wanted: Vec<String> = self.rules.choose(tracks, unix()).into_iter().map(|t| t.id).collect();
        wanted.truncate(on.capacity());

        if self.id.is_empty() {
            if wanted.is_empty() {
                bail!("{}", t!("no songs fit these rules"));
            }
            if dry_run {
                return Ok(count(wanted.len(), "song"));
            }
            self.id = on.create(&self.name, "", self.public).await?;
            store.history.record(self.service, Change::Created { playlist: self.id.clone(), name: self.name.clone() })?;
            self.save(store)?;
        }
        let playlist = Playlist { name: self.name.clone(), ..Playlist::with_id(&self.id) };
        let current: HashSet<String> = on.tracks(&playlist).await?.tracks.into_iter().map(|t| t.id).collect();
        let (add, remove) = changes(&wanted, &current, &self.known);
        if !dry_run {
            // Noted before they're added: if this stops halfway, they still count as ours.
            self.known.extend(add.iter().cloned());
            self.save(store)?;
            let tools = Tools { on, store, dry_run, yes: true, public: self.public };
            tools.remove(&playlist, &remove).await?;
            tools.add(&self.id, &self.name, &add).await?;
            let wanted: HashSet<&String> = wanted.iter().collect();
            self.known.retain(|id| wanted.contains(id));
        }
        self.outcome = if add.is_empty() && remove.is_empty() { Went::Same } else { Went::Changed };
        let parts: Vec<String> = [(add.len(), tr("added")), (remove.len(), tr("removed"))]
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect();
        Ok(if parts.is_empty() { tr("up to date").into() } else { parts.join(", ") })
    }

    fn save(&self, store: &Store) -> Result<()> {
        store.edit_smart(|all| match all.iter_mut().find(|s| s.service == self.service && s.name == self.name) {
            Some(place) => *place = self.clone(),
            None => all.push(self.clone()),
        })
    }

    /// Save how it went.
    pub fn finish(&mut self, result: &Result<String>, store: &Store) -> Result<()> {
        self.last = unix();
        self.note = match result {
            Ok(note) => note.clone(),
            Err(e) => {
                self.outcome = Went::Failed;
                t!("failed: {}", format!("{e:#}"))
            }
        };
        self.save(store)
    }
}

/// What to add and what to remove. Songs we didn't put in are never removed.
fn changes(wanted: &[String], current: &HashSet<String>, known: &[String]) -> (Vec<String>, Vec<String>) {
    let fits: HashSet<&String> = wanted.iter().collect();
    let add = wanted.iter().filter(|id| !current.contains(*id)).cloned().collect();
    let remove = known.iter().filter(|id| current.contains(*id) && !fits.contains(id)).cloned().collect();
    (add, remove)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn song(id: &str, title: &str, artist: &str, secs: u64, year: u16, days_ago: u64) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: vec![artist.into()],
            duration_ms: secs * 1000,
            year: Some(year),
            added: Some(NOW - days_ago * 86_400),
            ..Track::default()
        }
    }

    fn chosen(rules: &Rules) -> String {
        let songs = vec![
            song("a", "Alive", "Björk", 100, 1995, 400),
            song("b", "Alive (Live)", "Björk", 300, 2001, 5),
            song("c", "Other", "Queen", 200, 1975, 40),
            song("c", "Other", "Queen", 200, 1975, 40),
            song("", "My own file", "Me", 200, 1999, 1),
        ];
        rules.choose(songs, NOW).into_iter().map(|t| t.id).collect()
    }

    #[test]
    fn rules_choose_songs() {
        let none = Rules::default;
        assert_eq!(chosen(&none()), "abc");
        assert_eq!(chosen(&Rules { artist: vec!["bjork".into()], ..none() }), "ab");
        assert_eq!(chosen(&Rules { not_artist: vec!["BJÖRK".into()], ..none() }), "c");
        assert_eq!(chosen(&Rules { not_title: vec!["live".into()], ..none() }), "ac");
        assert_eq!(chosen(&Rules { released: "90s".parse().ok(), ..none() }), "a");
        assert_eq!(chosen(&Rules { added: "30d".parse().ok(), ..none() }), "b");
        assert_eq!(chosen(&Rules { shorter: length("3:20").ok(), ..none() }), "ac");
        assert_eq!(chosen(&Rules { longer: length("4m").ok(), ..none() }), "b");
        assert_eq!(chosen(&Rules { limit: Some(2), ..none() }), "bc");
        assert_eq!(chosen(&Rules { limit: Some(1), pick: Some(Pick::Oldest), ..none() }), "a");
        assert_eq!(chosen(&Rules { limit: Some(2), pick: Some(Pick::Random), ..none() }).len(), 2);
    }

    #[test]
    fn reading_rules() {
        let years = |t: &str| t.parse::<Years>().ok();
        assert_eq!(years("1997"), Some(Years(1997, 1997)));
        assert_eq!(years("1990-1999"), Some(Years(1990, 1999)));
        assert_eq!((years("90s"), years("10s"), years("1980s")), (Some(Years(1990, 1999)), Some(Years(2010, 2019)), Some(Years(1980, 1989))));
        assert_eq!(years("2020+"), Some(Years(2020, u16::MAX)));
        for bad in ["", "s", "95s", "1999-1990", "kaas", "é", "20", "+"] {
            assert_eq!(years(bad), None, "{bad}");
        }
        assert_eq!("6m".parse(), Ok(When::Days(180)));
        assert_eq!("2026".parse(), Ok(When::Years(Years(2026, 2026))));
        assert!("0d".parse::<When>().is_err() && "é".parse::<When>().is_err());
        assert_eq!((length("4m"), length("3:30"), length("90")), (Ok(240_000), Ok(210_000), Ok(90_000)));
        assert!(length("3:70").is_err() && length("long").is_err());
    }

    #[test]
    fn songs_added_by_hand_stay() {
        let list = |t: &str| t.chars().map(String::from).collect::<Vec<_>>();
        let current: HashSet<String> = list("abx").into_iter().collect();
        // a still fits, b doesn't any more, c is new, x was added by the user.
        assert_eq!(changes(&list("ac"), &current, &list("ab")), (list("c"), list("b")));
    }
}
