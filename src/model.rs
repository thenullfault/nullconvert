use std::fmt;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Service {
    Spotify,
    Deezer,
    /// YouTube Music.
    Youtube,
    Tidal,
    /// Apple Music.
    Apple,
    Listenbrainz,
    /// Playlists in files on this computer.
    #[value(skip)]
    File,
}

/// Things in a library besides songs and playlists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Album,
    Artist,
}

/// A saved album or followed artist.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    pub id: String,
    /// Album title or artist name.
    pub name: String,
    /// Of an album.
    pub artists: Vec<String>,
    /// The barcode that identifies a release.
    pub upc: Option<String>,
    /// Number of tracks, 0 when unknown.
    pub size: usize,
}

impl Service {
    /// The ones to choose from.
    pub const ALL: [Service; 6] =
        [Service::Spotify, Service::Deezer, Service::Youtube, Service::Tidal, Service::Apple, Service::Listenbrainz];

    pub fn slug(self) -> &'static str {
        match self {
            Service::Spotify => "spotify",
            Service::Deezer => "deezer",
            Service::Youtube => "youtube",
            Service::Tidal => "tidal",
            Service::Apple => "apple",
            Service::Listenbrainz => "listenbrainz",
            Service::File => "file",
        }
    }

    /// Brand colour, used for gradients.
    pub fn color(self) -> (u8, u8, u8) {
        match self {
            Service::Spotify => (30, 215, 96),
            Service::Deezer => (162, 56, 255),
            Service::Youtube => (255, 48, 64),
            Service::Tidal => (96, 220, 232),
            Service::Apple => (252, 92, 140),
            Service::Listenbrainz => (235, 116, 59),
            Service::File => (255, 190, 92),
        }
    }
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Service::Spotify => "Spotify",
            Service::Deezer => "Deezer",
            Service::Youtube => "YouTube Music",
            Service::Tidal => "Tidal",
            Service::Apple => "Apple Music",
            Service::Listenbrainz => "ListenBrainz",
            Service::File => "File",
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Track {
    /// Id on its own service. Empty for local files, which only have tags.
    pub id: String,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    /// 0 when unknown.
    pub duration_ms: u64,
    pub isrc: Option<String>,
    /// When it was added to the list it was read from, in unix seconds.
    pub added: Option<u64>,
    /// When it came out.
    pub year: Option<u16>,
    /// Listed, but the service says it can't be played any more.
    pub gone: bool,
}

impl Track {
    pub fn label(&self) -> String {
        match self.artists.first() {
            Some(artist) => format!("{artist} – {}", self.title),
            None => self.title.clone(),
        }
    }

    pub fn length(&self) -> String {
        let s = self.duration_ms / 1000;
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[derive(Clone, Debug)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub description: String,
    pub count: usize,
    pub owned: bool,
    /// The account's liked songs rather than a real playlist.
    pub liked: bool,
    /// Address of the cover image.
    pub cover: Option<String>,
}

impl Playlist {
    pub fn liked() -> Self {
        Playlist { name: crate::lang::tr("Liked songs").into(), liked: true, ..Playlist::with_id("liked") }
    }

    /// Just enough to ask a service for its tracks.
    pub fn with_id(id: &str) -> Self {
        Playlist {
            id: id.into(),
            name: String::new(),
            description: String::new(),
            count: 0,
            owned: true,
            liked: false,
            cover: None,
        }
    }
}

/// Text from the services ends up in the terminal, so control characters
/// (which could carry escape sequences) are dropped on the way in.
pub fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c == '\n' || c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn clean_isrc(isrc: Option<&str>) -> Option<String> {
    let s: String = isrc?
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_uppercase();
    (s.len() == 12).then_some(s)
}
