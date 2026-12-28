//! Correct a match by hand: choose what a song is on the other service. The choice
//! is remembered, and the song is swapped in the converted playlist.

use std::collections::{HashMap, HashSet};
use std::fmt;

use anyhow::{Context, Result, bail};
use inquire::{Select, Text};

use crate::lang::tr;
use crate::files::{track_id, track_link};
use crate::history::Change;
use crate::matcher::{core_title, score};
use crate::model::{Playlist, Service, Track};
use crate::provider::Provider;
use crate::store::{Match, Store};
use crate::tools::Tools;
use crate::ui::{self, Live, bold, dim};

pub struct Fix<'a> {
    pub from: &'a dyn Provider,
    pub to: &'a dyn Provider,
    pub store: &'a Store,
}

/// A song and what it was converted to.
struct Line {
    track: Track,
    /// Id on the other side. Empty when left out on purpose, `None` when not known.
    now: Option<String>,
    label: String,
    /// How alike they are; the least alike come first.
    rating: f64,
}

impl fmt::Display for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}  →  {}", self.track.label(), self.label)
    }
}

enum Choice {
    Song(Track),
    Search,
    Link,
    Nothing,
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Choice::Song(t) if t.album.is_empty() => write!(f, "{} ({})", t.label(), t.length()),
            Choice::Song(t) => write!(f, "{} ({}) · {}", t.label(), t.length(), t.album),
            Choice::Search => f.write_str(tr("Search for something else")),
            Choice::Link => f.write_str(tr("Paste a link")),
            Choice::Nothing => f.write_str(tr("Always leave this song out")),
        }
    }
}

