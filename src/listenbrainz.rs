//! ListenBrainz: the open listening history of the MusicBrainz project. Songs are
//! MusicBrainz recordings, found by ISRC or by title and artist.

use std::collections::HashSet;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use reqwest::{Client, Method, StatusCode, Url};
use serde_json::{Value, json};

use crate::model::{Kind, Playlist, Service, Track, clean};
use crate::net::{Gate, Stop, client, json as read_json, send};
use crate::provider::{Provider, Tracks};

const NAME: &str = "ListenBrainz";
const SONG: &str = "https://musicbrainz.org/recording/";
const LIST: &str = "https://listenbrainz.org/playlist/";
const EXTENSION: &str = "https://musicbrainz.org/doc/jspf#playlist";
/// Songs in a list of most played ones.
const TOP: usize = 100;
/// What was played most, offered as if they were playlists.
const RANGES: [(&str, &str); 3] =
    [("this_month", "Most played this month"), ("this_year", "Most played this year"), ("all_time", "Most played of all time")];

pub struct Hosts {
    pub api: String,
    pub labs: String,
    pub musicbrainz: String,
}

impl Default for Hosts {
    fn default() -> Self {
        Hosts {
            api: "https://api.listenbrainz.org/1".into(),
            labs: "https://labs.api.listenbrainz.org".into(),
            musicbrainz: "https://musicbrainz.org/ws/2".into(),
        }
    }
}

pub struct ListenBrainz {
    http: Client,
    hosts: Hosts,
    token: String,
    name: String,
    gate: Gate,
    /// MusicBrainz asks for no more than one request per second.
    slow: Gate,
}

/// Ids end up in addresses, so nothing else may pass for one.
pub fn is_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

