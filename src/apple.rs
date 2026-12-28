//! Apple Music, through its official API. That needs a (paid) Apple developer
//! account. Apple lets other apps add things, but never remove them.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}};
use reqwest::{Client, Method, StatusCode};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::dates;
use crate::model::{Item, Kind, Playlist, Service, Track, clean, clean_isrc};
use crate::net::{Gate, Stop, client, json as read_json, send, unix};
use crate::oauth::{self, page, read_request, reply};
use crate::provider::{Provider, Tracks};
use crate::store::AppleLogin;

pub const API: &str = "https://api.music.apple.com/v1";
/// Apple allows six months at most.
const LIFETIME: u64 = 180 * 86_400;

/// Make a developer token from the key file Apple gives out.
pub fn developer_token(team: &str, key_id: &str, pem: &str) -> Result<String> {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).map(str::trim).collect();
    let der = STANDARD.decode(body).context("that isn't a .p8 key file")?;
    let random = ring::rand::SystemRandom::new();
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &random)
        .map_err(|_| anyhow!("that isn't a key made for MusicKit"))?;
    let part = |v: Value| URL_SAFE_NO_PAD.encode(v.to_string());
    let now = unix();
    let text = format!(
        "{}.{}",
        part(json!({"alg": "ES256", "kid": key_id})),
        part(json!({"iss": team, "iat": now, "exp": now + LIFETIME}))
    );
    let signature = key.sign(&random, text.as_bytes()).map_err(|_| anyhow!("could not sign with that key"))?;
    Ok(format!("{text}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref())))
}

/// Let the user sign in on a local page with Apple's own login, and return their token.
pub async fn login(developer: &str, show: impl FnOnce(&str)) -> Result<String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.context("could not open a local port for the login")?;
    let place = format!("/{}", oauth::random());
    let origin = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    show(&format!("{origin}{place}"));
    let content = format!(
        r#"<button disabled>One moment…</button>
<script src="https://js-cdn.music.apple.com/musickit/v3/musickit.js" async></script>
<script>
const button = document.querySelector("button");
document.addEventListener("musickitloaded", async () => {{
  await MusicKit.configure({{ developerToken: {}, app: {{ name: "nullconvert", build: "1" }} }});
  button.textContent = "Sign in to Apple Music";
  button.disabled = false;
}});
button.onclick = async () => {{
  try {{
    const music = MusicKit.getInstance();
    const token = (await music.authorize()) || music.musicUserToken;
    const answer = await fetch(location.pathname, {{ method: "POST", body: token }});
    button.replaceWith(answer.ok ? "{}" : "That didn't work. Try again from your terminal");
  }} catch (error) {{ button.textContent = "That didn't work. Try again"; }}
}};
</script>"#,
        json!(developer),
        oauth::DONE,
    );
    let wait = async {
        loop {
            let (mut stream, _) = listener.accept().await?;
            let Some((method, path, body)) = read_request(&mut stream).await else { continue };
            // The address is a secret, so other pages in the browser can't take part.
            if path != place {
                reply(&mut stream, "404 Not Found", &page("Nothing here")).await;
            } else if method != "POST" {
                reply(&mut stream, "200 OK", &page(&content)).await;
            } else if body.len() > 20 && body.bytes().all(|b| b.is_ascii_graphic()) {
                reply(&mut stream, "200 OK", "").await;
                return Ok(body);
            } else {
                reply(&mut stream, "400 Bad Request", "").await;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(300), wait)
        .await
        .map_err(|_| anyhow!("gave up waiting for the Apple Music login after 5 minutes"))?
}

pub struct Apple {
    http: Client,
    api: String,
    login: AppleLogin,
    gate: Gate,
    country: String,
}

type Query<'q> = [(&'q str, &'q str)];

impl Apple {
    pub async fn connect(login: AppleLogin, api: &str) -> Result<Self> {
        let mut apple = Apple { http: client()?, api: api.into(), login, gate: Gate::new(120), country: String::new() };
        let store = apple.get("/me/storefront", &[]).await?;
        apple.country = store["data"][0]["id"].as_str().context("Apple Music didn't say which country you're in")?.into();
        Ok(apple)
    }

    async fn get(&self, path: &str, query: &Query<'_>) -> Result<Value> {
        self.request(Method::GET, path, query, None).await
    }

    async fn request(&self, method: Method, path: &str, query: &Query<'_>, body: Option<Value>) -> Result<Value> {
        let url = format!("{}{path}", self.api);
        let response = send(&self.gate, "Apple Music", method == Method::GET, || {
            let mut request = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(&self.login.developer)
                .header("music-user-token", &self.login.user)
                .query(query);
            if let Some(body) = &body {
                request = request.json(body);
            } else if method != Method::GET {
                request = request.header("content-length", 0);
            }
            request
        })
        .await?;
        let status = response.status();
        let value = read_json("Apple Music", response).await?;
        if status.is_success() {
            return Ok(value);
        }
        let error = &value["errors"][0];
        let why = clean(error["detail"].as_str().or(error["title"].as_str()).unwrap_or("no reason given"));
        Err(match status {
            StatusCode::UNAUTHORIZED => Stop::Auth(format!("Apple didn't accept your developer key: {why}")).into(),
            StatusCode::FORBIDDEN => Stop::Auth(format!("Your Apple Music login has expired: {why}")).into(),
            _ => anyhow!(Failed { status, why }),
        })
    }

    async fn all(&self, path: &str, query: &Query<'_>) -> Result<Vec<Value>> {
        let mut found = Vec::new();
        loop {
            let offset = found.len().to_string();
            let mut query = query.to_vec();
            query.extend([("limit", "100"), ("offset", offset.as_str())]);
            let mut page = match self.get(path, &query).await {
                Ok(page) => page,
                // How Apple says that a list is empty.
                Err(e) if found.is_empty() && e.downcast_ref::<Failed>().is_some_and(|f| f.status == StatusCode::NOT_FOUND) => return Ok(found),
                Err(e) => return Err(e),
            };
            let Value::Array(list) = page["data"].take() else {
                bail!("Apple Music sent only part of the list. Try again later");
            };
            let empty = list.is_empty();
            found.extend(list);
            if empty || page["next"].is_null() {
                return Ok(found);
            }
        }
    }

    async fn catalogue(&self, path: &str, query: &Query<'_>) -> Result<Value> {
        match self.get(&format!("/catalog/{}{path}", self.country), query).await {
            Err(e) if e.downcast_ref::<Failed>().is_some_and(|f| f.status.is_client_error()) => Ok(Value::Null),
            other => other,
        }
    }

    async fn put(&self, place: &Place, ids: &[String]) -> Result<Value> {
        match place {
            Place::Playlist(id) => {
                let data: Vec<Value> = ids.iter().map(|id| json!({"id": id, "type": "songs"})).collect();
                let path = format!("/me/library/playlists/{id}/tracks");
                self.request(Method::POST, &path, &[], Some(json!({"data": data}))).await
            }
            Place::Library(what) => self.request(Method::POST, "/me/library", &[(what, &ids.join(","))], None).await,
        }
    }

    /// Try all at once, and on refusal one by one. Returns the refused ones.
    async fn put_each(&self, place: Place, ids: &[String]) -> Result<Vec<String>> {
        match self.put(&place, ids).await {
            Ok(_) => return Ok(Vec::new()),
            Err(e) if !e.is::<Failed>() => return Err(e),
            Err(_) if ids.len() == 1 => return Ok(ids.to_vec()),
            Err(_) => {}
        }
        let mut bad = Vec::new();
        for id in ids {
            match self.put(&place, std::slice::from_ref(id)).await {
                Ok(_) => {}
                Err(e) if e.is::<Failed>() => bad.push(id.clone()),
                Err(e) => return Err(e),
            }
        }
        Ok(bad)
    }
}

/// Where things can be added.
enum Place {
    Playlist(String),
    Library(&'static str),
}

#[derive(Debug)]
struct Failed {
    status: StatusCode,
    why: String,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Apple Music answered {}: {}", self.status, self.why)
    }
}

impl std::error::Error for Failed {}

fn string(v: &Value) -> String {
    clean(v.as_str().unwrap_or_default())
}

/// Library entries point to the catalogue, where the ids are that can be added.
fn original(v: &Value) -> &Value {
    let catalogue = &v["relationships"]["catalog"]["data"][0];
    if catalogue["id"].is_string() { catalogue } else { v }
}

fn track(v: &Value) -> Track {
    let (own, source) = (&v["attributes"], original(v));
    let play = &own["playParams"]["catalogId"];
    Track {
        id: if source["id"] == v["id"] && play.is_string() { string(play) } else { string(&source["id"]) },
        title: string(&own["name"]),
        artists: vec![string(&own["artistName"])],
        album: string(&own["albumName"]),
        duration_ms: own["durationInMillis"].as_u64().unwrap_or(0),
        isrc: clean_isrc(source["attributes"]["isrc"].as_str()),
        year: own["releaseDate"].as_str().and_then(dates::year),
        added: None,
        gone: own["playParams"].is_null(),
    }
}

fn item(v: &Value) -> Item {
    let source = original(v);
    let about = &source["attributes"];
    Item {
        id: string(&source["id"]),
        name: string(&about["name"]),
        artists: about["artistName"].as_str().map(clean).into_iter().collect(),
        upc: about["upc"].as_str().map(|u| u.trim_start_matches('0').to_string()).filter(|u| !u.is_empty()),
        size: about["trackCount"].as_u64().unwrap_or(0) as usize,
    }
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

#[async_trait]
impl Provider for Apple {
    fn service(&self) -> Service {
        Service::Apple
    }

    fn account(&self) -> &str {
        "you"
    }

    fn batch(&self, library: bool) -> usize {
        if library { 25 } else { 100 }
    }

    fn removes(&self) -> bool {
        false
    }

    fn has(&self, kind: Kind) -> bool {
        kind == Kind::Album
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let found = self.all("/me/library/playlists", &[]).await?;
        Ok(found
            .iter()
            .map(|v| {
                let about = &v["attributes"];
                let cover = about["artwork"]["url"].as_str().map(|u| u.replace("{w}x{h}", "640x640"));
                Playlist {
                    name: string(&about["name"]),
                    description: string(&about["description"]["standard"]),
                    owned: about["canEdit"].as_bool().unwrap_or(false),
                    cover: cover.filter(|u| !u.contains('{')),
                    ..Playlist::with_id(&string(&v["id"]))
                }
            })
            .collect())
    }

    async fn playlist_at(&self, link: &str) -> Result<Option<Playlist>> {
        let Ok(url) = reqwest::Url::parse(link) else { return Ok(None) };
        if url.host_str() != Some("music.apple.com") || !url.path().contains("/playlist/") {
            return Ok(None);
        }
        let id = url.path().rsplit('/').next().unwrap_or_default().to_string();
        let found = self.catalogue(&format!("/playlists/{id}"), &[]).await?;
        let about = &found["data"][0]["attributes"];
        if about.is_null() {
            bail!("Apple Music doesn't have that playlist, or it isn't public");
        }
        Ok(Some(Playlist { name: string(&about["name"]), owned: false, ..Playlist::with_id(&id) }))
    }

    /// Apple has no list of liked songs that apps can see; the songs in the library come closest.
    async fn tracks(&self, playlist: &Playlist) -> Result<Tracks> {
        let path = if playlist.liked {
            "/me/library/songs".into()
        } else if playlist.id.starts_with("pl.") {
            format!("/catalog/{}/playlists/{}/tracks", self.country, playlist.id)
        } else {
            format!("/me/library/playlists/{}/tracks", playlist.id)
        };
        let found = self.all(&path, &[("include", "catalog")]).await?;
        let songs: Vec<Track> = found.iter().filter(|v| v["type"].as_str().is_some_and(|t| t.ends_with("songs"))).map(track).collect();
        Ok(Tracks { skipped: found.len() - songs.len(), tracks: songs })
    }

    async fn by_isrc(&self, isrc: &str) -> Result<Vec<Track>> {
        let found = self.catalogue("/songs", &[("filter[isrc]", isrc)]).await?;
        Ok(list(&found["data"]).map(track).collect())
    }

    async fn search(&self, title: &str, artist: &str) -> Result<Vec<Track>> {
        let term = format!("{artist} {title}");
        let found = self.catalogue("/search", &[("term", term.trim()), ("types", "songs"), ("limit", "25")]).await?;
        Ok(list(&found["results"]["songs"]["data"]).map(track).collect())
    }

    async fn create(&self, name: &str, description: &str, _public: bool) -> Result<String> {
        let body = json!({"attributes": {"name": name, "description": description}});
        let made = self.request(Method::POST, "/me/library/playlists", &[], Some(body)).await?;
        made["data"][0]["id"].as_str().map(String::from).context("Apple Music didn't say which playlist it made")
    }

    async fn add(&self, playlist_id: &str, ids: &[String]) -> Result<Vec<String>> {
        self.put_each(Place::Playlist(playlist_id.into()), ids).await
    }

    async fn like(&self, ids: &[String]) -> Result<Vec<String>> {
        self.put_each(Place::Library("ids[songs]"), ids).await
    }

    async fn library(&self, _kind: Kind) -> Result<Vec<Item>> {
        Ok(self.all("/me/library/albums", &[("include", "catalog")]).await?.iter().map(item).collect())
    }

    async fn lookup(&self, _kind: Kind, wanted: &Item) -> Result<Vec<Item>> {
        if let Some(upc) = &wanted.upc {
            // Not everyone writes the zeros in front.
            let codes = format!("{upc:0>12},{upc:0>13}");
            let found = self.catalogue("/albums", &[("filter[upc]", &codes)]).await?;
            let found: Vec<Item> = list(&found["data"]).map(item).collect();
            if !found.is_empty() {
                return Ok(found);
            }
        }
        let term = format!("{} {}", wanted.artists.first().map_or("", String::as_str), wanted.name);
        let found = self.catalogue("/search", &[("term", term.trim()), ("types", "albums"), ("limit", "25")]).await?;
        Ok(list(&found["results"]["albums"]["data"]).map(item).collect())
    }

    async fn save(&self, _kind: Kind, ids: &[String]) -> Result<Vec<String>> {
        self.put_each(Place::Library("ids[albums]"), ids).await
    }
}

#[cfg(test)]
mod tests {
    use ring::signature::{ECDSA_P256_SHA256_FIXED, KeyPair, UnparsedPublicKey};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[test]
    fn signs_developer_tokens() {
        let random = ring::rand::SystemRandom::new();
        let der = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        let pem = format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", STANDARD.encode(der.as_ref()));
        let token = developer_token("TEAM123456", "KEY1234567", &pem).unwrap();
        let (text, signature) = token.rsplit_once('.').unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der.as_ref(), &random).unwrap();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key.public_key().as_ref())
            .verify(text.as_bytes(), &URL_SAFE_NO_PAD.decode(signature).unwrap())
            .unwrap();
        assert!(developer_token("T", "K", "hello").is_err());
    }

    #[tokio::test]
    async fn local_login_page() {
        let (tell, told) = tokio::sync::oneshot::channel();
        let login = tokio::spawn(async move { login("dev", |url| tell.send(url.to_string()).unwrap()).await });
        let url = reqwest::Url::parse(&told.await.unwrap()).unwrap();
        let ask = async |request: String| {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", url.port().unwrap())).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.unwrap();
            answer
        };
        assert!(ask("GET / HTTP/1.1\r\n\r\n".into()).await.starts_with("HTTP/1.1 404"));
        assert!(ask(format!("GET {} HTTP/1.1\r\n\r\n", url.path())).await.contains("musickit.js"));
        let token = "t".repeat(60);
        ask(format!("POST {} HTTP/1.1\r\nContent-Length: 60\r\n\r\n{token}", url.path())).await;
        assert_eq!(login.await.unwrap().unwrap(), token);
    }

    #[tokio::test]
    async fn reads_and_adds() {
        let server = MockServer::start().await;
        let answer = |v: Value| ResponseTemplate::new(200).set_body_json(v);
        Mock::given(path("/me/storefront"))
            .and(header("music-user-token", "u"))
            .respond_with(answer(json!({"data": [{"id": "nl"}]})))
            .mount(&server)
            .await;
        let song = json!({"id": "i.1", "type": "library-songs",
            "attributes": {"name": "One", "artistName": "Anna", "durationInMillis": 1000, "playParams": {"catalogId": "11"}},
            "relationships": {"catalog": {"data": [{"id": "11", "attributes": {"isrc": "GBDUW0000059"}}]}}});
        let own = json!({"id": "i.2", "type": "library-songs", "attributes": {"name": "Demo", "artistName": "Me"}});
        Mock::given(path("/me/library/playlists/p.1/tracks"))
            .and(query_param("offset", "0"))
            .and(method("GET"))
            .respond_with(answer(json!({"data": [song, own, {"id": "i.3", "type": "library-music-videos"}]})))
            .mount(&server)
            .await;
        Mock::given(path("/me/library/playlists/p.1/tracks"))
            .and(method("POST"))
            .respond_with(|r: &wiremock::Request| {
                ResponseTemplate::new(if String::from_utf8_lossy(&r.body).contains("bad") { 400 } else { 204 })
            })
            .mount(&server)
            .await;
        let login = AppleLogin { developer: "d".into(), user: "u".into() };
        let apple = Apple::connect(login, &server.uri()).await.unwrap();
        let read = apple.tracks(&Playlist::with_id("p.1")).await.unwrap();
        assert_eq!((read.tracks.len(), read.skipped), (2, 1));
        assert_eq!((read.tracks[0].id.as_str(), read.tracks[0].isrc.as_deref()), ("11", Some("GBDUW0000059")));
        assert_eq!(read.tracks[1].id, "i.2");
        // A damaged answer is not an empty playlist.
        for (id, body) in [("p.html", "<html>"), ("p.odd", "{}")] {
            Mock::given(path(format!("/me/library/playlists/{id}/tracks")))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            assert!(apple.tracks(&Playlist::with_id(id)).await.is_err());
        }
        // A playlist without songs is "not found".
        assert!(apple.tracks(&Playlist::with_id("p.empty")).await.unwrap().tracks.is_empty());
        assert_eq!(apple.add("p.1", &["11", "bad"].map(String::from)).await.unwrap(), ["bad"]);
    }
}
