//! Spotify, through its official Web API with the user's own (free) client id.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use reqwest::{Client, Method, StatusCode, Url};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::model::{Item, Kind, Playlist, Service, Track, clean, clean_isrc};
use crate::net::{Gate, Stop, send, unix};
use crate::provider::{Provider, Tracks};
use crate::store::{SpotifyToken, Store};

pub const REDIRECT: &str = "http://127.0.0.1:8898/callback";
const PORT: u16 = 8898;
const SCOPES: &str = "playlist-read-private playlist-read-collaborative playlist-modify-public \
                      playlist-modify-private user-library-read user-library-modify user-follow-read \
                      user-follow-modify ugc-image-upload";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

pub struct Hosts {
    pub api: String,
    pub accounts: String,
}

impl Default for Hosts {
    fn default() -> Self {
        Hosts {
            api: "https://api.spotify.com/v1".into(),
            accounts: "https://accounts.spotify.com".into(),
        }
    }
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("nullconvert/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()?)
}

fn random() -> String {
    let mut bytes = [0u8; 48];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Sign in through the browser (OAuth with PKCE, so no client secret is needed).
/// `show` gets the address to open.
pub async fn login(hosts: &Hosts, client_id: &str, show: impl FnOnce(&str)) -> Result<SpotifyToken> {
    // Spotify accepts any port on 127.0.0.1 for PKCE logins as long as the path matches.
    let listener = match TcpListener::bind(("127.0.0.1", PORT)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind(("127.0.0.1", 0)).await.context("could not open a local port for the login")?,
    };
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr()?.port());
    let (verifier, state) = (random(), random());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
    let url = Url::parse_with_params(
        &format!("{}/authorize", hosts.accounts),
        [
            ("client_id", client_id),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", SCOPES),
            ("state", &state),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ],
    )?;
    show(url.as_str());

    let code = tokio::time::timeout(LOGIN_TIMEOUT, wait_for_code(&listener, &state))
        .await
        .map_err(|_| anyhow!("gave up waiting for the Spotify login after 5 minutes"))??;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &redirect),
        ("client_id", client_id),
        ("code_verifier", &verifier),
    ];
    request_token(&client()?, &Gate::new(0), hosts, &form, &SpotifyToken::default()).await
}

async fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        // Browsers open spare connections that never send anything.
        let read = tokio::time::timeout(Duration::from_secs(3), read_path(&mut stream)).await;
        let Ok(Some(url)) = read.map(|path| Url::parse("http://127.0.0.1").ok()?.join(&path?).ok()) else { continue };
        if url.path() != "/callback" {
            reply(&mut stream, "404 Not Found", "Nothing here").await;
            continue;
        }
        let get = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
        if get("state").as_deref() != Some(state) {
            reply(&mut stream, "400 Bad Request", "This login link is from another attempt").await;
            continue;
        }
        if let Some(code) = get("code") {
            reply(&mut stream, "200 OK", "You're in. Head back to your terminal").await;
            return Ok(code);
        }
        reply(&mut stream, "200 OK", "Login cancelled. You can close this tab").await;
        bail!("Spotify login was cancelled ({})", clean(&get("error").unwrap_or_default()));
    }
}

async fn read_path(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0; 2048];
    while !buffer.contains(&b'\n') && buffer.len() < 16 * 1024 {
        match stream.read(&mut chunk).await.ok()? {
            0 => break,
            n => buffer.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&buffer).split(' ').nth(1).map(String::from)
}

async fn reply(stream: &mut TcpStream, status: &str, message: &str) {
    let page = format!(
        "<!doctype html><meta charset=utf-8><title>nullconvert</title>\
         <style>body{{margin:0;height:100vh;display:grid;place-content:center;background:#0e0d12;\
         font:600 1.6rem system-ui;color:#f4f2f8}}i{{display:block;height:4px;border-radius:2px;\
         margin-top:1rem;background:linear-gradient(90deg,#1ed760,#a238ff)}}</style>\
         <div>{message}<i></i></div>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn request_token(
    http: &Client,
    gate: &Gate,
    hosts: &Hosts,
    form: &[(&str, &str)],
    old: &SpotifyToken,
) -> Result<SpotifyToken> {
    let url = format!("{}/api/token", hosts.accounts);
    // Not repeatable: codes and refresh tokens can be single-use.
    let response = send(gate, "Spotify", false, || http.post(&url).form(form)).await?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    if status.is_client_error() {
        let why = body["error_description"].as_str().or(body["error"].as_str()).unwrap_or("no reason given");
        return Err(Stop::Auth(format!("Spotify login didn't work: {}", clean(why))).into());
    }
    let access = body["access_token"].as_str().with_context(|| format!("Spotify answered {status} to the login"))?;
    Ok(SpotifyToken {
        access: access.into(),
        // Only sent when it changes.
        refresh: body["refresh_token"].as_str().unwrap_or(&old.refresh).into(),
        scope: body["scope"].as_str().unwrap_or(&old.scope).into(),
        expires_at: unix() + body["expires_in"].as_u64().unwrap_or(3600),
    })
}

pub struct Spotify<'a> {
    http: Client,
    hosts: Hosts,
    client_id: String,
    token: Mutex<SpotifyToken>,
    store: &'a Store,
    gate: Gate,
    user_id: String,
    name: String,
}

