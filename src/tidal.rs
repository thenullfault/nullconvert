//! Tidal, through its official API with the user's own (free) client id.

use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

use crate::dates;
use crate::model::{Item, Kind, Playlist, Service, Track, clean, clean_isrc};
use crate::net::{Gate, Stop, client, json as read_json, send};
use crate::oauth::{OAuth, Session};
use crate::provider::{Provider, Tracks};
use crate::store::{Store, Token};

const SCOPES: &str = "user.read collection.read collection.write playlists.read playlists.write search.read";
/// Most ids one lookup takes.
const LOOKUP: usize = 20;

pub struct Hosts {
    pub api: String,
    pub login: String,
    pub auth: String,
}

impl Default for Hosts {
    fn default() -> Self {
        Hosts {
            api: "https://openapi.tidal.com/v2".into(),
            login: "https://login.tidal.com".into(),
            auth: "https://auth.tidal.com".into(),
        }
    }
}

fn oauth(hosts: &Hosts) -> OAuth {
    OAuth {
        service: Service::Tidal,
        authorize: format!("{}/authorize", hosts.login),
        token: format!("{}/v1/oauth2/token", hosts.auth),
        scopes: SCOPES,
        any_port: false,
    }
}

pub async fn login(hosts: &Hosts, client_id: &str, show: impl FnOnce(&str)) -> Result<Token> {
    oauth(hosts).login(client_id, show).await
}

pub struct Tidal<'a> {
    http: Client,
    api: String,
    session: Session<'a>,
    gate: Gate,
    country: String,
    name: String,
}

type Query<'q> = [(&'q str, &'q str)];

impl<'a> Tidal<'a> {
    pub async fn connect(hosts: Hosts, client_id: String, token: Token, store: &'a Store) -> Result<Self> {
        let mut tidal = Tidal {
            http: client()?,
            session: Session::new(oauth(&hosts), client_id, token, store)?,
            api: hosts.api,
            gate: Gate::new(150),
            country: String::new(),
            name: String::new(),
        };
        let me = tidal.get("/users/me", &[]).await?;
        let about = &me["data"]["attributes"];
        tidal.country = string(&about["country"]);
        tidal.name = [&about["firstName"], &about["username"]]
            .iter()
            .map(|n| string(n))
            .find(|n| !n.is_empty())
            .unwrap_or_else(|| "you".into());
        Ok(tidal)
    }

    async fn get(&self, path: &str, query: &Query<'_>) -> Result<Value> {
        self.request(Method::GET, path, query, None).await
    }

    async fn request(&self, method: Method, path: &str, query: &Query<'_>, body: Option<Value>) -> Result<Value> {
        let url = format!("{}{path}", self.api);
        let mut token = self.session.token(None).await?;
        let mut renewed = false;
        loop {
            let response = send(&self.gate, "Tidal", method == Method::GET, || {
                let mut request = self
                    .http
                    .request(method.clone(), &url)
                    .bearer_auth(&token)
                    .header("accept", "application/vnd.api+json")
                    .query(query);
                if !self.country.is_empty() {
                    request = request.query(&[("countryCode", &self.country)]);
                }
                if let Some(body) = &body {
                    request = request.header("content-type", "application/vnd.api+json").body(body.to_string());
                }
                request
            })
            .await?;
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED && !renewed {
                token = self.session.token(Some(&token)).await?;
                renewed = true;
                continue;
            }
            let value = read_json("Tidal", response).await?;
            if status.is_success() {
                return Ok(value);
            }
            let error = &value["errors"][0];
            let why = clean(error["detail"].as_str().or(error["code"].as_str()).unwrap_or("no reason given"));
            return Err(match status {
                StatusCode::UNAUTHORIZED => Stop::Auth(format!("Tidal login expired: {why}")).into(),
                StatusCode::FORBIDDEN => Stop::Halt(format!(
                    "Tidal said no: {why}. Check that your app in Tidal's dashboard has all scopes enabled"
                ))
                .into(),
                _ => anyhow!(Failed { status, why }),
            });
        }
    }

