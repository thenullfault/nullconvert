//! nullconvert with a window. All the work is done by the same engine as the command.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use nullconvert::convert::{Outcome, Pick, Target, find_all, find_items};
use nullconvert::history;
use nullconvert::job::{library_name, playlist_link};
use nullconvert::model::{Kind, Playlist, Service, Track};
use nullconvert::net::Stop;
use nullconvert::provider::Provider;
use nullconvert::store::{Match, Store};
use nullconvert::{setup, ui};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Notify;

const SITE: &str = "https://thenullfault.github.io/nullconvert/";

static APP: OnceLock<AppHandle> = OnceLock::new();
/// One thing at a time: they share the data folder and the services' patience.
static TURN: Mutex<()> = Mutex::new(());
static CANCEL: Notify = Notify::const_new();

/// What went wrong, in a form the window can act on.
#[derive(Serialize)]
struct Problem {
    message: String,
    /// `login`, `cancelled` or `other`.
    kind: &'static str,
    service: Option<Service>,
}

/// An error that says which service has to be signed in to.
#[derive(Debug)]
struct NeedsLogin(Service, String);

impl std::fmt::Display for NeedsLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for NeedsLogin {}

#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stopped")
    }
}
impl std::error::Error for Cancelled {}

impl From<anyhow::Error> for Problem {
    fn from(e: anyhow::Error) -> Self {
        let (kind, service) = match (e.downcast_ref::<NeedsLogin>(), e.is::<Cancelled>()) {
            (Some(login), _) => ("login", Some(login.0)),
            (_, true) => ("cancelled", None),
            _ => ("other", None),
        };
        Problem { message: format!("{e:#}"), kind, service }
    }
}

type Work<'s, T> = Pin<Box<dyn Future<Output = Result<T>> + 's>>;

/// Do something with the data folder, away from the window's own thread. The folder is
/// opened again each time, as the command may have changed it in the meantime.
async fn work<T: Send + 'static>(job: impl for<'s> FnOnce(&'s Store) -> Work<'s, T> + Send + 'static) -> Result<T, Problem> {
    let task = move || -> Result<T> {
        let _turn = TURN.lock().unwrap_or_else(|broken| broken.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(async {
            let store = Store::open()?;
            let Some(_lock) = store.lock()? else {
                bail!("nullconvert is already busy in a terminal, or with a scheduled sync. Try again when that's done");
            };
            let result = tokio::select! {
                result = job(&store) => result,
                () = CANCEL.notified() => Err(Cancelled.into()),
            };
            store.flush()?;
            result
        })
    };
    let done = tauri::async_runtime::spawn_blocking(task).await;
    Ok(done.map_err(|_| anyhow!("Something unexpected went wrong. Please report it"))??)
}

/// Sign in with what was saved.
async fn open(service: Service, store: &Store) -> Result<Box<dyn Provider + '_>> {
    match setup::try_saved(service, store).await {
        Ok(Some(provider)) => Ok(provider),
        Ok(None) => Err(NeedsLogin(service, format!("You're not signed in to {service}")).into()),
        Err(e) if matches!(e.downcast_ref(), Some(Stop::Auth(_))) => Err(NeedsLogin(service, e.to_string()).into()),
        Err(e) => Err(e),
    }
}

fn describe(on: &dyn Provider) -> Value {
    json!({ "account": on.account(), "exposes": on.exposes(), "albums": on.has(Kind::Album), "artists": on.has(Kind::Artist) })
}

#[tauri::command]
fn services() -> Value {
    // Apple Music needs a paid developer account and a key file: that stays with the command.
    Service::ALL.iter().filter(|s| **s != Service::Apple).map(|s| json!({ "slug": s, "name": s.to_string() })).collect()
}

/// Who's signed in, and what the service can do.
#[tauri::command]
async fn account(service: Service) -> Result<Value, Problem> {
    work(move |store| Box::pin(async move { Ok(describe(open(service, store).await?.as_ref())) })).await
}

/// The same, with the playlists.
#[tauri::command]
async fn library(service: Service) -> Result<Value, Problem> {
    work(move |store| {
        Box::pin(async move {
            let on = open(service, store).await?;
            let all = on.playlists().await?;
            let playlists: Vec<Value> =
                all.iter().filter(|p| !p.liked).map(|p| json!({ "id": p.id, "name": p.name, "count": p.count, "owned": p.owned })).collect();
            Ok(json!({ "about": describe(on.as_ref()), "playlists": playlists }))
        })
    })
    .await
}