/// Whether a login from an older version lacks permissions that are needed now.
pub fn outdated(token: &SpotifyToken) -> bool {
    let granted: Vec<&str> = token.scope.split(' ').collect();
    SCOPES.split_whitespace().any(|s| !granted.contains(&s))
}

impl<'a> Spotify<'a> {
    pub async fn connect(hosts: Hosts, client_id: String, token: SpotifyToken, store: &'a Store) -> Result<Self> {
        let mut spotify = Spotify {
            http: client()?,
            hosts,
            client_id,
            token: Mutex::new(token),
            store,
            gate: Gate::new(80),
            user_id: String::new(),
            name: String::new(),
        };
        let me = spotify.get("/me", &[]).await?;
        spotify.user_id = string(&me["id"]);
        spotify.name = Some(string(&me["display_name"])).filter(|n| !n.is_empty()).unwrap_or(spotify.user_id.clone());
        Ok(spotify)
    }

    /// A valid access token. `rejected` is one that Spotify just turned down.
    async fn token(&self, rejected: Option<&str>) -> Result<String> {
        let mut token = self.token.lock().await;
        if token.expires_at < unix() + 60 || rejected == Some(token.access.as_str()) {
            let old = token.clone();
            let form = [
                ("grant_type", "refresh_token"),
                ("refresh_token", old.refresh.as_str()),
                ("client_id", self.client_id.as_str()),
            ];
            *token = request_token(&self.http, &self.gate, &self.hosts, &form, &old).await?;
            // The old refresh token may be dead now, so save right away.
            self.store.edit_credentials(|c| c.spotify = Some(token.clone()))?;
        }
        Ok(token.access.clone())
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.request(Method::GET, path, query, None).await
    }

    async fn request(&self, method: Method, path: &str, query: &[(&str, &str)], body: Option<Value>) -> Result<Value> {
        let url = format!("{}{path}", self.hosts.api);
        let repeatable = method != Method::POST;
        let mut token = self.token(None).await?;
        let mut renewed = false;
        loop {
            let response = send(&self.gate, "Spotify", repeatable, || {
                let mut request = self.http.request(method.clone(), &url).bearer_auth(&token).query(query);
                if let Some(body) = &body {
                    request = request.json(body);
                } else if method != Method::GET {
                    request = request.header("content-length", 0);
                }
                request
            })
            .await?;
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED && !renewed {
                token = self.token(Some(&token)).await?;
                renewed = true;
                continue;
            }
            // Some writes answer with an empty body.
            let bytes = response.bytes().await.map_err(|e| anyhow!("Spotify's answer was cut off: {}", e.without_url()))?;
            let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            if status.is_success() {
                return Ok(value);
            }
            let why = clean(value["error"]["message"].as_str().or(std::str::from_utf8(&bytes).ok()).unwrap_or(""));
            return Err(match status {
                StatusCode::UNAUTHORIZED => Stop::Auth(format!("Spotify login expired: {why}")).into(),
                StatusCode::FORBIDDEN => Stop::Halt(format!(
                    "Spotify said no: {why}. The owner of the Spotify app needs Premium, and other accounts must be added under User Management in its dashboard"
                ))
                .into(),
                _ => anyhow!(Failed { status, why }),
            });
        }
    }

    /// Every page of a list.
    async fn all(&self, path: &str, limit: usize, fields: Option<&str>) -> Result<Vec<Value>> {
        let limit_text = limit.to_string();
        let mut items = Vec::new();
        let mut offset = 0;
        loop {
            let offset_text = offset.to_string();
            let mut query = vec![("limit", limit_text.as_str()), ("offset", offset_text.as_str())];
            query.extend(fields.map(|f| ("fields", f)));
            let mut page = self.get(path, &query).await?;
            let Value::Array(found) = page["items"].take() else {
                bail!("Spotify sent an unexpected answer to {path}");
            };
            let empty = found.is_empty();
            items.extend(found);
            if empty || page["next"].is_null() {
                return Ok(items);
            }
            offset += limit;
        }
    }

