//! Deezer, through the gateway its own web player uses.
//!
//! Deezer no longer hands out developer keys, so there is no official way to edit
//! a playlist. The gateway takes the login cookie ("arl") of the user's own
//! browser session. The public API is only used as a shortcut for ISRC lookups;
//! if it goes away, the gateway's search takes over.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use reqwest::cookie::Jar;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use tokio::sync::RwLock;

use crate::dates;
use crate::model::{Item, Kind, Playlist, Service, Track, clean, clean_isrc};
use crate::net::{Gate, Stop, send};
use crate::provider::{Provider, Tracks};

const PAGE: usize = 1000;

pub struct Deezer {
    /// Carries the login cookie. Only ever talks to the gateway.
    session: Client,
    /// Carries nothing.
    plain: Client,
    gateway: String,
    api: String,
    token: RwLock<String>,
    user_id: String,
    name: String,
    loved_id: String,
    gateway_gate: Gate,
    api_gate: Gate,
    api_gone: AtomicBool,
}

/// The gateway answered, and the answer was no.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Deezer refused: {}", self.0)
    }
}

impl std::error::Error for Refused {}

impl Deezer {
    pub async fn connect(arl: &str) -> Result<Self> {
        Self::connect_to(arl, "https://www.deezer.com", "https://api.deezer.com").await
    }

