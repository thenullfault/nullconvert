//! Tidying playlists within one service.
//!
//! Sorting, merging and splitting make new playlists and leave the originals
//! alone. Removing duplicates and replacing dead songs change the playlist
//! itself, after asking, and can be undone.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use inquire::Confirm;
use rand::seq::SliceRandom;

use crate::lang::tr;
use crate::history::{Change, count};
use crate::job::playlist_link;
use crate::matcher::{SURE, core_title, normalize, score};
use crate::model::{Playlist, Track};
use crate::provider::{Provider, Tracks};
use crate::store::Store;
use crate::ui::{self, Live, bold, dim};

/// Songs listed before "and more".
const SHOWN: usize = 15;

pub struct Tools<'a> {
    pub on: &'a dyn Provider,
    pub store: &'a Store,
    pub dry_run: bool,
    /// Don't ask before changing something.
    pub yes: bool,
    pub public: bool,
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum By {
    Title,
    Artist,
    Album,
    Length,
    /// Last song first
    Reverse,
    /// In random order
    Shuffle,
}

impl By {
    pub const ALL: [By; 6] = [By::Title, By::Artist, By::Album, By::Length, By::Reverse, By::Shuffle];
}

impl std::fmt::Display for By {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            By::Title => tr("by title"),
            By::Artist => tr("by artist"),
            By::Album => tr("by album"),
            By::Length => tr("by length"),
            By::Reverse => tr("reversed"),
            By::Shuffle => tr("shuffled"),
        })
    }
}

#[derive(Clone, Copy)]
pub enum Split {
    /// At most this many songs each.
    Size(usize),
    /// This many playlists.
    Parts(usize),
}

pub fn sort(tracks: &mut [Track], by: By, descending: bool) {
    let artist = |t: &Track| normalize(t.artists.first().map_or("", String::as_str));
    match by {
        By::Title => tracks.sort_by_cached_key(|t| (normalize(&t.title), artist(t))),
        // Songs of one album stay together, in the order they had.
        By::Artist => tracks.sort_by_cached_key(|t| (artist(t), normalize(&t.album))),
        By::Album => tracks.sort_by_cached_key(|t| normalize(&t.album)),
        By::Length => tracks.sort_by_key(|t| t.duration_ms),
        By::Reverse => {}
        By::Shuffle => tracks.shuffle(&mut rand::rng()),
    }
    if descending != (by == By::Reverse) {
        tracks.reverse();
    }
}

/// Songs that are in the list already: (the first one, the repeat).
pub fn duplicates(tracks: &[Track]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let (mut ids, mut codes) = (HashMap::new(), HashMap::new());
    // Only songs with the same title have to be compared in full.
    let mut titles: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, track) in tracks.iter().enumerate() {
        let same_title = titles.entry(normalize(&core_title(&track.title))).or_default();
        let known = ids
            .get(&track.id)
            .or_else(|| codes.get(track.isrc.as_ref()?))
            .copied()
            .or_else(|| same_title.iter().copied().find(|k| same(&tracks[*k], track)));
        if let Some(known) = known {
            found.push((known, i));
            continue;
        }
        same_title.push(i);
        if !track.id.is_empty() {
            ids.insert(&track.id, i);
        }
        if let Some(isrc) = &track.isrc {
            codes.insert(isrc, i);
        }
    }
    found
}

/// Stricter than for conversions: the length has to be known, and equal.
fn same(a: &Track, b: &Track) -> bool {
    a.duration_ms > 0 && b.duration_ms > 0 && a.duration_ms.abs_diff(b.duration_ms) <= 3000 && score(a, b) >= SURE
}

/// The sizes of the parts, which differ by one song at most.
fn parts(total: usize, how: Split) -> Vec<usize> {
    let n = match how {
        Split::Size(size) => total.div_ceil(size.max(1)),
        Split::Parts(n) => n.clamp(1, total.max(1)),
    };
    (0..n).map(|i| total / n + usize::from(i < total % n)).collect()
}

fn ids(tracks: &[Track]) -> Vec<String> {
    tracks.iter().map(|t| t.id.clone()).filter(|id| !id.is_empty()).collect()
}

