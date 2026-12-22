// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Links that point into the file system: what they name, and where.

use std::path::{Path, PathBuf};

/// The file part of a link that points into the file system rather than
/// the web: `docs/a b.md` for `docs/a%20b.md#usage`.
pub fn local_path(url: &str) -> Option<String> {
    let scheme = url.find(':').is_some_and(|i| {
        url[..i]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
            && i > 1
    });
    if scheme || url.starts_with("//") {
        return None;
    }
    let path = url.split(['#', '?']).next().unwrap_or("");
    Some(percent_decode(path))
}

/// The file a link's path (from [`local_path`]) points to, from a document
/// in `base`. A leading `/` means `site`, the top of the repository, as on
/// GitHub, rather than the top of the disk.
pub fn local_target(base: &Path, site: Option<&Path>, path: &str) -> PathBuf {
    match (path.strip_prefix('/'), site) {
        (Some(rest), Some(site)) => site.join(rest),
        _ => base.join(path),
    }
}

/// Decodes `%20` and friends. Invalid escapes are kept as they are.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The folder a document's local links and pictures may reach: the
/// nearest one above it with `.obsidian` or `.git` in it (its vault or
/// repository), else the home
/// folder if it's in it, else its own folder. A cloned repository or a
/// downloaded file shouldn't reach the rest of the disk.
pub fn root_for(file: &Path) -> PathBuf {
    let dir = file.parent().unwrap_or(file);
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if let Some(repo) = dir
        .ancestors()
        .find(|d| d.join(".obsidian").is_dir() || d.join(".git").exists())
    {
        return repo.to_path_buf();
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .and_then(|h| h.canonicalize().ok());
    match home {
        Some(home) if dir.starts_with(&home) && dir != home => home,
        _ => dir,
    }
}

/// `path`, if it's inside `root` once links and `..` are resolved (so
/// neither can lead out); `None` if it isn't, or isn't there.
pub fn confined(root: &Path, path: &Path) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let path = path.canonicalize().ok()?;
    path.starts_with(&root).then_some(path)
}

/// The files under a folder by name, to find what wiki links and embeds
/// name as Obsidian does: `[[Trip plan]]` is `Trip plan.md` wherever it
/// is; when two share a name, the one nearest the top wins.
#[derive(Clone, Debug, Default)]
pub struct WikiIndex {
    /// Lowercased file name, and its paths, nearest the top first.
    files: std::collections::HashMap<String, Vec<PathBuf>>,
}

/// The most files [`WikiIndex::build`] reads, so a link in a document at
/// the top of a huge folder doesn't walk the whole disk.
const WIKI_MAX_FILES: usize = 200_000;

