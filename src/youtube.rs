//! YouTube Music, the way its own website talks to it.
//!
//! There is no official API, so this uses the cookies of the user's own browser
//! session. Finding songs works the same as in the website's search box.

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use crate::model::{Item, Kind, Playlist, Service, Track, clean};
use crate::net::{Gate, Stop, client, json as read_json, send, unix};
use crate::provider::{Provider, Tracks};

const SITE: &str = "https://music.youtube.com";
const LIKED: &str = "LM";
/// Search filters, as the website sends them.
const SONGS: &str = "EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D";
const ALBUMS: &str = "EgWKAQIYAWoKEAkQBRAKEAMQBA%3D%3D";
const ARTISTS: &str = "EgWKAQIgAWoKEAkQBRAKEAMQBA%3D%3D";

pub struct Youtube {
    http: Client,
    site: String,
    cookie: String,
    /// The part of the cookie that signs requests.
    secret: String,
    gate: Gate,
    name: String,
}

/// The value that signs requests, if this looks like the cookies of a login.
pub fn secret(cookie: &str) -> Option<&str> {
    let value = |name: &str| cookie.split(';').filter_map(|c| c.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v);
    value("__Secure-3PAPISID").or(value("SAPISID")).filter(|v| !v.is_empty())
}

/// Tidy up a pasted cookie header. `None` if it isn't one.
pub fn read_cookie(input: &str) -> Option<String> {
    let text = input.trim();
    let text = text.get(..7).filter(|p| p.eq_ignore_ascii_case("cookie:")).map_or(text, |_| text[7..].trim());
    let fine = text.bytes().all(|b| (0x20..0x7f).contains(&b)) && secret(text).is_some();
    fine.then(|| text.to_string())
}

impl Youtube {
    pub async fn connect(cookie: &str) -> Result<Self> {
        Self::connect_to(cookie, SITE).await
    }

    pub async fn connect_to(cookie: &str, site: &str) -> Result<Self> {
        let secret = secret(cookie).context("the saved YouTube Music login is damaged")?.to_string();
        let mut youtube = Self::anonymous(site)?;
        youtube.cookie = cookie.into();
        youtube.secret = secret;
        let menu = youtube.call("account/account_menu", json!({}), &[], true).await?;
        let header = first(&menu, "activeAccountHeaderRenderer")
            .ok_or_else(|| Stop::Auth("YouTube Music didn't accept the login (it may have expired)".into()))?;
        youtube.name = runs(&header["accountName"]);
        Ok(youtube)
    }

    fn anonymous(site: &str) -> Result<Self> {
        Ok(Youtube {
            http: client()?,
            site: site.into(),
            cookie: String::new(),
            secret: String::new(),
            gate: Gate::new(120),
            name: String::new(),
        })
    }

    async fn call(&self, what: &str, mut body: Value, query: &[(&str, &str)], repeatable: bool) -> Result<Value> {
        body["context"] = json!({"client": {"clientName": "WEB_REMIX", "clientVersion": version(unix()), "hl": "en"}});
        let url = format!("{}/youtubei/v1/{what}", self.site);
        let response = send(&self.gate, "YouTube Music", repeatable, || {
            let mut request = self.http.post(&url).query(&[("prettyPrint", "false")]).query(query);
            request = request.header("origin", SITE).header("x-origin", SITE).json(&body);
            if !self.cookie.is_empty() {
                let now = unix();
                let hash = Sha1::digest(format!("{now} {} {SITE}", self.secret));
                let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
                request = request
                    .header("cookie", &self.cookie)
                    .header("authorization", format!("SAPISIDHASH {now}_{hash}"))
                    .header("x-goog-authuser", "0");
            }
            request
        })
        .await?;
        let status = response.status();
        let answer = read_json("YouTube Music", response).await?;
        if status.as_u16() == 401 {
            return Err(Stop::Auth("Your YouTube Music login has expired".into()).into());
        }
        if !status.is_success() {
            let why = clean(answer["error"]["message"].as_str().unwrap_or("no reason given"));
            return Err(anyhow!(Refused(format!("{status}: {why}"))));
        }
        Ok(answer)
    }