    /// Every page of a list, together with everything that was included.
    async fn all(&self, path: &str, query: &Query<'_>) -> Result<(Vec<Value>, Vec<Value>)> {
        let (mut data, mut included) = (Vec::new(), Vec::new());
        let mut cursor = String::new();
        loop {
            let mut query = query.to_vec();
            if !cursor.is_empty() {
                query.push(("page[cursor]", &cursor));
            }
            let mut page = self.get(path, &query).await?;
            let Value::Array(list) = page["data"].take() else {
                bail!("Tidal sent only part of the list. Try again later");
            };
            data.extend(list);
            included.extend(take(&mut page["included"]));
            let next = &page["links"]["meta"]["nextCursor"];
            // The cursor is also part of the link to the next page.
            let next = next.as_str().map(String::from).or_else(|| {
                let link = reqwest::Url::parse("https://tidal.com").ok()?.join(page["links"]["next"].as_str()?).ok()?;
                link.query_pairs().find(|(k, _)| k == "page[cursor]").map(|(_, v)| v.into_owned())
            });
            match next {
                Some(next) if next != cursor && !next.is_empty() => cursor = next,
                _ => return Ok((data, included)),
            }
        }
    }

    /// Look things up by a filter, in batches. Results are in no particular order.
    async fn filtered(&self, path: &str, filter: &str, values: &[String], include: &[&str]) -> Result<Catalogue> {
        let mut found = Catalogue::default();
        for batch in values.chunks(LOOKUP) {
            let mut query: Vec<(&str, &str)> = batch.iter().map(|v| (filter, v.as_str())).collect();
            query.extend(include.iter().map(|i| ("include", *i)));
            let mut page = match self.get(path, &query).await {
                Ok(page) => page,
                Err(e) if refused(&e) => continue,
                Err(e) => return Err(e),
            };
            found.main.extend(take(&mut page["data"]));
            for thing in take(&mut page["included"]) {
                let name = string(thing["attributes"]["name"].as_str().map_or(&thing["attributes"]["title"], |_| &thing["attributes"]["name"]));
                if let Some(year) = thing["attributes"]["releaseDate"].as_str().and_then(dates::year) {
                    found.years.insert(string(&thing["id"]), year);
                }
                found.names.insert((string(&thing["type"]), string(&thing["id"])), name);
            }
        }
        Ok(found)
    }

    /// Full tracks for ids, in the same order. Unavailable ones are left out.
    async fn tracks_of(&self, ids: &[String]) -> Result<Vec<Track>> {
        let mut unique = ids.to_vec();
        unique.sort();
        unique.dedup();
        let found = self.filtered("/tracks", "filter[id]", &unique, &["artists", "albums"]).await?;
        let by_id: HashMap<String, Track> =
            found.main.iter().map(|v| found.track(v)).map(|t| (t.id.clone(), t)).collect();
        Ok(ids.iter().filter_map(|id| by_id.get(id).cloned()).collect())
    }

    async fn items_of(&self, kind: Kind, ids: &[String]) -> Result<Vec<Item>> {
        let found = match kind {
            Kind::Album => self.filtered("/albums", "filter[id]", ids, &["artists"]).await?,
            Kind::Artist => self.filtered("/artists", "filter[id]", ids, &[]).await?,
        };
        let by_id: HashMap<String, Item> = found.main.iter().map(|v| found.item(v)).map(|i| (i.id.clone(), i)).collect();
        Ok(ids.iter().filter_map(|id| by_id.get(id).cloned()).collect())
    }