impl WikiIndex {
    /// Every file under `root`, hidden folders (`.git`, `.obsidian`) left out.
    pub fn build(root: &Path) -> WikiIndex {
        let mut files: std::collections::HashMap<String, Vec<PathBuf>> = Default::default();
        let mut queue = std::collections::VecDeque::from([root.to_path_buf()]);
        let mut seen = 0;
        while let Some(dir) = queue.pop_front() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    queue.push_back(entry.path());
                } else {
                    seen += 1;
                    if seen > WIKI_MAX_FILES {
                        return WikiIndex { files };
                    }
                    files
                        .entry(name.to_lowercase())
                        .or_default()
                        .push(entry.path());
                }
            }
        }
        WikiIndex { files }
    }

    /// The files at `paths`, already known: nothing on the disk is read.
    /// They're all under one folder, and named from it.
    pub fn from_paths(paths: impl IntoIterator<Item = PathBuf>) -> WikiIndex {
        let mut paths: Vec<_> = paths.into_iter().collect();
        paths.sort_by_cached_key(|p| (p.components().count(), p.clone()));
        let mut files: std::collections::HashMap<String, Vec<PathBuf>> = Default::default();
        for path in paths {
            if let Some(name) = path.file_name() {
                let name = name.to_string_lossy().to_lowercase();
                files.entry(name).or_default().push(path);
            }
        }
        WikiIndex { files }
    }

    /// The file a wiki link's target names (`Trip plan`, `Trip plan#Day 2`,
    /// `shot.png`, `Trips/Trip plan`), if there is one.
    pub fn resolve(&self, target: &str) -> Option<&Path> {
        let name = target.split(['#', '^']).next().unwrap_or("").trim();
        if name.is_empty() {
            return None;
        }
        let (dirs, file) = match name.rsplit_once('/') {
            Some((d, f)) => (Some(d), f),
            None => (None, name),
        };
        let has_ext = file
            .rsplit_once('.')
            .is_some_and(|(_, e)| !e.contains(' ') && e.len() <= 5);
        let wanted = [file.to_lowercase(), format!("{}.md", file.to_lowercase())];
        for key in wanted
            .iter()
            .skip(usize::from(!has_ext))
            .chain(wanted.iter().take(usize::from(has_ext)))
        {
            let found = self.files.get(key).and_then(|paths| {
                paths.iter().find(|p| match dirs {
                    Some(d) => p.parent().is_some_and(|parent| {
                        parent
                            .to_string_lossy()
                            .to_lowercase()
                            .ends_with(&d.to_lowercase())
                    }),
                    None => true,
                })
            });
            if let Some(p) = found {
                return Some(p);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_local_paths() {
        assert_eq!(
            local_path("docs/a%20b.md#x").as_deref(),
            Some("docs/a b.md")
        );
        assert_eq!(local_path("#top").as_deref(), Some(""));
        assert_eq!(local_path("https://x.io/a.md"), None);
        assert_eq!(local_path("mailto:me@x.io"), None);
        assert_eq!(local_path("C:/x.md").as_deref(), Some("C:/x.md"));
    }

    #[test]
    fn keeps_links_inside_the_root() {
        let dir = std::env::temp_dir().join(format!("mdplus-root-{}", std::process::id()));
        let notes = dir.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(dir.join("outside.txt"), "").unwrap();
        std::fs::write(notes.join("in.md"), "").unwrap();
        assert!(confined(&notes, &notes.join("in.md")).is_some());
        assert!(confined(&notes, &notes.join("../outside.txt")).is_none());
        assert!(confined(&notes, &notes.join("gone.md")).is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("outside.txt"), notes.join("sneaky")).unwrap();
            assert!(confined(&notes, &notes.join("sneaky")).is_none());
        }
        std::fs::create_dir_all(dir.join("repo/.git")).unwrap();
        std::fs::create_dir_all(dir.join("repo/docs")).unwrap();
        assert_eq!(
            root_for(&dir.join("repo/docs/a.md")),
            dir.join("repo").canonicalize().unwrap()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_wiki_targets_among_known_paths() {
        let index = WikiIndex::from_paths(
            ["Trips/old/Plan.md", "Trips/Plan.md", "a.png"].map(PathBuf::from),
        );
        let found = |t: &str| index.resolve(t).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(found("plan").as_deref(), Some("Trips/Plan.md"));
        assert_eq!(found("old/Plan#x").as_deref(), Some("Trips/old/Plan.md"));
        assert_eq!(found("a.png").as_deref(), Some("a.png"));
        assert_eq!(found("b"), None);
    }

    #[test]
    fn finds_wiki_targets_by_name() {
        let dir = std::env::temp_dir().join(format!("mdplus-wiki-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Trips/old")).unwrap();
        std::fs::create_dir_all(dir.join(".obsidian")).unwrap();
        for f in [
            "Trips/Trip plan.md",
            "Trips/old/Trip plan.md",
            "shot.png",
            ".obsidian/x.md",
            "v1.2 notes.md",
        ] {
            std::fs::write(dir.join(f), "").unwrap();
        }
        let index = WikiIndex::build(&dir);
        assert_eq!(
            index.resolve("trip plan#Day 2"),
            Some(dir.join("Trips/Trip plan.md").as_path())
        );
        assert_eq!(
            index.resolve("old/Trip plan"),
            Some(dir.join("Trips/old/Trip plan.md").as_path())
        );
        assert_eq!(
            index.resolve("shot.png"),
            Some(dir.join("shot.png").as_path())
        );
        assert_eq!(
            index.resolve("v1.2 notes"),
            Some(dir.join("v1.2 notes.md").as_path())
        );
        assert_eq!(index.resolve("x"), None);
        assert_eq!(index.resolve("Nowhere"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
