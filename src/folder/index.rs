// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! An index of the links between the Markdown files under a directory, so a
//! document can show what links to it as well as what it links to.
//!
//! It can be kept between runs, in a file of the app's choosing, with each
//! file's size and modification time, so later runs only re-read the files
//! that changed.

use super::Entry;
use crate::links::WikiIndex;
use comrak::nodes::NodeValue;
use comrak::{Arena, parse_document};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::SystemTime;

/// Bump when what's stored changes, to rebuild old indexes.
const VERSION: u32 = 3;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct FileLinks {
    /// Modification time, as seconds and nanoseconds since 1970.
    modified: Option<(u64, u32)>,
    size: u64,
    /// The first heading.
    title: Option<String>,
    /// The Markdown files it links to, relative to the root.
    links: Vec<String>,
    /// What its wiki links name: which files those are depends on what else
    /// there is, so it's worked out once they're all known.
    wiki: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Stored<Files> {
    version: u32,
    root: String,
    files: Files,
}

/// What each file's called, and what links to what.
pub struct Index {
    files: HashMap<String, FileLinks>,
    /// For each file, the files it links to, in the order it does.
    forward: HashMap<String, Vec<String>>,
    /// For each file, the files that link to it, sorted.
    backlinks: HashMap<String, Vec<String>>,
    root: String,
    /// The root's path within its repository ("" at the top of one), for
    /// links starting with `/`.
    prefix: String,
    /// Where the index is kept between runs.
    cache: Option<PathBuf>,
}

impl Index {
    /// The first heading of the file at `rel`, if it's indexed and has one.
    pub fn title(&self, rel: &str) -> Option<&str> {
        self.files.get(rel)?.title.as_deref()
    }

    /// The Markdown files `rel` links to, whether or not they're there.
    pub fn links_to(&self, rel: &str) -> &[String] {
        self.forward.get(rel).map_or(&[], Vec::as_slice)
    }

    /// The files that link to `rel`.
    pub fn linked_from(&self, rel: &str) -> &[String] {
        self.backlinks.get(rel).map_or(&[], Vec::as_slice)
    }

    /// Re-indexes the file at `rel` (under the root, at `path`) after it
    /// changed or was deleted. Returns whether anything changed; if so,
    /// [`Index::commit`] once the batch is done.
    pub fn refresh(&mut self, rel: &str, path: &Path) -> bool {
        if path.is_file() {
            let (links, changed) = read(path, rel, &self.prefix, self.files.remove(rel));
            self.files.insert(rel.to_string(), links);
            changed
        } else {
            self.files.remove(rel).is_some()
        }
    }

    /// Brings the backlinks up to date after refreshes, and saves.
    pub fn commit(&mut self) {
        self.relink();
        self.save();
    }

    /// Rebuilds the backlinks from the links.
    fn relink(&mut self) {
        self.backlinks.clear();
        self.forward.clear();
        let names = WikiIndex::from_paths(self.files.keys().map(PathBuf::from));
        for (from, f) in &self.files {
            let mut links = f.links.clone();
            for target in &f.wiki {
                if let Some(to) = names.resolve(target).and_then(Path::to_str)
                    && !links.iter().any(|l| l == to)
                {
                    links.push(to.to_string());
                }
            }
            links.retain(|to| to != from);
            for to in &links {
                self.backlinks
                    .entry(to.clone())
                    .or_default()
                    .push(from.clone());
            }
            self.forward.insert(from.clone(), links);
        }
        for list in self.backlinks.values_mut() {
            list.sort();
        }
    }

    /// Writes the index, via a temporary file so a crash can't leave half
    /// of one. Failing to save only costs speed next time, so errors are
    /// ignored.
    fn save(&self) {
        let Some(path) = &self.cache else { return };
        let Some(dir) = path.parent() else { return };
        let stored = Stored {
            version: VERSION,
            root: self.root.clone(),
            files: &self.files,
        };
        let Ok(json) = serde_json::to_vec(&stored) else {
            return;
        };
        let tmp = path.with_extension("tmp");
        if std::fs::create_dir_all(dir).is_ok() && std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
        // The index holds the titles and links of every document browsed,
        // so keep the folder it's in to its owner.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
}

/// Indexes `entries` (files under `root`) on a background thread. With a
/// `cache` folder it's kept there, in a file for this root; the folder is
/// made readable to its owner only, so give the index one of its own.
pub fn build(root: &Path, entries: Vec<Entry>, cache: Option<&Path>) -> Receiver<Index> {
    let (tx, rx) = mpsc::channel();
    let cache = cache.map(|dir| dir.join(cache_name(root)));
    let root = root.to_path_buf();
    thread::spawn(move || {
        let _ = tx.send(update(&root, &entries, cache));
    });
    rx
}

/// Indexes `entries`, reusing and then updating what's stored in `cache`.
fn update(root: &Path, entries: &[Entry], cache: Option<PathBuf>) -> Index {
    let prefix = prefix(root);
    let root = root.to_string_lossy().into_owned();
    let mut old = cache
        .as_deref()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<Stored<HashMap<String, FileLinks>>>(&b).ok())
        .filter(|s| s.version == VERSION && s.root == root)
        .map(|s| s.files)
        .unwrap_or_default();

    let mut changed = old.len() != entries.len();
    let mut files = HashMap::with_capacity(entries.len());
    for e in entries {
        let (links, fresh) = read(&e.path, &e.rel, &prefix, old.remove(&e.rel));
        changed |= fresh;
        files.insert(e.rel.clone(), links);
    }
    let mut index = Index {
        files,
        forward: HashMap::new(),
        backlinks: HashMap::new(),
        root,
        prefix,
        cache,
    };
    index.relink();
    if changed {
        index.save();
    }
    index
}

/// The links of the file at `path`: `old` if it's still up to date, or
/// else read afresh (and then the bool is true).
fn read(path: &Path, rel: &str, prefix: &str, old: Option<FileLinks>) -> (FileLinks, bool) {
    let meta = std::fs::metadata(path).ok();
    let size = meta.as_ref().map_or(0, |m| m.len());
    let modified = meta.and_then(|m| m.modified().ok()).and_then(stamp);
    if let Some(f) = old
        && f.size == size
        && f.modified == modified
        && modified.is_some()
    {
        return (f, false);
    }
    let md = if size <= super::BACKGROUND_LIMIT {
        std::fs::read(path)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let (title, links, wiki) = extract(&md, rel, prefix);
    (
        FileLinks {
            modified,
            size,
            title,
            links,
            wiki,
        },
        true,
    )
}

/// `root`'s path within its repository, like "docs", or "" at the top.
fn prefix(root: &Path) -> String {
    let site = super::site_root(root);
    let rest = root.strip_prefix(&site).unwrap_or(Path::new(""));
    let parts: Vec<_> = rest
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

/// The first heading of a document, and the Markdown files it links to,
/// relative to the root. `rel` is the document's own path from the root, and
/// `prefix` the root's within its repository.
pub fn extract(md: &str, rel: &str, prefix: &str) -> (Option<String>, Vec<String>, Vec<String>) {
    let arena = Arena::new();
    let root = parse_document(&arena, md, &crate::options());
    let mut title = None;
    let mut links: Vec<String> = Vec::new();
    let mut wiki: Vec<String> = Vec::new();
    for node in root.descendants() {
        match &node.data().value {
            NodeValue::Heading(_) if title.is_none() => {
                title = Some(crate::plain_text(node)).filter(|t| !t.is_empty());
            }
            NodeValue::Link(link) => {
                if let Some(to) = resolve(rel, &link.url, prefix)
                    && !links.contains(&to)
                {
                    links.push(to);
                }
            }
            NodeValue::WikiLink(link) if !wiki.contains(&link.url) => wiki.push(link.url.clone()),
            _ => {}
        }
    }
    (title, links, wiki)
}

/// The Markdown file a link in the document at `from` points to, relative
/// to the root. `None` for web links, anchors, other kinds of file, and
/// paths that leave the root. A leading `/` means the top of the repository,
/// as on GitHub; the root is `prefix` below it.
pub fn resolve(from: &str, url: &str, prefix: &str) -> Option<String> {
    let path = crate::links::local_path(url)?;
    if path.is_empty() || !super::is_markdown(Path::new(&path)) {
        return None;
    }
    // Work from the top of the repository, then drop the root's part.
    let root: Vec<&str> = prefix.split('/').filter(|p| !p.is_empty()).collect();
    let mut parts: Vec<&str> = if path.starts_with('/') {
        Vec::new()
    } else {
        let mut dir = root.clone();
        dir.extend(from.split('/'));
        dir.pop();
        dir
    };
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    let under_root = parts.len() > root.len() && parts[..root.len()] == root[..];
    under_root.then(|| parts[root.len()..].join("/"))
}

fn stamp(t: SystemTime) -> Option<(u64, u32)> {
    let d = t.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some((d.as_secs(), d.subsec_nanos()))
}

/// The name of `root`'s file in the cache folder.
fn cache_name(root: &Path) -> String {
    format!("{:016x}.json", fnv1a(root.to_string_lossy().as_bytes()))
}

/// A hash that stays the same between runs and Rust versions, unlike std's.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_links() {
        assert_eq!(
            resolve("docs/a.md", "b.md", "").as_deref(),
            Some("docs/b.md")
        );
        assert_eq!(
            resolve("docs/a.md", "../README.md#x", "").as_deref(),
            Some("README.md")
        );
        assert_eq!(
            resolve("docs/a.md", "./sub/c.md", "").as_deref(),
            Some("docs/sub/c.md")
        );
        assert_eq!(
            resolve("docs/a.md", "/top.md", "").as_deref(),
            Some("top.md")
        );
        assert_eq!(resolve("a.md", "../outside.md", ""), None);
        assert_eq!(resolve("a.md", "https://x.io/b.md", ""), None);
        assert_eq!(resolve("a.md", "#anchor", ""), None);
        assert_eq!(resolve("a.md", "image.png", ""), None);
    }

    #[test]
    fn resolves_slash_links_from_the_repository_top() {
        // Browsing repo/docs: "/docs/x.md" is x.md here; "/README.md" is above.
        assert_eq!(
            resolve("a.md", "/docs/x.md", "docs").as_deref(),
            Some("x.md")
        );
        assert_eq!(
            resolve("sub/a.md", "/docs/sub/y.md", "docs").as_deref(),
            Some("sub/y.md")
        );
        assert_eq!(resolve("a.md", "/README.md", "docs"), None);
        assert_eq!(resolve("a.md", "../README.md", "docs"), None);
        assert_eq!(resolve("a.md", "b.md", "docs").as_deref(), Some("b.md"));
    }

    #[test]
    fn extracts_title_and_links_but_not_code() {
        let md = "Intro\n\n# The Title\n\n[b](b.md) [b again](b.md#x) [web](https://x.io)\n\n```\n[not](c.md) [[Nor this]]\n```\n\n[[Trip plan#Day 2|the plan]]\n";
        let (title, links, wiki) = extract(md, "a.md", "");
        assert_eq!(title.as_deref(), Some("The Title"));
        assert_eq!(links, ["b.md"]);
        assert_eq!(wiki, ["Trip plan#Day 2"]);
    }

    #[test]
    fn builds_backlinks_and_caches() {
        let dir = std::env::temp_dir().join(format!("mdplus-index-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(
            dir.join("README.md"),
            "# Readme\n\n[guide](docs/guide.md)\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("docs/guide.md"),
            "# Guide\n\n[home](../README.md)\n",
        )
        .unwrap();
        std::fs::write(dir.join("docs/other.md"), "[[Guide]]\n").unwrap();
        let entries: Vec<Entry> = ["README.md", "docs/guide.md", "docs/other.md"]
            .iter()
            .map(|rel| Entry {
                path: dir.join(rel),
                rel: rel.to_string(),
                modified: None,
            })
            .collect();
        let cache = dir.join("cache/test.json");
        let index = update(&dir, &entries, Some(cache.clone()));
        assert_eq!(
            index.linked_from("docs/guide.md"),
            ["README.md", "docs/other.md"]
        );
        assert_eq!(index.linked_from("README.md"), ["docs/guide.md"]);
        assert_eq!(index.links_to("docs/other.md"), ["docs/guide.md"]);
        assert_eq!(index.title("docs/guide.md"), Some("Guide"));
        assert!(cache.exists());

        // A second run reads the cache and gets the same answer.
        let mut again = update(&dir, &entries, Some(cache));
        assert_eq!(again.files, index.files);

        // Editing a file updates its links; deleting it drops them.
        std::fs::write(dir.join("docs/other.md"), "no links now, but longer\n").unwrap();
        assert!(again.refresh("docs/other.md", &dir.join("docs/other.md")));
        again.commit();
        assert_eq!(again.linked_from("docs/guide.md"), ["README.md"]);
        std::fs::remove_file(dir.join("README.md")).unwrap();
        assert!(again.refresh("README.md", &dir.join("README.md")));
        again.commit();
        assert!(again.linked_from("docs/guide.md").is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