    pub async fn connect_to(arl: &str, site: &str, api: &str) -> Result<Self> {
        let jar = Arc::new(Jar::default());
        let secure = if site.starts_with("https") { "; Secure" } else { "" };
        // No Domain attribute: the cookie stays with this exact host.
        jar.add_cookie_str(&format!("arl={arl}; Path=/{secure}"), &site.parse::<Url>()?);
        let client = || {
            Client::builder()
                .user_agent(concat!("nullconvert/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(30))
        };
        let mut deezer = Deezer {
            session: client().cookie_provider(jar).build()?,
            plain: client().build()?,
            gateway: format!("{site}/ajax/gw-light.php"),
            api: api.to_string(),
            token: RwLock::new("null".into()),
            user_id: String::new(),
            name: String::new(),
            loved_id: String::new(),
            gateway_gate: Gate::new(60),
            // The public API allows 50 requests per 5 seconds.
            api_gate: Gate::new(110),
            api_gone: AtomicBool::new(false),
        };
        let data = deezer.renew_token().await?;
        let user = &data["USER"];
        deezer.user_id = text(&user["USER_ID"]);
        deezer.name = clean(&text(&user["BLOG_NAME"]));
        deezer.loved_id = text(&user["LOVEDTRACKS_ID"]);
        Ok(deezer)
    }

    async fn renew_token(&self) -> Result<Value> {
        let data = self.request("deezer.getUserData", &json!({}), "null", true).await?;
        if matches!(text(&data["USER"]["USER_ID"]).as_str(), "" | "0") {
            return Err(Stop::Auth("Deezer didn't accept the login cookie (it may have expired)".into()).into());
        }
        *self.token.write().await = text(&data["checkForm"]);
        Ok(data)
    }

    async fn read(&self, method: &str, args: Value) -> Result<Value> {
        self.call(method, args, true).await
    }

    async fn write(&self, method: &str, args: Value) -> Result<Value> {
        self.call(method, args, false).await
    }

    async fn call(&self, method: &str, args: Value, repeatable: bool) -> Result<Value> {
        let token = self.token.read().await.clone();
        match self.request(method, &args, &token, repeatable).await {
            // The token outlived its session. The call was refused, so it's safe to repeat.
            Err(e) if e.downcast_ref::<Refused>().is_some_and(|r| r.0.to_lowercase().contains("token")) => {
                self.renew_token().await?;
                let token = self.token.read().await.clone();
                self.request(method, &args, &token, repeatable).await
            }
            other => other,
        }
    }

    async fn request(&self, method: &str, args: &Value, token: &str, repeatable: bool) -> Result<Value> {
        let response = send(&self.gateway_gate, "Deezer", repeatable, || {
            self.session
                .post(&self.gateway)
                .query(&[("method", method), ("input", "3"), ("api_version", "1.0"), ("api_token", token)])
                .json(args)
        })
        .await?;
        let status = response.status();
        if !status.is_success() {
            bail!("Deezer answered {status} to {method}");
        }
        let mut body: Value = response
            .json()
            .await
            .map_err(|e| anyhow!("Deezer sent an unreadable answer to {method}: {}", e.without_url()))?;
        // `error` is an empty array when all is well, an object otherwise.
        if let Some(error) = body["error"].as_object().filter(|e| !e.is_empty()) {
            let message = clean(&error.iter().map(|(k, v)| format!("{k}: {}", text(v))).collect::<Vec<_>>().join(", "));
            if message.contains("USER_AUTH_REQUIRED") {
                return Err(Stop::Auth("Your Deezer login has expired".into()).into());
            }
            return Err(Refused(message).into());
        }
        Ok(body["results"].take())
    }

    /// Ask the public API. `None` when it doesn't know, or isn't there anymore.
    async fn public(&self, path: &str) -> Option<Value> {
        for _ in 0..5 {
            if self.api_gone.load(Ordering::Relaxed) {
                return None;
            }
            let url = format!("{}/{path}", self.api);
            let reply = match send(&self.api_gate, "Deezer", true, || self.plain.get(&url)).await {
                Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
                _ => None,
            };
            let Some(found) = reply else {
                self.api_gone.store(true, Ordering::Relaxed);
                return None;
            };
            match found["error"]["code"].as_i64() {
                // Too many requests, sent as a normal reply.
                Some(4) => self.api_gate.pause(Duration::from_secs(5)),
                Some(_) => return None,
                None => return Some(found),
            }
        }
        None
    }

    async fn info(&self, id: &str) -> Result<Playlist> {
        let page = self
            .read("deezer.pagePlaylist", json!({"playlist_id": id, "lang": "en", "nb": 0, "start": 0, "tab": 0, "header": true}))
            .await
            .context("could not open that Deezer playlist (is it private?)")?;
        self.playlist(&page["DATA"]).context("that Deezer playlist doesn't exist")
    }

    fn playlist(&self, v: &Value) -> Option<Playlist> {
        let id = text(&v["PLAYLIST_ID"]);
        (!id.is_empty()).then(|| Playlist {
            liked: id == self.loved_id,
            id,
            name: clean(&text(&v["TITLE"])),
            description: clean(&text(&v["DESCRIPTION"])),
            count: text(&v["NB_SONG"]).parse().unwrap_or(0),
            owned: text(&v["PARENT_USER_ID"]) == self.user_id,
            cover: picture(v),
        })
    }

    /// Add tracks in one call; false if Deezer refused.
    async fn add_batch(&self, playlist_id: &str, ids: &[String]) -> Result<bool> {
        let songs: Vec<Value> = ids.iter().map(|id| json!([id, 0])).collect();
        let args = json!({"playlist_id": playlist_id, "songs": songs, "offset": -1});
        let result = self.write("playlist.addSongs", args).await;
        // For several tracks, "exists" means one of them does and none were added.
        match ids.len() {
            1 => accepted(result),
            _ => accepted(result.map_err(|e| match e.downcast::<Refused>() {
                Ok(_) => Refused("batch".into()).into(),
                Err(e) => e,
            })),
        }
    }
}

/// Tells "refused" (false) apart from real failures. Already being there counts as success.
fn accepted(result: Result<Value>) -> Result<bool> {
    match result {
        Ok(_) => Ok(true),
        Err(e) => match e.downcast_ref::<Refused>() {
            Some(refused) => Ok(refused.0.contains("EXISTS")),
            None => Err(e),
        },
    }
}

/// The address of a playlist's picture.
fn picture(v: &Value) -> Option<String> {
    let id = text(&v["PLAYLIST_PICTURE"]);
    let kind = Some(text(&v["PICTURE_TYPE"])).filter(|k| !k.is_empty()).unwrap_or("playlist".into());
    let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
    (plain(&id) && plain(&kind))
        .then(|| format!("https://cdn-images.dzcdn.net/images/{kind}/{id}/500x500-000000-80-0-0.jpg"))
}

fn names(list: &Value, single: &Value) -> Vec<String> {
    let mut names: Vec<String> = list
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| clean(&text(&a["ART_NAME"])))
        .filter(|a| !a.is_empty())
        .collect();
    if names.is_empty() {
        names.push(clean(&text(single)));
    }
    names
}

fn gateway_item(kind: Kind, v: &Value) -> Option<Item> {
    let item = match kind {
        Kind::Album => Item {
            id: text(&v["ALB_ID"]),
            name: clean(&text(&v["ALB_TITLE"])),
            artists: names(&v["ARTISTS"], &v["ART_NAME"]),
            upc: None,
            size: text(&v["NUMBER_TRACK"]).parse().unwrap_or(0),
        },
        Kind::Artist => Item { id: text(&v["ART_ID"]), name: clean(&text(&v["ART_NAME"])), ..Item::default() },
    };
    (!item.id.is_empty()).then_some(item)
}

/// The gateway mixes strings and numbers freely.
fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn gateway_track(v: &Value) -> Track {
    let mut title = text(&v["SNG_TITLE"]);
    let version = text(&v["VERSION"]);
    if !version.is_empty() && !title.contains(&version) {
        title = format!("{title} {version}");
    }
    let id = text(&v["SNG_ID"]);
    Track {
        // Negative ids are the user's own uploads: tags only.
        id: if id.starts_with('-') { String::new() } else { id },
        title: clean(&title),
        artists: names(&v["ARTISTS"], &v["ART_NAME"]),
        album: clean(&text(&v["ALB_TITLE"])),
        duration_ms: text(&v["DURATION"]).parse::<u64>().unwrap_or(0) * 1000,
        isrc: clean_isrc(v["ISRC"].as_str()),
        year: ["ORIGINAL_RELEASE_DATE", "PHYSICAL_RELEASE_DATE", "DIGITAL_RELEASE_DATE"].iter().find_map(|k| dates::year(v[*k].as_str()?)),
        added: [&v["DATE_ADD"], &v["DATE_FAVORITE"]].into_iter().find_map(|d| text(d).parse().ok().filter(|t| *t > 0)),
        // Deezer plays the fallback instead, when there is one.
        gone: v["RIGHTS"].as_object().is_some_and(|r| r.is_empty()) && !v["FALLBACK"].is_object(),
    }
}

fn api_track(v: &Value) -> Option<Track> {
    let id = text(&v["id"]);
    if id.is_empty() || v["readable"] == false {
        return None;
    }
    let mut artists = vec![clean(&text(&v["artist"]["name"]))];
    artists.extend(v["contributors"].as_array().into_iter().flatten().map(|a| clean(&text(&a["name"]))));
    Some(Track {
        id,
        title: clean(&text(&v["title"])),
        artists,
        album: clean(&text(&v["album"]["title"])),
        duration_ms: v["duration"].as_u64().unwrap_or(0) * 1000,
        isrc: clean_isrc(v["isrc"].as_str()),
        ..Track::default()
    })
}

/// The id in `https://www.deezer.com/nl/playlist/123?utm=...`.
fn link_id(link: &Url) -> Option<String> {
    let host = link.host_str()?;
    if host != "deezer.com" && !host.ends_with(".deezer.com") {
        return None;
    }
    let mut parts = link.path_segments()?.skip_while(|p| *p != "playlist").skip(1);
    parts.next().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).map(String::from)
}