    /// Ids of the best search results.
    async fn search_ids(&self, query: &str, what: &str) -> Result<Vec<String>> {
        let query: String = query.chars().take(250).collect();
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        match self.get("/searchResults", &[("filter[query]", query.trim()), ("include", what)]).await {
            Ok(page) => {
                let result = page["data"].get(0).unwrap_or(&page["data"]);
                let mut ids = ids(result["relationships"][what]["data"].as_array().map_or(&[], Vec::as_slice));
                ids.truncate(LOOKUP);
                Ok(ids)
            }
            Err(e) if refused(&e) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    async fn change(&self, method: Method, path: &str, data: Vec<Value>) -> Result<()> {
        self.request(method, path, &[], Some(json!({"data": data}))).await?;
        Ok(())
    }

    /// Try a batch, and on refusal every id by itself. Returns the refused ones.
    async fn add_each(&self, path: &str, kind: &str, ids: &[String]) -> Result<Vec<String>> {
        let data = |ids: &[String]| ids.iter().map(|id| json!({"id": id, "type": kind})).collect::<Vec<_>>();
        match self.change(Method::POST, path, data(ids)).await {
            Ok(()) => return Ok(Vec::new()),
            Err(e) if !refused(&e) => return Err(e),
            Err(_) if ids.len() == 1 => return Ok(ids.to_vec()),
            Err(_) => {}
        }
        let mut bad = Vec::new();
        for id in ids {
            match self.change(Method::POST, path, data(std::slice::from_ref(id))).await {
                Ok(()) => {}
                Err(e) if refused(&e) => bad.push(id.clone()),
                Err(e) => return Err(e),
            }
        }
        Ok(bad)
    }

    fn playlist(v: &Value, owned: bool, included: &[Value]) -> Playlist {
        let about = &v["attributes"];
        let art = &v["relationships"]["coverArt"]["data"][0]["id"];
        let files = included.iter().find(|i| i["type"] == "artworks" && i["id"] == *art).map(|a| &a["attributes"]["files"]);
        // Big enough to look good, small enough to upload elsewhere.
        let cover = files.and_then(|f| {
            f.as_array()?
                .iter()
                .filter(|f| f["meta"]["width"].as_u64().is_some_and(|w| w <= 750))
                .max_by_key(|f| f["meta"]["width"].as_u64())?["href"]
                .as_str()
        });
        Playlist {
            name: string(&about["name"]),
            description: string(&about["description"]),
            count: about["numberOfTrackItems"].as_u64().or(about["numberOfItems"].as_u64()).unwrap_or(0) as usize,
            owned,
            cover: cover.map(String::from),
            ..Playlist::with_id(&string(&v["id"]))
        }
    }
}

/// Things from one or more answers, with the names of what they refer to.
#[derive(Default)]
struct Catalogue {
    main: Vec<Value>,
    names: HashMap<(String, String), String>,
    /// Release years of albums.
    years: HashMap<String, u16>,
}

impl Catalogue {
    fn related(&self, v: &Value, what: &str) -> Vec<String> {
        ids(v["relationships"][what]["data"].as_array().map_or(&[], Vec::as_slice))
            .into_iter()
            .filter_map(|id| self.names.get(&(what.to_string(), id)).cloned())
            .collect()
    }

    fn track(&self, v: &Value) -> Track {
        let about = &v["attributes"];
        Track {
            id: string(&v["id"]),
            title: titled(about),
            artists: self.related(v, "artists"),
            album: self.related(v, "albums").into_iter().next().unwrap_or_default(),
            duration_ms: duration(about["duration"].as_str().unwrap_or_default()),
            isrc: clean_isrc(about["isrc"].as_str()),
            year: self.years.get(&string(&v["relationships"]["albums"]["data"][0]["id"])).copied(),
            added: None,
            gone: about["availability"].as_array().is_some_and(|a| !a.iter().any(|u| u == "STREAM")),
        }
    }

    fn item(&self, v: &Value) -> Item {
        let about = &v["attributes"];
        Item {
            id: string(&v["id"]),
            name: if about["name"].is_string() { string(&about["name"]) } else { titled(about) },
            artists: self.related(v, "artists"),
            upc: about["barcodeId"].as_str().map(|u| u.trim_start_matches('0').to_string()).filter(|u| !u.is_empty()),
            size: about["numberOfTrackItems"].as_u64().unwrap_or(0) as usize,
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
        write!(f, "Tidal answered {}: {}", self.status, self.why)
    }
}

impl std::error::Error for Failed {}

fn refused(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Failed>().is_some_and(|f| f.status.is_client_error())
}

fn string(v: &Value) -> String {
    clean(v.as_str().unwrap_or_default())
}

fn take(v: &mut Value) -> Vec<Value> {
    match v.take() {
        Value::Array(list) => list,
        _ => Vec::new(),
    }
}

fn ids(list: &[Value]) -> Vec<String> {
    list.iter().map(|v| string(&v["id"])).filter(|id| !id.is_empty()).collect()
}

/// The title with its version, like other services write it.
fn titled(about: &Value) -> String {
    let (title, version) = (string(&about["title"]), string(&about["version"]));
    if version.is_empty() || title.contains(&version) { title } else { format!("{title} ({version})") }
}

/// Milliseconds in an ISO 8601 duration like PT1H2M3S.
fn duration(text: &str) -> u64 {
    let mut total = 0.0;
    let mut number = String::new();
    for c in text.trim_start_matches("PT").chars() {
        let unit = match c {
            'H' => 3600.0,
            'M' => 60.0,
            'S' => 1.0,
            _ => {
                number.push(c);
                continue;
            }
        };
        total += number.parse::<f64>().unwrap_or(0.0) * unit;
        number.clear();
    }
    (total * 1000.0) as u64
}

fn collection(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::Album => ("/userCollectionAlbums/me/relationships/items", "albums"),
        Kind::Artist => ("/userCollectionArtists/me/relationships/items", "artists"),
    }
}

const LIKED: &str = "/userCollectionTracks/me/relationships/items";

#[async_trait]
impl Provider for Tidal<'_> {
    fn service(&self) -> Service {
        Service::Tidal
    }

    fn account(&self) -> &str {
        &self.name
    }

    fn exposes(&self) -> bool {
        true
    }

    fn capacity(&self) -> usize {
        10_000
    }

    fn batch(&self, _library: bool) -> usize {
        20
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let (mine, art) = self.all("/playlists", &[("filter[owners.id]", "me"), ("include", "coverArt")]).await?;
        let mut found: Vec<Playlist> = mine.iter().map(|v| Self::playlist(v, true, &art)).collect();
        let path = "/userCollectionPlaylists/me/relationships/items";
        let (_, saved) = self.all(path, &[("include", "items")]).await?;
        for v in saved.iter().filter(|v| v["type"] == "playlists") {
            if !found.iter().any(|p| v["id"] == p.id.as_str()) {
                found.push(Self::playlist(v, false, &[]));
            }
        }
        Ok(found)
    }

    async fn playlist_at(&self, link: &str) -> Result<Option<Playlist>> {
        let Some((host, rest)) = link.split_once("tidal.com/") else { return Ok(None) };
        let Some((_, id)) = rest.split_once("playlist/") else { return Ok(None) };
        let id = id.split(['?', '#', '/']).next().unwrap_or_default();
        if !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') || id.is_empty() || host.contains('?') {
            return Ok(None);
        }
        let page = self.get(&format!("/playlists/{id}"), &[]).await?;
        Ok(Some(Self::playlist(&page["data"], false, &[])))
    }

