//! Keep two playlists matched, also when songs are removed.
//!
//! After every run the pairs of tracks that are on both sides are remembered.
//! A track missing from one side next time was removed there; one that isn't in
//! the pairs is new.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::lang::tr;
use crate::convert::{Outcome, find_all, image};
use crate::history::Change;
use crate::model::{Playlist, Service, Track};
use crate::provider::Provider;
use crate::store::Store;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Side {
    pub service: Service,
    pub id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pair {
    pub name: String,
    pub from: Side,
    pub to: Side,
    /// Changes on either side go to the other. Otherwise only from `from` to `to`.
    pub both: bool,
    /// Ids of the tracks that were on both sides after the last run.
    #[serde(default)]
    pub known: Vec<(String, String)>,
    /// Entries that weren't readable as music at the last run, per side.
    #[serde(default)]
    pub skipped: (usize, usize),
    /// Unix seconds; 0 when it never ran.
    #[serde(default)]
    pub last: u64,
    /// What happened then.
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub outcome: Went,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Went {
    #[default]
    Same,
    Changed,
    Failed,
}

impl Side {
    pub fn playlist(&self) -> Playlist {
        if self.id == Playlist::liked().id { Playlist::liked() } else { Playlist::with_id(&self.id) }
    }
}

/// What has to happen to make both sides match.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub add_to: Vec<String>,
    pub add_from: Vec<String>,
    pub remove_to: Vec<String>,
    pub remove_from: Vec<String>,
    /// Pairs once this is done.
    known: Vec<(String, String)>,
    /// Tracks without a sure match.
    pub open: usize,
    /// Removals left for later, because a side may not have been read completely.
    pub held: usize,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.add_to.is_empty() && self.add_from.is_empty() && self.remove_to.is_empty() && self.remove_from.is_empty()
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (n, what) in [
            (self.add_to.len() + self.add_from.len(), tr("added")),
            (self.remove_to.len() + self.remove_from.len(), tr("removed")),
            (self.open, tr("without a match")),
            (self.held, tr("removals held back")),
        ] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        if self.is_empty() {
            parts.insert(0, tr("up to date").into());
        }
        parts.join(", ")
    }
}

/// One side as it is now: its track ids, and what the unpaired ones are on the other side.
struct Now<'a> {
    ids: &'a [String],
    matches: &'a HashMap<String, String>,
    /// More unreadable entries than before: a missing track may just be unavailable.
    doubtful: bool,
}

fn plan(known: &[(String, String)], from: &Now, to: &Now, both: bool) -> Plan {
    let mut plan = Plan::default();
    let in_from: HashSet<&str> = from.ids.iter().map(String::as_str).collect();
    let in_to: HashSet<&str> = to.ids.iter().map(String::as_str).collect();
    let mut paired_from = HashSet::new();
    let mut paired_to = HashSet::new();
    let mut gone_from = Vec::new();
    let mut gone_to = Vec::new();

    for (a, b) in known {
        match (in_from.contains(a.as_str()), in_to.contains(b.as_str())) {
            (true, true) => {
                paired_from.insert(a.as_str());
                paired_to.insert(b.as_str());
                plan.known.push((a.clone(), b.clone()));
            }
            (false, true) => gone_from.push((a, b)),
            (true, false) => gone_to.push((a, b)),
            (false, false) => {}
        }
    }
    let removed_in_to: HashSet<&str> = gone_to.iter().map(|(a, _)| a.as_str()).collect();
    let removed_in_from: HashSet<&str> = gone_from.iter().map(|(_, b)| b.as_str()).collect();

    // New tracks. Services sometimes give a track another id, so a "new" one can
    // turn out to be on the other side already: that isn't a removal either.
    let mut seen = HashSet::new();
    for a in from.ids {
        if paired_from.contains(a.as_str()) || removed_in_to.contains(a.as_str()) || !seen.insert(a) {
            continue;
        }
        let Some(b) = from.matches.get(a) else {
            plan.open += 1;
            continue;
        };
        if !in_to.contains(b.as_str()) && paired_to.insert(b) {
            plan.add_to.push(b.clone());
        }
        paired_to.insert(b);
        paired_from.insert(a);
        plan.known.push((a.clone(), b.clone()));
    }
    if both {
        let mut seen = HashSet::new();
        for b in to.ids {
            if paired_to.contains(b.as_str()) || removed_in_from.contains(b.as_str()) || !seen.insert(b) {
                continue;
            }
            let Some(a) = to.matches.get(b) else {
                plan.open += 1;
                continue;
            };
            if !in_from.contains(a.as_str()) && paired_from.insert(a) {
                plan.add_from.push(a.clone());
            }
            paired_from.insert(a);
            paired_to.insert(b);
            plan.known.push((a.clone(), b.clone()));
        }
    }

    for (a, b) in gone_from {
        if paired_to.contains(b.as_str()) {
            continue;
        }
        if from.doubtful {
            plan.held += 1;
            plan.known.push((a.clone(), b.clone()));
        } else if paired_to.insert(b) {
            plan.remove_to.push(b.clone());
        }
    }
    for (a, b) in gone_to {
        if paired_from.contains(a.as_str()) {
            continue;
        }
        if !both {
            // The other side follows this one, so it comes back.
            if paired_to.insert(b) {
                plan.add_to.push(b.clone());
            }
            plan.known.push((a.clone(), b.clone()));
        } else if to.doubtful {
            plan.held += 1;
            plan.known.push((a.clone(), b.clone()));
        } else if paired_from.insert(a) {
            plan.remove_from.push(a.clone());
        }
    }
    plan
}

