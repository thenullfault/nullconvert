//! Signing in: use what's saved, and walk through the setup when there's nothing.

use anyhow::{Context, Result, bail};
use inquire::{Password, PasswordDisplayMode, Text, validator::Validation};

use crate::lang::tr;
use crate::apple::{self, Apple};
use crate::deezer::Deezer;
use crate::listenbrainz::{self, ListenBrainz};
use crate::model::Service;
use crate::net::Stop;
use crate::provider::Provider;
use crate::spotify::{self, Hosts, Spotify};
use crate::oauth::REDIRECT;
use crate::store::{AppleLogin, Store};
use crate::tidal::{self, Tidal};
use crate::ui::{self, Live, bold, brand, dim};
use crate::youtube::{self, Youtube};

pub async fn connect(service: Service, store: &Store) -> Result<Box<dyn Provider + '_>> {
    let live = Live::spinner(&t!("Connecting to {}", brand(service)));
    let saved = try_saved(service, store).await;
    drop(live);
    match saved {
        Ok(Some(provider)) => return Ok(provider),
        Ok(None) => {}
        Err(e) if matches!(e.downcast_ref(), Some(Stop::Auth(_))) && ui::interactive() => ui::warn(&e.to_string()),
        Err(e) => return Err(e),
    }
    if !ui::interactive() {
        bail!("{}", t!("not signed in to {}. Run `nullconvert login {}` first", service, service.slug()));
    }
    login(service, store).await
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Debug builds can be pointed at a stand-in server.
pub fn override_host(name: &str, default: String) -> String {
    if cfg!(debug_assertions) { env(name).unwrap_or(default) } else { default }
}

fn hosts() -> Hosts {
    let real = Hosts::default();
    Hosts {
        api: override_host("NULLCONVERT_TEST_SPOTIFY_API", real.api),
        accounts: override_host("NULLCONVERT_TEST_SPOTIFY_ACCOUNTS", real.accounts),
    }
}

fn tidal_hosts() -> tidal::Hosts {
    let real = tidal::Hosts::default();
    tidal::Hosts {
        api: override_host("NULLCONVERT_TEST_TIDAL_API", real.api),
        login: override_host("NULLCONVERT_TEST_TIDAL_LOGIN", real.login),
        auth: override_host("NULLCONVERT_TEST_TIDAL_AUTH", real.auth),
    }
}

async fn open_youtube(cookie: &str) -> Result<Youtube> {
    let site = override_host("NULLCONVERT_TEST_YOUTUBE", String::new());
    if site.is_empty() { Youtube::connect(cookie).await } else { Youtube::connect_to(cookie, &site).await }
}

async fn open_listenbrainz(token: &str) -> Result<ListenBrainz> {
    let real = listenbrainz::Hosts::default();
    let hosts = listenbrainz::Hosts {
        api: override_host("NULLCONVERT_TEST_LISTENBRAINZ", real.api),
        labs: override_host("NULLCONVERT_TEST_LABS", real.labs),
        musicbrainz: override_host("NULLCONVERT_TEST_MUSICBRAINZ", real.musicbrainz),
    };
    ListenBrainz::connect(hosts, token).await
}

async fn open_apple(login: AppleLogin) -> Result<Apple> {
    Apple::connect(login, &override_host("NULLCONVERT_TEST_APPLE", apple::API.into())).await
}

async fn open_deezer(arl: &str) -> Result<Deezer> {
    let site = override_host("NULLCONVERT_TEST_DEEZER", String::new());
    if site.is_empty() { Deezer::connect(arl).await } else { Deezer::connect_to(arl, &site, &site).await }
}