    async fn write(&self, what: &str, body: Value) -> Result<Value> {
        let answer = self.call(what, body, &[], false).await?;
        // Sometimes the site wants to show a dialog first, and does nothing.
        if first(&answer, "showEngagementPanelEndpoint").is_some() {
            return Err(Stop::Halt(
                "YouTube Music wants to show you a message first. Make a change to any playlist on music.youtube.com, then try again"
                    .into(),
            )
            .into());
        }
        Ok(answer)
    }

    /// A page and everything that loads while scrolling down.
    async fn pages(&self, id: &str) -> Result<Vec<Value>> {
        let first_page = self.call("browse", json!({"browseId": id}), &[], true).await?;
        if first_page.is_null() {
            bail!("YouTube Music sent an empty answer. Try again later");
        }
        let mut pages = vec![first_page];
        loop {
            let last = pages.last().expect("starts with one");
            let list = list_of(last);
            let (body, query) = if let Some(token) = list.and_then(|l| new_token(l)) {
                (json!({"continuation": token}), vec![])
            } else if let Some(token) = list.and_then(|l| l["continuations"][0]["nextContinuationData"]["continuation"].as_str()) {
                (json!({}), vec![("ctoken", token), ("continuation", token), ("type", "next")])
            } else {
                return Ok(pages);
            };
            let next = self.call("browse", body, &query, true).await?;
            // More was promised, so an answer without a list isn't the end of it.
            match list_of(&next) {
                None => bail!("YouTube Music sent only part of the list. Try again later"),
                Some(list) if rows(list).is_empty() => return Ok(pages),
                Some(_) => {}
            }
            pages.push(next);
        }
    }

    async fn find(&self, query: &str, filter: &str) -> Result<Vec<Value>> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let query: String = query.trim().chars().take(250).collect();
        let found = self.call("search", json!({"query": query, "params": filter}), &[], true).await?;
        Ok(all(&found, "musicResponsiveListItemRenderer").into_iter().take(20).cloned().collect())
    }

    async fn edit(&self, playlist_id: &str, actions: Vec<Value>) -> Result<()> {
        let answer = self.write("browse/edit_playlist", json!({"playlistId": playlist_id, "actions": actions})).await?;
        match answer["status"].as_str() {
            Some(status) if status.contains("SUCCEEDED") => Ok(()),
            status => Err(anyhow!(Refused(format!("change not made ({})", clean(status.unwrap_or("no status")))))),
        }
    }
}

#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "YouTube Music refused: {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// The website's version number, which holds the date.
fn version(now: u64) -> String {
    // Days since 1970 to year, month and day.
    let z = now / 86_400 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("1.{year}{month:02}{day:02}.01.00")
}

/// Everything stored under a name, however deep.
fn all<'v>(v: &'v Value, name: &str) -> Vec<&'v Value> {
    let mut found = Vec::new();
    let mut open = vec![v];
    while let Some(v) = open.pop() {
        match v {
            Value::Object(map) => {
                found.extend(map.get(name));
                open.extend(map.iter().filter(|(k, _)| *k != name).map(|(_, v)| v).collect::<Vec<_>>().into_iter().rev());
            }
            Value::Array(list) => open.extend(list.iter().rev()),
            _ => {}
        }
    }
    found
}

fn first<'v>(v: &'v Value, name: &str) -> Option<&'v Value> {
    all(v, name).into_iter().next()
}

/// The main list of a page. Playlist pages also have one with suggestions.
fn list_of(page: &Value) -> Option<&Value> {
    ["musicPlaylistShelfRenderer", "appendContinuationItemsAction", "musicPlaylistShelfContinuation", "gridContinuation", "musicShelfContinuation"]
        .iter()
        .find_map(|name| first(page, name))
        .or_else(|| first(page, "gridRenderer"))
        .or_else(|| first(page, "musicShelfRenderer"))
}

