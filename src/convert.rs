//! The conversion itself: find every track on the other side, then write the playlist.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use futures::{StreamExt, stream};

use crate::history::Change;
use crate::matcher::{LIKELY, SURE, album_score, core_title, same_artist, score};
use crate::model::{Item, Kind, Playlist, Track};
use crate::provider::Provider;
use crate::store::{Match, Store};

/// Lookups in flight at once. The per-service pacing decides the actual speed.
const PARALLEL: usize = 8;

pub enum Outcome {
    /// Same recording according to its ISRC, or an earlier exact match.
    Exact(String),
    /// Same title, artist and length.
    Close(String),
    /// Candidates worth asking about, best first.
    Unsure(Vec<Track>),
    Missing,
    /// The user wants this one left out.
    Skip,
}

impl Outcome {
    pub fn id(&self) -> Option<&str> {
        match self {
            Outcome::Exact(id) | Outcome::Close(id) => Some(id),
            _ => None,
        }
    }
}

/// Look up all tracks. Results are in playlist order; `each` is called as they come in.
pub async fn find_all(
    tracks: &[Track],
    from: &dyn Provider,
    to: &dyn Provider,
    store: &Store,
    each: impl Fn(&Track, &Outcome),
) -> Result<Vec<Outcome>> {
    let mut found: Vec<Outcome> = tracks.iter().map(|_| Outcome::Missing).collect();
    let mut lookups = stream::iter(tracks.iter().enumerate())
        .map(|(i, track)| async move { (i, find(track, from, to, store).await) })
        .buffer_unordered(PARALLEL);
    while let Some((i, outcome)) = lookups.next().await {
        let outcome = outcome?;
        each(&tracks[i], &outcome);
        found[i] = outcome;
    }
    Ok(found)
}

async fn find(track: &Track, from: &dyn Provider, to: &dyn Provider, store: &Store) -> Result<Outcome> {
    if let Some(known) = store.cached(from.service(), &track.id, to.service()) {
        if known.id.is_empty() {
            return Ok(Outcome::Skip);
        }
        return Ok(if known.exact { Outcome::Exact(known.id) } else { Outcome::Close(known.id) });
    }
    let outcome = search(track, to).await?;
    if let Some(id) = outcome.id() {
        let exact = matches!(outcome, Outcome::Exact(_));
        store.remember(from.service(), &track.id, to.service(), Match { id: id.into(), exact });
    }
    Ok(outcome)
}

async fn search(track: &Track, to: &dyn Provider) -> Result<Outcome> {
    let mut candidates = Vec::new();
    if let Some(isrc) = &track.isrc {
        candidates = to.by_isrc(isrc).await?;
        // One recording can be on several albums: prefer the best fitting one.
        // A code that leads to an unrelated song is a labelling mistake.
        let best = ranked(track, &candidates).into_iter().next();
        if let Some((rating, best)) = best
            && rating >= 0.4
        {
            return Ok(Outcome::Exact(best.id.clone()));
        }
    }

    let artist = track.artists.first().map_or("", String::as_str);
    let core = core_title(&track.title);
    let mut titles = vec![core.as_str()];
    if core != track.title {
        titles.push(&track.title);
    }
    for title in titles {
        candidates.extend(to.search(title, artist).await?);
        if track.isrc.is_some()
            && let Some(same) = candidates.iter().find(|c| c.isrc == track.isrc && score(track, c) >= 0.4)
        {
            return Ok(Outcome::Exact(same.id.clone()));
        }
        if let Some((rating, best)) = ranked(track, &candidates).first()
            && *rating >= SURE
        {
            return Ok(Outcome::Close(best.id.clone()));
        }
    }

    let mut seen = HashSet::new();
    let likely: Vec<Track> = ranked(track, &candidates)
        .into_iter()
        .filter(|(rating, c)| *rating >= LIKELY && seen.insert(&c.id))
        .take(4)
        .map(|(_, c)| c.clone())
        .collect();
    Ok(if likely.is_empty() { Outcome::Missing } else { Outcome::Unsure(likely) })
}