    async fn tracks(&self, playlist: &Playlist) -> Result<Tracks> {
        let path = if playlist.liked { LIKED.into() } else { format!("/playlists/{}/relationships/items", playlist.id) };
        // The newest liked songs come first, as elsewhere.
        let query: &Query = if playlist.liked { &[("sort", "-addedAt")] } else { &[] };
        let (list, _) = self.all(&path, query).await?;
        let wanted = ids(&list.iter().filter(|v| v["type"] == "tracks").cloned().collect::<Vec<_>>());
        let added: HashMap<String, u64> =
            list.iter().filter_map(|v| Some((string(&v["id"]), dates::moment(v["meta"]["addedAt"].as_str()?)?))).collect();
        let mut tracks = self.tracks_of(&wanted).await?;
        for track in &mut tracks {
            track.added = added.get(&track.id).copied();
        }
        Ok(Tracks { skipped: list.len() - tracks.len(), tracks })
    }

    async fn by_isrc(&self, isrc: &str) -> Result<Vec<Track>> {
        let found = self.filtered("/tracks", "filter[isrc]", &[isrc.to_string()], &["artists", "albums"]).await?;
        Ok(found.main.iter().map(|v| found.track(v)).collect())
    }

    async fn search(&self, title: &str, artist: &str) -> Result<Vec<Track>> {
        let ids = self.search_ids(&format!("{artist} {title}"), "tracks").await?;
        self.tracks_of(&ids).await
    }

