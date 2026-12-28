//! Signing in: use what's saved, and walk through the setup when there's nothing.

use anyhow::{Result, bail};
use inquire::{Password, PasswordDisplayMode, Text, validator::Validation};

use crate::deezer::Deezer;
use crate::model::Service;
use crate::net::Stop;
use crate::provider::Provider;
use crate::spotify::{self, Hosts, Spotify};
use crate::store::Store;
use crate::ui::{self, Live, bold, brand, dim};

pub async fn connect(service: Service, store: &Store) -> Result<Box<dyn Provider + '_>> {
    match try_saved(service, store).await {
        Ok(Some(provider)) => return Ok(provider),
        Ok(None) => {}
        Err(e) if matches!(e.downcast_ref(), Some(Stop::Auth(_))) && ui::interactive() => ui::warn(&e.to_string()),
        Err(e) => return Err(e),
    }
    if !ui::interactive() {
        bail!("not signed in to {service}. Run `nullconvert login {}` first", service.slug());
    }
    login(service, store).await
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Debug builds can be pointed at a stand-in server.
fn override_host(name: &str, default: String) -> String {
    if cfg!(debug_assertions) { env(name).unwrap_or(default) } else { default }
}

fn hosts() -> Hosts {
    let real = Hosts::default();
    Hosts {
        api: override_host("NULLCONVERT_TEST_SPOTIFY_API", real.api),
        accounts: override_host("NULLCONVERT_TEST_SPOTIFY_ACCOUNTS", real.accounts),
    }
}

async fn open_deezer(arl: &str) -> Result<Deezer> {
    let site = override_host("NULLCONVERT_TEST_DEEZER", String::new());
    if site.is_empty() { Deezer::connect(arl).await } else { Deezer::connect_to(arl, &site, &site).await }
}

async fn try_saved(service: Service, store: &Store) -> Result<Option<Box<dyn Provider + '_>>> {
    let saved = store.credentials();
    let _live = Live::spinner(&format!("Connecting to {}", brand(service)));
    Ok(match service {
        Service::File => None,
        Service::Spotify => match (saved.spotify_client_id, saved.spotify) {
            (_, Some(token)) if spotify::outdated(&token) => {
                return Err(Stop::Auth("This version can do more, so Spotify has to ask for your permission once more".into()).into());
            }
            (Some(id), Some(token)) => Some(Box::new(Spotify::connect(hosts(), id, token, store).await?)),
            _ => None,
        },
        Service::Deezer => match env("NULLCONVERT_DEEZER_ARL").or(saved.deezer_arl) {
            Some(arl) => Some(Box::new(open_deezer(&read_arl(&arl).unwrap_or(arl)).await?)),
            None => None,
        },
    })
}

pub async fn login(service: Service, store: &Store) -> Result<Box<dyn Provider + '_>> {
    match service {
        Service::Spotify => login_spotify(store).await,
        Service::Deezer => login_deezer(store).await,
        Service::File => bail!("files need no login"),
    }
}

fn steps(title: &str, steps: &[String]) {
    println!("\n  {}", bold(title));
    for (i, step) in steps.iter().enumerate() {
        println!("   {} {step}", dim(&format!("{}.", i + 1)));
    }
    println!();
}

async fn login_spotify(store: &Store) -> Result<Box<dyn Provider + '_>> {
    let client_id = match env("NULLCONVERT_SPOTIFY_CLIENT_ID").or(store.credentials().spotify_client_id) {
        Some(id) => id,
        None => {
            steps(
                "Connect Spotify (once, about two minutes)",
                &[
                    format!("Open {} and press {}", bold("https://developer.spotify.com/dashboard"), bold("Create app")),
                    format!("Name it anything. Redirect URI: {}", bold(spotify::REDIRECT)),
                    format!("Tick {}, save, and copy the {}", bold("Web API"), bold("Client ID")),
                ],
            );
            ui::note("Spotify only allows this if the account that makes the app has Premium");
            Text::new("Client ID:")
                .with_validator(|id: &str| {
                    let id = id.trim();
                    Ok(if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                        Validation::Valid
                    } else {
                        Validation::Invalid("That doesn't look right: a Client ID is 32 letters and digits".into())
                    })
                })
                .prompt()?
        }
    };
    let client_id = client_id.trim().to_string();
    let hosts = hosts();
    let token = {
        let mut live = None;
        spotify::login(&hosts, &client_id, |url| {
            let opened = open::that_detached(url).is_ok();
            ui::note(if opened { "Your browser is opening. If it doesn't, go to:" } else { "Open this in your browser:" });
            println!("    {url}");
            live = Some(Live::spinner("Waiting for you to approve it in the browser"));
        })
        .await?
    };
    let provider = Spotify::connect(hosts, client_id.clone(), token.clone(), store).await?;
    store.edit_credentials(|c| {
        c.spotify_client_id = Some(client_id);
        c.spotify = Some(token);
    })?;
    Ok(Box::new(provider))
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
        "Connect Deezer (once)",
        &[
            format!("Log in at {}", bold("https://www.deezer.com")),
            format!("Press {}, then open {} (Firefox: {})", bold("F12"), bold("Application › Cookies"), bold("Storage › Cookies")),
            format!("Copy the value of the cookie called {}", bold("arl")),
        ],
    );
    ui::note("Deezer gives out no app keys, so this uses your own browser login");
    ui::note("Treat that value like a password. It's saved on this computer and only sent to deezer.com");
    loop {
        let input = Password::new("arl:")
            .without_confirmation()
            .with_display_mode(PasswordDisplayMode::Masked)
            .with_validator(|v: &str| {
                Ok(match read_arl(v) {
                    Some(_) => Validation::Valid,
                    None => Validation::Invalid("That doesn't look right: it's a long row of letters and digits".into()),
                })
            })
            .prompt()?;
        let arl = read_arl(&input).expect("validated");
        let live = Live::spinner(&format!("Connecting to {}", brand(Service::Deezer)));
        let result = open_deezer(&arl).await;
        drop(live);
        match result {
            Ok(provider) => {
                store.edit_credentials(|c| c.deezer_arl = Some(arl))?;
                return Ok(Box::new(provider));
            }
            Err(e) if matches!(e.downcast_ref(), Some(Stop::Auth(_))) => ui::warn(&format!("{e}. Try copying it again")),
            Err(e) => return Err(e),
        }
    }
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
