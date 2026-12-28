//! Playlists as files: export to CSV, JSON or M3U, and read them back in.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::model::{Item, Kind, Playlist, Service, Track, clean, clean_isrc};
use crate::provider::{Provider, Tracks};

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum, Debug)]
pub enum Format {
    Csv,
    Json,
    M3u,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    title: String,
    #[serde(default)]
    artists: Vec<String>,
    #[serde(default)]
    album: String,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    isrc: Option<String>,
    #[serde(default)]
    link: Option<String>,
}

impl Entry {
    fn new(from: Service, t: &Track) -> Self {
        Entry {
            title: t.title.clone(),
            artists: t.artists.clone(),
            album: t.album.clone(),
            duration_ms: t.duration_ms,
            isrc: t.isrc.clone(),
            link: track_link(from, &t.id),
        }
    }

    fn track(self) -> Option<Track> {
        let track = Track {
            title: clean(&self.title),
            artists: self.artists.iter().map(|a| clean(a)).collect(),
            album: clean(&self.album),
            duration_ms: self.duration_ms,
            isrc: clean_isrc(self.isrc.as_deref()),
            ..Track::default()
        };
        (!track.title.is_empty()).then_some(track)
    }
}

/// A whole library in one file.
#[derive(Serialize, Deserialize)]
pub struct Backup {
    /// Version of this format.
    nullconvert_backup: u32,
    service: Service,
    /// Unix seconds.
    made: u64,
    playlists: Vec<Document>,
    liked: Vec<Entry>,
    albums: Vec<Item>,
    artists: Vec<Item>,
}

impl Backup {
    pub fn new(service: Service, made: u64) -> Self {
        Backup { nullconvert_backup: 1, service, made, playlists: vec![], liked: vec![], albums: vec![], artists: vec![] }
    }

    pub fn put(&mut self, playlist: &Playlist, tracks: &[Track]) {
        let tracks: Vec<Entry> = tracks.iter().map(|t| Entry::new(self.service, t)).collect();
        if playlist.liked {
            self.liked = tracks;
            return;
        }
        self.playlists.push(Document {
            id: Some(playlist.id.clone()),
            followed: !playlist.owned,
            name: playlist.name.clone(),
            description: playlist.description.clone(),
            tracks,
        });
    }

    pub fn put_items(&mut self, kind: Kind, items: Vec<Item>) {
        match kind {
            Kind::Album => self.albums = items,
            Kind::Artist => self.artists = items,
        }
    }

    /// Existing files are never touched.
    pub fn write(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("could not create {}", path.display()))?;
        file.write_all(&bytes).with_context(|| format!("could not write {}", path.display()))
    }
}

#[derive(Serialize, Deserialize)]
struct Document {
    /// On its own service; only in backups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    followed: bool,
    name: String,
    #[serde(default)]
    description: String,
    tracks: Vec<Entry>,
}

pub fn track_link(service: Service, id: &str) -> Option<String> {
    if id.is_empty() {
        return None;
    }
    match service {
        Service::Spotify => Some(format!("https://open.spotify.com/track/{id}")),
        Service::Deezer => Some(format!("https://www.deezer.com/track/{id}")),
        Service::Youtube => Some(format!("https://music.youtube.com/watch?v={id}")),
        Service::Tidal => Some(format!("https://tidal.com/browse/track/{id}")),
        // Songs from the user's own files have ids that lead nowhere.
        Service::Apple => id.bytes().all(|b| b.is_ascii_digit()).then(|| format!("https://music.apple.com/song/{id}")),
        Service::Listenbrainz => Some(format!("https://musicbrainz.org/recording/{id}")),
        Service::File => None,
    }
}

