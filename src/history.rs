//! A record of every change made to an account, so a run can be taken back.
//!
//! One file per run, one JSON line per change, written right after the change
//! happened: also an interrupted run can be undone.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::lang::{fill, find, tr};
use crate::model::{Kind, Playlist, Service};
use crate::provider::Provider;
use crate::store::Store;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Created { playlist: String, name: String },
    Added { playlist: String, name: String, ids: Vec<String> },
    Removed { playlist: String, name: String, ids: Vec<String> },
    Liked { ids: Vec<String> },
    Unliked { ids: Vec<String> },
    Saved { kind: Kind, ids: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub service: Service,
    pub change: Change,
}

/// The file of the run in progress. Only made once something changes.
pub struct History {
    dir: PathBuf,
    /// When the run started, and its file.
    file: Mutex<(u64, Option<fs::File>)>,
}

pub struct Run {
    pub path: PathBuf,
    /// Unix seconds.
    pub started: u64,
    pub steps: Vec<Step>,
}

impl History {
    pub fn new(dir: PathBuf, started: u64) -> Self {
        History { dir, file: Mutex::new((started, None)) }
    }

    /// What follows is a new run, to be undone by itself.
    pub fn next(&self, now: u64) {
        let mut file = self.file.lock().unwrap();
        *file = (now.max(file.0 + 1), None);
    }

    pub fn record(&self, service: Service, change: Change) -> Result<()> {
        let write = || -> Result<()> {
            let mut guard = self.file.lock().unwrap();
            let (started, file) = &mut *guard;
            if file.is_none() {
                private_dir(&self.dir)?;
                let path = self.dir.join(format!("{}.jsonl", started));
                let mut options = fs::OpenOptions::new();
                options.append(true).create(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                *file = Some(options.open(path)?);
            }
            let mut line = serde_json::to_vec(&Step { service, change })?;
            line.push(b'\n');
            file.as_mut().expect("opened above").write_all(&line)?;
            Ok(())
        };
        write().context(tr("could not write the history needed for undo"))
    }
}

/// Make a folder only its owner can look into.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

/// Runs that changed something and weren't undone, newest first.
pub fn runs(dir: &Path) -> Vec<Run> {
    let mut runs: Vec<Run> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension()? != "jsonl" {
                return None;
            }
            let started = path.file_stem()?.to_str()?.parse().ok()?;
            let text = fs::read_to_string(&path).ok()?;
            // A crash can leave half a last line.
            let steps: Vec<Step> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
            (!steps.is_empty()).then_some(Run { path, started, steps })
        })
        .collect();
    runs.sort_by_key(|r| std::cmp::Reverse(r.started));
    runs
}

impl Run {
    pub fn services(&self) -> Vec<Service> {
        let mut found: Vec<Service> = Vec::new();
        for step in &self.steps {
            if !found.contains(&step.service) {
                found.push(step.service);
            }
        }
        found
    }

    pub fn created(&self) -> HashSet<(Service, &str)> {
        self.steps
            .iter()
            .filter_map(|s| match &s.change {
                Change::Created { playlist, .. } => Some((s.service, playlist.as_str())),
                _ => None,
            })
            .collect()
    }

    /// The playlists it changed. Liked songs count as one.
    pub fn playlists(&self) -> HashSet<(Service, &str)> {
        self.steps
            .iter()
            .filter_map(|s| match &s.change {
                Change::Created { playlist, .. } | Change::Added { playlist, .. } | Change::Removed { playlist, .. } => {
                    Some((s.service, playlist.as_str()))
                }
                Change::Liked { .. } | Change::Unliked { .. } => Some((s.service, "liked")),
                Change::Saved { .. } => None,
            })
            .collect()
    }