    fn playlist(&self, v: &Value) -> Option<Playlist> {
        let count = v["items"]["total"].as_u64().or(v["tracks"]["total"].as_u64());
        Some(Playlist {
            id: v["id"].as_str()?.into(),
            name: string(&v["name"]),
            description: unescape(&string(&v["description"])),
            count: count.unwrap_or(0) as usize,
            owned: v["owner"]["id"] == self.user_id.as_str(),
            liked: false,
            cover: v["images"][0]["url"].as_str().map(String::from),
        })
    }

    async fn library_call(&self, method: Method, kind: &str, ids: &[String]) -> Result<()> {
        let uris: Vec<_> = ids.iter().map(|id| format!("spotify:{kind}:{id}")).collect();
        self.request(method, "/me/library", &[("uris", &uris.join(","))], None).await?;
        Ok(())
    }

    /// Search for anything but tracks.
    async fn find_items(&self, kind: Kind, query: &str) -> Result<Vec<Item>> {
        let (one, many) = names(kind);
        let query: String = query.chars().take(250).collect();
        match self.get("/search", &[("q", &query), ("type", one), ("limit", "10")]).await {
            Ok(page) => Ok(page[many]["items"].as_array().into_iter().flatten().filter_map(item).collect()),
            Err(e) if e.downcast_ref::<Failed>().is_some_and(|f| f.status.is_client_error()) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    async fn find(&self, query: &str) -> Result<Vec<Track>> {
        let query: String = query.chars().take(250).collect();
        match self.get("/search", &[("q", &query), ("type", "track"), ("limit", "10")]).await {
            Ok(page) => {
                let found = page["tracks"]["items"].as_array().map(Vec::as_slice).unwrap_or_default();
                Ok(found.iter().filter_map(track).filter(|t| !t.id.is_empty()).collect())
            }
            // A query Spotify can't digest is a search without results.
            Err(e) if e.downcast_ref::<Failed>().is_some_and(|f| f.status.is_client_error()) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }
}

fn names(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::Album => ("album", "albums"),
        Kind::Artist => ("artist", "artists"),
    }
}

fn item(v: &Value) -> Option<Item> {
    Some(Item {
        id: v["id"].as_str()?.into(),
        name: string(&v["name"]),
        artists: v["artists"].as_array().into_iter().flatten().map(|a| string(&a["name"])).collect(),
        // Written with a varying number of zeros in front.
        upc: v["external_ids"]["upc"].as_str().map(|u| u.trim_start_matches('0').to_string()).filter(|u| !u.is_empty()),
        size: v["total_tracks"].as_u64().unwrap_or(0) as usize,
    })
}

#[derive(Debug)]
struct Failed {
    status: StatusCode,
    why: String,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Spotify answered {}: {}", self.status, self.why)
    }
}

impl std::error::Error for Failed {}

fn string(v: &Value) -> String {
    clean(v.as_str().unwrap_or_default())
}

/// Descriptions come HTML-escaped.
fn unescape(text: &str) -> String {
    text.replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&#x2F;", "/")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// `None` for podcast episodes and entries Spotify has emptied out.
fn track(v: &Value) -> Option<Track> {
    if v["type"] == "episode" || v["name"].as_str().is_none_or(str::is_empty) {
        return None;
    }
    let local = v["is_local"] == true;
    Some(Track {
        id: if local { String::new() } else { string(&v["id"]) },
        title: string(&v["name"]),
        artists: v["artists"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| string(&a["name"]))
            .filter(|a| !a.is_empty())
            .collect(),
        album: string(&v["album"]["name"]),
        duration_ms: v["duration_ms"].as_u64().unwrap_or(0),
        isrc: clean_isrc(v["external_ids"]["isrc"].as_str()),
    })
}

/// The id in `https://open.spotify.com/intl-nl/playlist/ID?si=...` or `spotify:playlist:ID`.
fn link_id(link: &str) -> Option<String> {
    let id = match link.strip_prefix("spotify:playlist:") {
        Some(id) => id.to_string(),
        None => {
            let url = link.parse::<Url>().ok()?;
            if url.host_str() != Some("open.spotify.com") {
                return None;
            }
            url.path_segments()?.skip_while(|p| *p != "playlist").nth(1)?.to_string()
        }
    };
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(id)
}

#[async_trait]
impl Provider for Spotify<'_> {
    fn service(&self) -> Service {
        Service::Spotify
    }

    fn account(&self) -> &str {
        &self.name
    }

    fn capacity(&self) -> usize {
        10_000
    }

    fn batch(&self, liked: bool) -> usize {
        if liked { 40 } else { 100 }
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let list = self.all("/me/playlists", 50, None).await?;
        Ok(list.iter().filter_map(|p| self.playlist(p)).collect())
    }

    async fn playlist_at(&self, link: &str) -> Result<Option<Playlist>> {
        let Some(id) = link_id(link) else { return Ok(None) };
        let found = self.get(&format!("/playlists/{id}"), &[]).await.context(
            "could not open that Spotify playlist. Private playlists and the ones Spotify makes itself aren't available to apps",
        )?;
        Ok(self.playlist(&found))
    }

    async fn tracks(&self, playlist: &Playlist) -> Result<Tracks> {
        let entries = if playlist.liked {
            self.all("/me/tracks", 50, None).await?
        } else {
            let fields = "next,items(item(id,type,name,duration_ms,is_local,artists(name),album(name),external_ids))";
            self.all(&format!("/playlists/{}/items", playlist.id), 100, Some(fields)).await?
        };
        // Liked songs still use the older field name.
        let tracks: Vec<_> = entries
            .iter()
            .filter_map(|e| track(if e["item"].is_object() { &e["item"] } else { &e["track"] }))
            .collect();
        Ok(Tracks { skipped: entries.len() - tracks.len(), tracks })
    }

    async fn by_isrc(&self, isrc: &str) -> Result<Vec<Track>> {
        self.find(&format!("isrc:{isrc}")).await
    }

    async fn search(&self, title: &str, artist: &str) -> Result<Vec<Track>> {
        let bare = |s: &str| s.replace('"', " ");
        let found = self.find(&format!("track:\"{}\" artist:\"{}\"", bare(title), bare(artist))).await?;
        if !found.is_empty() {
            return Ok(found);
        }
        self.find(&format!("{artist} {title}")).await
    }

    async fn create(&self, name: &str, description: &str, public: bool) -> Result<String> {
        let mut body = json!({"name": name, "public": public});
        if !description.is_empty() {
            body["description"] = description.chars().take(300).collect::<String>().into();
        }
        let made = self.request(Method::POST, "/me/playlists", &[], Some(body)).await?;
        made["id"].as_str().map(String::from).context("Spotify didn't create the playlist")
    }

    async fn add(&self, playlist_id: &str, ids: &[String]) -> Result<Vec<String>> {
        let uris: Vec<_> = ids.iter().map(|id| format!("spotify:track:{id}")).collect();
        self.request(Method::POST, &format!("/playlists/{playlist_id}/items"), &[], Some(json!({"uris": uris})))
            .await?;
        Ok(Vec::new())
    }

    async fn like(&self, ids: &[String]) -> Result<Vec<String>> {
        self.library_call(Method::PUT, "track", ids).await?;
        Ok(Vec::new())
    }

    async fn unlike(&self, ids: &[String]) -> Result<()> {
        self.library_call(Method::DELETE, "track", ids).await
    }

    async fn remove(&self, playlist_id: &str, ids: &[String]) -> Result<()> {
        let items: Vec<_> = ids.iter().map(|id| json!({"uri": format!("spotify:track:{id}")})).collect();
        let path = format!("/playlists/{playlist_id}/items");
        self.request(Method::DELETE, &path, &[], Some(json!({"items": items}))).await?;
        Ok(())
    }

    async fn delete(&self, playlist_id: &str) -> Result<()> {
        self.library_call(Method::DELETE, "playlist", &[playlist_id.to_string()]).await
    }

    async fn set_cover(&self, playlist_id: &str, jpeg: &[u8]) -> Result<bool> {
        let image = base64::engine::general_purpose::STANDARD.encode(jpeg);
        if image.len() > 256 * 1024 {
            return Ok(false);
        }
        let url = format!("{}/playlists/{playlist_id}/images", self.hosts.api);
        let token = self.token(None).await?;
        let response = send(&self.gate, "Spotify", true, || {
            self.http.put(&url).bearer_auth(&token).header("content-type", "image/jpeg").body(image.clone())
        })
        .await?;
        Ok(response.status().is_success())
    }

    async fn library(&self, kind: Kind) -> Result<Vec<Item>> {
        if kind == Kind::Album {
            let list = self.all("/me/albums", 50, None).await?;
            return Ok(list.iter().filter_map(|e| item(&e["album"])).collect());
        }
        let mut found = Vec::new();
        let mut after = String::new();
        loop {
            let mut query = vec![("type", "artist"), ("limit", "50")];
            if !after.is_empty() {
                query.push(("after", &after));
            }
            let page = self.get("/me/following", &query).await?;
            let artists = &page["artists"];
            found.extend(artists["items"].as_array().into_iter().flatten().filter_map(item));
            match artists["cursors"]["after"].as_str() {
                Some(next) if next != after => after = next.into(),
                _ => return Ok(found),
            }
        }
    }

    async fn lookup(&self, kind: Kind, item: &Item) -> Result<Vec<Item>> {
        let bare = |s: &str| s.replace('"', " ");
        if kind == Kind::Artist {
            return self.find_items(kind, &format!("artist:\"{}\"", bare(&item.name))).await;
        }
        if let Some(upc) = &item.upc {
            let mut found = self.find_items(kind, &format!("upc:{upc}")).await?;
            if !found.is_empty() {
                found.iter_mut().for_each(|f| f.upc = Some(upc.clone()));
                return Ok(found);
            }
        }
        let artist = item.artists.first().map_or("", String::as_str);
        let title = crate::matcher::core_title(&item.name);
        self.find_items(kind, &format!("album:\"{}\" artist:\"{}\"", bare(&title), bare(artist))).await
    }

    async fn save(&self, kind: Kind, ids: &[String]) -> Result<Vec<String>> {
        self.library_call(Method::PUT, names(kind).0, ids).await?;
        Ok(Vec::new())
    }

    async fn unsave(&self, kind: Kind, ids: &[String]) -> Result<()> {
        self.library_call(Method::DELETE, names(kind).0, ids).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links() {
        let id = "37i9dQZF1DXcBWIGoYBM5M";
        assert_eq!(link_id(&format!("https://open.spotify.com/intl-nl/playlist/{id}?si=x")).as_deref(), Some(id));
        assert_eq!(link_id(&format!("spotify:playlist:{id}")).as_deref(), Some(id));
        assert_eq!(link_id("https://open.spotify.com/album/abc"), None);
        assert_eq!(link_id("Road trip"), None);
        assert_eq!(link_id("spotify:playlist:../me"), None);
    }
}

#[cfg(test)]
mod server_tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn browser_login_then_token_renewal() {
        let server = MockServer::start().await;
        let hosts = || Hosts { api: server.uri(), accounts: server.uri() };
        for (grant, access) in [("authorization_code", "first"), ("refresh_token", "second")] {
            Mock::given(path("/api/token"))
                .and(body_string_contains(format!("grant_type={grant}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    json!({"access_token": access, "refresh_token": format!("after-{access}"), "expires_in": 3600}),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/me"))
            .and(header("authorization", "Bearer second"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "me", "display_name": "Me"})))
            .mount(&server)
            .await;
        Mock::given(path("/me")).respond_with(ResponseTemplate::new(401)).with_priority(9).mount(&server).await;

        // Plays the browser: a forged callback first, then the real one.
        let token = login(&hosts(), "client", |url| {
            let url = Url::parse(url).unwrap();
            let get = |k: &str| url.query_pairs().find(|(n, _)| n == k).unwrap().1.into_owned();
            let (back, state) = (get("redirect_uri"), get("state"));
            assert_eq!(get("code_challenge_method"), "S256");
            tokio::spawn(async move {
                let forged = reqwest::get(format!("{back}?code=evil&state=nope")).await.unwrap();
                assert_eq!(forged.status(), 400);
                assert!(reqwest::get(format!("{back}?code=good&state={state}")).await.unwrap().status().is_success());
            });
        })
        .await
        .unwrap();
        assert_eq!(token.access, "first");

        // Spotify turns the first token down: it's renewed and the new one is saved.
        let dir = std::env::temp_dir().join(format!("nullconvert-test-login-{}", rand::random::<u64>()));
        let store = Store::at(dir).unwrap();
        let spotify = Spotify::connect(hosts(), "client".into(), token, &store).await.unwrap();
        assert_eq!(spotify.account(), "Me");
        assert_eq!(store.credentials().spotify.unwrap().refresh, "after-second");
    }
}