/// Whether so much disappeared that something is probably wrong.
fn suspicious(known: usize, gone: usize) -> bool {
    known > 0 && (gone == known || (known >= 10 && gone * 2 > known))
}

const OWN_FILE: &str = "file:";

/// The user's own files have no id, but have to be told apart.
fn name_own_files(tracks: &mut [Track]) {
    for track in tracks.iter_mut().filter(|t| t.id.is_empty()) {
        track.id = format!("{OWN_FILE}{}", track.label());
    }
}

fn ids(tracks: &[Track]) -> Vec<String> {
    tracks.iter().map(|t| t.id.clone()).collect()
}

/// What the unpaired tracks of one side are on the other.
async fn match_new(
    tracks: &[Track],
    paired: &HashSet<&str>,
    there: &[Track],
    from: &dyn Provider,
    to: &dyn Provider,
    store: &Store,
) -> Result<HashMap<String, String>> {
    let new: Vec<Track> = tracks.iter().filter(|t| !paired.contains(t.id.as_str())).cloned().collect();
    let by_isrc: HashMap<&str, &str> =
        there.iter().filter_map(|t| Some((t.isrc.as_deref()?, t.id.as_str()))).collect();
    let mut found = HashMap::new();
    // The same recording that is there already beats another copy from the catalogue.
    let (here, search): (Vec<Track>, Vec<Track>) =
        new.into_iter().partition(|t| t.isrc.as_deref().is_some_and(|i| by_isrc.contains_key(i)));
    for track in here {
        let isrc = track.isrc.as_deref().expect("partitioned on it");
        found.insert(track.id.clone(), by_isrc[isrc].to_string());
    }
    let outcomes: Vec<Outcome> = find_all(&search, from, to, store, |_, _| {}).await?;
    for (track, outcome) in search.into_iter().zip(outcomes) {
        if let Some(id) = outcome.id() {
            found.insert(track.id, id.to_string());
        }
    }
    Ok(found)
}

pub struct Sync<'a> {
    pub from: &'a dyn Provider,
    pub to: &'a dyn Provider,
    pub store: &'a Store,
    pub dry_run: bool,
    /// Go ahead even when most of a playlist disappeared.
    pub force: bool,
}