    async fn create(&self, name: &str, description: &str, public: bool) -> Result<String> {
        let access = if public { "PUBLIC" } else { "UNLISTED" };
        let about = json!({"name": name, "description": description, "accessType": access});
        let body = json!({"data": {"type": "playlists", "attributes": about}});
        let made = self.request(Method::POST, "/playlists", &[], Some(body)).await?;
        made["data"]["id"].as_str().map(String::from).context("Tidal didn't say which playlist it made")
    }

    async fn add(&self, playlist_id: &str, ids: &[String]) -> Result<Vec<String>> {
        self.add_each(&format!("/playlists/{playlist_id}/relationships/items"), "tracks", ids).await
    }

    async fn remove(&self, playlist_id: &str, ids: &[String]) -> Result<()> {
        let path = format!("/playlists/{playlist_id}/relationships/items");
        let (list, _) = self.all(&path, &[]).await?;
        // Every entry has an id of its own.
        let entries: Vec<Value> = list
            .iter()
            .filter(|v| v["id"].as_str().is_some_and(|id| ids.iter().any(|i| i == id)))
            .map(|v| json!({"id": v["id"], "type": v["type"], "meta": {"itemId": v["meta"]["itemId"]}}))
            .collect();
        for batch in entries.chunks(self.batch(false)) {
            self.change(Method::DELETE, &path, batch.to_vec()).await?;
        }
        Ok(())
    }

    async fn delete(&self, playlist_id: &str) -> Result<()> {
        self.request(Method::DELETE, &format!("/playlists/{playlist_id}"), &[], None).await?;
        Ok(())
    }

    async fn like(&self, ids: &[String]) -> Result<Vec<String>> {
        self.add_each(LIKED, "tracks", ids).await
    }

    async fn unlike(&self, ids: &[String]) -> Result<()> {
        self.change(Method::DELETE, LIKED, ids.iter().map(|id| json!({"id": id, "type": "tracks"})).collect()).await
    }

    async fn library(&self, kind: Kind) -> Result<Vec<Item>> {
        let (list, _) = self.all(collection(kind).0, &[("sort", "-addedAt")]).await?;
        self.items_of(kind, &ids(&list)).await
    }

    async fn lookup(&self, kind: Kind, item: &Item) -> Result<Vec<Item>> {
        if let Some(upc) = &item.upc {
            // Barcodes are 12 or 13 digits, but not everyone writes the zeros in front.
            let codes = [format!("{upc:0>12}"), format!("{upc:0>13}")];
            let found = self.filtered("/albums", "filter[barcodeId]", &codes, &["artists"]).await?;
            if !found.main.is_empty() {
                return Ok(found.main.iter().map(|v| found.item(v)).collect());
            }
        }
        let query = format!("{} {}", item.artists.first().map_or("", String::as_str), item.name);
        let ids = self.search_ids(&query, collection(kind).1).await?;
        self.items_of(kind, &ids).await
    }

    async fn save(&self, kind: Kind, ids: &[String]) -> Result<Vec<String>> {
        let (path, what) = collection(kind);
        self.add_each(path, what, ids).await
    }

