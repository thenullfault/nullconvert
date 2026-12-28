//! One conversion run, from reading to reporting.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::{Context, Result};
use inquire::{Confirm, Select};

use crate::lang::tr;
use crate::convert::{self, Outcome, Pick, Target, Written};
use crate::files::csv_bytes;
use crate::model::{Kind, Playlist, Service, Track};
use crate::net;
use crate::provider::Provider;
use crate::store::{Match, Store};
use crate::ui::{self, Live, Tally, bold, dim, paint};

pub struct Job<'a> {
    pub from: &'a dyn Provider,
    pub target: Target<'a>,
    /// Let the user decide on uncertain matches.
    pub ask: bool,
    pub dry_run: bool,
}

impl Job<'_> {
    pub async fn convert(&self, playlist: &Playlist, report: &mut Report) -> Result<()> {
        let (from, to) = (self.from.service(), self.target.to.service());
        let live = Live::spinner(&t!("Reading {}", bold(&playlist.name)));
        let read = self.from.tracks(playlist).await?;
        drop(live);
        let tracks = read.tracks;

        let tally = Arc::new(Tally::default());
        let live = Live::bar(&bold(&playlist.name), tracks.len(), from, to, tally.clone());
        let mut found = convert::find_all(&tracks, self.from, self.target.to, self.target.store, |track, outcome| {
            let counter = if outcome.id().is_some() { &tally.found } else { &tally.open };
            counter.fetch_add(1, Ordering::Relaxed);
            live.step(1, &track.label());
        })
        .await?;
        drop(live);
        if self.ask {
            self.review(playlist, &tracks, &mut found)?;
        }

        let picks: Vec<Pick> = tracks
            .iter()
            .zip(&found)
            .filter_map(|(t, o)| Some(Pick { id: o.id()?.into(), isrc: t.isrc.clone() }))
            .collect();
        let matched = picks.len();
        let mut parts = Vec::new();
        let mut refused = Vec::new();
        let mut targets = Vec::new();
        if self.dry_run {
            parts.push(t!("{} of {} found", matched, tracks.len()));
        } else {
            let live = Live::bar(&bold(&playlist.name), matched, from, to, tally);
            let written = self
                .target
                .write(playlist, self.from, picks, |n| live.step(n, &t!("Saving to {}", to)))
                .await?;
            drop(live);
            parts = describe(&written);
            if written.cover {
                parts.push(tr("cover").into());
            }
            report.added += written.added;
            refused = written.refused;
            targets = written.targets;
        }

        let (mut lost, mut skipped) = (0, 0);
        for (track, outcome) in tracks.into_iter().zip(&found) {
            let why = match outcome {
                Outcome::Unsure(_) => tr("only similar tracks found"),
                Outcome::Missing => tr("not found"),
                Outcome::Exact(id) | Outcome::Close(id) if refused.contains(id) => tr("refused"),
                Outcome::Skip => {
                    skipped += 1;
                    continue;
                }
                _ => continue,
            };
            lost += 1;
            report.missing.push(Missing { on: to, playlist: playlist.name.clone(), track, why });
        }
        if lost > 0 {
            parts.push(paint(&t!("{} left out", lost), (255, 190, 92)));
        }
        if skipped > 0 {
            parts.push(t!("{} left out by you", skipped));
        }
        if read.skipped > 0 {
            parts.push(t!("{} not music", read.skipped));
        }
        ui::done(&format!("{}  {}", bold(&playlist.name), parts.join(&dim(" · "))));
        for id in targets {
            println!("    {}", dim(&playlist_link(to, &id)));
        }
        Ok(())
    }

    /// Bring over saved albums or followed artists.
    pub async fn convert_library(&self, kind: Kind, report: &mut Report) -> Result<()> {
        let (from, to) = (self.from.service(), self.target.to.service());
        let title = library_name(kind);
        let live = Live::spinner(&t!("Reading {}", bold(title)));
        let items = self.from.library(kind).await?;
        drop(live);

        let tally = Arc::new(Tally::default());
        let live = Live::bar(&bold(title), items.len(), from, to, tally.clone());
        let found = convert::find_items(kind, &items, self.target.to, |item, ok| {
            let counter = if ok { &tally.found } else { &tally.open };
            counter.fetch_add(1, Ordering::Relaxed);
            live.step(1, &item.name);
        })
        .await?;
        drop(live);

        let ids: Vec<String> = found.iter().flatten().cloned().collect();
        let mut refused = Vec::new();
        let mut parts = if self.dry_run {
            vec![t!("{} of {} found", ids.len(), items.len())]
        } else {
            let live = Live::bar(&bold(title), ids.len(), from, to, tally);
            let written = self.target.write_items(kind, ids, |n| live.step(n, &t!("Saving to {}", to))).await?;
            drop(live);
            report.added += written.added;
            let parts = describe(&written);
            refused = written.refused;
            parts
        };
        let mut lost = 0;
        for (item, found) in items.into_iter().zip(&found) {
            let why = match found {
                None => tr("not found"),
                Some(id) if refused.contains(id) => tr("refused"),
                Some(_) => continue,
            };
            lost += 1;
            let track = Track { title: item.name, artists: item.artists, ..Track::default() };
            report.missing.push(Missing { on: to, playlist: title.into(), track, why });
        }
        if lost > 0 {
            parts.push(paint(&t!("{} left out", lost), (255, 190, 92)));
        }
        ui::done(&format!("{}  {}", bold(title), parts.join(&dim(" · "))));
        Ok(())
    }

    /// Let the user decide on tracks that only have a similar match.
    fn review(&self, playlist: &Playlist, tracks: &[Track], found: &mut [Outcome]) -> Result<()> {
        let unsure = found.iter().filter(|o| matches!(o, Outcome::Unsure(_))).count();
        if unsure == 0 {
            return Ok(());
        }
        let question = t!("{}: {} uncertain. Have a look?", playlist.name, unsure);
        let help = tr("They might be live versions or covers. Say no to leave them out");
        if !Confirm::new(&question).with_default(true).with_help_message(help).prompt()? {
            return Ok(());
        }
        for (track, outcome) in tracks.iter().zip(found) {
            let Outcome::Unsure(candidates) = outcome else { continue };
            let mut options: Vec<Choice> = candidates.iter().cloned().map(|t| Choice(Some(t))).collect();
            options.push(Choice(None));
            let question = t!("{} ({}) is", track.label(), track.length());
            let Some(Choice(Some(pick))) = Select::new(&question, options)
                .with_help_message(tr("enter to choose, esc to leave it out"))
                .prompt_skippable()?
            else {
                continue;
            };
            let known = Match { id: pick.id.clone(), exact: false };
            self.target.store.remember(self.from.service(), &track.id, self.target.to.service(), known);
            *outcome = Outcome::Close(pick.id);
        }
        Ok(())
    }
}

