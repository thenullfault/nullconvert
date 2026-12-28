//! What's in a library: artists, decades, overlap between playlists and services.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::dates::year_of;
use crate::history::count;
use crate::lang::tr;
use crate::matcher::normalize;
use crate::model::{Service, Track};
use crate::ui::{self, bold, brand, dim};

pub struct List {
    pub service: Service,
    pub name: String,
    pub tracks: Vec<Track>,
}

#[derive(Default)]
pub struct Stats {
    /// Every song counts once from here on, also when it's in several lists.
    pub songs: usize,
    pub lists: usize,
    pub ms: u64,
    pub artists: Vec<(String, usize)>,
    /// How many different ones.
    pub artist_count: usize,
    /// Songs by the first year of the decade they came out.
    pub decades: BTreeMap<u16, usize>,
    /// Songs by the year they were added.
    pub added: BTreeMap<u16, usize>,
    pub longest: Option<Track>,
    pub shortest: Option<Track>,
    /// Lists that share songs: names, how many, and the share of the smaller list in percent.
    pub overlaps: Vec<(String, String, usize, usize)>,
}

/// Give every song a number; the same song has the same number everywhere.
fn number(lists: &[List]) -> Vec<Vec<usize>> {
    let mut known: HashMap<String, usize> = HashMap::new();
    let mut next = 0;
    let mut numbers = Vec::new();
    for list in lists {
        numbers.push(
            list.tracks
                .iter()
                .map(|t| {
                    let artist = t.artists.first().map_or("", String::as_str);
                    let mut keys = vec![format!("name:{}\0{}", normalize(artist), normalize(&t.title))];
                    if !t.id.is_empty() {
                        keys.push(format!("{}:{}", list.service.slug(), t.id));
                    }
                    keys.extend(t.isrc.iter().map(|i| format!("isrc:{i}")));
                    let n = keys.iter().find_map(|k| known.get(k).copied()).unwrap_or_else(|| {
                        next += 1;
                        next
                    });
                    for key in keys {
                        known.entry(key).or_insert(n);
                    }
                    n
                })
                .collect(),
        );
    }
    numbers
}

pub fn of(lists: &[List]) -> Stats {
    let numbers = number(lists);
    let mut stats = Stats { lists: lists.len(), ..Stats::default() };
    let mut artists: HashMap<String, (String, usize)> = HashMap::new();
    let mut seen = HashSet::new();
    for (track, n) in lists.iter().zip(&numbers).flat_map(|(l, ns)| l.tracks.iter().zip(ns)) {
        if !seen.insert(*n) {
            continue;
        }
        stats.songs += 1;
        stats.ms += track.duration_ms;
        if let Some(name) = track.artists.first().filter(|a| !a.is_empty()) {
            artists.entry(normalize(name)).or_insert_with(|| (name.clone(), 0)).1 += 1;
        }
        if let Some(year) = track.year {
            *stats.decades.entry(year / 10 * 10).or_default() += 1;
        }
        if let Some(added) = track.added {
            *stats.added.entry(year_of(added)).or_default() += 1;
        }
        if track.duration_ms > 0 {
            if stats.longest.as_ref().is_none_or(|l| track.duration_ms > l.duration_ms) {
                stats.longest = Some(track.clone());
            }
            if stats.shortest.as_ref().is_none_or(|s| track.duration_ms < s.duration_ms) {
                stats.shortest = Some(track.clone());
            }
        }
    }
    stats.artist_count = artists.len();
    stats.artists = artists.into_values().collect();
    stats.artists.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let sets: Vec<HashSet<usize>> = numbers.into_iter().map(HashSet::from_iter).collect();
    for (i, a) in sets.iter().enumerate() {
        for (j, b) in sets.iter().enumerate().skip(i + 1) {
            let shared = a.intersection(b).count();
            if shared > 0 {
                stats.overlaps.push((lists[i].name.clone(), lists[j].name.clone(), shared, shared * 100 / a.len().min(b.len())));
            }
        }
    }
    stats.overlaps.sort_by_key(|o| std::cmp::Reverse((o.2, o.3)));
    stats
}

/// How the services compare: songs on each, and how many of those are nowhere else.
pub fn compare(lists: &[List]) -> (usize, Vec<(Service, usize, usize)>) {
    let mut on: HashMap<usize, HashSet<Service>> = HashMap::new();
    for (list, numbers) in lists.iter().zip(number(lists)) {
        for n in numbers {
            on.entry(n).or_default().insert(list.service);
        }
    }
    let services: HashSet<Service> = lists.iter().map(|l| l.service).collect();
    let everywhere = on.values().filter(|s| s.len() == services.len()).count();
    let rows = Service::ALL
        .into_iter()
        .filter(|s| services.contains(s))
        .map(|s| {
            let here = on.values().filter(|o| o.contains(&s));
            (s, here.clone().count(), here.filter(|o| o.len() == 1).count())
        })
        .collect();
    (everywhere, rows)
}