/// Best first; ties keep the service's own order, which is by popularity.
fn ranked<'t>(track: &Track, candidates: &'t [Track]) -> Vec<(f64, &'t Track)> {
    let mut rated: Vec<_> = candidates.iter().map(|c| (score(track, c), c)).collect();
    rated.sort_by(|a, b| b.0.total_cmp(&a.0));
    rated
}

/// Look up saved albums or followed artists. Results are in the same order.
pub async fn find_items(kind: Kind, items: &[Item], to: &dyn Provider, each: impl Fn(&Item, bool)) -> Result<Vec<Option<String>>> {
    let mut found = vec![None; items.len()];
    let mut lookups = stream::iter(items.iter().enumerate())
        .map(|(i, item)| async move { (i, to.lookup(kind, item).await) })
        .buffer_unordered(PARALLEL);
    while let Some((i, candidates)) = lookups.next().await {
        let candidates = candidates?;
        let best = match kind {
            // Namesakes exist; services put the best known one first.
            Kind::Artist => candidates.iter().find(|c| same_artist(&items[i], c)),
            Kind::Album => candidates
                .iter()
                .map(|c| (album_score(&items[i], c), c))
                .filter(|(rating, _)| *rating >= SURE)
                // `max_by` prefers the last of equals, so go backwards to get the first.
                .rev()
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, c)| c),
        };
        found[i] = best.map(|c| c.id.clone());
        each(&items[i], best.is_some());
    }
    Ok(found)
}

/// A found track, ready to be added.
pub struct Pick {
    pub id: String,
    pub isrc: Option<String>,
}

#[derive(Default)]
pub struct Written {
    pub added: usize,
    /// Were in the target already.
    pub present: usize,
    /// Same track more than once in the source.
    pub repeated: usize,
    pub refused: Vec<String>,
    /// The target playlists; more than one when it didn't fit. Empty for liked songs.
    pub targets: Vec<String>,
    pub cover: bool,
}

pub struct Target<'a> {
    pub to: &'a dyn Provider,
    /// Playlists on the target account, by id.
    pub existing: &'a HashMap<String, Playlist>,
    pub store: &'a Store,
    pub public: bool,
    /// Don't continue in the playlist an earlier run made.
    pub fresh: bool,
}