pub fn library_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Album => tr("Saved albums"),
        Kind::Artist => tr("Followed artists"),
    }
}

/// "3 added", "2 already there", ...
fn describe(written: &Written) -> Vec<String> {
    let mut parts = vec![t!("{} added", written.added)];
    for (n, what) in [(written.present, tr("already there")), (written.repeated, tr("repeated"))] {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    }
    parts
}

struct Choice(Option<Track>);

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(track) => write!(f, "{} ({})", track.label(), track.length()),
            None => f.write_str(tr("None of these")),
        }
    }
}

pub fn playlist_link(service: Service, id: &str) -> String {
    match service {
        Service::Spotify => format!("https://open.spotify.com/playlist/{id}"),
        Service::Deezer => format!("https://www.deezer.com/playlist/{id}"),
        Service::Youtube => format!("https://music.youtube.com/playlist?list={id}"),
        Service::Tidal => format!("https://tidal.com/browse/playlist/{id}"),
        Service::Apple => format!("https://music.apple.com/library/playlist/{id}"),
        Service::Listenbrainz => format!("https://listenbrainz.org/playlist/{id}"),
        Service::File => id.to_string(),
    }
}

pub struct Missing {
    on: Service,
    playlist: String,
    track: Track,
    why: &'static str,
}

#[derive(Default)]
pub struct Report {
    pub added: usize,
    pub failed: usize,
    pub missing: Vec<Missing>,
}

impl Report {
    pub fn print(&self, store: &Store, started: Instant, dry_run: bool) -> Result<()> {
        const SHOWN: usize = 8;
        if !self.missing.is_empty() {
            println!("\n  {}", bold(tr("Left out")));
            let several = self.missing.iter().any(|m| m.on != self.missing[0].on);
            for m in self.missing.iter().take(SHOWN) {
                let on = if several { t!("{} on {}", m.why, m.on) } else { m.why.into() };
                println!("   {} {} {}", paint("○", (255, 190, 92)), m.track.label(), dim(&on));
            }
            if self.missing.len() > SHOWN {
                println!("   {}", dim(&t!("and {} more", self.missing.len() - SHOWN)));
            }
            println!("   {}", dim(&t!("Full list: {}", self.save(store)?.display())));
        }
        let seconds = started.elapsed().as_secs();
        println!();
        if dry_run {
            ui::note(tr("Dry run: nothing was changed"));
        } else if self.failed == 0 {
            let what = match self.added {
                0 => tr("Nothing new to add").to_string(),
                n => t!("{} added", n),
            };
            ui::done(&format!("{} {}", bold(&what), dim(&t!("in {}m {}s", seconds / 60, format!("{:02}", seconds % 60)))));
        }
        Ok(())
    }

    fn save(&self, store: &Store) -> Result<PathBuf> {
        let dir = store.dir().join("reports");
        let path = dir.join(format!("left-out-{}.csv", net::unix()));
        let rows = self.missing.iter().map(|m| {
            vec![
                m.playlist.clone(),
                m.track.title.clone(),
                m.track.artists.join(", "),
                m.track.isrc.clone().unwrap_or_default(),
                m.why.to_string(),
                m.on.to_string(),
            ]
        });
        let csv = csv_bytes(&["playlist", "title", "artist", "isrc", "reason", "service"], rows)?;
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&path, csv))
            .with_context(|| t!("could not save {}", path.display()))?;
        Ok(path)
    }
}