    async fn unsave(&self, kind: Kind, ids: &[String]) -> Result<()> {
        let (path, what) = collection(kind);
        self.change(Method::DELETE, path, ids.iter().map(|id| json!({"id": id, "type": what})).collect()).await
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::net::unix;

    #[test]
    fn durations() {
        assert_eq!(duration("PT3M20S"), 200_000);
        assert_eq!(duration("PT1H0M1.5S"), 3_601_500);
        assert_eq!(duration(""), 0);
    }

    fn found(v: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(v)
    }

    async fn on(server: &MockServer, verb: &str, at: &str, answer: ResponseTemplate) {
        Mock::given(method(verb)).and(path(at)).respond_with(answer).with_priority(9).mount(server).await;
    }

    #[tokio::test]
    async fn reads_matches_and_writes() {
        let server = MockServer::start().await;
        on(&server, "GET", "/users/me", found(json!({"data": {"attributes": {"username": "jo", "country": "NL"}}}))).await;
        let entry = |id: &str, n: u8| json!({"id": id, "type": "tracks", "meta": {"itemId": format!("e{n}")}});
        // Two pages, with a video and a track that's gone.
        Mock::given(path("/playlists/p1/relationships/items"))
            .and(query_param("page[cursor]", "next"))
            .respond_with(found(json!({"data": [entry("2", 3), entry("1", 4)], "links": {}})))
            .mount(&server)
            .await;
        let first = json!({"data": [entry("1", 1), {"id": "9", "type": "videos"}, entry("404", 2)],
            "links": {"next": "/playlists/p1/relationships/items?page%5Bcursor%5D=next"}});
        on(&server, "GET", "/playlists/p1/relationships/items", found(first)).await;
        let track = |id: &str, title: &str| {
            json!({"id": id, "type": "tracks",
                "attributes": {"title": title, "version": "Radio Edit", "duration": "PT3M", "isrc": "GBDUW0000059"},
                "relationships": {"artists": {"data": [{"id": "27", "type": "artists"}]}, "albums": {"data": [{"id": "5", "type": "albums"}]}}})
        };
        let included = json!([{"id": "27", "type": "artists", "attributes": {"name": "Daft Punk"}},
            {"id": "5", "type": "albums", "attributes": {"title": "Discovery"}}]);
        // Sent back in another order than asked.
        let tracks = json!({"data": [track("2", "Two"), track("1", "One")], "included": included});
        Mock::given(path("/tracks")).and(query_param("countryCode", "NL")).respond_with(found(tracks)).mount(&server).await;
        // One track in the batch is refused.
        Mock::given(method("POST"))
            .and(path("/playlists/p1/relationships/items"))
            .respond_with(|r: &wiremock::Request| {
                let bad = String::from_utf8_lossy(&r.body).contains("\"bad\"");
                ResponseTemplate::new(if bad { 404 } else { 200 })
            })
            .mount(&server)
            .await;
        on(&server, "DELETE", "/playlists/p1/relationships/items", ResponseTemplate::new(200)).await;

        let dir = std::env::temp_dir().join(format!("nullconvert-test-tidal-{}", rand::random::<u64>()));
        let store = Store::at(dir.clone()).unwrap();
        let token = Token { access: "a".into(), expires_at: unix() + 9999, ..Token::default() };
        let hosts = Hosts { api: server.uri(), login: server.uri(), auth: server.uri() };
        let tidal = Tidal::connect(hosts, "id".into(), token, &store).await.unwrap();
        assert_eq!(tidal.account(), "jo");

        let read = tidal.tracks(&Playlist::with_id("p1")).await.unwrap();
        assert_eq!(read.tracks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["One (Radio Edit)", "Two (Radio Edit)", "One (Radio Edit)"]);
        assert_eq!((read.skipped, read.tracks[0].artists[0].as_str(), read.tracks[0].album.as_str()), (2, "Daft Punk", "Discovery"));

        let ids = ["1", "bad", "2"].map(String::from);
        assert_eq!(tidal.add("p1", &ids).await.unwrap(), ["bad"]);
        tidal.remove("p1", &ids[..1]).await.unwrap();
        let sent = server.received_requests().await.unwrap();
        let removal: Value = sent.iter().find(|r| r.method.as_str() == "DELETE").unwrap().body_json().unwrap();
        let entries: Vec<_> = removal["data"].as_array().unwrap().iter().map(|e| e["meta"]["itemId"].as_str().unwrap()).collect();
        assert_eq!(entries, ["e1", "e4"]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