impl Target<'_> {
    pub async fn write(
        &self,
        source: &Playlist,
        from: &dyn Provider,
        picks: Vec<Pick>,
        progress: impl Fn(usize),
    ) -> Result<Written> {
        let mut done = Written::default();
        let mut seen = HashSet::new();
        let total = picks.len();
        let picks: Vec<Pick> = picks.into_iter().filter(|p| seen.insert(p.id.clone())).collect();
        done.repeated = total - picks.len();

        if source.liked {
            let have = self.to.tracks(&Playlist::liked()).await?.tracks;
            let mut ids = missing_from(&have, picks, &mut done);
            // Liked songs show the newest on top, so the oldest goes in first.
            ids.reverse();
            for batch in ids.chunks(self.to.batch(true)) {
                let refused = self.to.like(batch).await?;
                self.settle(batch, refused, &mut done, |ids| Change::Liked { ids })?;
                progress(batch.len());
            }
            return Ok(done);
        }

        // Continue where an earlier run left off, unless its playlists were deleted
        // or belong to another account.
        let (from, to) = (from.service(), self.to.service());
        if !self.fresh {
            done.targets = self.store.linked(from, &source.id, to);
            done.targets.retain(|id| self.existing.get(id).is_some_and(|p| p.owned));
        }
        let mut have = Vec::new();
        let mut room = 0;
        for id in &done.targets {
            let tracks = self.to.tracks(&Playlist { id: id.clone(), liked: false, ..source.clone() }).await?.tracks;
            room = self.to.capacity().saturating_sub(tracks.len());
            have.extend(tracks);
        }
        let ids = missing_from(&have, picks, &mut done);
        let mut rest = ids.as_slice();
        let cover = match &source.cover {
            Some(url) if done.targets.is_empty() && !rest.is_empty() => image(url).await,
            _ => None,
        };
        while !rest.is_empty() {
            if room == 0 {
                let name = match done.targets.len() {
                    0 => source.name.clone(),
                    n => format!("{} ({})", source.name, n + 1),
                };
                let id = self.to.create(&name, &source.description, self.public).await?;
                self.store.history.record(to, Change::Created { playlist: id.clone(), name })?;
                if let Some(jpeg) = &cover {
                    // Nice to have: a playlist without its cover is still a success.
                    done.cover = self.to.set_cover(&id, jpeg).await.unwrap_or(false);
                }
                done.targets.push(id);
                self.store.link(from, &source.id, to, &done.targets)?;
                room = self.to.capacity();
            }
            let (batch, after) = rest.split_at(rest.len().min(room).min(self.to.batch(false)));
            let target = done.targets.last().expect("created above").clone();
            let refused = self.to.add(&target, batch).await?;
            self.settle(batch, refused, &mut done, |ids| Change::Added { playlist: target, name: source.name.clone(), ids })?;
            room -= batch.len();
            rest = after;
            progress(batch.len());
        }
        Ok(done)
    }

    /// Save albums or follow artists.
    pub async fn write_items(&self, kind: Kind, ids: Vec<String>, progress: impl Fn(usize)) -> Result<Written> {
        let mut done = Written::default();
        let have: HashSet<String> = self.to.library(kind).await?.into_iter().map(|i| i.id).collect();
        let mut seen = HashSet::new();
        let total = ids.len();
        let unique: Vec<String> = ids.into_iter().filter(|id| seen.insert(id.clone())).collect();
        done.repeated = total - unique.len();
        let mut new: Vec<String> = unique.iter().filter(|id| !have.contains(*id)).cloned().collect();
        done.present = unique.len() - new.len();
        // The newest are on top, so the oldest goes in first.
        new.reverse();
        for batch in new.chunks(self.to.batch(true)) {
            let refused = self.to.save(kind, batch).await?;
            self.settle(batch, refused, &mut done, |ids| Change::Saved { kind, ids })?;
            progress(batch.len());
        }
        Ok(done)
    }

    /// Count a finished batch and note it for undo.
    fn settle(&self, batch: &[String], refused: Vec<String>, done: &mut Written, change: impl FnOnce(Vec<String>) -> Change) -> Result<()> {
        let went: Vec<String> = batch.iter().filter(|id| !refused.contains(id)).cloned().collect();
        done.added += went.len();
        done.refused.extend(refused);
        if went.is_empty() {
            return Ok(());
        }
        self.store.history.record(self.to.service(), change(went))
    }
}

/// Fetch a cover image, if it's a JPEG of a reasonable size.
pub async fn image(url: &str) -> Option<Vec<u8>> {
    if !url.starts_with("https://") {
        return None;
    }
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).build().ok()?;
    let response = http.get(url).send().await.ok()?.error_for_status().ok()?;
    if response.content_length().is_some_and(|n| n > 2_000_000) {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    bytes.starts_with(&[0xff, 0xd8, 0xff]).then(|| bytes.to_vec())
}