impl Sync<'_> {
    /// Make both sides match and update what is known about them.
    pub async fn run(&self, pair: &mut Pair) -> Result<Plan> {
        let mut a = self.from.tracks(&pair.from.playlist()).await?;
        let mut b = self.to.tracks(&pair.to.playlist()).await?;
        name_own_files(&mut a.tracks);
        name_own_files(&mut b.tracks);
        let (a_ids, b_ids) = (ids(&a.tracks), ids(&b.tracks));

        if !self.force {
            let (in_a, in_b): (HashSet<&String>, HashSet<&String>) = (a_ids.iter().collect(), b_ids.iter().collect());
            let gone_a = pair.known.iter().filter(|(x, _)| !in_a.contains(x)).count();
            let gone_b = pair.known.iter().filter(|(_, y)| !in_b.contains(y)).count();
            for (gone, service, matters) in [(gone_a, pair.from.service, true), (gone_b, pair.to.service, pair.both)] {
                if matters && suspicious(pair.known.len(), gone) {
                    bail!("{}", t!("{} of {} songs disappeared on {}. If you meant that, run `nullconvert sync run --force`", gone, pair.known.len(), service));
                }
            }
        }

        let paired_a: HashSet<&str> = pair.known.iter().map(|(x, _)| x.as_str()).collect();
        let paired_b: HashSet<&str> = pair.known.iter().map(|(_, y)| y.as_str()).collect();
        let to_b = match_new(&a.tracks, &paired_a, &b.tracks, self.from, self.to, self.store).await?;
        let to_a = if pair.both {
            // What was just matched in one direction needs no search in the other.
            let mut done = paired_b;
            done.extend(to_b.values().map(String::as_str));
            match_new(&b.tracks, &done, &a.tracks, self.to, self.from, self.store).await?
        } else {
            HashMap::new()
        };
        let mut plan = plan(
            &pair.known,
            &Now { ids: &a_ids, matches: &to_b, doubtful: a.skipped > pair.skipped.0 },
            &Now { ids: &b_ids, matches: &to_a, doubtful: b.skipped > pair.skipped.1 },
            pair.both,
        );
        // Apps can't remove those.
        plan.remove_from.retain(|id| !id.starts_with(OWN_FILE));
        plan.remove_to.retain(|id| !id.starts_with(OWN_FILE));
        for (provider, side, now, more, less) in [
            (self.from, &pair.from, a_ids.len(), plan.add_from.len(), plan.remove_from.len()),
            (self.to, &pair.to, b_ids.len(), plan.add_to.len(), plan.remove_to.len()),
        ] {
            if !side.playlist().liked && now + more > provider.capacity() + less {
                bail!("{}", t!("a {} playlist holds at most {} songs", side.service, provider.capacity()));
            }
        }
        if self.dry_run {
            return Ok(plan);
        }

        // Removing first makes room.
        self.remove(self.to, pair, &pair.to, &plan.remove_to).await?;
        self.remove(self.from, pair, &pair.from, &plan.remove_from).await?;
        let mut refused = self.add(self.to, pair, &pair.to, &plan.add_to).await?;
        plan.add_to.retain(|id| !refused.contains(id));
        plan.known.retain(|(_, y)| !refused.contains(y));
        plan.open += refused.len();
        refused = self.add(self.from, pair, &pair.from, &plan.add_from).await?;
        plan.add_from.retain(|id| !refused.contains(id));
        plan.known.retain(|(x, _)| !refused.contains(x));
        plan.open += refused.len();

        pair.known = plan.known.clone();
        if plan.held == 0 {
            pair.skipped = (a.skipped, b.skipped);
        }
        Ok(plan)
    }

    async fn add(&self, on: &dyn Provider, pair: &Pair, side: &Side, ids: &[String]) -> Result<Vec<String>> {
        let liked = side.playlist().liked;
        let mut ids = ids.to_vec();
        if liked {
            // The newest are on top, so the oldest goes in first.
            ids.reverse();
        }
        let mut all_refused = Vec::new();
        for batch in ids.chunks(on.batch(liked)) {
            let refused = if liked { on.like(batch).await? } else { on.add(&side.id, batch).await? };
            let went: Vec<String> = batch.iter().filter(|id| !refused.contains(id)).cloned().collect();
            all_refused.extend(refused);
            if went.is_empty() {
                continue;
            }
            let change = match liked {
                true => Change::Liked { ids: went },
                false => Change::Added { playlist: side.id.clone(), name: pair.name.clone(), ids: went },
            };
            self.store.history.record(side.service, change)?;
        }
        Ok(all_refused)
    }

    async fn remove(&self, on: &dyn Provider, pair: &Pair, side: &Side, ids: &[String]) -> Result<()> {
        let liked = side.playlist().liked;
        for batch in ids.chunks(on.batch(liked)) {
            let change = if liked {
                on.unlike(batch).await?;
                Change::Unliked { ids: batch.to_vec() }
            } else {
                on.remove(&side.id, batch).await?;
                Change::Removed { playlist: side.id.clone(), name: pair.name.clone(), ids: batch.to_vec() }
            };
            self.store.history.record(side.service, change)?;
        }
        Ok(())
    }
}