#[async_trait]
impl Provider for Deezer {
    fn service(&self) -> Service {
        Service::Deezer
    }

    fn account(&self) -> &str {
        &self.name
    }

    fn capacity(&self) -> usize {
        2000
    }

    fn batch(&self, liked: bool) -> usize {
        if liked { 1 } else { 100 }
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let page = self
            .read("deezer.pageProfile", json!({"USER_ID": self.user_id, "tab": "playlists", "nb": 5000}))
            .await?;
        let list = page["TAB"]["playlists"]["data"]
            .as_array()
            .context("Deezer didn't return your playlists")?;
        Ok(list.iter().filter_map(|p| self.playlist(p)).filter(|p| !p.liked).collect())
    }

    async fn playlist_at(&self, link: &str) -> Result<Option<Playlist>> {
        let Ok(mut url) = link.parse::<Url>() else { return Ok(None) };
        // Links from the share button redirect to the real one.
        if matches!(url.host_str(), Some("link.deezer.com" | "deezer.page.link")) {
            let followed = self.plain.get(url).send().await.context("could not follow that Deezer link")?;
            url = followed.url().clone();
        }
        match link_id(&url) {
            Some(id) => self.info(&id).await.map(Some),
            None => Ok(None),
        }
    }

    async fn tracks(&self, playlist: &Playlist) -> Result<Tracks> {
        let id = if playlist.liked { &self.loved_id } else { &playlist.id };
        let mut tracks = Vec::new();
        loop {
            let page = self
                .read("playlist.getSongs", json!({"playlist_id": id, "start": tracks.len(), "nb": PAGE}))
                .await?;
            let songs = page["data"].as_array().context("Deezer didn't return the playlist's tracks")?;
            tracks.extend(songs.iter().map(gateway_track));
            let total: usize = text(&page["total"]).parse().unwrap_or(0);
            if songs.is_empty() || tracks.len() >= total {
                return Ok(Tracks { tracks, skipped: 0 });
            }
        }
    }