/// The other way around: the id in a link to a song.
pub fn track_id(service: Service, text: &str) -> Option<String> {
    let url = reqwest::Url::parse(text.trim()).ok().filter(|u| matches!(u.scheme(), "https" | "http"))?;
    let host = url.host_str()?;
    let after = |word: &str| {
        let mut parts = url.path_segments()?;
        parts.find(|p| *p == word)?;
        parts.next().map(String::from)
    };
    let digits = |id: &String| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    let query = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    match (service, host) {
        (Service::Spotify, "open.spotify.com") => {
            after("track").filter(|id| id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        }
        (Service::Deezer, "www.deezer.com" | "deezer.com") => after("track").filter(digits),
        (Service::Tidal, "tidal.com" | "www.tidal.com" | "listen.tidal.com") => after("track").filter(digits),
        (Service::Youtube, "music.youtube.com" | "www.youtube.com" | "youtube.com") => query("v"),
        (Service::Youtube, "youtu.be") => url.path_segments()?.next().map(String::from),
        (Service::Listenbrainz, "musicbrainz.org" | "listenbrainz.org") => {
            after("recording").or_else(|| after("track")).filter(|id| crate::listenbrainz::is_id(id))
        }
        // An album page with a song selected, or the page of a song.
        (Service::Apple, "music.apple.com") => {
            query("i").or_else(|| url.path_segments()?.next_back().map(String::from)).filter(digits)
        }
        _ => None,
    }
    .filter(|id| service != Service::Youtube || (id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))))
}

/// Write one playlist to a new file in `dir`. Existing files are never touched.
pub fn export(dir: &Path, format: Format, from: Service, playlist: &Playlist, tracks: &[Track]) -> Result<PathBuf> {
    let content = match format {
        Format::Csv => to_csv(from, playlist, tracks)?,
        Format::Json => {
            let document = Document {
                id: None,
                followed: false,
                name: playlist.name.clone(),
                description: playlist.description.clone(),
                tracks: tracks.iter().map(|t| Entry::new(from, t)).collect(),
            };
            serde_json::to_vec_pretty(&document)?
        }
        Format::M3u => to_m3u(from, playlist, tracks).into_bytes(),
    };
    let extension = match format {
        Format::Csv => "csv",
        Format::Json => "json",
        Format::M3u => "m3u8",
    };
    write_new(dir, &playlist.name, extension, &content)
}

/// Make a new file in `dir`, with a number behind the name if it's taken.
pub fn write_new(dir: &Path, name: &str, extension: &str, content: &[u8]) -> Result<PathBuf> {
    fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let name = file_name(name);
    for n in 1..1000 {
        let suffix = if n == 1 { String::new() } else { format!(" ({n})") };
        let path = dir.join(format!("{name}{suffix}.{extension}"));
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(content).with_context(|| format!("could not write {}", path.display()))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("could not create {}", path.display())),
        }
    }
    bail!("there are already a thousand files called {name}")
}

/// A name every operating system accepts.
fn file_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
        .take(100)
        .collect();
    let safe = safe.trim().trim_matches('.').trim();
    let stem = safe.split('.').next().unwrap_or_default().trim().to_ascii_uppercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit());
    if safe.is_empty() {
        "playlist".into()
    } else if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT") {
        format!("_{safe}")
    } else {
        safe.into()
    }
}

const FORMULA: [char; 8] = ['=', '+', '-', '@', '＝', '＋', '－', '＠'];

/// Names come from other people. A leading quote keeps spreadsheets from running
/// one that looks like a formula. Excel splits on semicolons in many countries, so
/// those go too: otherwise the rest of a name could become a cell of its own.
pub fn safe_cell(text: &str) -> String {
    let text = text.replace([';', '\t', '\r', '\n'], ",");
    if text.trim_start().starts_with(FORMULA) { format!("'{text}") } else { text }
}

/// Write rows as CSV. The mark at the start makes Excel read accents correctly.
pub fn csv_bytes(header: &[&str], rows: impl Iterator<Item = Vec<String>>) -> Result<Vec<u8>> {
    let mut writer = csv::Writer::from_writer("\u{feff}".as_bytes().to_vec());
    writer.write_record(header)?;
    for row in rows {
        writer.write_record(row.iter().map(|c| safe_cell(c)))?;
    }
    writer.into_inner().map_err(|e| anyhow::anyhow!("{e}"))
}

fn to_csv(from: Service, playlist: &Playlist, tracks: &[Track]) -> Result<Vec<u8>> {
    let rows = tracks.iter().map(|t| {
        vec![
            playlist.name.clone(),
            t.title.clone(),
            t.artists.join(", "),
            t.album.clone(),
            t.duration_ms.to_string(),
            t.isrc.clone().unwrap_or_default(),
            track_link(from, &t.id).unwrap_or_default(),
        ]
    });
    csv_bytes(&["playlist", "title", "artist", "album", "duration_ms", "isrc", "link"], rows)
}