fn string(v: &Value) -> String {
    clean(v.as_str().unwrap_or_default())
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// The id at the end of an address.
fn tail(address: &str, start: &str) -> Option<String> {
    let id = address.strip_prefix(start)?.trim_end_matches('/');
    is_id(id).then(|| id.to_lowercase())
}

fn song(title: &Value, artist: &Value, album: &Value, id: Option<String>, duration: &Value) -> Option<Track> {
    let track = Track {
        id: id.unwrap_or_default(),
        title: string(title),
        artists: Some(string(artist)).filter(|a| !a.is_empty()).into_iter().collect(),
        album: string(album),
        duration_ms: duration.as_u64().unwrap_or(0),
        ..Track::default()
    };
    (!track.title.is_empty()).then_some(track)
}

fn id_of(v: &Value) -> Option<String> {
    v.as_str().filter(|id| is_id(id)).map(str::to_lowercase)
}

fn from_playlist(v: &Value) -> Option<Track> {
    let one = std::slice::from_ref(&v["identifier"]);
    let identifiers = v["identifier"].as_array().map_or(one, Vec::as_slice);
    let id = identifiers.iter().find_map(|i| tail(i.as_str()?, SONG));
    song(&v["title"], &v["creator"], &v["album"], id, &v["duration"])
}

fn playlist(v: &Value, owned: bool) -> Option<Playlist> {
    let v = &v["playlist"];
    // Descriptions are HTML.
    let mut inside = false;
    let description = string(&v["annotation"]).chars().filter(|c| match c {
        '<' => { inside = true; false }
        '>' if inside => { inside = false; false }
        _ => !inside,
    }).collect();
    Some(Playlist {
        name: string(&v["title"]),
        description,
        count: list(&v["track"]).len(),
        owned,
        ..Playlist::with_id(&tail(v["identifier"].as_str()?, LIST)?)
    })
}

fn body(ids: &[String]) -> Value {
    json!({"playlist": {"track": ids.iter().map(|id| json!({"identifier": [format!("{SONG}{id}")]})).collect::<Vec<_>>()}})
}

/// Where the songs to remove are, as (start, length), last one first so that the
/// earlier positions stay right.
fn stretches(now: &[Track], ids: &[String]) -> Vec<(usize, usize)> {
    let mut found: Vec<(usize, usize)> = Vec::new();
    for (i, _) in now.iter().enumerate().filter(|(_, t)| !t.id.is_empty() && ids.contains(&t.id)) {
        match found.last_mut() {
            Some((start, len)) if *start + *len == i => *len += 1,
            _ => found.push((i, 1)),
        }
    }
    found.reverse();
    found
}

impl ListenBrainz {
    pub async fn connect(hosts: Hosts, token: &str) -> Result<Self> {
        let mut this = ListenBrainz {
            http: client()?,
            hosts,
            token: token.into(),
            name: String::new(),
            gate: Gate::new(350),
            slow: Gate::new(1100),
        };
        let who = this.get("/validate-token", &[]).await?;
        if who["valid"] != true {
            return Err(Stop::Auth("ListenBrainz doesn't accept that token".into()).into());
        }
        this.name = string(&who["user_name"]);
        Ok(this)
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.request(Method::GET, path, query, None).await
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.request(Method::POST, path, &[], Some(body)).await
    }

    async fn request(&self, method: Method, path: &str, query: &[(&str, &str)], body: Option<Value>) -> Result<Value> {
        let url = format!("{}{path}", self.hosts.api);
        let response = send(&self.gate, NAME, method == Method::GET, || {
            let request = self.http.request(method.clone(), &url).header("authorization", format!("Token {}", self.token)).query(query);
            match &body {
                Some(body) => request.json(body),
                None => request,
            }
        })
        .await?;
        let status = response.status();
        let value = read_json(NAME, response).await?;
        if status.is_success() {
            return Ok(value);
        }
        let why = string(&value["error"]);
        Err(match status {
            StatusCode::UNAUTHORIZED => Stop::Auth(format!("ListenBrainz login expired: {why}")).into(),
            _ => anyhow!(Failed { status, why }),
        })
    }

    /// The name in an address.
    fn user(&self) -> String {
        let mut url = Url::parse("https://x").expect("valid");
        url.path_segments_mut().expect("has a path").push(&self.name);
        url.path().trim_start_matches('/').to_string()
    }

    async fn songs(&self, id: &str) -> Result<Vec<Value>> {
        if !is_id(id) {
            bail!("ListenBrainz has no playlist {id}");
        }
        let mut page = self.get(&format!("/playlist/{id}"), &[]).await?;
        match page["playlist"]["track"].take() {
            Value::Array(songs) => Ok(songs),
            _ => bail!("ListenBrainz sent only part of the playlist. Try again later"),
        }
    }

    async fn love(&self, id: &str, score: u8) -> Result<bool> {
        match self.post("/feedback/recording-feedback", json!({"recording_mbid": id, "score": score})).await {
            Ok(_) => Ok(true),
            Err(e) if refused(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[derive(Debug)]
struct Failed {
    status: StatusCode,
    why: String,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ListenBrainz answered {}: {}", self.status, self.why)
    }
}

impl std::error::Error for Failed {}

fn refused(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Failed>().is_some_and(|f| f.status.is_client_error())
}

#[async_trait]
impl Provider for ListenBrainz {
    fn service(&self) -> Service {
        Service::Listenbrainz
    }

    fn account(&self) -> &str {
        &self.name
    }

    fn batch(&self, library: bool) -> usize {
        if library { 1 } else { 100 }
    }

    fn has(&self, _kind: Kind) -> bool {
        false
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let path = format!("/user/{}/playlists", self.user());
        let mut found = Vec::new();
        let mut offset = 0;
        loop {
            let page = self.get(&path, &[("count", "100"), ("offset", &offset.to_string())]).await?;
            let Some(some) = page["playlists"].as_array() else { bail!("ListenBrainz sent an unexpected answer") };
            // Also playlists of others that this account may change are listed.
            found.extend(some.iter().filter_map(|p| playlist(p, p["playlist"]["creator"].as_str() == Some(&self.name))));
            offset += some.len();
            if some.is_empty() || offset as u64 >= page["playlist_count"].as_u64().unwrap_or(0) {
                break;
            }
        }
        found.extend(RANGES.iter().map(|(id, name)| Playlist { name: (*name).into(), owned: false, ..Playlist::with_id(id) }));
        Ok(found)
    }

    async fn playlist_at(&self, link: &str) -> Result<Option<Playlist>> {
        let Some(id) = Url::parse(link).ok().and_then(|u| tail(&format!("https://{}{}", u.host_str()?, u.path()), LIST)) else {
            return Ok(None);
        };
        let page = self.get(&format!("/playlist/{id}"), &[]).await.context("ListenBrainz doesn't have that playlist, or it is private")?;
        Ok(playlist(&page, page["playlist"]["creator"].as_str() == Some(&self.name)))
    }

    async fn tracks(&self, playlist: &Playlist) -> Result<Tracks> {
        let mut all: Vec<Option<Track>> = Vec::new();
        if playlist.liked {
            let path = format!("/feedback/user/{}/get-feedback", self.user());
            let mut offset = 0;
            loop {
                let at = offset.to_string();
                let page = self.get(&path, &[("score", "1"), ("count", "100"), ("offset", &at), ("metadata", "true")]).await?;
                let Some(some) = page["feedback"].as_array() else { bail!("ListenBrainz sent only part of the list. Try again later") };
                all.extend(some.iter().map(|f| {
                    let about = &f["track_metadata"];
                    let id = id_of(&f["recording_mbid"]).or_else(|| id_of(&about["mbid_mapping"]["recording_mbid"]));
                    song(&about["track_name"], &about["artist_name"], &about["release_name"], id, &about["additional_info"]["duration_ms"])
                }));
                offset += some.len();
                if some.is_empty() || offset as u64 >= page["total_count"].as_u64().unwrap_or(0) {
                    break;
                }
            }
        } else if RANGES.iter().any(|(id, _)| *id == playlist.id) {
            let path = format!("/stats/user/{}/recordings", self.user());
            // Empty when nothing was played, or not counted yet.
            let page = self.get(&path, &[("range", &playlist.id), ("count", &TOP.to_string())]).await?;
            all.extend(list(&page["payload"]["recordings"]).iter().map(|r| {
                song(&r["track_name"], &r["artist_name"], &r["release_name"], id_of(&r["recording_mbid"]), &Value::Null)
            }));
        } else {
            all.extend(self.songs(&playlist.id).await?.iter().map(from_playlist));
        }
        let total = all.len();
        let tracks: Vec<Track> = all.into_iter().flatten().collect();
        Ok(Tracks { skipped: total - tracks.len(), tracks })
    }

    async fn by_isrc(&self, isrc: &str) -> Result<Vec<Track>> {
        let url = format!("{}/isrc/{isrc}", self.hosts.musicbrainz);
        // It's often too busy to answer. Searching by title does well enough, so don't insist.
        let answer = send(&self.slow, "MusicBrainz", false, || {
            self.http.get(&url).query(&[("fmt", "json"), ("inc", "artist-credits")])
        })
        .await;
        let page = match answer {
            Ok(response) if response.status().is_success() => read_json("MusicBrainz", response).await.unwrap_or_default(),
            _ => return Ok(Vec::new()),
        };
        Ok(list(&page["recordings"])
            .iter()
            .filter_map(|r| {
                let mut track = song(&r["title"], &Value::Null, &Value::Null, id_of(&r["id"]), &r["length"])?;
                track.artists = list(&r["artist-credit"]).iter().map(|a| string(&a["name"])).filter(|a| !a.is_empty()).collect();
                track.isrc = Some(isrc.to_string());
                (!track.id.is_empty()).then_some(track)
            })
            .collect())
    }

    async fn search(&self, title: &str, artist: &str) -> Result<Vec<Track>> {
        let mut found = Vec::new();
        if !title.is_empty() && !artist.is_empty() && title.len() + artist.len() <= 250 {
            match self.get("/metadata/lookup/", &[("artist_name", artist), ("recording_name", title)]).await {
                Ok(v) => found.extend(song(
                    &v["recording_name"],
                    &v["artist_credit_name"],
                    &v["release_name"],
                    id_of(&v["recording_mbid"]),
                    &Value::Null,
                )),
                Err(e) if refused(&e) => {}
                Err(e) => return Err(e),
            }
        }
        let url = format!("{}/recording-search/json", self.hosts.labs);
        let query = format!("{title} {artist}");
        // An experiment of theirs, so it may be gone one day.
        if let Ok(response) = send(&self.gate, NAME, false, || self.http.get(&url).query(&[("query", query.trim())])).await
            && response.status().is_success()
            && let Ok(v) = read_json(NAME, response).await
        {
            found.extend(list(&v).iter().filter_map(|r| {
                song(&r["recording_name"], &r["artist_credit_name"], &r["release_name"], id_of(&r["recording_mbid"]), &Value::Null)
            }));
        }
        found.retain(|t| !t.id.is_empty());
        Ok(found)
    }

    async fn create(&self, name: &str, description: &str, public: bool) -> Result<String> {
        let name = if name.trim().is_empty() { "Playlist" } else { name };
        let made = self
            .post(
                "/playlist/create",
                json!({"playlist": {"title": name, "annotation": description, "track": [], "extension": {EXTENSION: {"public": public}}}}),
            )
            .await?;
        id_of(&made["playlist_mbid"]).context("ListenBrainz didn't say which playlist it made")
    }

    async fn add(&self, playlist_id: &str, ids: &[String]) -> Result<Vec<String>> {
        let (good, mut bad): (Vec<String>, Vec<String>) = ids.iter().cloned().partition(|id| is_id(id));
        if good.is_empty() {
            return Ok(bad);
        }
        let path = format!("/playlist/{playlist_id}/item/add");
        match self.post(&path, body(&good)).await {
            Ok(_) => return Ok(bad),
            Err(e) if !refused(&e) => return Err(e),
            Err(_) => {}
        }
        for id in good {
            match self.post(&path, body(std::slice::from_ref(&id))).await {
                Ok(_) => {}
                Err(e) if refused(&e) => bad.push(id),
                Err(e) => return Err(e),
            }
        }
        Ok(bad)
    }

    async fn remove(&self, playlist_id: &str, ids: &[String]) -> Result<()> {
        // Songs are removed by position, so every entry has to count.
        let now: Vec<Track> = self.songs(playlist_id).await?.iter().map(|v| from_playlist(v).unwrap_or_default()).collect();
        for (index, count) in stretches(&now, ids) {
            self.post(&format!("/playlist/{playlist_id}/item/delete"), json!({"index": index, "count": count})).await?;
        }
        Ok(())
    }

    async fn delete(&self, playlist_id: &str) -> Result<()> {
        if !is_id(playlist_id) {
            bail!("ListenBrainz has no playlist {playlist_id}");
        }
        self.post(&format!("/playlist/{playlist_id}/delete"), json!({})).await?;
        Ok(())
    }

    async fn like(&self, ids: &[String]) -> Result<Vec<String>> {
        let known: HashSet<&String> = ids.iter().filter(|id| is_id(id)).collect();
        let mut bad = Vec::new();
        for id in ids {
            if !known.contains(id) || !self.love(id, 1).await? {
                bad.push(id.clone());
            }
        }
        Ok(bad)
    }

    async fn unlike(&self, ids: &[String]) -> Result<()> {
        for id in ids {
            self.love(id, 0).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_partial_json, header, method, path, path_regex, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const A: &str = "60fa767a-d85d-4991-82bc-4294e0b11ae7";
    const B: &str = "22c7fa7f-2404-4103-8267-6a98b4b1f8ee";

    fn answer(v: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(v)
    }

    async fn connected(server: &MockServer) -> ListenBrainz {
        Mock::given(path("/validate-token"))
            .and(header("authorization", "Token t"))
            .respond_with(answer(json!({"valid": true, "user_name": "a b/c"})))
            .mount(server)
            .await;
        let hosts = Hosts { api: server.uri(), labs: server.uri(), musicbrainz: server.uri() };
        ListenBrainz::connect(hosts, "t").await.unwrap()
    }

    #[test]
    fn positions() {
        let t = |id: &str| Track { id: id.into(), ..Track::default() };
        let now = [t(A), t(B), t(B), t(""), t(A)];
        assert_eq!(stretches(&now, &[B.into(), String::new()]), [(1, 2)]);
        assert_eq!(stretches(&now, &[A.into()]), [(4, 1), (0, 1)]);
        assert!(is_id(A) && !is_id("../../user/x") && !is_id("60fa767a-d85d-4991-82bc-4294e0b11ae/"));
    }

    #[tokio::test]
    async fn reading() {
        let server = MockServer::start().await;
        let lb = connected(&server).await;
        let entry = |id: &str, by: &str| json!({"playlist": {"title": "L", "annotation": "<p>Hi <b>you</b></p>", "creator": by, "identifier": format!("{LIST}{id}"), "track": []}});
        Mock::given(path("/user/a%20b%2Fc/playlists"))
            .and(query_param("offset", "0"))
            .respond_with(answer(json!({"playlist_count": 2, "playlists": [entry(A, "a b/c")]})))
            .mount(&server)
            .await;
        Mock::given(path("/user/a%20b%2Fc/playlists"))
            .and(query_param("offset", "1"))
            .respond_with(answer(json!({"playlist_count": 2, "playlists": [entry(B, "other")]})))
            .mount(&server)
            .await;
        let all = lb.playlists().await.unwrap();
        assert_eq!((all.len(), all[0].owned, all[1].owned, all[0].description.as_str()), (5, true, false, "Hi you"));

        Mock::given(path(format!("/playlist/{A}")))
            .respond_with(answer(json!({"playlist": {"track": [
                {"title": "One", "creator": "U2", "duration": 276000, "identifier": [format!("{SONG}{B}")]},
                {"title": "", "identifier": []}]}})))
            .mount(&server)
            .await;
        let read = lb.tracks(&all[0]).await.unwrap();
        assert_eq!((read.tracks[0].id.as_str(), read.tracks[0].duration_ms, read.skipped), (B, 276_000, 1));

        // Not counted yet: an empty answer.
        Mock::given(path("/stats/user/a%20b%2Fc/recordings")).respond_with(ResponseTemplate::new(204)).mount(&server).await;
        assert!(lb.tracks(&Playlist::with_id("this_year")).await.unwrap().tracks.is_empty());
        // Half an answer isn't an empty list.
        Mock::given(path_regex("get-feedback$")).respond_with(answer(json!({}))).mount(&server).await;
        assert!(lb.tracks(&Playlist::liked()).await.is_err());
    }

    #[tokio::test]
    async fn writing() {
        let server = MockServer::start().await;
        let lb = connected(&server).await;
        Mock::given(path("/playlist/create"))
            .and(body_partial_json(json!({"playlist": {"title": "New", "extension": {EXTENSION: {"public": false}}}})))
            .respond_with(answer(json!({"status": "ok", "playlist_mbid": A})))
            .mount(&server)
            .await;
        assert_eq!(lb.create("New", "", false).await.unwrap(), A);

        // One song is refused, so the batch is tried one by one.
        let one = |id: &str| json!({"playlist": {"track": [{"identifier": [format!("{SONG}{id}")]}]}});
        Mock::given(path(format!("/playlist/{A}/item/add")))
            .and(wiremock::matchers::body_json(one(B)))
            .respond_with(answer(json!({"status": "ok"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path(format!("/playlist/{A}/item/add")))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": "no"})))
            .with_priority(9)
            .mount(&server)
            .await;
        assert_eq!(lb.add(A, &[A.into(), B.into(), "x".into()]).await.unwrap(), ["x", A]);

        Mock::given(path(format!("/playlist/{A}")))
            .respond_with(answer(json!({"playlist": {"track": [{"title": ""}, {"title": "One", "identifier": format!("{SONG}{B}")}]}})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/playlist/{A}/item/delete")))
            .and(wiremock::matchers::body_json(json!({"index": 1, "count": 1})))
            .respond_with(answer(json!({"status": "ok"})))
            .expect(1)
            .mount(&server)
            .await;
        lb.remove(A, &[B.into()]).await.unwrap();
    }

    #[tokio::test]
    async fn a_busy_musicbrainz_is_no_problem() {
        let server = MockServer::start().await;
        let lb = connected(&server).await;
        Mock::given(path_regex("^/isrc/")).respond_with(ResponseTemplate::new(503)).expect(1).mount(&server).await;
        assert!(lb.by_isrc("GBDUW0000053").await.unwrap().is_empty());
        Mock::given(path("/metadata/lookup/"))
            .respond_with(answer(json!({"recording_name": "One More Time", "artist_credit_name": "Daft Punk", "recording_mbid": A})))
            .mount(&server)
            .await;
        assert_eq!(lb.search("One More Time", "Daft Punk").await.unwrap()[0].id, A);
    }
}