    async fn by_isrc(&self, isrc: &str) -> Result<Vec<Track>> {
        let found = self.public(&format!("track/isrc:{isrc}")).await;
        Ok(found.as_ref().and_then(api_track).into_iter().collect())
    }

    async fn search(&self, title: &str, artist: &str) -> Result<Vec<Track>> {
        let query = format!("{artist} {title}");
        let page = self
            .read("search.music", json!({"query": query.trim(), "filter": "ALL", "output": "TRACK", "start": 0, "nb": 20}))
            .await?;
        let found = page["data"].as_array().map(Vec::as_slice).unwrap_or_default();
        Ok(found.iter().map(gateway_track).filter(|t| !t.id.is_empty()).collect())
    }

    async fn create(&self, name: &str, description: &str, public: bool) -> Result<String> {
        let status = if public { 0 } else { 1 };
        let id = self
            .write("playlist.create", json!({"title": name, "description": description, "status": status, "songs": []}))
            .await?;
        Some(text(&id)).filter(|id| !id.is_empty()).context("Deezer didn't create the playlist")
    }

    async fn add(&self, playlist_id: &str, ids: &[String]) -> Result<Vec<String>> {
        // Deezer turns down a whole batch over one bad track, so after a refusal
        // they go one by one to find the culprits.
        if self.add_batch(playlist_id, ids).await? {
            return Ok(Vec::new());
        }
        if ids.len() == 1 {
            return Ok(ids.to_vec());
        }
        let mut refused = Vec::new();
        for id in ids {
            if !self.add_batch(playlist_id, std::slice::from_ref(id)).await? {
                refused.push(id.clone());
            }
        }
        Ok(refused)
    }

    async fn remove(&self, playlist_id: &str, ids: &[String]) -> Result<()> {
        let songs: Vec<Value> = ids.iter().map(|id| json!([id, 0])).collect();
        self.write("playlist.deleteSongs", json!({"playlist_id": playlist_id, "songs": songs})).await?;
        Ok(())
    }

    async fn delete(&self, playlist_id: &str) -> Result<()> {
        self.write("playlist.delete", json!({"playlist_id": playlist_id})).await?;
        Ok(())
    }

    async fn unlike(&self, ids: &[String]) -> Result<()> {
        for id in ids {
            self.write("favorite_song.remove", json!({"SNG_ID": id})).await?;
        }
        Ok(())
    }

    async fn library(&self, kind: Kind) -> Result<Vec<Item>> {
        let tab = match kind {
            Kind::Album => "albums",
            Kind::Artist => "artists",
        };
        let page = self
            .read("deezer.pageProfile", json!({"USER_ID": self.user_id, "tab": tab, "nb": 10_000}))
            .await?;
        let list = page["TAB"][tab]["data"].as_array().with_context(|| format!("Deezer didn't return your {tab}"))?;
        Ok(list.iter().filter_map(|v| gateway_item(kind, v)).collect())
    }

    async fn lookup(&self, kind: Kind, item: &Item) -> Result<Vec<Item>> {
        let (output, query) = match kind {
            Kind::Album => ("ALBUM", format!("{} {}", item.artists.first().map_or("", String::as_str), item.name)),
            Kind::Artist => ("ARTIST", item.name.clone()),
        };
        let mut found = Vec::new();
        if let Some(upc) = &item.upc
            && let Some(album) = self.public(&format!("album/upc:{upc}")).await
        {
            found.push(Item {
                id: text(&album["id"]),
                name: clean(&text(&album["title"])),
                artists: vec![clean(&text(&album["artist"]["name"]))],
                upc: item.upc.clone(),
                size: album["nb_tracks"].as_u64().unwrap_or(0) as usize,
            });
            return Ok(found);
        }
        let args = json!({"query": query.trim(), "filter": "ALL", "output": output, "start": 0, "nb": 20});
        let page = self.read("search.music", args).await?;
        found.extend(page["data"].as_array().into_iter().flatten().filter_map(|v| gateway_item(kind, v)));
        Ok(found)
    }

