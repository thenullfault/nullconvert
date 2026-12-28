//! Polite HTTP: request pacing, retries and rate-limit handling.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::Value;
use tokio::time::{Instant, sleep, sleep_until};

/// Longest rate-limit pause we sit through; beyond it the run stops and can be resumed.
const MAX_PAUSE: Duration = Duration::from_secs(120);
const ATTEMPTS: u32 = 5;

/// An error that makes continuing with other playlists pointless.
#[derive(Debug)]
pub enum Stop {
    /// The login is missing, expired or revoked.
    Auth(String),
    /// The service won't let this account go on for now.
    Halt(String),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Auth(m) | Stop::Halt(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Stop {}

pub fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("nullconvert/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()?)
}

static PAUSED_UNTIL: AtomicU64 = AtomicU64::new(0);

pub fn unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Seconds left of a rate-limit pause, for the progress display.
pub fn pause_left() -> u64 {
    PAUSED_UNTIL.load(Ordering::Relaxed).saturating_sub(unix())
}

/// Spaces out requests to one host.
pub struct Gate {
    gap: Duration,
    next: Mutex<Instant>,
}

impl Gate {
    pub fn new(gap_ms: u64) -> Self {
        Gate {
            gap: Duration::from_millis(gap_ms),
            next: Mutex::new(Instant::now()),
        }
    }

    pub async fn wait(&self) {
        let at = {
            let mut next = self.next.lock().unwrap();
            let at = (*next).max(Instant::now());
            *next = at + self.gap;
            at
        };
        sleep_until(at).await;
    }

    pub fn pause(&self, how_long: Duration) {
        let mut next = self.next.lock().unwrap();
        *next = (*next).max(Instant::now() + how_long);
        PAUSED_UNTIL.fetch_max(unix() + how_long.as_secs(), Ordering::Relaxed);
    }
}

/// Send a request, retrying what is safe to retry.
///
/// `repeatable` must be false for writes: when a reply gets lost we can't know
/// whether the write happened, and repeating it could duplicate tracks. A 429 is
/// always retried, because the service refused the request without acting on it.
pub async fn send(
    gate: &Gate,
    service: &str,
    repeatable: bool,
    build: impl Fn() -> RequestBuilder,
) -> Result<Response> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        gate.wait().await;
        let last = attempt >= ATTEMPTS;
        let backoff = Duration::from_millis(400 * 2u64.pow(attempt));
        match build().send().await {
            Ok(r) if r.status() == StatusCode::TOO_MANY_REQUESTS => {
                let wait = r
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()?.parse().ok())
                    .map_or(backoff, |s: u64| Duration::from_secs(s.saturating_add(1)));
                let body = r.text().await.unwrap_or_default();
                if last || wait > MAX_PAUSE || body.contains("QUOTA_EXCEEDED") {
                    return Err(Stop::Halt(format!(
                        "{service} wants a break of about {}. Progress is saved: run the same command again later to continue",
                        human(wait)
                    ))
                    .into());
                }
                gate.pause(wait);
            }
            Ok(r) if r.status().is_server_error() && repeatable && !last => sleep(backoff).await,
            Ok(r) => return Ok(r),
            Err(_) if repeatable && !last => sleep(backoff).await,
            // `without_url`: query strings can hold session tokens.
            Err(e) => {
                return Err(e.without_url()).with_context(|| format!("could not reach {service}"));
            }
        }
    }
}

/// The JSON in an answer. Damaged answers are errors: taking half a playlist for a
/// whole one would make a sync remove songs. Refusals may hold anything.
pub async fn json(service: &str, response: Response) -> Result<Value> {
    let fine = response.status().is_success();
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) if !fine => return Ok(Value::Null),
        Err(e) => return Err(e.without_url()).with_context(|| format!("{service}'s answer was cut off")),
    };
    // Some changes are confirmed with an empty answer.
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(value),
        Err(_) if !fine => Ok(Value::Null),
        Err(_) => bail!("{service} sent an unreadable answer"),
    }
}

fn human(d: Duration) -> String {
    match d.as_secs() {
        s @ 0..=90 => format!("{s} seconds"),
        s @ 91..=5400 => format!("{} minutes", s.div_ceil(60)),
        s => format!("{} hours", s.div_ceil(3600)),
    }
}