fn rows(list: &Value) -> &[Value] {
    ["contents", "continuationItems", "items"].iter().find_map(|k| list[*k].as_array()).map_or(&[], Vec::as_slice)
}

/// The token for the next part, the way playlists have it.
fn new_token(list: &Value) -> Option<&str> {
    let last = &rows(list).last()?["continuationItemRenderer"];
    first(last, "continuationCommand")?["token"].as_str()
}

fn runs(v: &Value) -> String {
    clean(&v["runs"].as_array().into_iter().flatten().filter_map(|r| r["text"].as_str()).collect::<String>())
}

/// "3:20" or "1:02:03" in milliseconds.
fn length(text: &str) -> Option<u64> {
    let parts: Vec<&str> = text.split(':').collect();
    if !(2..=3).contains(&parts.len()) || parts.iter().any(|p| p.is_empty() || p.len() > 2) {
        return None;
    }
    let seconds = parts.iter().try_fold(0u64, |total, p| Some(total * 60 + p.parse::<u64>().ok()?))?;
    Some(seconds * 1000)
}

/// The names in a line like "A & B • Album • 3:20".
fn people(cells: &[&Value]) -> Vec<String> {
    let parts = || cells.iter().flat_map(|c| c["runs"].as_array().into_iter().flatten());
    let page = |r: &Value| r["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str().unwrap_or_default().to_string();
    let linked: Vec<String> =
        parts().filter(|r| page(r).starts_with("UC")).filter_map(|r| r["text"].as_str()).map(clean).collect();
    if !linked.is_empty() {
        return linked;
    }
    // Artists without a page of their own.
    parts()
        .filter_map(|r| r["text"].as_str())
        .take_while(|t| t.trim() != "•")
        .map(clean)
        .filter(|t| !matches!(t.as_str(), "" | "&" | ","))
        .collect()
}

fn cells(row: &Value) -> Vec<&Value> {
    let of = |kind: &str, inner: &str| -> Vec<&Value> {
        row[kind].as_array().into_iter().flatten().map(|c| &c[inner]["text"]).collect()
    };
    let mut cells = of("flexColumns", "musicResponsiveListItemFlexColumnRenderer");
    cells.extend(of("fixedColumns", "musicResponsiveListItemFixedColumnRenderer"));
    cells
}

fn track(row: &Value) -> Option<Track> {
    let cells = cells(row);
    let id = row["playlistItemData"]["videoId"].as_str()?;
    let rest = cells.get(1..).unwrap_or_default();
    let linked = |start: &str| {
        rest.iter()
            .flat_map(|c| c["runs"].as_array().into_iter().flatten())
            .find(|r| r["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str().is_some_and(|b| b.starts_with(start)))
            .and_then(|r| r["text"].as_str())
            .map(clean)
    };
    let duration = rest
        .iter()
        .flat_map(|c| c["runs"].as_array().into_iter().flatten())
        .filter_map(|r| length(r["text"].as_str()?.trim()))
        .next_back();
    let artists = people(rest);
    let title = video_title(&runs(cells.first()?), artists.first().map_or("", String::as_str));
    (!title.is_empty()).then(|| Track {
        id: id.into(),
        title,
        artists,
        album: linked("MPREb").unwrap_or_default(),
        duration_ms: duration.unwrap_or(0),
        gone: row["musicItemRendererDisplayPolicy"] == "MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT",
        ..Track::default()
    })
}

/// Videos are called things like "Artist - Song (Official Video)".
fn video_title(title: &str, artist: &str) -> String {
    let mut title = title.to_string();
    for (open, close) in [('(', ')'), ('[', ']')] {
        if let Some(start) = title.to_ascii_lowercase().find(&format!("{open}official "))
            && let Some(end) = title[start..].find(close)
        {
            title.replace_range(start..start + end + 1, "");
        }
    }
    let title = title.trim();
    match title.split_once(" - ") {
        Some((head, tail)) if !artist.is_empty() && head.to_lowercase().starts_with(&artist.to_lowercase()) => tail.trim().into(),
        _ => title.into(),
    }
}

/// Albums can only be saved by the id of their hidden playlist.
fn audio_id(v: &Value) -> Option<String> {
    let text = v.to_string();
    let start = text.find("OLAK5uy_")?;
    Some(text[start..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')).collect())
}

fn item(kind: Kind, v: &Value) -> Option<Item> {
    // Library pages use tiles for albums, everything else uses rows.
    let tile = &v["musicTwoRowItemRenderer"];
    let row = if v["musicResponsiveListItemRenderer"].is_object() { &v["musicResponsiveListItemRenderer"] } else { v };
    let (name, about) = if tile.is_object() {
        (runs(&tile["title"]), vec![&tile["subtitle"]])
    } else {
        let cells = cells(row);
        (runs(cells.first()?), cells.get(1..).unwrap_or_default().to_vec())
    };
    let id = match kind {
        Kind::Album => audio_id(v)?,
        Kind::Artist => {
            let page = row["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str()?;
            page.strip_prefix("MPLA").unwrap_or(page).to_string()
        }
    };
    let artists = if kind == Kind::Album { people(&about) } else { Vec::new() };
    (!name.is_empty()).then_some(Item { id, name, artists, upc: None, size: 0 })
}

#[async_trait]
impl Provider for Youtube {
    fn service(&self) -> Service {
        Service::Youtube
    }

    fn account(&self) -> &str {
        &self.name
    }

    fn capacity(&self) -> usize {
        5000
    }

    fn batch(&self, library: bool) -> usize {
        if library { 1 } else { 50 }
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let mut found = Vec::new();
        for page in self.pages("FEmusic_liked_playlists").await? {
            for tile in list_of(&page).map(rows).unwrap_or_default().iter().map(|r| &r["musicTwoRowItemRenderer"]) {
                let browse = &tile["title"]["runs"][0]["navigationEndpoint"]["browseEndpoint"]["browseId"];
                let Some(id) = browse.as_str().and_then(|b| b.strip_prefix("VL")) else { continue };
                // Liked songs, and saved podcast episodes.
                if matches!(id, "LM" | "SE" | "RDPN") {
                    continue;
                }
                let about = runs(&tile["subtitle"]);
                let count = about.split('•').find_map(|part| {
                    let number = part.trim().strip_suffix("tracks").or(part.trim().strip_suffix("songs"))?;
                    number.trim().replace([',', '.'], "").parse().ok()
                });
                let author = people(&[&tile["subtitle"]]);
                let linked = !all(&tile["subtitle"], "browseId").is_empty();
                found.push(Playlist {
                    name: runs(&tile["title"]),
                    count: count.unwrap_or(0),
                    owned: !linked || author.contains(&self.name),
                    ..Playlist::with_id(id)
                });
            }
        }
        Ok(found)
    }

    async fn playlist_at(&self, link: &str) -> Result<Option<Playlist>> {
        let Ok(url) = reqwest::Url::parse(link) else { return Ok(None) };
        if !url.host_str().is_some_and(|h| h == "youtube.com" || h.ends_with(".youtube.com")) {
            return Ok(None);
        }
        let Some(id) = url.query_pairs().find(|(k, _)| k == "list").map(|(_, v)| v.into_owned()) else { return Ok(None) };
        if id == LIKED {
            return Ok(Some(Playlist::liked()));
        }
        let page = self.call("browse", json!({"browseId": format!("VL{id}")}), &[], true).await?;
        let header = first(&page, "musicResponsiveHeaderRenderer").or(first(&page, "musicDetailHeaderRenderer"));
        let Some(header) = header else { bail!("YouTube Music doesn't have that playlist, or it is private") };
        Ok(Some(Playlist {
            name: runs(&header["title"]),
            owned: first(&page, "musicEditablePlaylistDetailHeaderRenderer").is_some(),
            ..Playlist::with_id(&id)
        }))
    }

    async fn tracks(&self, playlist: &Playlist) -> Result<Tracks> {
        let id = if playlist.liked { LIKED } else { &playlist.id };
        let (mut tracks, mut skipped) = (Vec::new(), 0);
        for page in self.pages(&format!("VL{id}")).await? {
            for row in list_of(&page).map(rows).unwrap_or_default() {
                let row = &row["musicResponsiveListItemRenderer"];
                if row.is_object() {
                    match track(row) {
                        Some(track) => tracks.push(track),
                        None => skipped += 1,
                    }
                }
            }
        }
        Ok(Tracks { tracks, skipped })
    }

    async fn search(&self, title: &str, artist: &str) -> Result<Vec<Track>> {
        Ok(self.find(&format!("{artist} {title}"), SONGS).await?.iter().filter_map(track).collect())
    }

    async fn create(&self, name: &str, description: &str, public: bool) -> Result<String> {
        // These aren't allowed in names.
        let name = name.replace(['<', '>'], "");
        let privacy = if public { "PUBLIC" } else { "PRIVATE" };
        let body = json!({"title": name, "description": description.replace(['<', '>'], ""), "privacyStatus": privacy});
        let made = self.write("playlist/create", body).await?;
        made["playlistId"].as_str().map(String::from).context("YouTube Music didn't say which playlist it made")
    }

    async fn add(&self, playlist_id: &str, ids: &[String]) -> Result<Vec<String>> {
        let action = |id: &String| {
            json!({"action": "ACTION_ADD_VIDEO", "addedVideoId": id, "dedupeOption": "DEDUPE_OPTION_SKIP"})
        };
        match self.edit(playlist_id, ids.iter().map(action).collect()).await {
            Ok(()) => return Ok(Vec::new()),
            Err(e) if !e.is::<Refused>() => return Err(e),
            Err(_) if ids.len() == 1 => return Ok(ids.to_vec()),
            Err(_) => {}
        }
        // One bad video sinks the batch.
        let mut bad = Vec::new();
        for id in ids {
            match self.edit(playlist_id, vec![action(id)]).await {
                Ok(()) => {}
                Err(e) if e.is::<Refused>() => bad.push(id.clone()),
                Err(e) => return Err(e),
            }
        }
        Ok(bad)
    }

    async fn remove(&self, playlist_id: &str, ids: &[String]) -> Result<()> {
        // Every entry has an id of its own.
        let mut actions = Vec::new();
        for page in self.pages(&format!("VL{playlist_id}")).await? {
            for row in list_of(&page).map(rows).unwrap_or_default() {
                let data = &row["musicResponsiveListItemRenderer"]["playlistItemData"];
                if data["videoId"].as_str().is_some_and(|id| ids.iter().any(|i| i == id)) {
                    actions.push(json!({"action": "ACTION_REMOVE_VIDEO", "setVideoId": data["playlistSetVideoId"], "removedVideoId": data["videoId"]}));
                }
            }
        }
        for batch in actions.chunks(self.batch(false)) {
            self.edit(playlist_id, batch.to_vec()).await?;
        }
        Ok(())
    }

    async fn delete(&self, playlist_id: &str) -> Result<()> {
        self.write("playlist/delete", json!({"playlistId": playlist_id})).await?;
        Ok(())
    }

    async fn like(&self, ids: &[String]) -> Result<Vec<String>> {
        self.each(ids, "like/like", |id| json!({"target": {"videoId": id}})).await
    }

    async fn unlike(&self, ids: &[String]) -> Result<()> {
        self.each(ids, "like/removelike", |id| json!({"target": {"videoId": id}})).await?;
        Ok(())
    }

    async fn library(&self, kind: Kind) -> Result<Vec<Item>> {
        let page = match kind {
            Kind::Album => "FEmusic_liked_albums",
            Kind::Artist => "FEmusic_library_corpus_artists",
        };
        let pages = self.pages(page).await?;
        Ok(pages.iter().filter_map(list_of).flat_map(rows).filter_map(|v| item(kind, v)).collect())
    }

    async fn lookup(&self, kind: Kind, wanted: &Item) -> Result<Vec<Item>> {
        let (query, filter) = match kind {
            Kind::Album => (format!("{} {}", wanted.artists.first().map_or("", String::as_str), wanted.name), ALBUMS),
            Kind::Artist => (wanted.name.clone(), ARTISTS),
        };
        Ok(self.find(&query, filter).await?.iter().filter_map(|v| item(kind, v)).collect())
    }

    async fn save(&self, kind: Kind, ids: &[String]) -> Result<Vec<String>> {
        match kind {
            Kind::Album => self.each(ids, "like/like", |id| json!({"target": {"playlistId": id}})).await,
            Kind::Artist => self.each(ids, "subscription/subscribe", |id| json!({"channelIds": [id]})).await,
        }
    }

    async fn unsave(&self, kind: Kind, ids: &[String]) -> Result<()> {
        match kind {
            Kind::Album => self.each(ids, "like/removelike", |id| json!({"target": {"playlistId": id}})).await?,
            Kind::Artist => self.each(ids, "subscription/unsubscribe", |id| json!({"channelIds": [id]})).await?,
        };
        Ok(())
    }
}

impl Youtube {
    async fn each(&self, ids: &[String], what: &str, body: impl Fn(&str) -> Value) -> Result<Vec<String>> {
        let mut refused = Vec::new();
        for id in ids {
            match self.write(what, body(id)).await {
                Ok(_) => {}
                Err(e) if e.is::<Refused>() => refused.push(id.clone()),
                Err(e) => return Err(e),
            }
        }
        Ok(refused)
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{body_partial_json, header_regex, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[test]
    fn small_things() {
        assert_eq!(version(1_798_416_000), "1.20261228.01.00");
        assert_eq!(version(951_782_400), "1.20000229.01.00");
        assert_eq!((length("3:20"), length("1:00:01"), length("869M plays"), length("2001")), (Some(200_000), Some(3_601_000), None, None));
        assert_eq!(video_title("Daft Punk - Around the World (Official Music Video) [HD]", "Daft Punk"), "Around the World  [HD]");
        assert_eq!(video_title("Song - Live", "Someone"), "Song - Live");
        assert_eq!(read_cookie("Cookie: a=b; SAPISID=xyz ").as_deref(), Some("a=b; SAPISID=xyz"));
        assert_eq!(read_cookie("a=b; HSID=c"), None);
    }

    fn row(id: &str, set: &str, title: &str) -> Value {
        let cell = |runs: Value| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}});
        let link = |id: &str| json!({"browseEndpoint": {"browseId": id}});
        json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": id, "playlistSetVideoId": set},
            "flexColumns": [cell(json!([{"text": title}])), cell(json!([{"text": "Anna", "navigationEndpoint": link("UC1")}, {"text": " & "}, {"text": "Bo", "navigationEndpoint": link("UC2")}])),
                cell(json!([{"text": "The Album", "navigationEndpoint": link("MPREb_1")}]))],
            "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": {"runs": [{"text": "3:20"}]}}}]
        }})
    }

    #[tokio::test]
    async fn reads_and_edits_playlists() {
        let server = MockServer::start().await;
        let on = async |at: &str, body: Value, answer: Value| {
            Mock::given(path(format!("/youtubei/v1/{at}")))
                .and(header_regex("authorization", "^SAPISIDHASH [0-9]+_[0-9a-f]{40}$"))
                .and(body_partial_json(body))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .mount(&server)
                .await;
        };
        on("account/account_menu", json!({}), json!({"x": [{"activeAccountHeaderRenderer": {"accountName": {"runs": [{"text": "Jo"}]}}}]})).await;
        let more = json!({"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "T"}}}});
        let gone = json!({"musicResponsiveListItemRenderer": {"flexColumns": []}});
        let page = json!({"a": {"musicPlaylistShelfRenderer": {"contents": [row("v1", "s1", "One"), gone, more]}},
            "b": {"musicShelfRenderer": {"contents": [row("suggestion", "", "No")]}}});
        on("browse", json!({"browseId": "VLp"}), page).await;
        let rest = json!({"onResponseReceivedActions": [{"appendContinuationItemsAction": {"continuationItems": [row("v2", "s2", "Two"), row("v1", "s3", "One")]}}]});
        on("browse", json!({"continuation": "T"}), rest).await;
        Mock::given(path("/youtubei/v1/browse/edit_playlist"))
            .respond_with(|r: &wiremock::Request| {
                let bad = String::from_utf8_lossy(&r.body).contains("\"bad\"");
                ResponseTemplate::new(200).set_body_json(json!({"status": if bad { "STATUS_FAILED" } else { "STATUS_SUCCEEDED" }}))
            })
            .mount(&server)
            .await;

        let youtube = Youtube::connect_to("SAPISID=s", &server.uri()).await.unwrap();
        let read = youtube.tracks(&Playlist::with_id("p")).await.unwrap();
        assert_eq!(read.tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["v1", "v2", "v1"]);
        let one = &read.tracks[0];
        assert_eq!((read.skipped, one.duration_ms, one.album.as_str()), (1, 200_000, "The Album"));
        assert_eq!(one.artists, ["Anna", "Bo"]);

        // More songs were promised, but never came.
        let more = json!({"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "lost"}}}});
        on("browse", json!({"browseId": "VLcut"}), json!({"musicPlaylistShelfRenderer": {"contents": [row("v1", "s1", "One"), more]}})).await;
        on("browse", json!({"continuation": "lost"}), json!({})).await;
        assert!(youtube.tracks(&Playlist::with_id("cut")).await.is_err());

        assert_eq!(youtube.add("p", &["a", "bad"].map(String::from)).await.unwrap(), ["bad"]);
        youtube.remove("p", &["v1".to_string()]).await.unwrap();
        let sent = server.received_requests().await.unwrap();
        let last: Value = sent.last().unwrap().body_json().unwrap();
        let sets: Vec<_> = last["actions"].as_array().unwrap().iter().map(|a| a["setVideoId"].as_str().unwrap()).collect();
        assert_eq!(sets, ["s1", "s3"]);
    }

    /// Against the real site, logged out: `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn the_real_site_still_answers_the_same() {
        let youtube = Youtube::anonymous(SITE).unwrap();
        let found = youtube.search("One More Time", "Daft Punk").await.unwrap();
        assert!(found.iter().any(|t| t.artists == ["Daft Punk"] && t.duration_ms == 321_000), "{found:?}");
        let album = Item { name: "Discovery".into(), artists: vec!["Daft Punk".into()], ..Item::default() };
        let albums = youtube.lookup(Kind::Album, &album).await.unwrap();
        assert!(albums[0].id.starts_with("OLAK5uy_") && albums[0].artists == ["Daft Punk"], "{albums:?}");
        let artist = Item { name: "Daft Punk".into(), ..Item::default() };
        assert!(youtube.lookup(Kind::Artist, &artist).await.unwrap()[0].id.starts_with("UC"));
        let link = "https://www.youtube.com/playlist?list=PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI";
        let playlist = youtube.playlist_at(link).await.unwrap().unwrap();
        let read = youtube.tracks(&playlist).await.unwrap();
        assert!(!playlist.name.is_empty() && read.tracks.len() > 150, "{} {}", playlist.name, read.tracks.len());
        assert!(read.tracks.iter().all(|t| !t.artists.is_empty() && t.duration_ms > 0));
    }
}
