//! A web page of a playlist that anyone can use, whatever service they have.

use crate::files::track_link;
use crate::model::{Playlist, Service, Track};

/// A song, and what it's called elsewhere.
pub struct Row {
    pub track: Track,
    pub links: Vec<(Service, String)>,
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// Where someone can look for the song when we don't have it for them.
fn search(service: Service, track: &Track) -> Option<String> {
    let base = match service {
        Service::Spotify => "https://open.spotify.com/search/",
        Service::Deezer => "https://www.deezer.com/search/",
        Service::Youtube => "https://music.youtube.com/search?q=",
        Service::Tidal => "https://tidal.com/search?q=",
        Service::Apple => "https://music.apple.com/search?term=",
        Service::Listenbrainz | Service::File => return None,
    };
    let what = format!("{} {}", track.artists.first().map_or("", String::as_str), track.title);
    let encoded: String = what.trim().bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    Some(format!("{base}{encoded}"))
}

const STYLE: &str = include_str!("share.css");

pub fn page(playlist: &Playlist, rows: &[Row]) -> String {
    let mut songs = String::new();
    for Row { track, links } in rows {
        let mut out = String::new();
        for service in Service::ALL {
            let exact = links.iter().find(|(s, _)| *s == service).and_then(|(_, id)| track_link(service, id));
            let (class, hint) = if exact.is_some() { ("", "Open on") } else { (" class=look", "Search on") };
            if let Some(link) = exact.or_else(|| search(service, track)) {
                out.push_str(&format!(
                    "<a{class} data-s={} href=\"{}\" title=\"{hint} {service}\" rel=\"noreferrer noopener\" target=_blank>{service}</a>",
                    service.slug(),
                    escape(&link)
                ));
            }
        }
        let length = if track.duration_ms > 0 { track.length() } else { String::new() };
        songs.push_str(&format!(
            "<li><div><b>{}</b><span>{}</span></div><time>{length}</time><nav>{out}</nav></li>\n",
            escape(&track.title),
            escape(&track.artists.join(", "))
        ));
    }
    let name = escape(&playlist.name);
    let minutes = rows.iter().map(|r| r.track.duration_ms).sum::<u64>() / 60_000;
    let many = rows.len();
    format!(
        "<!doctype html>\n<html lang=en><meta charset=utf-8><meta name=viewport content=\"width=device-width\">\n\
         <meta http-equiv=Content-Security-Policy content=\"default-src 'none'; style-src 'unsafe-inline'\">\n\
         <title>{name}</title><style>{STYLE}</style>\n\
         <header><h1>{name}</h1><p>{many} {}, {minutes} minutes. Open each one on the service you use; a dashed link searches for it there.</p></header>\n\
         <ol>\n{songs}</ol>\n\
         <footer>Made with <a href=\"https://github.com/thenullfault/nullconvert\">nullconvert</a></footer></html>\n",
        if many == 1 { "song" } else { "songs" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_break_out() {
        let evil = "\"><script>alert(1)</script>&'";
        let track = Track { id: "x\" onclick=1".into(), title: evil.into(), artists: vec![evil.into()], ..Track::default() };
        let playlist = Playlist { name: evil.into(), ..Playlist::with_id("p") };
        let html = page(&playlist, &[Row { links: vec![(Service::Spotify, track.id.clone())], track }]);
        assert!(!html.contains("<script>") && !html.contains("x\" onclick"), "{html}");
        assert!(html.contains("&lt;script&gt;"));
        // Exact where known, a search elsewhere.
        assert!(html.contains("https://open.spotify.com/track/") && html.contains("class=look data-s=deezer"));
        assert!(html.contains("https://www.deezer.com/search/%22%3E%3Cscript"));
    }
}