/// Use the saved login, if there is one. Quiet, as the full-screen mode uses it too.
pub async fn try_saved(service: Service, store: &Store) -> Result<Option<Box<dyn Provider + '_>>> {
    let saved = store.credentials()?;
    Ok(match service {
        Service::File => None,
        Service::Spotify => match (saved.spotify_client_id, saved.spotify) {
            (_, Some(token)) if spotify::outdated(&token) => {
                return Err(Stop::Auth(tr("This version can do more, so Spotify has to ask for your permission once more").into()).into());
            }
            (Some(id), Some(token)) => Some(Box::new(Spotify::connect(hosts(), id, token, store).await?)),
            _ => None,
        },
        Service::Deezer => match env("NULLCONVERT_DEEZER_ARL").or(saved.deezer_arl) {
            Some(arl) => Some(Box::new(open_deezer(&read_arl(&arl).unwrap_or(arl)).await?)),
            None => None,
        },
        Service::Tidal => match (saved.tidal_client_id, saved.tidal) {
            (Some(id), Some(token)) => Some(Box::new(Tidal::connect(tidal_hosts(), id, token, store).await?)),
            _ => None,
        },
        Service::Youtube => match env("NULLCONVERT_YOUTUBE_COOKIE").or(saved.youtube_cookie) {
            Some(cookie) => Some(Box::new(open_youtube(&youtube::read_cookie(&cookie).unwrap_or(cookie)).await?)),
            None => None,
        },
        Service::Listenbrainz => match env("NULLCONVERT_LISTENBRAINZ_TOKEN").or(saved.listenbrainz) {
            Some(token) => Some(Box::new(open_listenbrainz(token.trim()).await?)),
            None => None,
        },
        Service::Apple => match saved.apple {
            Some(login) => Some(Box::new(open_apple(login).await?)),
            None => None,
        },
    })
}

/// What the user has to paste to sign in, cleaned up. `None` if it can't be right.
pub fn read_secret(service: Service, input: &str) -> Option<String> {
    let input = input.trim();
    let fine = match service {
        Service::Spotify => input.len() == 32 && input.bytes().all(|b| b.is_ascii_hexdigit()),
        Service::Tidal => (8..=64).contains(&input.len()) && plain(input),
        Service::Listenbrainz => listenbrainz::is_id(input),
        Service::Deezer => return read_arl(input),
        Service::Youtube => return youtube::read_cookie(input),
        Service::Apple | Service::File => false,
    };
    fine.then(|| input.to_string())
}

/// The Client ID from an earlier login, so nobody has to look it up twice.
pub fn known_app(service: Service, store: &Store) -> Result<Option<String>> {
    Ok(match service {
        Service::Spotify => env("NULLCONVERT_SPOTIFY_CLIENT_ID").or(store.credentials()?.spotify_client_id),
        Service::Tidal => env("NULLCONVERT_TIDAL_CLIENT_ID").or(store.credentials()?.tidal_client_id),
        _ => None,
    }
    .map(|id| id.trim().to_string()))
}

/// Sign in with what [`read_secret`] gave, and save it once it works.
/// `show` gets the address to approve it at, for services that have one.
pub async fn login_with<'s>(service: Service, secret: String, store: &'s Store, show: impl FnOnce(&str)) -> Result<Box<dyn Provider + 's>> {
    Ok(match service {
        Service::Spotify => {
            let token = spotify::login(&hosts(), &secret, show).await?;
            let provider = Spotify::connect(hosts(), secret.clone(), token.clone(), store).await?;
            store.edit_credentials(|c| {
                c.spotify_client_id = Some(secret);
                c.spotify = Some(token);
            })?;
            Box::new(provider)
        }
        Service::Tidal => {
            let token = tidal::login(&tidal_hosts(), &secret, show).await?;
            let provider = Tidal::connect(tidal_hosts(), secret.clone(), token.clone(), store).await?;
            store.edit_credentials(|c| {
                c.tidal_client_id = Some(secret);
                c.tidal = Some(token);
            })?;
            Box::new(provider)
        }
        Service::Deezer => {
            let provider = open_deezer(&secret).await?;
            store.edit_credentials(|c| c.deezer_arl = Some(secret))?;
            Box::new(provider)
        }
        Service::Youtube => {
            let provider = open_youtube(&secret).await?;
            store.edit_credentials(|c| c.youtube_cookie = Some(secret))?;
            Box::new(provider)
        }
        Service::Listenbrainz => {
            let provider = open_listenbrainz(&secret).await?;
            store.edit_credentials(|c| c.listenbrainz = Some(secret))?;
            Box::new(provider)
        }
        Service::Apple | Service::File => bail!("{}", t!("files need no login")),
    })
}

/// Ask for a secret until one works.
async fn ask_secret<'s>(service: Service, question: &str, hint: &'static str, store: &'s Store) -> Result<Box<dyn Provider + 's>> {
    loop {
        let input = Password::new(question)
            .without_confirmation()
            .with_display_mode(PasswordDisplayMode::Masked)
            .with_validator(move |v: &str| {
                Ok(match read_secret(service, v) {
                    Some(_) => Validation::Valid,
                    None => Validation::Invalid(hint.into()),
                })
            })
            .prompt()?;
        let secret = read_secret(service, &input).expect("validated");
        let live = Live::spinner(&t!("Connecting to {}", brand(service)));
        let result = login_with(service, secret, store, |_| ()).await;
        drop(live);
        match result {
            Err(e) if matches!(e.downcast_ref(), Some(Stop::Auth(_))) => ui::warn(&t!("{}. Try copying it again", e)),
            result => return result,
        }
    }
}