fn to_m3u(from: Service, playlist: &Playlist, tracks: &[Track]) -> String {
    let mut out = format!("#EXTM3U\n#PLAYLIST:{}\n", playlist.name);
    for t in tracks {
        // A name on the location line could pass for a path on someone's network.
        let link = track_link(from, &t.id).unwrap_or_else(|| format!("{}.mp3", file_name(&t.label())));
        out.push_str(&format!("#EXTINF:{},{} - {}\n{link}\n", t.duration_ms / 1000, t.artists.join(", "), t.title));
    }
    out
}

/// Files acting as a music service that can only be read.
#[derive(Default)]
pub struct Files {
    playlists: Vec<(Playlist, Vec<Track>)>,
    liked: Vec<Track>,
    albums: Vec<Item>,
    artists: Vec<Item>,
}

impl Files {
    /// Read a backup. Also returns the service it was made of, and when.
    pub fn restore(path: &Path) -> Result<(Self, Service, u64)> {
        let bytes = fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
        let backup: Backup = serde_json::from_slice(&bytes).context("that isn't a backup made by nullconvert")?;
        if backup.nullconvert_backup != 1 {
            bail!("this backup was made by a newer version. Run `nullconvert update`");
        }
        let service = backup.service;
        let tidy = |items: Vec<Item>| -> Vec<Item> {
            let fix = |i: Item| Item { name: clean(&i.name), artists: i.artists.iter().map(|a| clean(a)).collect(), ..i };
            items.into_iter().map(fix).filter(|i| !i.name.is_empty()).collect()
        };
        let mut files = Files {
            playlists: Vec::new(),
            liked: backup.liked.into_iter().filter_map(Entry::track).collect(),
            albums: tidy(backup.albums),
            artists: tidy(backup.artists),
        };
        for mut document in backup.playlists {
            // The same for every backup, so a newer one updates the playlists restored before.
            let id = format!("backup#{}#{}", service.slug(), document.id.take().unwrap_or_else(|| document.name.clone()));
            let owned = !document.followed;
            let (name, description, tracks) = from_document(document);
            let playlist = Playlist { name, description, count: tracks.len(), owned, ..Playlist::with_id(&id) };
            files.playlists.push((playlist, tracks));
        }
        Ok((files, service, backup.made))
    }

    pub fn open(paths: &[PathBuf]) -> Result<Self> {
        let mut playlists: Vec<(Playlist, Vec<Track>)> = Vec::new();
        for path in paths {
            let found = read(path).with_context(|| format!("could not read {}", path.display()))?;
            if found.iter().all(|(_, _, tracks)| tracks.is_empty()) {
                bail!("found no songs in {}", path.display());
            }
            // The same file gives the same id, so importing it again updates the playlist.
            let place = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            for (name, description, tracks) in found.into_iter().filter(|f| !f.2.is_empty()) {
                let playlist = Playlist {
                    id: format!("{}#{name}", place.display()),
                    name,
                    description,
                    count: tracks.len(),
                    ..Playlist::with_id("")
                };
                playlists.push((playlist, tracks));
            }
        }
        Ok(Files { playlists, ..Files::default() })
    }
}

type Found = (String, String, Vec<Track>);

