use anyhow::Result;
use async_trait::async_trait;

use crate::model::{Playlist, Service, Track};

pub struct Tracks {
    pub tracks: Vec<Track>,
    /// Entries that aren't music (podcast episodes, removed tracks).
    pub skipped: usize,
}

/// Everything the converter needs from a music service. Adding a service means
/// implementing this and extending [`Service`].
#[async_trait]
pub trait Provider: Send + Sync {
    fn service(&self) -> Service;
    /// Display name of the signed-in account.
    fn account(&self) -> &str;
    /// Most tracks one playlist can hold.
    fn capacity(&self) -> usize;
    /// Most tracks per `add` or `like` call.
    fn batch(&self, liked: bool) -> usize;

    async fn playlists(&self) -> Result<Vec<Playlist>>;
    /// Look up a playlist by link; `None` if the text isn't a link of this service.
    async fn playlist_at(&self, link: &str) -> Result<Option<Playlist>>;
    async fn tracks(&self, playlist: &Playlist) -> Result<Tracks>;

    async fn by_isrc(&self, isrc: &str) -> Result<Vec<Track>>;
    async fn search(&self, title: &str, artist: &str) -> Result<Vec<Track>>;

    async fn create(&self, name: &str, description: &str, public: bool) -> Result<String>;
    /// Append tracks. Returns the ids the service refused.
    async fn add(&self, playlist_id: &str, ids: &[String]) -> Result<Vec<String>>;
    /// Add to the liked songs. Returns the ids the service refused.
    async fn like(&self, ids: &[String]) -> Result<Vec<String>>;
}