/// Approve it in the browser.
async fn approve<'s>(service: Service, client_id: String, store: &'s Store) -> Result<Box<dyn Provider + 's>> {
    let mut live = None;
    login_with(service, client_id, store, |url| live = Some(open_browser(url))).await
}

pub async fn login(service: Service, store: &Store) -> Result<Box<dyn Provider + '_>> {
    match service {
        Service::Spotify => login_spotify(store).await,
        Service::Deezer => login_deezer(store).await,
        Service::Tidal => login_tidal(store).await,
        Service::Youtube => login_youtube(store).await,
        Service::Apple => login_apple(store).await,
        Service::Listenbrainz => login_listenbrainz(store).await,
        Service::File => bail!("{}", t!("files need no login")),
    }
}

fn steps(title: &str, steps: &[String]) {
    println!("\n  {}", bold(title));
    for (i, step) in steps.iter().enumerate() {
        println!("   {} {step}", dim(&format!("{}.", i + 1)));
    }
    println!();
}

fn open_browser(url: &str) -> Live {
    if crate::oauth::is_by_hand() {
        ui::note(tr("Open this on any computer and approve it. You then end up on a page that doesn't load, which is fine:"));
        println!("    {url}");
        println!();
        return Live::quiet();
    }
    let opened = open::that_detached(url).is_ok();
    ui::note(if opened { tr("Your browser is opening. If it doesn't, go to:") } else { tr("Open this in your browser:") });
    println!("    {url}");
    Live::spinner(tr("Waiting for you to approve it in the browser"))
}

/// Ask for something short that is easy to check.
fn ask(question: &str, hint: &'static str, fine: impl Fn(&str) -> bool + Clone) -> Result<String> {
    let check = move |v: &str| {
        Ok(if fine(v.trim()) { Validation::Valid } else { Validation::Invalid(t!("That doesn't look right: {}", hint).into()) })
    };
    Ok(Text::new(question).with_validator(check).prompt()?.trim().to_string())
}

fn plain(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_alphanumeric())
}

async fn login_tidal(store: &Store) -> Result<Box<dyn Provider + '_>> {
    let client_id = match known_app(Service::Tidal, store)? {
        Some(id) => id,
        None => {
            steps(
                tr("Connect Tidal (once, about two minutes)"),
                &[
                    t!("Open {}, log in and press {}", bold("https://developer.tidal.com/dashboard"), bold(tr("Create app"))),
                    t!("In its settings, add the redirect URI {}", bold(REDIRECT)),
                    t!("Enable the scopes for {}, {}, {} and {}", bold("user"), bold("collection"), bold("playlists"), bold("search")),
                    t!("Save, and copy the {}", bold(tr("Client ID"))),
                ],
            );
            ask(tr("Client ID:"), tr("a Client ID is a short row of letters and digits"), |id| read_secret(Service::Tidal, id).is_some())?
        }
    };
    approve(Service::Tidal, client_id, store).await
}

async fn login_youtube(store: &Store) -> Result<Box<dyn Provider + '_>> {
    steps(
        tr("Connect YouTube Music (once)"),
        &[
            t!("Open {} and make sure you're logged in", bold("https://music.youtube.com")),
            t!("Press {}, open {}, and type {} in its filter", bold("F12"), bold(tr("Network")), bold("browse")),
            t!("Click {} on the page, then click the first line that appears in the list", bold(tr("Library"))),
            t!("Under {}, copy the whole value of {}", bold(tr("Request Headers")), bold("cookie")),
        ],
    );
    ui::note(tr("YouTube Music has no way in for apps, so this uses your own browser login"));
    ui::warn(tr("That value gives access to your Google account: never share it. It's saved on this computer and only sent to music.youtube.com"));
    ask_secret(Service::Youtube, "cookie:", tr("That doesn't look right: it's a very long line with SAPISID somewhere in it"), store).await
}

