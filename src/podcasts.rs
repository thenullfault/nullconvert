//! Podcasts someone follows, as an OPML file: the format every other podcast app reads.
//!
//! Music services don't tell where a podcast comes from, so its address is looked up
//! in Apple's public directory.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::matcher::normalize;
use crate::model::clean;
use crate::net::{Gate, client, json, send};

pub const DIRECTORY: &str = "https://itunes.apple.com";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Show {
    pub name: String,
    /// Empty when unknown.
    pub publisher: String,
}

pub struct Directory {
    http: reqwest::Client,
    gate: Gate,
    site: String,
}

impl Directory {
    pub fn new(site: &str) -> Result<Self> {
        // Apple allows about twenty searches per minute.
        Ok(Directory { http: client()?, gate: Gate::new(3100), site: site.into() })
    }

    /// The address of a podcast's feed.
    pub async fn feed(&self, show: &Show) -> Result<Option<String>> {
        let url = format!("{}/search", self.site);
        let response = send(&self.gate, "Apple's podcast directory", true, || {
            self.http.get(&url).query(&[("media", "podcast"), ("entity", "podcast"), ("limit", "15"), ("term", &show.name)])
        })
        .await?
        .error_for_status()?;
        let page = json("Apple's podcast directory", response).await?;
        Ok(best(show, page["results"].as_array().map(Vec::as_slice).unwrap_or_default()))
    }
}

fn best(show: &Show, results: &[Value]) -> Option<String> {
    let text = |v: &Value| normalize(&clean(v.as_str().unwrap_or_default()));
    let (name, publisher) = (normalize(&show.name), normalize(&show.publisher));
    let feed = |r: &Value| r["feedUrl"].as_str().filter(|f| f.starts_with("https://") || f.starts_with("http://")).map(String::from);
    let same: Vec<&Value> = results.iter().filter(|r| text(&r["collectionName"]) == name && feed(r).is_some()).collect();
    if let Some(sure) = same.iter().find(|r| !publisher.is_empty() && text(&r["artistName"]) == publisher) {
        return feed(sure);
    }
    // Publishers are often written differently. With namesakes around, don't guess.
    match same[..] {
        [one] => feed(one),
        _ => None,
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn opml(shows: &[(Show, String)]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<opml version=\"2.0\">\n  <head><title>Podcasts</title></head>\n  <body>\n",
    );
    for (show, feed) in shows {
        let (name, feed) = (escape(&show.name), escape(feed));
        out.push_str(&format!("    <outline type=\"rss\" text=\"{name}\" title=\"{name}\" xmlUrl=\"{feed}\"/>\n"));
    }
    out.push_str("  </body>\n</opml>\n");
    out
}

/// Existing files are never touched.
pub fn write(path: &Path, shows: &[(Show, String)]) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("could not create {}", path.display()))?;
    file.write_all(opml(shows).as_bytes()).with_context(|| format!("could not write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn namesakes_are_not_guessed() {
        let entry = |name: &str, by: &str, feed: &str| json!({"collectionName": name, "artistName": by, "feedUrl": feed});
        let show = |by: &str| Show { name: "The Daily".into(), publisher: by.into() };
        let two = [entry("The Daily", "A", "https://a"), entry("The Daily", "The New York Times", "https://b")];
        assert_eq!(best(&show("The New York Times"), &two).as_deref(), Some("https://b"));
        assert_eq!(best(&show("Someone"), &two), None);
        assert_eq!(best(&show("Someone"), &two[..1]).as_deref(), Some("https://a"));
        assert_eq!(best(&show("A"), &[entry("The Daily", "A", "file:///x")]), None);
        assert_eq!(best(&show("A"), &[entry("The Daily Show", "A", "https://c")]), None);
    }

    #[test]
    fn names_stay_text() {
        let show = Show { name: "A \"b\" <c> & d".into(), publisher: String::new() };
        let text = opml(&[(show, "https://x/?a=1&b=2".into())]);
        assert!(text.contains("text=\"A &quot;b&quot; &lt;c&gt; &amp; d\"") && text.contains("xmlUrl=\"https://x/?a=1&amp;b=2\""));
    }
}