/// Whether signing in only takes the browser, because the app was set up before.
#[tauri::command]
async fn known_app(service: Service) -> Result<bool, Problem> {
    work(move |store| Box::pin(async move { Ok(setup::known_app(service, store)?.is_some()) })).await
}

#[tauri::command]
async fn login(service: Service, secret: Option<String>) -> Result<Value, Problem> {
    work(move |store| {
        Box::pin(async move {
            let secret = match secret {
                Some(typed) => setup::read_secret(service, &typed).context("That doesn't look right. Copy it again, without anything around it")?,
                None => setup::known_app(service, store)?.context("Paste the Client ID first")?,
            };
            let show = |url: &str| {
                let opened = browse(url);
                tell("approve", json!({ "url": url, "opened": opened }));
            };
            Ok(describe(setup::login_with(service, secret, store, show).await?.as_ref()))
        })
    })
    .await
}

#[tauri::command]
fn cancel() {
    CANCEL.notify_waiters();
}

/// Move playlists over. `ids` are playlists, or `liked`, `albums` and `artists`.
#[tauri::command]
async fn convert(from: Service, to: Service, ids: Vec<String>, public: bool) -> Result<(), Problem> {
    work(move |store| {
        Box::pin(async move {
            if from == to {
                bail!("Choose two different services");
            }
            let source = open(from, store).await?;
            let destination = open(to, store).await?;
            let mine = source.playlists().await?;
            let existing: HashMap<String, Playlist> = destination.playlists().await?.into_iter().map(|p| (p.id.clone(), p)).collect();
            let target = Target { to: destination.as_ref(), existing: &existing, store, public, fresh: false };
            for id in ids {
                let result = match id.as_str() {
                    "albums" => move_items(Kind::Album, &id, source.as_ref(), &target).await,
                    "artists" => move_items(Kind::Artist, &id, source.as_ref(), &target).await,
                    "liked" => move_songs(&Playlist::liked(), &id, source.as_ref(), &target).await,
                    _ => match mine.iter().find(|p| p.id == id) {
                        Some(playlist) => move_songs(playlist, &id, source.as_ref(), &target).await,
                        None => Err(anyhow!("This playlist is gone")),
                    },
                };
                // One bad playlist shouldn't hold up the rest, but a lost login would.
                let result = match result {
                    Err(e) if e.is::<Stop>() => return Err(e),
                    Err(e) => json!({ "id": id, "error": format!("{e:#}") }),
                    Ok(result) => result,
                };
                tell("moved", result);
            }
            Ok(())
        })
    })
    .await
}

fn tell(event: &str, what: Value) {
    if let Some(app) = APP.get() {
        // Only fails when the window is closing.
        let _ = app.emit(event, what);
    }
}

/// Tells the window how far a playlist is.
struct Progress<'a> {
    id: &'a str,
    total: usize,
    stage: &'static str,
    done: Cell<usize>,
}

impl<'a> Progress<'a> {
    fn new(id: &'a str, total: usize, stage: &'static str) -> Self {
        let new = Progress { id, total, stage, done: Cell::new(0) };
        new.step(0);
        new
    }

    fn step(&self, by: usize) {
        self.done.set(self.done.get() + by);
        tell("progress", json!({ "id": self.id, "done": self.done.get(), "total": self.total, "stage": self.stage }));
    }
}

fn song(track: &Track) -> Value {
    json!({ "id": track.id, "label": track.label(), "length": if track.duration_ms > 0 { track.length() } else { String::new() } })
}

async fn move_songs(playlist: &Playlist, id: &str, from: &dyn Provider, target: &Target<'_>) -> Result<Value> {
    Progress::new(id, 0, "read");
    let read = from.tracks(playlist).await?;
    let progress = Progress::new(id, read.tracks.len(), "find");
    let found = find_all(&read.tracks, from, target.to, target.store, |_, _| progress.step(1)).await?;
    let picks: Vec<Pick> =
        read.tracks.iter().zip(&found).filter_map(|(t, o)| Some(Pick { id: o.id()?.into(), isrc: t.isrc.clone() })).collect();
    let progress = Progress::new(id, picks.len(), "save");
    let written = target.write(playlist, from, picks, |n| progress.step(n)).await?;

    let (mut lost, mut unsure) = (Vec::new(), Vec::new());
    for (track, outcome) in read.tracks.iter().zip(&found) {
        match outcome {
            Outcome::Unsure(maybe) => unsure.push(json!({ "song": song(track), "maybe": maybe.iter().map(song).collect::<Vec<_>>() })),
            Outcome::Missing => lost.push(json!({ "song": song(track), "why": "not found" })),
            Outcome::Exact(id) | Outcome::Close(id) if written.refused.contains(id) => {
                lost.push(json!({ "song": song(track), "why": format!("refused by {}", target.to.service()) }));
            }
            _ => {}
        }
    }
    Ok(json!({ "id": id, "added": written.added, "present": written.present, "made": written.targets, "lost": lost, "unsure": unsure }))
}