/// Make the pair for a playlist: with the one an earlier conversion made, or a new one.
pub async fn pair_up(
    source: &Playlist,
    from: &dyn Provider,
    to: &dyn Provider,
    existing: &HashMap<String, Playlist>,
    store: &Store,
    both: bool,
    public: bool,
) -> Result<Pair> {
    let follower = [(to, true), (from, both)].into_iter().find(|(p, written)| *written && !p.removes());
    if let Some((provider, _)) = follower {
        bail!("{}", t!("{} doesn't let other apps remove songs, so a playlist there can't be kept in sync. You can convert it instead", provider.service()));
    }
    if both && !source.owned {
        bail!("{}", t!("this playlist belongs to someone else, so it can only be followed in one direction"));
    }
    let target = if source.liked {
        source.id.clone()
    } else {
        let linked = store.linked(from.service(), &source.id, to.service());
        if linked.len() > 1 {
            bail!("{}", t!("this playlist was split over {} playlists, which can't be kept in sync", linked.len()));
        }
        match linked.into_iter().find(|id| existing.get(id).is_some_and(|p| p.owned)) {
            Some(id) => id,
            None => {
                let id = to.create(&source.name, &source.description, public).await?;
                let made = Change::Created { playlist: id.clone(), name: source.name.clone() };
                store.history.record(to.service(), made)?;
                store.link(from.service(), &source.id, to.service(), std::slice::from_ref(&id))?;
                if let Some(url) = &source.cover
                    && let Some(jpeg) = image(url).await
                {
                    let _ = to.set_cover(&id, &jpeg).await;
                }
                id
            }
        }
    };
    Ok(Pair {
        name: source.name.clone(),
        from: Side { service: from.service(), id: source.id.clone() },
        to: Side { service: to.service(), id: target },
        both,
        known: Vec::new(),
        skipped: (0, 0),
        last: 0,
        note: String::new(),
        outcome: Went::Same,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// Track "a1" on one side is "b1" on the other. An x has no counterpart.
    fn go(known: &[&str], from: &[&str], to: &[&str], both: bool, doubtful: bool) -> Plan {
        let known: Vec<_> = known.iter().map(|n| (format!("a{n}"), format!("b{n}"))).collect();
        let (from, to) = (list(from), list(to));
        let pairs = |ids: &[String], other: &str| -> HashMap<String, String> {
            ids.iter().filter(|i| !i.contains('x')).map(|i| (i.clone(), format!("{other}{}", &i[1..2]))).collect()
        };
        plan(
            &known,
            &Now { ids: &from, matches: &pairs(&from, "b"), doubtful },
            &Now { ids: &to, matches: &pairs(&to, "a"), doubtful },
            both,
        )
    }

    #[test]
    fn own_files_are_told_apart() {
        let song = |title: &str| Track { title: title.into(), ..Track::default() };
        let mut tracks = [song("A"), song("B"), Track { id: "1".into(), ..song("C") }];
        name_own_files(&mut tracks);
        assert_eq!(ids(&tracks), ["file:A", "file:B", "1"]);
        // A pair saved before they had names leads to no removal.
        let (now, there) = (["file:A".to_string()], ["9".to_string()]);
        let matches = HashMap::from([("file:A".to_string(), "9".to_string())]);
        let none = HashMap::new();
        let plan = plan(
            &[(String::new(), "9".into())],
            &Now { ids: &now, matches: &matches, doubtful: false },
            &Now { ids: &there, matches: &none, doubtful: false },
            false,
        );
        assert!(plan.is_empty());
    }

    #[test]
    fn first_run_only_adds() {
        let p = go(&[], &["a1", "a2", "ax"], &["b2", "b3"], true, false);
        assert_eq!((p.add_to.clone(), p.add_from.clone()), (list(&["b1"]), list(&["a3"])));
        assert!(p.remove_to.is_empty() && p.remove_from.is_empty());
        assert_eq!((p.known.len(), p.open), (3, 1));
        let p = go(&[], &["a1"], &["b3"], false, false);
        assert_eq!((p.add_to.clone(), p.add_from.len(), p.known.len()), (list(&["b1"]), 0, 1));
    }

    #[test]
    fn removals_cross_over() {
        let p = go(&["1", "2", "3"], &["a1", "a2"], &["b1", "b3"], true, false);
        assert_eq!((p.remove_to.clone(), p.remove_from.clone()), (list(&["b3"]), list(&["a2"])));
        assert!(p.add_to.is_empty() && p.add_from.is_empty());
        assert_eq!(p.known, [("a1".to_string(), "b1".to_string())]);
    }

    #[test]
    fn one_direction_restores_the_copy() {
        let p = go(&["1", "2"], &["a1", "a2"], &["b1", "b9"], false, false);
        assert_eq!((p.add_to.clone(), p.known.len()), (list(&["b2"]), 2));
        assert!(p.remove_to.is_empty() && p.remove_from.is_empty());
    }

    #[test]
    fn a_new_id_is_not_a_removal() {
        // a1 became a1' and still matches b1.
        let p = go(&["1"], &["a1'"], &["b1"], true, false);
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(p.known, [("a1'".to_string(), "b1".to_string())]);
        let p = go(&["1"], &["a1"], &["b1'"], true, false);
        assert!(p.is_empty(), "{p:?}");
    }

    #[test]
    fn unreadable_tracks_hold_removals_back() {
        let p = go(&["1", "2"], &["a1"], &["b1", "b2"], true, true);
        assert!(p.is_empty());
        assert_eq!((p.held, p.known.len()), (1, 2));
    }

    #[test]
    fn repeats_and_settled_playlists() {
        let p = go(&["1"], &["a1", "a1", "a2", "a2"], &["b1"], true, false);
        assert_eq!((p.add_to.clone(), p.known.len()), (list(&["b2"]), 2));
        assert_eq!(go(&["1"], &["a1"], &["b1"], true, false).summary(), "up to date");
    }

    #[test]
    fn notices_emptied_playlists() {
        assert!(suspicious(1, 1) && suspicious(20, 11));
        assert!(!suspicious(0, 0) && !suspicious(3, 2) && !suspicious(20, 10));
    }
}
