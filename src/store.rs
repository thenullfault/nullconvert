//! What is kept between runs: logins, found matches, and which playlist became which.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::history::{History, private_dir};
use crate::model::Service;
use crate::net::unix;
use crate::smart::Smart;
use crate::sync::Pair;
use crate::vault::{Safe, Vault};

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    pub spotify_client_id: Option<String>,
    pub spotify: Option<Token>,
    pub deezer_arl: Option<String>,
    pub tidal_client_id: Option<String>,
    pub tidal: Option<Token>,
    /// The cookie header of a signed-in browser.
    pub youtube_cookie: Option<String>,
    pub apple: Option<AppleLogin>,
    pub listenbrainz: Option<String>,
}

impl Credentials {
    /// Where the login of a service with a token is kept.
    pub fn token(&mut self, service: Service) -> Option<&mut Option<Token>> {
        match service {
            Service::Spotify => Some(&mut self.spotify),
            Service::Tidal => Some(&mut self.tidal),
            _ => None,
        }
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct AppleLogin {
    /// Proves who the developer is; valid for months.
    pub developer: String,
    /// Gives access to the library of the user.
    pub user: String,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Token {
    pub access: String,
    pub refresh: String,
    /// Unix seconds.
    pub expires_at: u64,
    /// Granted permissions, separated by spaces.
    #[serde(default)]
    pub scope: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Match {
    /// Empty when the user wants this song left out.
    pub id: String,
    pub exact: bool,
}

pub struct Store {
    dir: PathBuf,
    /// Read when first needed: opening them can mean asking the system for the key.
    credentials: Mutex<Option<Credentials>>,
    vault: Mutex<Vault>,
    matches: Mutex<HashMap<String, Match>>,
    links: Mutex<HashMap<String, Vec<String>>>,
    syncs: Mutex<Vec<Pair>>,
    smart: Mutex<Vec<Smart>>,
    pub history: History,
}

impl Store {
    pub fn open() -> Result<Self> {
        // A folder of one's own choice may travel between computers, so it has to work by itself.
        let (dir, key) = match std::env::var_os("NULLCONVERT_HOME") {
            Some(dir) => (PathBuf::from(dir), crate::setup::override_host("NULLCONVERT_TEST_KEY", String::new())),
            None => (
                directories::ProjectDirs::from("", "", "nullconvert")
                    .context("could not find your home folder")?
                    .data_local_dir()
                    .to_path_buf(),
                "logins".to_string(),
            ),
        };
        Self::with_key(dir, Some(key).filter(|k| !k.is_empty()))
    }

    #[cfg(test)]
    pub fn at(dir: PathBuf) -> Result<Self> {
        Self::with_key(dir, None)
    }

    fn with_key(dir: PathBuf, key: Option<String>) -> Result<Self> {
        private_dir(&dir).with_context(|| format!("could not create {}", dir.display()))?;
        Ok(Store {
            syncs: Mutex::new(load_list(&dir.join("syncs.json"))?),
            smart: Mutex::new(load_list(&dir.join("smart.json"))?),
            credentials: Mutex::default(),
            vault: Mutex::new(Vault::new(key)),
            matches: Mutex::new(load(&dir.join("matches.json"))),
            links: Mutex::new(load(&dir.join("links.json"))),
            history: History::new(dir.join("history"), unix()),
            dir,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn credentials(&self) -> Result<Credentials> {
        let mut known = self.credentials.lock().unwrap();
        Ok(self.unlocked(&mut known)?.clone())
    }

    /// The logins, read from disk the first time. Files of older versions get encrypted.
    fn unlocked<'c>(&self, known: &'c mut Option<Credentials>) -> Result<&'c mut Credentials> {
        if known.is_none() {
            let path = self.dir.join("credentials.json");
            let read = match fs::read(&path) {
                Ok(bytes) => {
                    let opened = self.vault.lock().unwrap().open(&bytes)?;
                    if opened.text.is_none() {
                        crate::ui::warn(crate::lang::tr("Your saved logins can't be read any more, so you have to sign in again"));
                    }
                    let read = opened.text.and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
                    if !opened.sealed {
                        self.save_credentials(&read)?;
                    }
                    read
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Credentials::default(),
                Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
            };
            *known = Some(read);
        }
        Ok(known.as_mut().expect("filled above"))
    }

    fn save_credentials(&self, credentials: &Credentials) -> Result<()> {
        let plain = serde_json::to_vec(credentials)?;
        let path = self.dir.join("credentials.json");
        match self.vault.lock().unwrap().seal(&plain)? {
            Safe::Yes(sealed) => write(&path, &sealed),
            Safe::ByChoice => write(&path, &plain),
            Safe::No(why) => {
                static SAID: AtomicBool = AtomicBool::new(false);
                if !SAID.swap(true, Ordering::Relaxed) {
                    crate::ui::warn(&t!("Your logins are saved without encryption, because {}", why));
                }
                write(&path, &plain)
            }
        }
    }

    pub fn edit_credentials(&self, edit: impl FnOnce(&mut Credentials)) -> Result<()> {
        let mut known = self.credentials.lock().unwrap();
        let credentials = self.unlocked(&mut known)?;
        edit(credentials);
        self.save_credentials(credentials)
    }

    pub fn cached(&self, from: Service, id: &str, to: Service) -> Option<Match> {
        self.matches.lock().unwrap().get(&key(from, id, to)).cloned()
    }

    /// Remember a match. Written to disk by [`Store::flush`].
    pub fn remember(&self, from: Service, id: &str, to: Service, found: Match) {
        if !id.is_empty() {
            self.matches.lock().unwrap().insert(key(from, id, to), found);
        }
    }

    pub fn flush(&self) -> Result<()> {
        save(&self.dir.join("matches.json"), &*self.matches.lock().unwrap())
    }

    pub fn syncs(&self) -> Vec<Pair> {
        self.syncs.lock().unwrap().clone()
    }

    pub fn edit_syncs<T>(&self, edit: impl FnOnce(&mut Vec<Pair>) -> T) -> Result<T> {
        let mut syncs = self.syncs.lock().unwrap();
        let result = edit(&mut syncs);
        save(&self.dir.join("syncs.json"), &*syncs)?;
        Ok(result)
    }

    pub fn smart(&self) -> Vec<Smart> {
        self.smart.lock().unwrap().clone()
    }

    pub fn edit_smart<T>(&self, edit: impl FnOnce(&mut Vec<Smart>) -> T) -> Result<T> {
        let mut smart = self.smart.lock().unwrap();
        let result = edit(&mut smart);
        save(&self.dir.join("smart.json"), &*smart)?;
        Ok(result)
    }

    /// Keep other runs out until the returned file is dropped. `None` if one is busy.
    pub fn lock(&self) -> Result<Option<fs::File>> {
        let file = fs::File::create(self.dir.join("lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e).context("could not lock the data folder"),
        }
    }

    /// Playlists an earlier run made for this source playlist.
    pub fn linked(&self, from: Service, id: &str, to: Service) -> Vec<String> {
        self.links.lock().unwrap().get(&key(from, id, to)).cloned().unwrap_or_default()
    }

    pub fn link(&self, from: Service, id: &str, to: Service, targets: &[String]) -> Result<()> {
        let mut links = self.links.lock().unwrap();
        links.insert(key(from, id, to), targets.to_vec());
        save(&self.dir.join("links.json"), &*links)
    }
}

/// Unlike the rest these can't be rebuilt, so a damaged file is reported.
fn load_list<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("{} is damaged", path.display())),
        Err(_) => Ok(Vec::new()),
    }
}

fn key(from: Service, id: &str, to: Service) -> String {
    format!("{}:{id}>{}", from.slug(), to.slug())
}

/// A missing or damaged file counts as empty: everything here can be rebuilt.
fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    write(path, &serde_json::to_vec(value)?)
}

/// Write to a temporary file and swap it in, so a crash can't leave half a file.
/// Readable by the owner only.
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let write = || -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    };
    write().with_context(|| format!("could not save {}", path.display()))
}