fn hours(ms: u64) -> String {
    let minutes = ms / 60_000;
    if minutes >= 60 { t!("{} h {} min", minutes / 60, minutes % 60) } else { t!("{} min", minutes) }
}

const SHOWN: usize = 10;

impl Stats {
    pub fn print(&self, service: Service) {
        let color = service.color();
        println!();
        println!(
            "  {}  {}",
            bold(&count(self.songs, "song")),
            dim(&format!("{} · {} · {}", hours(self.ms), count(self.artist_count, "artist"), count(self.lists, "playlist")))
        );
        let top: Vec<_> = self.artists.iter().take(SHOWN).map(|(a, n)| (a.clone(), *n)).collect();
        ui::chart(tr("Most songs by"), &top, color);
        let by_year = |m: &BTreeMap<u16, usize>| m.iter().map(|(y, n)| (y.to_string(), *n)).collect::<Vec<_>>();
        let decades: Vec<_> = self.decades.iter().map(|(y, n)| (format!("{y}s"), *n)).collect();
        ui::chart(tr("Released in"), &decades, color);
        ui::chart(tr("Added in"), &by_year(&self.added), color);
        if !self.overlaps.is_empty() {
            println!("\n  {}", bold(tr("Playlists that share songs")));
            for (a, b, shared, percent) in self.overlaps.iter().take(5) {
                println!("   {a} {} {b}  {}", dim("+"), dim(&format!("{} ({percent}%)", count(*shared, "song"))));
            }
        }
        if let (Some(long), Some(short)) = (&self.longest, &self.shortest) {
            println!();
            println!("  {} {} {}", dim(tr("Longest")), long.label(), dim(&long.length()));
            println!("  {} {} {}", dim(tr("Shortest")), short.label(), dim(&short.length()));
        }
        println!();
    }
}

pub fn print_comparison(lists: &[List]) {
    let (everywhere, rows) = compare(lists);
    println!();
    for (service, songs, alone) in rows {
        println!("  {}  {}  {}", brand(service), count(songs, "song"), dim(&t!("{} only there", alone)));
    }
    println!("\n  {}\n", t!("{} on all of them", bold(&count(everywhere, "song"))));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, title: &str, artist: &str, year: u16, isrc: Option<&str>) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: vec![artist.into()],
            duration_ms: 60_000 * id.len() as u64,
            isrc: isrc.map(String::from),
            year: Some(year),
            ..Track::default()
        }
    }

    fn list(service: Service, name: &str, tracks: Vec<Track>) -> List {
        List { service, name: name.into(), tracks }
    }

    #[test]
    fn counts_every_song_once() {
        let lists = [
            list(Service::Spotify, "A", vec![song("1", "One", "Björk", 1997, None), song("22", "Two", "Queen", 1975, None)]),
            list(Service::Spotify, "B", vec![song("1", "One", "Björk", 1997, None), song("333", "Three", "Bjork", 1995, None)]),
        ];
        let stats = of(&lists);
        assert_eq!((stats.songs, stats.artist_count, stats.ms), (3, 2, 360_000));
        assert_eq!(stats.artists[0], ("Björk".into(), 2));
        assert_eq!(stats.decades, BTreeMap::from([(1970, 1), (1990, 2)]));
        assert_eq!(stats.overlaps, [("A".into(), "B".into(), 1, 50)]);
        assert_eq!(stats.longest.unwrap().id, "333");
    }

    #[test]
    fn compares_services() {
        let lists = [
            list(Service::Spotify, "A", vec![song("1", "One", "X", 2000, Some("AAAA00000001")), song("2", "Two", "X", 2000, None)]),
            // The same recordings: one by its code, one by name. The ids mean something else there.
            list(Service::Deezer, "A", vec![song("2", "One (Remastered)", "X", 2000, Some("AAAA00000001")), song("9", "TWO", "x", 2000, None), song("1", "Other", "X", 2000, None)]),
        ];
        let (everywhere, rows) = compare(&lists);
        assert_eq!(everywhere, 2);
        assert_eq!(rows, [(Service::Spotify, 2, 0), (Service::Deezer, 3, 1)]);
    }

    #[test]
    fn nothing_at_all() {
        assert_eq!(of(&[]).songs, 0);
        assert!(of(&[list(Service::Spotify, "A", vec![])]).overlaps.is_empty());
    }
}