fn read(path: &Path) -> Result<Vec<Found>> {
    let bytes = fs::read(path)?;
    let text = decode(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    let stem = clean(&path.file_stem().unwrap_or_default().to_string_lossy());
    let kind = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    match kind.as_str() {
        "json" => {
            let documents = match serde_json::from_str::<Document>(text) {
                Ok(one) => vec![one],
                Err(_) => serde_json::from_str::<Vec<Document>>(text)
                    .context("expected {\"name\": ..., \"tracks\": [{\"title\": ..., \"artists\": [...]}]}")?,
            };
            Ok(documents.into_iter().map(from_document).collect())
        }
        "csv" | "tsv" => from_csv(text, &stem),
        "m3u" | "m3u8" => Ok(vec![from_m3u(text, &stem)]),
        // Exported by the Music app of Apple.
        "txt" if text.lines().next().is_some_and(|l| l.split('\t').count() > 3) => from_csv(text, &stem),
        "txt" => Ok(vec![(stem, String::new(), text.lines().filter_map(from_line).collect())]),
        _ => bail!("can't read .{kind} files. Use CSV, JSON, M3U or TXT"),
    }
}

/// Text in UTF-8, or in the UTF-16 that Apple and some Windows programs write.
fn decode(bytes: &[u8]) -> String {
    let units = |of: fn([u8; 2]) -> u16| -> Vec<u16> { bytes[2..].as_chunks().0.iter().map(|c| of(*c)).collect() };
    match bytes {
        [0xff, 0xfe, ..] => String::from_utf16_lossy(&units(u16::from_le_bytes)),
        [0xfe, 0xff, ..] => String::from_utf16_lossy(&units(u16::from_be_bytes)),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn from_document(d: Document) -> Found {
    let tracks = d.tracks.into_iter().filter_map(Entry::track).collect();
    (clean(&d.name), clean(&d.description), tracks)
}

/// "Artist - Title", the way people write lists.
fn from_line(line: &str) -> Option<Track> {
    let line = clean(line);
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (artist, title) = [" - ", " – ", " — "].iter().find_map(|dash| line.split_once(dash)).unwrap_or(("", &line));
    let artists = if artist.is_empty() { vec![] } else { vec![artist.trim().to_string()] };
    Some(Track { title: title.trim().into(), artists, ..Track::default() })
}

fn from_m3u(text: &str, stem: &str) -> Found {
    let mut name = stem.to_string();
    let mut tracks = Vec::new();
    let mut described = false;
    for line in text.lines().map(str::trim) {
        if let Some(title) = line.strip_prefix("#PLAYLIST:") {
            name = clean(title);
        } else if let Some(info) = line.strip_prefix("#EXTINF:") {
            let (seconds, label) = info.split_once(',').unwrap_or(("", info));
            if let Some(mut track) = from_line(label) {
                let seconds = seconds.split(' ').next().unwrap_or_default();
                track.duration_ms = seconds.parse::<u64>().unwrap_or(0) * 1000;
                tracks.push(track);
                described = true;
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            // Without a description, the file name is the best there is.
            if !std::mem::take(&mut described) && !line.contains("://") {
                let file = line.rsplit(['/', '\\']).next().unwrap_or(line);
                tracks.extend(from_line(file.rsplit_once('.').map_or(file, |(name, _)| name)));
            }
        }
    }
    (name, String::new(), tracks)
}

/// Milliseconds in "295" or "4:55".
fn time(text: &str) -> u64 {
    text.split(':').try_fold(0u64, |total, part| Some(total * 60 + part.trim().parse::<u64>().ok()?)).unwrap_or(0).min(86_400) * 1000
}

/// Our own CSV files, and those of the well-known export sites.
fn from_csv(text: &str, stem: &str) -> Result<Vec<Found>> {
    let head = text.lines().next().unwrap_or_default();
    let delimiter = *b",;\t".iter().max_by_key(|d| head.bytes().filter(|b| b == *d).count()).expect("three options");
    let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).flexible(true).from_reader(text.as_bytes());
    let header: Vec<String> = reader
        .headers()?
        .iter()
        .map(|h| h.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase())
        .collect();
    let column = |names: &[&str]| names.iter().find_map(|n| header.iter().position(|h| h == n));
    let title = column(&["title", "trackname", "track", "name", "song", "songname", "tracktitle"])
        .context("there is no column called title or track name")?;
    let artist = column(&["artist", "artists", "artistnames", "artistname", "trackartist", "creator"]);
    let album = column(&["album", "albumname", "albumtitle"]);
    let isrc = column(&["isrc", "trackisrc"]);
    let millis = column(&["durationms", "trackdurationms"]);
    let seconds = column(&["time", "duration", "seconds", "length"]);
    let playlist = column(&["playlist", "playlistname"]);

    let mut found: Vec<Found> = Vec::new();
    for row in reader.records() {
        let row = row?;
        let cell = |i: Option<usize>| {
            let text = clean(i.and_then(|i| row.get(i)).unwrap_or_default());
            // Undo the protection against formulas.
            match text.strip_prefix('\'') {
                Some(rest) if rest.trim_start().starts_with(FORMULA) => rest.to_string(),
                _ => text,
            }
        };
        let track = Track {
            id: String::new(),
            title: cell(Some(title)),
            artists: cell(artist).split([',', ';']).map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect(),
            album: cell(album),
            duration_ms: cell(millis).parse().ok().unwrap_or_else(|| time(&cell(seconds))),
            isrc: clean_isrc(Some(&cell(isrc))),
            ..Track::default()
        };
        if track.title.is_empty() {
            continue;
        }
        let name = Some(cell(playlist)).filter(|n| !n.is_empty()).unwrap_or_else(|| stem.to_string());
        match found.iter_mut().find(|(n, _, _)| *n == name) {
            Some((_, _, tracks)) => tracks.push(track),
            None => found.push((name, String::new(), vec![track])),
        }
    }
    Ok(found)
}

#[async_trait]
impl Provider for Files {
    fn service(&self) -> Service {
        Service::File
    }

    fn account(&self) -> &str {
        "files"
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        Ok(self.playlists.iter().map(|(p, _)| p.clone()).collect())
    }

    fn has(&self, kind: Kind) -> bool {
        match kind {
            Kind::Album => !self.albums.is_empty(),
            Kind::Artist => !self.artists.is_empty(),
        }
    }

    async fn library(&self, kind: Kind) -> Result<Vec<Item>> {
        Ok(match kind {
            Kind::Album => self.albums.clone(),
            Kind::Artist => self.artists.clone(),
        })
    }

    async fn tracks(&self, playlist: &Playlist) -> Result<Tracks> {
        if playlist.liked {
            return Ok(Tracks { tracks: self.liked.clone(), skipped: 0 });
        }
        let (_, tracks) = self.playlists.iter().find(|(p, _)| p.id == playlist.id).context("no such playlist")?;
        Ok(Tracks { tracks: tracks.clone(), skipped: 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Playlist, Vec<Track>) {
        let playlist = Playlist { name: "Mix: 1/2".into(), ..Playlist::with_id("p") };
        let track = |id: &str, title: &str, artists: &[&str], isrc: Option<&str>| Track {
            id: id.into(),
            title: title.into(),
            artists: artists.iter().map(|a| a.to_string()).collect(),
            album: "Álbum \"x\"".into(),
            duration_ms: 61_000,
            isrc: isrc.map(String::from),
            ..Track::default()
        };
        let tracks = vec![
            track("1", "=Formula", &["A", "B"], Some("GBDUW0000059")),
            track("2", "Titi, Me Preguntó", &["Bad Bunny"], None),
        ];
        (playlist, tracks)
    }

    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!("nullconvert-test-files-{}", rand::random::<u64>()))
    }

    #[tokio::test]
    async fn every_format_survives_the_round_trip() {
        let dir = scratch();
        let (playlist, tracks) = sample();
        for format in [Format::Csv, Format::Json, Format::M3u] {
            let path = export(&dir, format, Service::Spotify, &playlist, &tracks).unwrap();
            assert!(path.file_name().unwrap().to_str().unwrap().starts_with("Mix_ 1_2."));
            let files = Files::open(&[path]).unwrap();
            let back = files.playlists().await.unwrap();
            assert_eq!(back[0].name, "Mix: 1/2");
            let read = files.tracks(&back[0]).await.unwrap().tracks;
            assert_eq!(read.len(), 2, "{format:?}");
            assert_eq!(read[0].title, "=Formula");
            assert_eq!(read[1].title, "Titi, Me Preguntó");
            assert_eq!(read[0].duration_ms, 61_000);
            if format != Format::M3u {
                assert_eq!(read[0].artists, ["A", "B"]);
                assert_eq!(read[0].isrc.as_deref(), Some("GBDUW0000059"));
                assert_eq!(read[0].album, "Álbum \"x\"");
            }
        }
        // A second export doesn't replace the first.
        let again = export(&dir, Format::Csv, Service::Spotify, &playlist, &tracks).unwrap();
        assert!(again.ends_with("Mix_ 1_2 (2).csv"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn links_to_songs() {
        for (service, id) in [
            (Service::Spotify, "4cOdK2wGLETKBW3PvgPWqT"),
            (Service::Deezer, "3135556"),
            (Service::Youtube, "dQw4w9WgXcQ"),
            (Service::Tidal, "1234"),
            (Service::Apple, "1440833098"),
            (Service::Listenbrainz, "60fa767a-d85d-4991-82bc-4294e0b11ae7"),
        ] {
            assert_eq!(track_id(service, &track_link(service, id).unwrap()).as_deref(), Some(id));
        }
        let is = |service, link| track_id(service, link);
        assert_eq!(is(Service::Apple, "https://music.apple.com/nl/album/x/1440833081?i=1440833098").as_deref(), Some("1440833098"));
        assert_eq!(is(Service::Deezer, "https://www.deezer.com/en/track/5?utm=x").as_deref(), Some("5"));
        assert_eq!(is(Service::Deezer, "https://www.deezer.com/en/album/5"), None);
        assert_eq!(is(Service::Spotify, "https://evil.example/track/4cOdK2wGLETKBW3PvgPWqT"), None);
        assert_eq!(is(Service::Spotify, "Song"), None);
    }

    #[tokio::test]
    async fn backups_hold_everything() {
        let dir = scratch();
        fs::create_dir_all(&dir).unwrap();
        let (playlist, tracks) = sample();
        let mut backup = Backup::new(Service::Spotify, 5);
        backup.put(&playlist, &tracks);
        backup.put(&Playlist { owned: false, ..Playlist::with_id("q") }, &tracks);
        backup.put(&Playlist::liked(), &tracks[..1]);
        let album = Item { id: "a".into(), name: "Album".into(), upc: Some("1".into()), size: 3, ..Item::default() };
        backup.put_items(Kind::Album, vec![album]);
        let path = dir.join("b.json");
        backup.write(&path).unwrap();
        assert!(backup.write(&path).is_err());

        let (files, service, made) = Files::restore(&path).unwrap();
        assert_eq!((service, made), (Service::Spotify, 5));
        let back = files.playlists().await.unwrap();
        assert_eq!((back[0].id.as_str(), back[0].owned, back[1].owned), ("backup#spotify#p", true, false));
        assert_eq!(files.tracks(&back[0]).await.unwrap().tracks.len(), 2);
        assert_eq!(files.tracks(&Playlist::liked()).await.unwrap().tracks[0].isrc.as_deref(), Some("GBDUW0000059"));
        assert_eq!(files.library(Kind::Album).await.unwrap()[0].upc.as_deref(), Some("1"));
        assert!(files.has(Kind::Album) && !files.has(Kind::Artist));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn other_peoples_csv() {
        let exportify = "\"Track Name\",\"Artist Name(s)\",\"Track Duration (ms)\",ISRC\nOne,\"U2;Mary\",276000,x\n";
        let found = from_csv(exportify, "list").unwrap();
        assert_eq!((found[0].0.as_str(), found[0].2[0].artists.len(), found[0].2[0].duration_ms), ("list", 2, 276_000));
        let dutch = "Playlist name;Track name;Artist name\nA;One;U2\nB;Two;U2\nA;Three;U2\n";
        let found = from_csv(dutch, "list").unwrap();
        assert_eq!(found.iter().map(|f| (f.0.as_str(), f.2.len())).collect::<Vec<_>>(), [("A", 2), ("B", 1)]);
        assert!(from_csv("a,b\n1,2\n", "x").is_err());
    }

    #[test]
    fn plain_lists() {
        let (name, _, tracks) = from_m3u("C:\\Music\\Queen - Innuendo.mp3\n/m/Song.flac\nhttps://x.y/1\n", "old");
        assert_eq!((name.as_str(), tracks.len()), ("old", 2));
        assert_eq!((tracks[0].title.as_str(), tracks[0].artists[0].as_str()), ("Innuendo", "Queen"));
        assert_eq!(from_line("Just a title").unwrap().artists.len(), 0);
    }

    #[test]
    fn list_from_the_music_app() {
        let dir = scratch();
        fs::create_dir_all(&dir).unwrap();
        let text = "Name\tArtist\tComposer\tAlbum\tTime\r\n\"Hello\" Song\tAdèle\t\t25\t295\r\nTwo\tBo\t\t\t61\r\n";
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        let path = dir.join("Favourites.txt");
        fs::write(&path, bytes).unwrap();
        let found = read(&path).unwrap();
        assert_eq!((found[0].0.as_str(), found[0].2.len()), ("Favourites", 2));
        let song = &found[0].2[0];
        assert_eq!((song.artists[0].as_str(), song.album.as_str(), song.duration_ms), ("Adèle", "25", 295_000));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cells_are_inert() {
        assert_eq!(safe_cell("=HYPERLINK(1)"), "'=HYPERLINK(1)");
        assert_eq!(safe_cell(" @cmd"), "' @cmd");
        assert_eq!(safe_cell("x;=1+1;y"), "x,=1+1,y");
    }

    #[test]
    fn file_names() {
        assert_eq!(file_name("../../etc"), "_.._etc");
        assert_eq!(file_name("CON"), "_CON");
        assert_eq!(file_name("com1.mix"), "_com1.mix");
        assert_eq!(file_name("..."), "playlist");
        assert_eq!(file_name("Café ♥"), "Café ♥");
    }
}