/// The picks that aren't in `have` yet. The same recording can have another id there.
fn missing_from(have: &[Track], picks: Vec<Pick>, done: &mut Written) -> Vec<String> {
    let ids: HashSet<&str> = have.iter().map(|t| t.id.as_str()).collect();
    let isrcs: HashSet<&str> = have.iter().filter_map(|t| t.isrc.as_deref()).collect();
    let total = picks.len();
    let new: Vec<String> = picks
        .into_iter()
        .filter(|p| !ids.contains(p.id.as_str()) && !p.isrc.as_deref().is_some_and(|i| isrcs.contains(i)))
        .map(|p| p.id)
        .collect();
    done.present = total - new.len();
    new
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::model::Service;
    use crate::provider::Tracks;

    /// A music service in memory. Playlists hold three tracks at most.
    struct Fake {
        service: Service,
        catalogue: Vec<Track>,
        playlists: Mutex<Vec<(String, Vec<String>)>>,
        /// Fail the n-th `add` from now.
        fail_in: Mutex<Option<usize>>,
    }

    impl Fake {
        fn new(service: Service, catalogue: Vec<Track>) -> Self {
            Fake { service, catalogue, playlists: Mutex::default(), fail_in: Mutex::default() }
        }

        fn existing(&self) -> HashMap<String, Playlist> {
            let count = self.playlists.lock().unwrap().len();
            (0..count).map(|i| (i.to_string(), Playlist::with_id(&i.to_string()))).collect()
        }
    }

    #[async_trait]
    impl Provider for Fake {
        fn service(&self) -> Service {
            self.service
        }
        fn account(&self) -> &str {
            "me"
        }
        fn capacity(&self) -> usize {
            3
        }
        fn batch(&self, _: bool) -> usize {
            2
        }
        async fn playlists(&self) -> Result<Vec<Playlist>> {
            Ok(self.existing().into_values().collect())
        }
        async fn playlist_at(&self, _: &str) -> Result<Option<Playlist>> {
            Ok(None)
        }
        async fn tracks(&self, playlist: &Playlist) -> Result<Tracks> {
            let ids = self.playlists.lock().unwrap()[playlist.id.parse::<usize>()?].1.clone();
            let tracks = ids.into_iter().map(|id| Track { id, ..Track::default() }).collect();
            Ok(Tracks { tracks, skipped: 0 })
        }
        async fn by_isrc(&self, isrc: &str) -> Result<Vec<Track>> {
            Ok(self.catalogue.iter().filter(|t| t.isrc.as_deref() == Some(isrc)).cloned().collect())
        }
        async fn search(&self, _: &str, _: &str) -> Result<Vec<Track>> {
            Ok(self.catalogue.clone())
        }
        async fn create(&self, name: &str, _: &str, _: bool) -> Result<String> {
            let mut playlists = self.playlists.lock().unwrap();
            playlists.push((name.into(), Vec::new()));
            Ok((playlists.len() - 1).to_string())
        }
        async fn add(&self, id: &str, ids: &[String]) -> Result<Vec<String>> {
            let mut fail = self.fail_in.lock().unwrap();
            if *fail == Some(0) {
                *fail = None;
                anyhow::bail!("connection lost");
            }
            *fail = fail.map(|n| n - 1);
            self.playlists.lock().unwrap()[id.parse::<usize>()?].1.extend_from_slice(ids);
            Ok(Vec::new())
        }
        async fn remove(&self, id: &str, ids: &[String]) -> Result<()> {
            self.playlists.lock().unwrap()[id.parse::<usize>()?].1.retain(|t| !ids.contains(t));
            Ok(())
        }
        async fn delete(&self, id: &str) -> Result<()> {
            self.playlists.lock().unwrap()[id.parse::<usize>()?] = ("deleted".into(), Vec::new());
            Ok(())
        }
        async fn lookup(&self, _: Kind, _: &Item) -> Result<Vec<Item>> {
            Ok(vec![
                album("deluxe", "Discovery (Deluxe)", 20),
                album("live", "Discovery (Live)", 14),
                album("right", "Discovery", 14),
                album("copy", "Discovery", 14),
            ])
        }
    }

    fn song(id: &str, title: &str, isrc: Option<&str>) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: vec!["Band".into()],
            album: String::new(),
            duration_ms: 200_000,
            isrc: isrc.map(String::from),
            ..Track::default()
        }
    }

    fn album(id: &str, name: &str, size: usize) -> Item {
        Item { id: id.into(), name: name.into(), artists: vec!["Daft Punk".into()], upc: None, size }
    }

    #[tokio::test]
    async fn albums_pick_the_right_edition() {
        let to = Fake::new(Service::Deezer, vec![]);
        let wanted = [album("1", "Discovery", 14), album("2", "Homework", 16)];
        let found = find_items(Kind::Album, &wanted, &to, |_, _| {}).await.unwrap();
        assert_eq!(found, [Some("right".to_string()), None]);
    }

    #[tokio::test]
    async fn undo_spares_songs_added_by_hand() {
        let (from, to) = (Fake::new(Service::Spotify, vec![]), Fake::new(Service::Deezer, vec![]));
        let store = store("undo");
        let none = HashMap::new();
        let target = Target { to: &to, existing: &none, store: &store, public: false, fresh: false };
        for name in ["a", "b"] {
            let source = Playlist { name: name.into(), ..Playlist::with_id(name) };
            target.write(&source, &from, picks(0..2), |_| {}).await.unwrap();
        }
        to.playlists.lock().unwrap()[1].1.push("mine".into());
        let runs = crate::history::runs(&store.dir().join("history"));
        assert_eq!(runs[0].summary(), "2 playlists made, 4 tracks added");
        let remarks = runs[0].undo(&to).await.unwrap();
        assert_eq!(remarks.len(), 1);
        assert_eq!(*to.playlists.lock().unwrap(), [("deleted".to_string(), vec![]), ("b".to_string(), vec!["mine".to_string()])]);
        runs[0].close().unwrap();
        assert!(crate::history::runs(&store.dir().join("history")).is_empty());
    }

    fn store(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("nullconvert-test-{name}-{}", rand::random::<u64>()));
        Store::at(dir).unwrap()
    }

    fn picks(range: std::ops::Range<u32>) -> Vec<Pick> {
        range.map(|i| Pick { id: format!("t{i}"), isrc: None }).collect()
    }

    #[tokio::test]
    async fn outcomes_keep_playlist_order() {
        let from = Fake::new(Service::Spotify, vec![]);
        let to = Fake::new(
            Service::Deezer,
            vec![
                song("live", "First (Live)", None),
                song("b", "Second", Some("GBAAA0000002")),
                song("wrong", "Unrelated thing", Some("GBAAA0000004")),
            ],
        );
        let tracks = [
            song("1", "First", None),
            song("2", "Something else entirely", Some("GBAAA0000009")),
            song("3", "Second", Some("GBAAA0000002")),
            song("4", "Second", None),
        ];
        let store = store("order");
        let found = find_all(&tracks, &from, &to, &store, |_, _| {}).await.unwrap();
        assert!(matches!(&found[0], Outcome::Unsure(c) if c[0].id == "live"));
        assert!(matches!(found[1], Outcome::Missing));
        assert!(matches!(&found[2], Outcome::Exact(id) if id == "b"));
        assert!(matches!(&found[3], Outcome::Close(id) if id == "b"));
        assert!(store.cached(Service::Spotify, "3", Service::Deezer).unwrap().exact);
        assert!(store.cached(Service::Spotify, "1", Service::Deezer).is_none());
    }

    #[tokio::test]
    async fn interrupted_split_playlist_resumes_without_duplicates() {
        let (from, to) = (Fake::new(Service::Spotify, vec![]), Fake::new(Service::Deezer, vec![]));
        let store = store("resume");
        let source = Playlist { name: "Mix".into(), ..Playlist::with_id("src") };
        // Fails after the first playlist is full and the second one exists.
        *to.fail_in.lock().unwrap() = Some(2);
        let mut twice = picks(0..5);
        twice.extend(picks(0..1));
        let none = HashMap::new();
        let target = Target { to: &to, existing: &none, store: &store, public: false, fresh: false };
        assert!(target.write(&source, &from, twice, |_| {}).await.is_err());

        let existing = to.existing();
        let target = Target { existing: &existing, ..target };
        let done = target.write(&source, &from, picks(0..6), |_| {}).await.unwrap();
        assert_eq!((done.added, done.present), (3, 3));
        let playlists = to.playlists.lock().unwrap();
        let ids = |r: std::ops::Range<u32>| picks(r).into_iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(*playlists, [("Mix".to_string(), ids(0..3)), ("Mix (2)".to_string(), ids(3..6))]);
    }

    #[tokio::test]
    async fn deleted_playlists_are_made_again() {
        let (from, to) = (Fake::new(Service::Spotify, vec![]), Fake::new(Service::Deezer, vec![]));
        let store = store("deleted");
        store.link(Service::Spotify, "src", Service::Deezer, &["gone".into()]).unwrap();
        let source = Playlist { name: "Mix".into(), ..Playlist::with_id("src") };
        let none = HashMap::new();
        let target = Target { to: &to, existing: &none, store: &store, public: false, fresh: false };
        let done = target.write(&source, &from, picks(0..2), |_| {}).await.unwrap();
        assert_eq!(done.targets, ["0"]);
        assert_eq!(store.linked(Service::Spotify, "src", Service::Deezer), ["0"]);
    }
}