async fn move_items(kind: Kind, id: &str, from: &dyn Provider, target: &Target<'_>) -> Result<Value> {
    Progress::new(id, 0, "read");
    let items = from.library(kind).await.with_context(|| library_name(kind).to_string())?;
    let progress = Progress::new(id, items.len(), "find");
    let found = find_items(kind, &items, target.to, |_, _| progress.step(1)).await?;
    let ids: Vec<String> = found.iter().flatten().cloned().collect();
    let progress = Progress::new(id, ids.len(), "save");
    let written = target.write_items(kind, ids, |n| progress.step(n)).await?;
    let mut lost = Vec::new();
    for (item, found) in items.iter().zip(&found) {
        let why = match found {
            None => "not found",
            Some(id) if written.refused.contains(id) => "refused",
            Some(_) => continue,
        };
        // An album looks like a song here: artist and title.
        let shown = Track { title: item.name.clone(), artists: item.artists.clone(), ..Track::default() };
        lost.push(json!({ "song": song(&shown), "why": why }));
    }
    Ok(json!({ "id": id, "added": written.added, "present": written.present, "made": [], "lost": lost, "unsure": [] }))
}

#[derive(Deserialize)]
struct Choice {
    song: String,
    /// `None` leaves the song out from now on.
    pick: Option<String>,
}

/// Remember the choices for songs with only similar matches. Converting again adds them.
#[tauri::command]
async fn choose(from: Service, to: Service, choices: Vec<Choice>) -> Result<(), Problem> {
    work(move |store| {
        Box::pin(async move {
            for choice in choices {
                store.remember(from, &choice.song, to, Match { id: choice.pick.unwrap_or_default(), exact: false });
            }
            Ok(())
        })
    })
    .await
}

/// What the last run changed, or nothing.
#[tauri::command]
async fn last_run() -> Result<Option<Value>, Problem> {
    work(|store| {
        Box::pin(async move {
            Ok(history::runs(&store.dir().join("history")).first().map(|run| {
                let on: Vec<String> = run.services().iter().map(ToString::to_string).collect();
                json!({ "started": run.started, "summary": run.summary(), "on": on.join(", ") })
            }))
        })
    })
    .await
}

/// Take back the run that was shown, not one that a sync made since.
#[tauri::command]
async fn undo(started: u64) -> Result<Vec<String>, Problem> {
    work(move |store| {
        Box::pin(async move {
            let runs = history::runs(&store.dir().join("history"));
            let run = runs.first().filter(|r| r.started == started).context("Something else changed your playlists since. Look again")?;
            let mut remarks = Vec::new();
            for service in run.services() {
                remarks.extend(run.undo(open(service, store).await?.as_ref()).await?);
            }
            run.close()?;
            remarks.extend(run.forget(store)?);
            Ok(remarks)
        })
    })
    .await
}

/// Whether it could be opened. Tests of debug builds keep the browser closed.
fn browse(address: &str) -> bool {
    let stay = cfg!(debug_assertions) && std::env::var_os("NULLCONVERT_TEST_NO_BROWSER").is_some();
    !stay && open::that_detached(address).is_ok()
}

/// Open something in the browser. The window can only name what, not give an address.
#[tauri::command]
fn show(what: &str, service: Option<Service>, id: Option<String>) {
    let address = match (what, service, id) {
        ("playlist", Some(service), Some(id)) => playlist_link(service, &id),
        ("guide", Some(service), _) => format!("{SITE}#{}", service.slug()),
        ("start", Some(service), _) => match service {
            Service::Spotify => "https://developer.spotify.com/dashboard",
            Service::Tidal => "https://developer.tidal.com/dashboard",
            Service::Deezer => "https://www.deezer.com",
            Service::Youtube => "https://music.youtube.com",
            Service::Listenbrainz => "https://listenbrainz.org/settings/",
            Service::Apple | Service::File => return,
        }
        .into(),
        _ => SITE.into(),
    };
    if address.starts_with("https://") {
        browse(&address);
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .setup(|app| {
            let _ = APP.set(app.handle().clone());
            let _ = ui::WARNINGS.set(|text| tell("warning", json!(text)));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![services, account, library, known_app, login, cancel, convert, choose, last_run, undo, show])
        .run(tauri::generate_context!())
        .expect("could not open the window");
}
