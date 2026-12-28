use anyhow::{Result, bail};
use async_trait::async_trait;

use crate::model::{Item, Kind, Playlist, Service, Track};
use crate::podcasts::Show;

pub struct Tracks {
    pub tracks: Vec<Track>,
    /// Entries that aren't music (podcast episodes, removed tracks).
    pub skipped: usize,
}

/// Everything the converter needs from a music service. Adding a service means
/// implementing this and extending [`Service`]. What a service can't do is left
/// out and answers with an error.
#[async_trait]
pub trait Provider: Send + Sync {
    fn service(&self) -> Service;
    /// Display name of the signed-in account.
    fn account(&self) -> &str;
    /// Most tracks one playlist can hold.
    fn capacity(&self) -> usize {
        usize::MAX
    }
    /// Most tracks per `add` or `remove` call, or items per call for the library
    /// (`like`, `save` and their opposites).
    fn batch(&self, _library: bool) -> usize {
        1
    }

    /// Whether even a playlist that isn't public opens for anyone with its link.
    fn exposes(&self) -> bool {
        false
    }
    /// Whether apps may take things away again.
    fn removes(&self) -> bool {
        true
    }
    /// Whether apps can see and change this part of the library.
    fn has(&self, _kind: Kind) -> bool {
        true
    }

    async fn playlists(&self) -> Result<Vec<Playlist>>;
    async fn tracks(&self, playlist: &Playlist) -> Result<Tracks>;
    /// The tracks with [`Track::gone`] filled in, for services where that takes more work.
    async fn checked(&self, playlist: &Playlist) -> Result<Tracks> {
        self.tracks(playlist).await
    }
    /// Look up a playlist by link; `None` if the text isn't a link of this service.
    async fn playlist_at(&self, _link: &str) -> Result<Option<Playlist>> {
        Ok(None)
    }

    async fn by_isrc(&self, _isrc: &str) -> Result<Vec<Track>> {
        Ok(Vec::new())
    }
    async fn search(&self, _title: &str, _artist: &str) -> Result<Vec<Track>> {
        self.cannot("search")
    }

    async fn create(&self, _name: &str, _description: &str, _public: bool) -> Result<String> {
        self.cannot("make playlists")
    }
    /// Append tracks. Returns the ids the service refused.
    async fn add(&self, _playlist_id: &str, _ids: &[String]) -> Result<Vec<String>> {
        self.cannot("add tracks")
    }
    async fn remove(&self, _playlist_id: &str, _ids: &[String]) -> Result<()> {
        self.cannot("remove tracks")
    }
    async fn delete(&self, _playlist_id: &str) -> Result<()> {
        self.cannot("delete playlists")
    }
    /// Set the cover of an own playlist. False if this service doesn't let us.
    async fn set_cover(&self, _playlist_id: &str, _jpeg: &[u8]) -> Result<bool> {
        Ok(false)
    }

    /// Add to the liked songs. Returns the ids the service refused.
    async fn like(&self, _ids: &[String]) -> Result<Vec<String>> {
        self.cannot("like songs")
    }
    async fn unlike(&self, _ids: &[String]) -> Result<()> {
        self.cannot("unlike songs")
    }

    /// Podcasts the user follows.
    async fn shows(&self) -> Result<Vec<Show>> {
        self.cannot("see podcasts")
    }

    /// Saved albums or followed artists, newest first where the service knows.
    async fn library(&self, _kind: Kind) -> Result<Vec<Item>> {
        self.cannot("list saved albums and artists")
    }
    /// Albums or artists that could be this one.
    async fn lookup(&self, _kind: Kind, _item: &Item) -> Result<Vec<Item>> {
        self.cannot("search albums and artists")
    }
    /// Returns the ids the service refused.
    async fn save(&self, _kind: Kind, _ids: &[String]) -> Result<Vec<String>> {
        self.cannot("save albums and artists")
    }
    async fn unsave(&self, _kind: Kind, _ids: &[String]) -> Result<()> {
        self.cannot("remove albums and artists")
    }
}

/// The answer to things a service can't do.
trait Cannot {
    fn cannot<T>(&self, what: &str) -> Result<T>;
}

impl<P: Provider + ?Sized> Cannot for P {
    fn cannot<T>(&self, what: &str) -> Result<T> {
        bail!("nullconvert can't {what} on {}", self.service())
    }
}