    async fn save(&self, kind: Kind, ids: &[String]) -> Result<Vec<String>> {
        let mut refused = Vec::new();
        for id in ids {
            let result = match kind {
                Kind::Album => self.write("album.addFavorite", json!({"ALB_ID": id})).await,
                Kind::Artist => self.write("artist.addFavorite", json!({"ART_ID": id})).await,
            };
            if !accepted(result)? {
                refused.push(id.clone());
            }
        }
        Ok(refused)
    }

    async fn unsave(&self, kind: Kind, ids: &[String]) -> Result<()> {
        for id in ids {
            match kind {
                Kind::Album => self.write("album.deleteFavorite", json!({"ALB_ID": id})).await?,
                Kind::Artist => self.write("artist.deleteFavorite", json!({"ART_ID": id})).await?,
            };
        }
        Ok(())
    }

    async fn like(&self, ids: &[String]) -> Result<Vec<String>> {
        let mut refused = Vec::new();
        for id in ids {
            if !accepted(self.write("favorite_song.add", json!({"SNG_ID": id})).await)? {
                refused.push(id.clone());
            }
        }
        Ok(refused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links() {
        let id = |s: &str| link_id(&s.parse().unwrap());
        assert_eq!(id("https://www.deezer.com/nl/playlist/908622995?utm_source=x"), Some("908622995".into()));
        assert_eq!(id("https://deezer.com/playlist/1"), Some("1".into()));
        assert_eq!(id("https://www.deezer.com/en/album/1"), None);
        assert_eq!(id("https://evildeezer.com/playlist/1"), None);
    }
}

#[cfg(test)]
mod server_tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn answer(server: &MockServer, call: &str, body: Value, reply: Value) {
        Mock::given(method("POST"))
            .and(query_param("method", call))
            .and(body_partial_json(body))
            .respond_with(ResponseTemplate::new(200).set_body_json(reply))
            .mount(server)
            .await;
    }

    async fn deezer(server: &MockServer) -> Deezer {
        let user = json!({"USER": {"USER_ID": 7, "BLOG_NAME": "me", "LOVEDTRACKS_ID": "5"}, "checkForm": "t"});
        answer(server, "deezer.getUserData", json!({}), json!({"error": [], "results": user})).await;
        Deezer::connect_to("abc", &server.uri(), &server.uri()).await.unwrap()
    }

    #[tokio::test]
    async fn one_bad_track_does_not_sink_the_batch() {
        let server = MockServer::start().await;
        let deezer = deezer(&server).await;
        let no = json!({"error": {"ERROR": "bad song"}, "results": {}});
        let yes = json!({"error": [], "results": true});
        answer(&server, "playlist.addSongs", json!({"songs": [["1", 0], ["2", 0], ["3", 0]]}), no.clone()).await;
        answer(&server, "playlist.addSongs", json!({"songs": [["2", 0]]}), no).await;
        let exists = json!({"error": {"ERROR_DATA_EXISTS": "already there"}, "results": {}});
        answer(&server, "playlist.addSongs", json!({"songs": [["3", 0]]}), exists).await;
        answer(&server, "playlist.addSongs", json!({"songs": [["1", 0]]}), yes).await;
        let ids = ["1", "2", "3"].map(String::from);
        assert_eq!(deezer.add("9", &ids).await.unwrap(), ["2"]);
    }

    #[tokio::test]
    async fn isrc_lookup_survives_the_public_api_going_away() {
        let server = MockServer::start().await;
        let deezer = deezer(&server).await;
        Mock::given(path("/track/isrc:GBDUW0000059"))
            .respond_with(ResponseTemplate::new(410))
            .expect(1)
            .mount(&server)
            .await;
        for _ in 0..3 {
            assert!(deezer.by_isrc("GBDUW0000059").await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn rejected_cookie_is_a_login_problem() {
        let server = MockServer::start().await;
        let nobody = json!({"error": [], "results": {"USER": {"USER_ID": 0}, "checkForm": "t"}});
        answer(&server, "deezer.getUserData", json!({}), nobody).await;
        let error = Deezer::connect_to("abc", &server.uri(), &server.uri()).await.err().unwrap();
        assert!(matches!(error.downcast_ref(), Some(Stop::Auth(_))));
    }
}