impl Fix<'_> {
    /// `song` and `with` answer the questions beforehand.
    pub async fn run(&self, playlist: &Playlist, song: Option<&str>, with: Option<&str>) -> Result<()> {
        let live = Live::spinner(&t!("Reading {}", bold(&playlist.name)));
        let tracks = self.from.tracks(playlist).await?.tracks;
        let targets = self.targets(playlist);
        let mut there = HashMap::new();
        let mine = self.to.playlists().await?;
        let mut open = Vec::new();
        for id in targets {
            let target = if id == Playlist::liked().id {
                Playlist::liked()
            } else {
                let Some(found) = mine.iter().find(|p| p.id == id && p.owned) else { continue };
                found.clone()
            };
            let inside = self.to.tracks(&target).await?.tracks;
            open.push((target, inside.iter().map(|t| t.id.clone()).collect::<HashSet<_>>()));
            there.extend(inside.into_iter().map(|t| (t.id.clone(), t)));
        }
        drop(live);

        let mut seen = HashSet::new();
        let mut lines: Vec<Line> = tracks
            .iter()
            .filter(|t| !t.id.is_empty() && seen.insert(t.id.clone()))
            .map(|t| self.line(t, &there))
            .collect();
        if lines.is_empty() {
            bail!("{}", t!("there are no songs in {}", playlist.name));
        }
        lines.sort_by(|a, b| a.rating.total_cmp(&b.rating));

        let line = match song {
            Some(song) => {
                let id = track_id(self.from.service(), song);
                let wanted = song.to_lowercase();
                let fits = |l: &Line| match &id {
                    Some(id) => l.track.id == *id,
                    None => l.track.title.to_lowercase() == wanted || l.track.label().to_lowercase() == wanted,
                };
                let at = lines.iter().position(fits).with_context(|| t!("there is no \"{}\" in {}", song, playlist.name))?;
                lines.swap_remove(at)
            }
            None if !ui::interactive() => bail!("{}", t!("add --song and --with to do this without a terminal")),
            None => Select::new(tr("Which song is wrong?"), lines)
                .with_help_message(tr("the least certain ones are on top; type to search"))
                .with_page_size(14)
                .prompt()?,
        };
        let new = match with {
            Some("none") => String::new(),
            Some(link) => self.by_link(link)?,
            None if !ui::interactive() => bail!("{}", t!("add --with and a link, or --with none to leave it out")),
            None => self.pick(&line.track).await?,
        };
        if line.now.as_ref() == Some(&new) {
            ui::done(tr("It was that one already"));
            return Ok(());
        }
        self.apply(&line, &new, &tracks, &open).await
    }

    /// The playlists on the other side that follow this one.
    fn targets(&self, playlist: &Playlist) -> Vec<String> {
        let (from, to) = (self.from.service(), self.to.service());
        if playlist.liked {
            return vec![Playlist::liked().id];
        }
        let mut found = self.store.linked(from, &playlist.id, to);
        for pair in self.store.syncs() {
            for (a, b) in [(&pair.from, &pair.to), (&pair.to, &pair.from)] {
                if a.service == from && a.id == playlist.id && b.service == to && !found.contains(&b.id) {
                    found.push(b.id.clone());
                }
            }
        }
        found
    }

    fn line(&self, track: &Track, there: &HashMap<String, Track>) -> Line {
        let now = self.store.cached(self.from.service(), &track.id, self.to.service()).map(|m| m.id);
        let (label, rating) = match &now {
            None => (tr("not found").into(), 0.0),
            Some(id) if id.is_empty() => (tr("left out").into(), 1.0),
            Some(id) => match there.get(id) {
                Some(t) => (format!("{} ({})", t.label(), t.length()), score(track, t)),
                // Matched, but not in the playlist any more.
                None => (track_link(self.to.service(), id).unwrap_or_else(|| id.clone()), 0.9),
            },
        };
        Line { track: track.clone(), now, label, rating }
    }

    fn by_link(&self, text: &str) -> Result<String> {
        let service = self.to.service();
        track_id(service, text).with_context(|| t!("that isn't a link to a song on {}", service))
    }

    async fn pick(&self, track: &Track) -> Result<String> {
        let artist = track.artists.first().map_or("", String::as_str);
        let mut words = (core_title(&track.title), artist.to_string());
        loop {
            let live = Live::spinner(&t!("Searching {}", self.to.service()));
            let mut found = match &track.isrc {
                Some(isrc) => self.to.by_isrc(isrc).await?,
                None => Vec::new(),
            };
            found.extend(self.to.search(&words.0, &words.1).await?);
            drop(live);
            let mut seen = HashSet::new();
            found.retain(|t| seen.insert(t.id.clone()));
            found.truncate(12);
            let mut options: Vec<Choice> = found.into_iter().map(Choice::Song).collect();
            options.extend([Choice::Search, Choice::Link, Choice::Nothing]);
            let question = t!("{} ({}) should be", track.label(), track.length());
            match Select::new(&question, options).with_page_size(15).prompt()? {
                Choice::Song(t) => return Ok(t.id),
                Choice::Nothing => return Ok(String::new()),
                Choice::Search => {
                    let typed = Text::new(tr("Search for:")).with_help_message(tr("artist - title, or just a title")).prompt()?;
                    words = match typed.split_once(" - ") {
                        Some((artist, title)) => (title.trim().into(), artist.trim().into()),
                        None => (typed.trim().to_string(), String::new()),
                    };
                }
                Choice::Link => match self.by_link(&Text::new(tr("Link:")).prompt()?) {
                    Ok(id) => return Ok(id),
                    Err(e) => ui::warn(&format!("{e}")),
                },
            }
        }
    }

    async fn apply(&self, line: &Line, new: &str, tracks: &[Track], open: &[(Playlist, HashSet<String>)]) -> Result<()> {
        let (from, to) = (self.from.service(), self.to.service());
        let old = line.now.clone().filter(|id| !id.is_empty());
        // Another song in the list may rightly have led to the same one.
        let shared = old.as_ref().is_some_and(|old| {
            tracks
                .iter()
                .filter(|t| t.id != line.track.id)
                .any(|t| self.store.cached(from, &t.id, to).is_some_and(|m| m.id == *old))
        });
        let tools = Tools { on: self.to, store: self.store, dry_run: false, yes: true, public: false };
        let live = Live::spinner(tr("Putting it right"));
        let mut stuck = false;
        for (target, inside) in open {
            // The new one goes in first: if that fails, nothing is lost.
            if !new.is_empty() && !inside.contains(new) {
                let ids = [new.to_string()];
                let refused = if target.liked {
                    let refused = self.to.like(&ids).await?.len();
                    if refused == 0 {
                        self.store.history.record(to, Change::Liked { ids: ids.to_vec() })?;
                    }
                    refused
                } else {
                    tools.add(&target.id, &target.name, &ids).await?
                };
                if refused > 0 {
                    bail!("{}", t!("{} refused that song. Nothing was changed", to));
                }
            }
            if let Some(old) = old.as_ref().filter(|old| !shared && inside.contains(*old)) {
                if self.to.removes() {
                    tools.remove(target, std::slice::from_ref(old)).await?;
                } else {
                    stuck = true;
                }
            }
        }
        self.store.remember(from, &line.track.id, to, Match { id: new.into(), exact: false });
        self.store.flush()?;
        self.update_syncs(&line.track.id, old.as_deref(), new, open)?;
        drop(live);
        if stuck {
            ui::warn(&t!("{} doesn't let other apps remove songs, so take the old one out yourself", to));
        }
        let label = bold(&line.track.label());
        ui::done(&match new.is_empty() {
            true => t!("{} will be left out from now on", label),
            false => t!("{} is right from now on", label),
        });
        if let Some(link) = track_link(to, new) {
            println!("    {}", dim(&link));
        }
        Ok(())
    }

    /// Otherwise the next sync takes the swap for a removal, and puts the wrong song back.
    fn update_syncs(&self, id: &str, old: Option<&str>, new: &str, open: &[(Playlist, HashSet<String>)]) -> Result<()> {
        let Some(old) = old else { return Ok(()) };
        let (from, to) = (self.from.service(), self.to.service());
        let ours = |service: Service, target: &str| service == to && open.iter().any(|(p, _)| p.id == target);
        self.store.edit_syncs(|pairs| {
            for pair in pairs {
                let forward = pair.from.service == from && ours(pair.to.service, &pair.to.id);
                let backward = pair.to.service == from && ours(pair.from.service, &pair.from.id);
                if !forward && !backward {
                    continue;
                }
                pair.known.retain_mut(|(a, b)| {
                    let (here, there) = if forward { (a, b) } else { (b, a) };
                    if here != id || there != old {
                        return true;
                    }
                    *there = new.to_string();
                    !new.is_empty()
                });
            }
        })
    }
}