    /// Songs it took out of a playlist.
    pub fn removed_from(&self, service: Service, id: &str) -> Vec<String> {
        self.steps
            .iter()
            .filter_map(|s| match &s.change {
                Change::Removed { playlist, ids, .. } if s.service == service && playlist == id => Some(ids.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// What this run did, in words.
    pub fn summary(&self) -> String {
        let (mut made, mut added, mut removed, mut liked, mut unliked, mut albums, mut artists) = (0, 0, 0, 0, 0, 0, 0);
        for step in &self.steps {
            match &step.change {
                Change::Created { .. } => made += 1,
                Change::Added { ids, .. } => added += ids.len(),
                Change::Removed { ids, .. } => removed += ids.len(),
                Change::Liked { ids } => liked += ids.len(),
                Change::Unliked { ids } => unliked += ids.len(),
                Change::Saved { kind: Kind::Album, ids } => albums += ids.len(),
                Change::Saved { kind: Kind::Artist, ids } => artists += ids.len(),
            }
        }
        [
            (made, tr("1 playlist made"), tr("{} playlists made")),
            (added, tr("1 track added"), tr("{} tracks added")),
            (removed, tr("1 track removed"), tr("{} tracks removed")),
            (liked, tr("1 song liked"), tr("{} songs liked")),
            (unliked, tr("1 song unliked"), tr("{} songs unliked")),
            (albums, tr("1 album saved"), tr("{} albums saved")),
            (artists, tr("1 artist followed"), tr("{} artists followed")),
        ]
        .iter()
        .filter(|(n, ..)| *n > 0)
        .map(|(n, one, many)| if *n == 1 { one.to_string() } else { fill(many, &[&n]) })
        .collect::<Vec<_>>()
        .join(", ")
    }

    /// Mark as undone, so it isn't offered again.
    pub fn close(&self) -> Result<()> {
        fs::rename(&self.path, self.path.with_extension("undone")).context(tr("could not update the history"))
    }

    /// Tell syncs and smart playlists what was taken back, or it would look like
    /// something the user removed. Returns remarks for the user.
    pub fn forget(&self, store: &Store) -> Result<Vec<String>> {
        let mut remarks = Vec::new();
        let touched = self.playlists();
        let made: HashSet<(Service, &str)> = self.created();
        store.edit_syncs(|pairs| {
            pairs.retain(|p| {
                let gone = [&p.from, &p.to].iter().any(|s| made.contains(&(s.service, s.id.as_str())));
                if gone {
                    remarks.push(t!("No longer syncing {}", p.name));
                }
                !gone
            });
            for pair in pairs {
                if [&pair.from, &pair.to].iter().any(|s| touched.contains(&(s.service, s.id.as_str()))) {
                    pair.known.clear();
                }
            }
        })?;
        store.edit_smart(|all| {
            all.retain(|s| {
                let gone = made.contains(&(s.service, s.id.as_str()));
                if gone {
                    remarks.push(t!("No longer updating {}", s.name));
                }
                !gone
            });
            for smart in all {
                // Songs that were put back are still ours, not added by hand.
                for id in self.removed_from(smart.service, &smart.id) {
                    if !smart.known.contains(&id) {
                        smart.known.push(id);
                    }
                }
            }
        })?;
        Ok(remarks)
    }

    /// Take back what this run did on one service. Returns remarks for the user.
    pub async fn undo(&self, on: &dyn Provider) -> Result<Vec<String>> {
        let mut remarks = Vec::new();
        let mine: Vec<&Change> =
            self.steps.iter().filter(|s| s.service == on.service()).map(|s| &s.change).collect();
        let still: HashSet<String> =
            on.playlists().await?.into_iter().filter(|p| p.owned).map(|p| p.id).collect();
        let mut deleted: HashSet<&str> = HashSet::new();

        for change in &mine {
            let Change::Created { playlist, name } = change else { continue };
            if !still.contains(playlist) {
                deleted.insert(playlist);
                continue;
            }
            let added: HashSet<&str> = mine
                .iter()
                .filter_map(|c| match c {
                    Change::Added { playlist: p, ids, .. } if p == playlist => Some(ids),
                    _ => None,
                })
                .flatten()
                .map(String::as_str)
                .collect();
            let now = on.tracks(&Playlist::with_id(playlist)).await?;
            // Never throw away songs that were added by hand afterwards.
            if now.skipped == 0 && now.tracks.iter().all(|t| added.contains(t.id.as_str())) {
                on.delete(playlist).await?;
                deleted.insert(playlist);
            } else {
                remarks.push(t!("Kept {}: it has songs that nullconvert didn't add", name));
            }
        }

        for change in mine.iter().rev() {
            match change {
                Change::Created { .. } => {}
                Change::Added { playlist, name, ids } => {
                    if deleted.contains(playlist.as_str()) {
                        continue;
                    }
                    if !still.contains(playlist) {
                        remarks.push(t!("{} no longer exists", name));
                        continue;
                    }
                    // Only what's still there, so undoing can be repeated after an error.
                    let there = ids_in(on, playlist).await?;
                    let ids: Vec<String> = ids.iter().filter(|id| there.contains(*id)).cloned().collect();
                    for batch in ids.chunks(on.batch(false)) {
                        on.remove(playlist, batch).await?;
                    }
                }
                Change::Removed { playlist, name, ids } => {
                    if !still.contains(playlist) {
                        remarks.push(t!("{} no longer exists", name));
                        continue;
                    }
                    let there = ids_in(on, playlist).await?;
                    let ids: Vec<String> = ids.iter().filter(|id| !there.contains(*id)).cloned().collect();
                    for batch in ids.chunks(on.batch(false)) {
                        on.add(playlist, batch).await?;
                    }
                    remarks.push(t!("Put {} back at the end of {}", count(ids.len(), "song"), name));
                }
                Change::Liked { ids } => {
                    for batch in ids.chunks(on.batch(true)) {
                        on.unlike(batch).await?;
                    }
                }
                Change::Unliked { ids } => {
                    for batch in ids.chunks(on.batch(true)) {
                        on.like(batch).await?;
                    }
                }
                Change::Saved { kind, ids } => {
                    for batch in ids.chunks(on.batch(true)) {
                        on.unsave(*kind, batch).await?;
                    }
                }
            }
        }
        remarks.dedup();
        Ok(remarks)
    }
}

async fn ids_in(on: &dyn Provider, playlist: &str) -> Result<HashSet<String>> {
    Ok(on.tracks(&Playlist::with_id(playlist)).await?.tracks.into_iter().map(|t| t.id).collect())
}

/// "1 song", "2 songs".
pub fn count(n: usize, what: &str) -> String {
    if n == 1 {
        return find(&format!("1 {what}")).map_or_else(|| format!("1 {what}"), String::from);
    }
    let many = format!("{{}} {what}s");
    fill(find(&many).unwrap_or(&many), &[&n])
}