async fn login_listenbrainz(store: &Store) -> Result<Box<dyn Provider + '_>> {
    steps(
        tr("Connect ListenBrainz (once)"),
        &[
            t!("Log in at {}", bold("https://listenbrainz.org/settings/")),
            t!("Copy your {}", bold(tr("user token"))),
        ],
    );
    ask_secret(Service::Listenbrainz, tr("User token:"), tr("That doesn't look right: it's 36 characters, with dashes"), store).await
}

async fn login_apple(store: &Store) -> Result<Box<dyn Provider + '_>> {
    steps(
        tr("Connect Apple Music (once)"),
        &[
            t!("This needs a membership of the {} (about $99 a year)", bold(tr("Apple Developer Program"))),
            t!("At {}, make a {} and then a key for it", bold("https://developer.apple.com/account"), bold(tr("Media ID"))),
            t!("Download the key: a file ending in {}", bold(".p8")),
        ],
    );
    ui::note(tr("No membership? In the Music app, use File › Library › Export Playlist, and then: nullconvert import spotify playlist.txt"));
    let id = |v: &str| v.len() == 10 && plain(v);
    let team = ask(tr("Team ID:"), tr("it's 10 letters and digits, shown under Membership"), id)?;
    let key = ask(tr("Key ID:"), tr("it's 10 letters and digits, shown with the key"), id)?;
    let file = Text::new(tr("Where is the .p8 file?")).prompt()?;
    let file = file.trim().trim_matches(['"', '\'']);
    let pem = std::fs::read_to_string(file).with_context(|| t!("could not read {}", file))?;
    let developer = apple::developer_token(&team, &key, &pem)?;
    let user = {
        let mut live = None;
        apple::login(&developer, |url| live = Some(open_browser(url))).await?
    };
    let login = AppleLogin { developer, user };
    let provider = open_apple(login.clone()).await?;
    store.edit_credentials(|c| c.apple = Some(login))?;
    Ok(Box::new(provider))
}

async fn login_spotify(store: &Store) -> Result<Box<dyn Provider + '_>> {
    let client_id = match known_app(Service::Spotify, store)? {
        Some(id) => id,
        None => {
            steps(
                tr("Connect Spotify (once, about two minutes)"),
                &[
                    t!("Open {} and press {}", bold("https://developer.spotify.com/dashboard"), bold(tr("Create app"))),
                    t!("Name it anything. Redirect URI: {}", bold(REDIRECT)),
                    t!("Tick {}, save, and copy the {}", bold(tr("Web API")), bold(tr("Client ID"))),
                ],
            );
            ui::note(tr("Spotify only allows this if the account that makes the app has Premium"));
            Text::new(tr("Client ID:"))
                .with_validator(|id: &str| {
                    Ok(if read_secret(Service::Spotify, id).is_some() {
                        Validation::Valid
                    } else {
                        Validation::Invalid(tr("That doesn't look right: a Client ID is 32 letters and digits").into())
                    })
                })
                .prompt()?
        }
    };
    approve(Service::Spotify, client_id.trim().to_string(), store).await
}

/// Accepts the bare value as well as `arl=...;` copied from a cookie header.
fn read_arl(input: &str) -> Option<String> {
    let value = input.trim().trim_matches('"');
    let value = value.strip_prefix("arl=").unwrap_or(value);
    let value = value.split(';').next()?.trim();
    (value.len() >= 100 && value.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| value.to_string())
}

async fn login_deezer(store: &Store) -> Result<Box<dyn Provider + '_>> {
    steps(
        tr("Connect Deezer (once)"),
        &[
            t!("Log in at {}", bold("https://www.deezer.com")),
            t!("Press {}, then open {} (Firefox: {})", bold("F12"), bold(tr("Application › Cookies")), bold(tr("Storage › Cookies"))),
            t!("Copy the value of the cookie called {}", bold("arl")),
        ],
    );
    ui::note(tr("Deezer gives out no app keys, so this uses your own browser login"));
    ui::note(tr("Treat that value like a password. It's saved on this computer and only sent to deezer.com"));
    ask_secret(Service::Deezer, "arl:", tr("That doesn't look right: it's a long row of letters and digits"), store).await
}

#[cfg(test)]
mod tests {
    use super::read_arl;

    #[test]
    fn arl_formats() {
        let arl = "a1".repeat(96);
        assert_eq!(read_arl(&arl), Some(arl.clone()));
        assert_eq!(read_arl(&format!(" arl={arl}; Path=/ ")), Some(arl));
        assert_eq!(read_arl("short"), None);
        assert_eq!(read_arl(&format!("{}\r\nx", "a1".repeat(96))), None);
    }
}
