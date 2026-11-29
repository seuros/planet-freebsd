//! Compare what the build would publish with what readers can already subscribe to.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Cursor,
    path::Path,
};

use anyhow::{Context, bail, ensure};
use jiff::Timestamp;
use rama::http::client::DefaultHttpWebClient;
use rama::http::protocols::rss::{AtomEntry, AtomFeed, AtomFeedStream};
use rama::net::uri::Uri;
use roxmltree::Document;
use serde::{Deserialize, Serialize};

use crate::fetch::{FetchError, Fetched, Validators, fetch_with_retry};
use crate::render::feed_topics;
use crate::state::write_atomic;

async fn atom(body: String) -> anyhow::Result<AtomFeed> {
    let stream = AtomFeedStream::new_strict(Cursor::new(body.into_bytes())).await?;
    Ok(stream.collect().await.map_err(|e| e.error)?)
}

fn identity(entry: &AtomEntry) -> (Option<&Uri>, &Uri) {
    (entry.source.as_ref().and_then(|source| source.id.as_ref()), &entry.id)
}

/// The feed as a reader sees it. `updated` only says when a publisher last
/// touched an entry: continuous builds and re-saved posts bump it without
/// changing anything to read. Empty feeds also put the build time there.
fn readable(mut feed: AtomFeed) -> AtomFeed {
    feed.updated = Timestamp::UNIX_EPOCH;
    for entry in &mut feed.entries {
        entry.updated = Timestamp::UNIX_EPOCH;
    }
    feed
}

/// Whether the build differs from the live feed in anything but `updated`
/// times. For the combined feed, also print which posts are new, edited or
/// gone.
async fn atom_changed(live: String, local: String, combined: bool) -> anyhow::Result<bool> {
    let old = readable(atom(live).await?);
    let new = readable(atom(local).await?);
    ensure!(old.id == new.id, "live feed ID does not match the build");
    if combined {
        let before: HashMap<_, _> = old.entries.iter().map(|e| (identity(e), e)).collect();
        let after: HashSet<_> = new.entries.iter().map(identity).collect();
        for entry in &new.entries {
            match before.get(&identity(entry)) {
                None => {
                    let date = entry.published.map_or_else(
                        || "date unknown".to_owned(),
                        |at| format!("published {}", at.strftime("%Y-%m-%d")),
                    );
                    println!("  + {} ({date})", entry.title.value);
                }
                Some(previous) if *previous != entry => println!("  ~ {}", entry.title.value),
                Some(_) => {}
            }
        }
        for entry in old.entries.iter().filter(|entry| !after.contains(&identity(entry))) {
            println!("  - {}", entry.title.value);
        }
    }
    Ok(old != new)
}

fn sources<'a>(doc: &'a Document<'_>) -> anyhow::Result<Vec<(&'a str, &'a str)>> {
    let root = doc.root_element();
    ensure!(root.has_tag_name("opml"), "expected an OPML subscription list");
    let body =
        root.children().find(|node| node.has_tag_name("body")).context("missing OPML body")?;
    body.children()
        .filter(|n| n.has_tag_name("outline"))
        .map(|n| {
            Ok((
                n.attribute("xmlUrl").context("missing subscription URL")?,
                n.attribute("text").context("missing subscription name")?,
            ))
        })
        .collect()
}

fn opml_changed(live: &str, local: &str) -> anyhow::Result<bool> {
    let old = Document::parse(live)?;
    let new = Document::parse(local)?;
    let known: HashSet<_> = sources(&old)?.into_iter().map(|(url, _)| url).collect();
    for (url, name) in sources(&new)? {
        if !known.contains(url) {
            println!("  + Source: {name} ({url})");
        }
    }
    // Our OPML template has no build clock or cache metadata.
    Ok(live != local)
}

/// The last production copy of each published file, so an unchanged one costs
/// a 304 instead of a download. Keyed by URL.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Cache {
    #[serde(default)]
    files: BTreeMap<String, LiveCopy>,
}

#[derive(Debug, Serialize, Deserialize)]
struct LiveCopy {
    etag: Option<String>,
    last_modified: Option<String>,
    body: String,
}

impl Cache {
    /// A missing or unreadable cache only costs full downloads.
    fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn validators(&self, url: &str) -> Validators {
        self.files.get(url).map_or_else(Validators::default, |copy| Validators {
            etag: copy.etag.clone(),
            last_modified: copy.last_modified.clone(),
        })
    }
}

/// Fetch `url`, revalidating the cached copy. `None` on 404.
async fn fetch_live(
    client: &DefaultHttpWebClient,
    cache: &mut Cache,
    url: &str,
) -> anyhow::Result<Option<String>> {
    let known = cache.validators(url);
    match fetch_with_retry(client, "planet-feed-check", url, &known).await {
        Err(FetchError::Status(404)) => {
            cache.files.remove(url);
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| format!("fetching {url}")),
        Ok(Fetched::NotModified) => match cache.files.get(url) {
            Some(copy) => Ok(Some(copy.body.clone())),
            None => bail!("unexpected 304 without a cached copy of {url}"),
        },
        Ok(Fetched::Fresh { body, validators }) => {
            if validators == Validators::default() {
                cache.files.remove(url);
            } else {
                let copy = LiveCopy {
                    etag: validators.etag,
                    last_modified: validators.last_modified,
                    body: body.clone(),
                };
                cache.files.insert(url.to_owned(), copy);
            }
            Ok(Some(body))
        }
    }
}

/// Compare the build in `out` with production at `base`, revalidating the
/// copies remembered in `cache_path`.
///
/// # Errors
/// A file cannot be fetched, read or parsed, or the cache cannot be saved.
pub async fn compare(out: &Path, base: &str, cache_path: &Path) -> anyhow::Result<Vec<String>> {
    let mut cache = Cache::load(cache_path);
    let result = compare_with(&DefaultHttpWebClient::default(), &mut cache, out, base).await;
    write_atomic(cache_path, &serde_json::to_vec(&cache)?)?;
    result
}

async fn compare_with(
    client: &DefaultHttpWebClient,
    cache: &mut Cache,
    out: &Path,
    base: &str,
) -> anyhow::Result<Vec<String>> {
    let mut changes = Vec::new();
    let paths = feed_topics()
        .map(|topic| {
            topic.map_or_else(|| "atom.xml".to_owned(), |tag| format!("tags/{tag}/atom.xml"))
        })
        .chain(std::iter::once("opml.xml".to_owned()));
    for path in paths {
        let url = format!("{}/{path}", base.trim_end_matches('/'));
        let Some(live) = fetch_live(client, cache, &url).await? else {
            ensure!(path.starts_with("tags/"), "fetching {url}: HTTP 404");
            changes.push(path);
            continue;
        };
        let local =
            std::fs::read_to_string(out.join(&path)).with_context(|| format!("reading {path}"))?;
        let differs = if path == "opml.xml" {
            opml_changed(&live, &local)
        } else {
            atom_changed(live, local, path == "atom.xml").await
        }
        .with_context(|| format!("comparing {url}"))?;
        if differs {
            changes.push(path);
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests;
