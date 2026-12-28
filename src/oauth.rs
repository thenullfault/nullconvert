//! Signing in through the browser (OAuth with PKCE, so no secret is needed), and
//! keeping the login fresh.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use inquire::{Text, validator::Validation};
use rand::RngCore;
use reqwest::{Client, Url};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::lang::tr;
use crate::model::{Service, clean};
use crate::net::{Gate, Stop, client, send, unix};
use crate::store::{Store, Token};

/// To be registered with the user's app.
pub const REDIRECT: &str = "http://127.0.0.1:8898/callback";
const PORT: u16 = 8898;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

pub fn random() -> String {
    let mut bytes = [0u8; 48];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

static BY_HAND: AtomicBool = AtomicBool::new(false);

/// The browser is on another computer, so the answer can't reach us by itself.
pub fn by_hand() {
    BY_HAND.store(true, Ordering::Relaxed);
}

pub fn is_by_hand() -> bool {
    BY_HAND.load(Ordering::Relaxed)
}

/// The code in the address the browser ended up on.
fn pasted_code(address: &str, state: &str) -> Option<String> {
    let url = Url::parse(address.trim()).ok()?;
    let get = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    (get("state")? == state).then(|| get("code"))?
}

/// How a service does its logins.
pub struct OAuth {
    pub service: Service,
    pub authorize: String,
    pub token: String,
    pub scopes: &'static str,
    /// Whether the port may differ from the registered one.
    pub any_port: bool,
}

impl OAuth {
    /// `show` gets the address to open.
    pub async fn login(&self, client_id: &str, show: impl FnOnce(&str)) -> Result<Token> {
        let listener = match TcpListener::bind(("127.0.0.1", PORT)).await {
            _ if is_by_hand() => None,
            Ok(l) => Some(l),
            Err(_) if self.any_port => {
                Some(TcpListener::bind(("127.0.0.1", 0)).await.context("could not open a local port for the login")?)
            }
            Err(e) => return Err(e).with_context(|| format!("another program is using port {PORT}, which the login needs")),
        };
        let port = listener.as_ref().map_or(Ok(PORT), |l| l.local_addr().map(|a| a.port()))?;
        let redirect = format!("http://127.0.0.1:{port}/callback");
        let (verifier, state) = (random(), random());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let url = Url::parse_with_params(
            &self.authorize,
            [
                ("client_id", client_id),
                ("response_type", "code"),
                ("redirect_uri", &redirect),
                ("scope", self.scopes),
                ("state", &state),
                ("code_challenge_method", "S256"),
                ("code_challenge", &challenge),
            ],
        )?;
        show(url.as_str());

        let code = match &listener {
            Some(listener) => tokio::time::timeout(LOGIN_TIMEOUT, wait_for_code(self.service, listener, &state))
                .await
                .map_err(|_| anyhow!("gave up waiting for the {} login after 5 minutes", self.service))??,
            None => {
                let expected = state.clone();
                let fine = move |v: &str| {
                    Ok(match pasted_code(v, &expected) {
                        Some(_) => Validation::Valid,
                        None => Validation::Invalid(tr("That doesn't look right: copy the whole address, starting with http://127.0.0.1").into()),
                    })
                };
                let address = Text::new(tr("The address you ended up on:")).with_validator(fine).prompt()?;
                pasted_code(&address, &state).context("no code in that address")?
            }
        };
        let form = [
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("client_id", client_id),
            ("code_verifier", &verifier),
        ];
        self.request(&client()?, &form, &Token::default()).await
    }

    async fn request(&self, http: &Client, form: &[(&str, &str)], old: &Token) -> Result<Token> {
        let name = self.service.to_string();
        // Not repeatable: codes and refresh tokens can be single-use.
        let response = send(&Gate::new(0), &name, false, || http.post(&self.token).form(form)).await?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or_default();
        if status.is_client_error() {
            let why = body["error_description"].as_str().or(body["error"].as_str()).unwrap_or("no reason given");
            return Err(Stop::Auth(format!("{name} login didn't work: {}", clean(why))).into());
        }
        let access = body["access_token"].as_str().with_context(|| format!("{name} answered {status} to the login"))?;
        Ok(Token {
            access: access.into(),
            // Only sent when it changes.
            refresh: body["refresh_token"].as_str().unwrap_or(&old.refresh).into(),
            scope: body["scope"].as_str().unwrap_or(&old.scope).into(),
            expires_at: unix() + body["expires_in"].as_u64().unwrap_or(3600),
        })
    }
}

/// A login that renews itself.
pub struct Session<'a> {
    oauth: OAuth,
    http: Client,
    client_id: String,
    token: Mutex<Token>,
    store: &'a Store,
}

