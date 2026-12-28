use std::fmt;

use clap::ValueEnum;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ValueEnum)]
pub enum Service {
    Spotify,
    Deezer,
}

impl Service {
    pub const ALL: [Service; 2] = [Service::Spotify, Service::Deezer];

    pub fn slug(self) -> &'static str {
        match self {
            Service::Spotify => "spotify",
            Service::Deezer => "deezer",
        }
    }

    /// Brand colour, used for gradients.
    pub fn color(self) -> (u8, u8, u8) {
        match self {
            Service::Spotify => (30, 215, 96),
            Service::Deezer => (162, 56, 255),
        }
    }
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Service::Spotify => "Spotify",
            Service::Deezer => "Deezer",
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Track {
    /// Id on its own service. Empty for local files, which only have tags.
    pub id: String,
    pub title: String,
    pub artists: Vec<String>,
    /// 0 when unknown.
    pub duration_ms: u64,
    pub isrc: Option<String>,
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
}

impl Playlist {
    pub fn liked() -> Self {
        Playlist {
            id: "liked".into(),
            name: "Liked songs".into(),
            description: String::new(),
            count: 0,
            owned: true,
            liked: true,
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