fn show<'t>(lines: impl ExactSizeIterator<Item = (&'t Track, String)>) {
    let more = lines.len().saturating_sub(SHOWN);
    for (track, why) in lines.take(SHOWN) {
        println!("   {} {} {}", dim("·"), track.label(), dim(&why));
    }
    if more > 0 {
        println!("   {}", dim(&t!("and {} more", more)));
    }
}

impl Tools<'_> {
    async fn read(&self, playlist: &Playlist) -> Result<Tracks> {
        let live = Live::spinner(&t!("Reading {}", bold(&playlist.name)));
        let read = self.on.tracks(playlist).await?;
        drop(live);
        Ok(read)
    }

    /// For making a new playlist.
    async fn songs(&self, playlist: &Playlist) -> Result<Vec<Track>> {
        let read = self.read(playlist).await?;
        if read.skipped > 0 {
            ui::note(&t!("{}: {} left out that isn't a song or was taken down", playlist.name, read.skipped));
        }
        Ok(read.tracks)
    }

    fn agreed(&self, question: &str) -> Result<bool> {
        if self.yes {
            return Ok(true);
        }
        if !ui::interactive() {
            bail!("{}", t!("add --yes to change playlists without being asked, or --dry-run to only look"));
        }
        Ok(Confirm::new(question).with_default(false).prompt()?)
    }

    /// Changing a playlist in place needs more rights than reading it.
    fn may_change(&self, playlist: &Playlist) -> Result<()> {
        if !self.on.removes() {
            bail!("{}", t!("{} doesn't let other apps remove songs", self.on.service()));
        }
        if !playlist.liked && !playlist.owned {
            bail!("{}", t!("this playlist belongs to someone else"));
        }
        Ok(())
    }

    /// Make a playlist, or several if one can't hold all songs.
    async fn make(&self, name: &str, tracks: &[Track]) -> Result<()> {
        let ids = ids(tracks);
        if ids.is_empty() {
            bail!("{}", t!("there are no songs to put in \"{}\"", name));
        }
        let local = tracks.len() - ids.len();
        if local > 0 {
            ui::warn(&t!("{} left out: your own files can't be added by apps", count(local, "song")));
        }
        if self.dry_run {
            ui::done(&t!("{}  {} · not made", bold(name), count(ids.len(), "song")));
            return Ok(());
        }
        let several = ids.len() > self.on.capacity();
        for (i, part) in ids.chunks(self.on.capacity()).enumerate() {
            let name = if several { format!("{name} ({})", i + 1) } else { name.to_string() };
            let live = Live::spinner(&t!("Making {}", bold(&name)));
            let service = self.on.service();
            let id = self.on.create(&name, "", self.public).await?;
            self.store.history.record(service, Change::Created { playlist: id.clone(), name: name.clone() })?;
            let refused = self.add(&id, &name, part).await?;
            drop(live);
            ui::done(&format!("{}  {}", bold(&name), count(part.len() - refused, "song")));
            println!("    {}", dim(&playlist_link(service, &id)));
            if refused > 0 {
                ui::warn(&t!("{} refused by {}", count(refused, "song"), service));
            }
        }
        Ok(())
    }

    /// Returns how many were refused.
    pub async fn add(&self, playlist: &str, name: &str, ids: &[String]) -> Result<usize> {
        let mut refused = 0;
        for batch in ids.chunks(self.on.batch(false)) {
            let bad = self.on.add(playlist, batch).await?;
            refused += bad.len();
            let ids: Vec<String> = batch.iter().filter(|id| !bad.contains(id)).cloned().collect();
            if !ids.is_empty() {
                self.store.history.record(self.on.service(), Change::Added { playlist: playlist.into(), name: name.into(), ids })?;
            }
        }
        Ok(refused)
    }

    pub async fn remove(&self, playlist: &Playlist, ids: &[String]) -> Result<()> {
        for batch in ids.chunks(self.on.batch(playlist.liked)) {
            let change = if playlist.liked {
                self.on.unlike(batch).await?;
                Change::Unliked { ids: batch.to_vec() }
            } else {
                self.on.remove(&playlist.id, batch).await?;
                Change::Removed { playlist: playlist.id.clone(), name: playlist.name.clone(), ids: batch.to_vec() }
            };
            self.store.history.record(self.on.service(), change)?;
        }
        Ok(())
    }

    pub async fn sort(&self, playlist: &Playlist, by: By, descending: bool) -> Result<()> {
        let mut tracks = self.songs(playlist).await?;
        sort(&mut tracks, by, descending);
        self.make(&format!("{} ({by})", playlist.name), &tracks).await
    }

    pub async fn split(&self, playlist: &Playlist, how: Split) -> Result<()> {
        let tracks = self.songs(playlist).await?;
        let sizes = parts(tracks.len(), how);
        if sizes.len() < 2 {
            bail!("{}", t!("it has {}, so there is nothing to split", count(tracks.len(), "song")));
        }
        let mut rest = &tracks[..];
        for (i, size) in sizes.iter().enumerate() {
            let (part, left) = rest.split_at(*size);
            self.make(&format!("{} ({}/{})", playlist.name, i + 1, sizes.len()), part).await?;
            rest = left;
        }
        Ok(())
    }

    pub async fn merge(&self, playlists: &[Playlist], name: &str) -> Result<()> {
        let mut tracks = Vec::new();
        for playlist in playlists {
            tracks.extend(self.songs(playlist).await?);
        }
        let repeats: HashSet<usize> = duplicates(&tracks).into_iter().map(|(_, i)| i).collect();
        let mut i = 0..;
        tracks.retain(|_| !repeats.contains(&i.next().expect("endless")));
        if !repeats.is_empty() {
            ui::note(&t!("{} in more than one place, added once", count(repeats.len(), "song")));
        }
        self.make(name, &tracks).await
    }

    pub async fn dedupe(&self, playlist: &Playlist) -> Result<()> {
        let tracks = self.read(playlist).await?.tracks;
        let found = duplicates(&tracks);
        if found.is_empty() {
            ui::done(&t!("{}  no duplicates", bold(&playlist.name)));
            return Ok(());
        }
        println!("  {}  {}", bold(&playlist.name), count(found.len(), "duplicate"));
        show(found.iter().map(|&(first, again)| {
            let (a, b) = (&tracks[first], &tracks[again]);
            let how = if a.id == b.id { tr("same song").into() } else { t!("also from {}", if a.album.is_empty() { tr("elsewhere") } else { &a.album }) };
            (b, how)
        }));
        if self.dry_run {
            return Ok(());
        }
        self.may_change(playlist)?;
        // Services remove every copy of a song at once, so exact copies go back in once.
        let mut seen = HashSet::new();
        let (mut other, mut twice) = (Vec::new(), Vec::new());
        for (first, again) in &found {
            let id = &tracks[*again].id;
            if !id.is_empty() && seen.insert(id) {
                if tracks[*first].id == *id { twice.push(id.clone()) } else { other.push(id.clone()) }
            }
        }
        if other.is_empty() && twice.is_empty() {
            ui::note(tr("These are your own files, which apps can't remove"));
            return Ok(());
        }
        if !twice.is_empty() {
            ui::note(&t!("{} will move to the end of the playlist", count(twice.len(), "song")));
        }
        if !self.agreed(tr("Remove the duplicates?"))? {
            return Ok(());
        }
        let live = Live::spinner(tr("Removing duplicates"));
        self.remove(playlist, &other).await?;
        let mut lost = 0;
        // In small steps, so that little is missing if it's interrupted halfway.
        for batch in twice.chunks(self.on.batch(false)) {
            self.remove(playlist, batch).await?;
            lost += self.add(&playlist.id, &playlist.name, batch).await?;
        }
        drop(live);
        if lost > 0 {
            ui::warn(&t!("{} could not be put back. `nullconvert undo` tries again", count(lost, "song")));
        }
        ui::done(&t!("{}  {} removed", bold(&playlist.name), count(found.len(), "duplicate")));
        Ok(())
    }

    /// Find songs that can't be played any more, and optionally replace them.
    pub async fn check(&self, playlist: &Playlist, fix: bool) -> Result<()> {
        let live = Live::spinner(&t!("Checking {}", bold(&playlist.name)));
        let read = self.on.checked(playlist).await?;
        drop(live);
        let gone: Vec<&Track> = read.tracks.iter().filter(|t| t.gone).collect();
        if gone.is_empty() && read.skipped == 0 {
            ui::done(&t!("{}  all {} can be played", bold(&playlist.name), count(read.tracks.len(), "song")));
            return Ok(());
        }
        println!("  {}", t!("{}  {} can't be played", bold(&playlist.name), count(gone.len(), "song")));
        if read.skipped > 0 {
            ui::note(&t!("{} more without a song to show: episodes, videos, or songs that were taken down", read.skipped));
        }
        if !fix || gone.is_empty() {
            show(gone.iter().map(|t| (*t, t.album.clone())));
            return Ok(());
        }

        let live = Live::spinner(tr("Looking for the same songs elsewhere"));
        let mut swaps = Vec::new();
        for track in &gone {
            if let Some(new) = self.replacement(track).await? {
                swaps.push((*track, new));
            }
        }
        drop(live);
        let missing: Vec<&&Track> = gone.iter().filter(|t| !swaps.iter().any(|(old, _)| std::ptr::eq(**t, *old))).collect();
        show(missing.iter().map(|t| (**t, tr("no replacement found").into())));
        if swaps.is_empty() {
            return Ok(());
        }
        show(swaps.iter().map(|(old, new)| (*old, if new.album.is_empty() { format!("→ {}", new.label()) } else { t!("→ {}, from {}", new.label(), new.album) })));
        if self.dry_run {
            return Ok(());
        }
        self.may_change(playlist)?;
        ui::note(tr("Replacements go to the end of the playlist"));
        if !self.agreed(tr("Replace them?"))? {
            return Ok(());
        }
        let live = Live::spinner(tr("Replacing"));
        let mut have: HashSet<&str> = read.tracks.iter().filter(|t| !t.gone).map(|t| t.id.as_str()).collect();
        let mut replaced = 0;
        for (old, new) in &swaps {
            // The old one only goes once the new one is in.
            if have.insert(&new.id) {
                let refused = if playlist.liked {
                    let bad = self.on.like(std::slice::from_ref(&new.id)).await?.len();
                    if bad == 0 {
                        self.store.history.record(self.on.service(), Change::Liked { ids: vec![new.id.clone()] })?;
                    }
                    bad
                } else {
                    self.add(&playlist.id, &playlist.name, std::slice::from_ref(&new.id)).await?
                };
                if refused > 0 {
                    ui::warn(&t!("{} was refused, so the old one stays", new.label()));
                    continue;
                }
            }
            self.remove(playlist, std::slice::from_ref(&old.id)).await?;
            replaced += 1;
        }
        drop(live);
        ui::done(&t!("{}  {} replaced", bold(&playlist.name), count(replaced, "song")));
        Ok(())
    }

    async fn replacement(&self, track: &Track) -> Result<Option<Track>> {
        if track.id.is_empty() {
            return Ok(None);
        }
        let mut found = Vec::new();
        if let Some(isrc) = &track.isrc {
            found = self.on.by_isrc(isrc).await?;
        }
        let artist = track.artists.first().map_or("", String::as_str);
        found.extend(self.on.search(&core_title(&track.title), artist).await?);
        let rate = |c: &Track| score(track, c) + if c.isrc.is_some() && c.isrc == track.isrc { 0.5 } else { 0.0 };
        Ok(found
            .into_iter()
            .filter(|c| !c.gone && c.id != track.id && !c.id.is_empty() && rate(c) >= SURE)
            .max_by(|a, b| rate(a).partial_cmp(&rate(b)).unwrap_or(Ordering::Equal)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::history;
    use crate::model::Service;

    fn song(id: &str, title: &str, artist: &str, secs: u64) -> Track {
        Track { id: id.into(), title: title.into(), artists: vec![artist.into()], duration_ms: secs * 1000, ..Track::default() }
    }

    fn order(tracks: &[Track]) -> String {
        tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn sorting() {
        let mut list = [song("1", "Zebra", "Élan", 30), song("2", "apple", "beck", 10), song("3", "Banana", "Elan", 20)];
        for (by, down, want) in [
            (By::Title, false, "2 3 1"),
            (By::Title, true, "1 3 2"),
            (By::Length, false, "2 3 1"),
            (By::Reverse, false, "1 3 2"),
            (By::Reverse, true, "1 3 2"),
        ] {
            sort(&mut list, by, down);
            assert_eq!(order(&list), want);
        }
        sort(&mut list, By::Artist, false);
        assert_eq!(order(&list), "2 1 3");
        sort(&mut list, By::Shuffle, false);
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn finding_duplicates() {
        let mut coded = song("5", "Completely Different Name", "X", 9);
        coded.isrc = Some("GBDUW0000059".into());
        let mut again = song("6", "Name", "Y", 99);
        again.isrc = coded.isrc.clone();
        let list = [
            song("1", "One More Time", "Daft Punk", 320),
            song("2", "One More Time (Remastered)", "Daft Punk", 321),
            song("3", "One More Time (Live)", "Daft Punk", 320), // another recording
            song("4", "One More Time", "Daft Punk", 240),        // a shorter one
            song("1", "One More Time", "Daft Punk", 320),
            coded,
            again,
            song("", "Demo", "Me", 0), // own files without a length
            song("", "Demo", "Me", 0),
        ];
        assert_eq!(duplicates(&list), [(0, 1), (0, 4), (5, 6)]);
    }

    #[test]
    fn splitting() {
        assert_eq!(parts(10, Split::Size(4)), [4, 3, 3]);
        assert_eq!(parts(10, Split::Parts(3)), [4, 3, 3]);
        assert_eq!(parts(2, Split::Parts(5)), [1, 1]);
        assert_eq!(parts(5, Split::Size(5)), [5]);
        assert!(parts(0, Split::Size(5)).is_empty());
    }

    /// One account with playlists; removing takes every copy, like the real ones.
    #[derive(Default)]
    struct Fake {
        lists: Mutex<HashMap<String, Vec<Track>>>,
        shop: Vec<Track>,
        refuses: Option<String>,
    }

    impl Fake {
        fn with(list: &[Track], shop: &[Track]) -> Self {
            let lists = HashMap::from([("p".to_string(), list.to_vec())]);
            Fake { lists: Mutex::new(lists), shop: [list, shop].concat(), refuses: None }
        }
        fn list(&self, id: &str) -> String {
            self.lists.lock().unwrap().get(id).map_or("-".into(), |l| order(l))
        }
    }

    #[async_trait]
    impl Provider for Fake {
        fn service(&self) -> Service {
            Service::Spotify
        }
        fn account(&self) -> &str {
            "me"
        }
        fn capacity(&self) -> usize {
            4
        }
        fn batch(&self, _library: bool) -> usize {
            2
        }
        async fn playlists(&self) -> Result<Vec<Playlist>> {
            Ok(self.lists.lock().unwrap().keys().map(|id| mine(id)).collect())
        }
        async fn tracks(&self, playlist: &Playlist) -> Result<Tracks> {
            Ok(Tracks { tracks: self.lists.lock().unwrap()[&playlist.id].clone(), skipped: 0 })
        }
        async fn search(&self, _title: &str, _artist: &str) -> Result<Vec<Track>> {
            Ok(self.shop.clone())
        }
        async fn create(&self, name: &str, _description: &str, _public: bool) -> Result<String> {
            self.lists.lock().unwrap().insert(name.into(), Vec::new());
            Ok(name.into())
        }
        async fn add(&self, playlist: &str, ids: &[String]) -> Result<Vec<String>> {
            let (bad, good): (Vec<_>, Vec<_>) = ids.iter().cloned().partition(|id| self.refuses.as_ref() == Some(id));
            let songs = good.iter().map(|id| self.shop.iter().find(|t| t.id == *id).unwrap().clone());
            self.lists.lock().unwrap().get_mut(playlist).unwrap().extend(songs);
            Ok(bad)
        }
        async fn remove(&self, playlist: &str, ids: &[String]) -> Result<()> {
            self.lists.lock().unwrap().get_mut(playlist).unwrap().retain(|t| !ids.contains(&t.id));
            Ok(())
        }
        async fn delete(&self, playlist: &str) -> Result<()> {
            self.lists.lock().unwrap().remove(playlist);
            Ok(())
        }
    }

    fn mine(id: &str) -> Playlist {
        Playlist { name: "Mix".into(), owned: true, ..Playlist::with_id(id) }
    }

    fn store() -> Store {
        Store::at(std::env::temp_dir().join(format!("nullconvert-test-tools-{}", rand::random::<u64>()))).unwrap()
    }

    fn tools<'a>(on: &'a Fake, store: &'a Store) -> Tools<'a> {
        Tools { on, store, dry_run: false, yes: true, public: false }
    }

    async fn undo(on: &Fake, store: &Store) {
        let runs = history::runs(&store.dir().join("history"));
        runs[0].undo(on).await.unwrap();
    }

    #[tokio::test]
    async fn dedupe_and_undo() {
        let one = song("1", "One", "A", 100);
        let list = [one.clone(), song("2", "Two", "A", 100), song("9", "One", "A", 101), one.clone(), song("3", "Three", "A", 9), one];
        let (fake, store) = (Fake::with(&list, &[]), store());
        Tools { dry_run: true, ..tools(&fake, &store) }.dedupe(&mine("p")).await.unwrap();
        assert_eq!(fake.list("p"), "1 2 9 1 3 1");
        tools(&fake, &store).dedupe(&mine("p")).await.unwrap();
        assert_eq!(fake.list("p"), "2 3 1");
        undo(&fake, &store).await;
        let mut back: Vec<String> = fake.list("p").split(' ').map(String::from).collect();
        back.sort();
        assert_eq!(back, ["1", "2", "3", "9"]);

        // Never touch what isn't ours.
        let theirs = Playlist { owned: false, ..mine("p") };
        assert!(tools(&Fake::with(&list, &[]), &store).dedupe(&theirs).await.is_err());
        std::fs::remove_dir_all(store.dir()).unwrap();
    }

    #[tokio::test]
    async fn new_playlists_leave_the_original() {
        let list: Vec<Track> = (1..=5).map(|i| song(&i.to_string(), &format!("Song {}", 9 - i), "A", i * 50)).collect();
        let (fake, store) = (Fake::with(&list, &[]), store());
        let t = tools(&fake, &store);
        t.split(&mine("p"), Split::Parts(2)).await.unwrap();
        assert_eq!((fake.list("Mix (1/2)"), fake.list("Mix (2/2)")), ("1 2 3".into(), "4 5".into()));
        // More than fits in one.
        t.sort(&mine("p"), By::Title, false).await.unwrap();
        assert_eq!((fake.list("Mix (by title) (1)"), fake.list("Mix (by title) (2)")), ("5 4 3 2".into(), "1".into()));
        t.merge(&[mine("Mix (2/2)"), mine("Mix (1/2)"), mine("Mix (2/2)")], "All").await.unwrap();
        assert_eq!((fake.list("All (1)"), fake.list("All (2)")), ("4 5 1 2".into(), "3".into()));
        assert_eq!(fake.list("p"), "1 2 3 4 5");
        assert!(t.split(&mine("p"), Split::Size(5)).await.is_err());
        undo(&fake, &store).await;
        assert_eq!(fake.lists.lock().unwrap().len(), 1);
        std::fs::remove_dir_all(store.dir()).unwrap();
    }

    #[tokio::test]
    async fn dead_songs_are_replaced() {
        let gone = |id: &str, title: &str| Track { gone: true, ..song(id, title, "A", 100) };
        let list = [gone("1", "One"), song("2", "Two", "A", 100), gone("3", "Lost"), gone("4", "Four")];
        let shop = [gone("10", "One"), song("11", "One", "A", 101), song("12", "One (Live)", "A", 100), song("41", "Four", "A", 100)];
        let store = store();
        let fake = Fake { refuses: Some("41".into()), ..Fake::with(&list, &shop) };
        tools(&fake, &store).check(&mine("p"), false).await.unwrap();
        assert_eq!(fake.list("p"), "1 2 3 4");
        tools(&fake, &store).check(&mine("p"), true).await.unwrap();
        // A refused replacement leaves the old one in place.
        assert_eq!(fake.list("p"), "2 3 4 11");
        std::fs::remove_dir_all(store.dir()).unwrap();
    }
}