impl<'a> Session<'a> {
    pub fn new(oauth: OAuth, client_id: String, token: Token, store: &'a Store) -> Result<Self> {
        Ok(Session { oauth, http: client()?, client_id, token: Mutex::new(token), store })
    }

    /// A valid access token. `rejected` is one that the service just turned down.
    pub async fn token(&self, rejected: Option<&str>) -> Result<String> {
        let mut token = self.token.lock().await;
        if token.expires_at < unix() + 60 || rejected == Some(token.access.as_str()) {
            let old = token.clone();
            let form = [
                ("grant_type", "refresh_token"),
                ("refresh_token", old.refresh.as_str()),
                ("client_id", self.client_id.as_str()),
            ];
            *token = self.oauth.request(&self.http, &form, &old).await?;
            // The old refresh token may be dead now, so save right away.
            self.store.edit_credentials(|c| {
                if let Some(place) = c.token(self.oauth.service) {
                    *place = Some(token.clone());
                }
            })?;
        }
        Ok(token.access.clone())
    }
}

async fn wait_for_code(service: Service, listener: &TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let Some((_, path, _)) = read_request(&mut stream).await else { continue };
        let Ok(url) = Url::parse("http://127.0.0.1").expect("valid").join(&path) else { continue };
        if url.path() != "/callback" {
            reply(&mut stream, "404 Not Found", &page("Nothing here")).await;
            continue;
        }
        let get = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
        if get("state").as_deref() != Some(state) {
            reply(&mut stream, "400 Bad Request", &page("This login link is from another attempt")).await;
            continue;
        }
        if let Some(code) = get("code") {
            reply(&mut stream, "200 OK", &page(DONE)).await;
            return Ok(code);
        }
        reply(&mut stream, "200 OK", &page("Login cancelled. You can close this tab")).await;
        bail!("{service} login was cancelled ({})", clean(&get("error").unwrap_or_default()));
    }
}

pub const DONE: &str = "You're in. Head back to your terminal";

/// Method, path and body. `None` for the spare connections browsers open.
pub async fn read_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    const LIMIT: usize = 32 * 1024;
    let read = async {
        let mut buffer = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let text = String::from_utf8_lossy(&buffer).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if body.len() >= length || buffer.len() > LIMIT {
                    let mut first = head.split(' ');
                    return Some((first.next()?.to_string(), first.next()?.to_string(), body.to_string()));
                }
            } else if buffer.len() > LIMIT {
                return None;
            }
            match stream.read(&mut chunk).await.ok()? {
                0 => return None,
                n => buffer.extend_from_slice(&chunk[..n]),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(3), read).await.ok().flatten()
}

/// A page in our style. `content` is trusted HTML.
pub fn page(content: &str) -> String {
    format!(
        "<!doctype html><meta charset=utf-8><title>nullconvert</title>\
         <style>body{{margin:0;height:100vh;display:grid;place-content:center;background:#0e0d12;\
         font:600 1.6rem system-ui;color:#f4f2f8}}i{{display:block;height:4px;border-radius:2px;\
         margin-top:1rem;background:linear-gradient(90deg,#1ed760,#a238ff)}}button{{font:inherit;padding:.6em 1.2em;\
         border:0;border-radius:.6em;background:#f4f2f8;color:#0e0d12;cursor:pointer}}</style>\
         <div>{content}<i></i></div>"
    )
}

pub async fn reply(stream: &mut TcpStream, status: &str, page: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_addresses() {
        let code = |a: &str| pasted_code(a, "s1");
        assert_eq!(code(" http://127.0.0.1:8898/callback?code=abc&state=s1\n").as_deref(), Some("abc"));
        assert_eq!(code("http://127.0.0.1:8898/callback?code=abc&state=other"), None);
        assert_eq!(code("http://127.0.0.1:8898/callback?error=access_denied&state=s1"), None);
        assert_eq!(code("abc"), None);
    }
}
