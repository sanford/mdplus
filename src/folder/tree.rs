// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The folders over a list of files, so a project with thousands of them
//! is easy to get around. Each folder knows how many files are under it and
//! when the newest changed; a chain of folders that each hold only the next
//! is one row.

use super::Entry;
use std::collections::{BTreeMap, HashSet};
use std::time::SystemTime;

/// A folder's row.
#[derive(Clone, Debug)]
pub struct Dir {
    /// Its path from the root, ending in `/`: what opens and closes it.
    pub rel: String,
    /// Its name, or the names of a chain of folders that each hold only
    /// the next one: `web/components/`.
    pub label: String,
    pub depth: usize,
    pub open: bool,
    /// Files under it.
    pub files: usize,
    pub newest: Option<SystemTime>,
}

/// A row of the list.
#[derive(Clone, Debug)]
pub enum Row {
    Dir(Dir),
    File {
        /// Which of the files.
        file: usize,
        /// Where in its `rel` the name shown starts.
        from: usize,
        depth: usize,
    },
    /// Between the folders with the files beside them, and every file.
    Rule,
}

#[derive(Default)]
struct Node {
    /// By lowercased name, then name: the order they're listed in.
    dirs: BTreeMap<(String, String), Node>,
    /// Files directly in it, in the list's order.
    files: Vec<usize>,
    count: usize,
    newest: Option<SystemTime>,
}

/// The tree's rows for `listed` (files below `scope`, already in order):
/// its folders, then the files directly in `scope`. Folders in `open` show
/// what's in them, or all of them with `all_open`.
pub fn rows(
    files: &[Entry],
    listed: &[usize],
    scope: &str,
    all_open: bool,
    open: &HashSet<String>,
    by_time: bool,
) -> Vec<Row> {
    let mut root = Node::default();
    for &file in listed {
        let e = &files[file];
        let mut node = &mut root;
        let dirs = e.rel[scope.len()..].rsplit_once('/').map_or("", |(d, _)| d);
        for name in dirs.split('/').filter(|n| !n.is_empty()) {
            node.count += 1;
            node.newest = node.newest.max(e.modified);
            node = node
                .dirs
                .entry((name.to_lowercase(), name.to_string()))
                .or_default();
        }
        node.count += 1;
        node.newest = node.newest.max(e.modified);
        node.files.push(file);
    }
    let mut out = Vec::new();
    let tree = Tree {
        files,
        all_open,
        open,
        by_time,
    };
    tree.flatten(&root, scope, 0, &mut out);
    out
}

/// The list for `scope`, unfiltered: its folders and the files directly
/// in it, then every file in its folders, with its path from `scope`.
pub fn listing(
    files: &[Entry],
    listed: &[usize],
    scope: &str,
    open: &HashSet<String>,
    by_time: bool,
) -> Vec<Row> {
    let mut out = rows(files, listed, scope, false, open, by_time);
    let mut nested = listed
        .iter()
        .filter(|&&i| files[i].rel[scope.len()..].contains('/'))
        .peekable();
    if nested.peek().is_some() {
        out.push(Row::Rule);
    }
    out.extend(nested.map(|&file| Row::File {
        file,
        from: scope.len(),
        depth: 0,
    }));
    out
}

/// Every folder below `scope`, for finding one by name: closed, and
/// labelled with its path from `scope`.
pub fn dirs(files: &[Entry], listed: &[usize], scope: &str, by_time: bool) -> Vec<Dir> {
    rows(files, listed, scope, true, &HashSet::new(), by_time)
        .into_iter()
        .filter_map(|row| match row {
            Row::Dir(d) => Some(Dir {
                label: d.rel[scope.len()..].to_string(),
                depth: 0,
                open: false,
                ..d
            }),
            _ => None,
        })
        .collect()
}

/// The folder above `scope`, as the tree shows folders: past any that hold
/// nothing but the one folder, since those fold into it. `""` is the root.
pub fn parent(files: &[Entry], scope: &str) -> String {
    let mut up = scope.trim_end_matches('/');
    while let Some(i) = up.rfind('/') {
        up = &up[..i];
        let dir = format!("{up}/");
        if !lone_folder(files, &dir) {
            return dir;
        }
    }
    String::new()
}

/// Whether `dir` holds no files of its own and just one folder.
fn lone_folder(files: &[Entry], dir: &str) -> bool {
    let mut only = None;
    for e in files {
        let Some(rest) = e.rel.strip_prefix(dir) else {
            continue;
        };
        match rest.split_once('/') {
            None => return false,
            Some((name, _)) if only.is_none_or(|o| o == name) => only = Some(name),
            Some(_) => return false,
        }
    }
    true
}

struct Tree<'a> {
    files: &'a [Entry],
    all_open: bool,
    open: &'a HashSet<String>,
    by_time: bool,
}

impl Tree<'_> {
    /// Adds `node`'s rows: its folders first, then its files. `rel` is its
    /// path from the root.
    fn flatten(&self, node: &Node, rel: &str, depth: usize, out: &mut Vec<Row>) {
        let mut dirs: Vec<_> = node.dirs.iter().collect();
        if self.by_time {
            dirs.sort_by_key(|d| std::cmp::Reverse(d.1.newest));
        }
        for ((_, name), mut child) in dirs {
            let mut label = format!("{name}/");
            // Fold a chain of lone folders into one row.
            while child.files.is_empty() && child.dirs.len() == 1 {
                let ((_, name), only) = child.dirs.iter().next().unwrap();
                label.push_str(name);
                label.push('/');
                child = only;
            }
            let dir_rel = format!("{rel}{label}");
            let open = self.all_open || self.open.contains(&dir_rel);
            out.push(Row::Dir(Dir {
                rel: dir_rel.clone(),
                label,
                depth,
                open,
                files: child.count,
                newest: child.newest,
            }));
            if open {
                self.flatten(child, &dir_rel, depth + 1, out);
            }
        }
        for &file in &node.files {
            let from = self.files[file].rel.rfind('/').map_or(0, |i| i + 1);
            out.push(Row::File { file, from, depth });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(rel: &str) -> Entry {
        Entry {
            path: PathBuf::from("/r").join(rel),
            rel: rel.into(),
            modified: None,
        }
    }

    fn in_scope(files: &[Entry], scope: &str) -> Vec<usize> {
        (0..files.len())
            .filter(|&i| files[i].rel.starts_with(scope))
            .collect()
    }

    fn render(files: &[Entry], scope: &str, open: &[&str]) -> Vec<String> {
        let open: HashSet<String> = open.iter().map(|s| s.to_string()).collect();
        rows(files, &in_scope(files, scope), scope, false, &open, false)
            .iter()
            .map(|r| match r {
                Row::Dir(d) => format!(
                    "{}{} {} ({})",
                    "  ".repeat(d.depth),
                    if d.open { "▾" } else { "▸" },
                    d.label,
                    d.files
                ),
                Row::File { file, from, depth } => {
                    format!("{}{}", "  ".repeat(*depth), &files[*file].rel[*from..])
                }
                Row::Rule => "─".into(),
            })
            .collect()
    }

    fn sample() -> Vec<Entry> {
        [
            "README.md",
            "docs/a.md",
            "docs/api/b.md",
            "docs/api/c.md",
            "web/src/components/d.md",
        ]
        .map(entry)
        .into()
    }

    #[test]
    fn folders_come_first_with_counts_and_lone_chains_fold() {
        let files = sample();
        assert_eq!(
            render(&files, "", &[]),
            ["▸ docs/ (3)", "▸ web/src/components/ (1)", "README.md"]
        );
        assert_eq!(
            render(&files, "", &["docs/"]),
            [
                "▾ docs/ (3)",
                "  ▸ api/ (2)",
                "  a.md",
                "▸ web/src/components/ (1)",
                "README.md"
            ]
        );
        // Inside a folder, paths start there.
        assert_eq!(render(&files, "docs/", &[]), ["▸ api/ (2)", "a.md"]);
    }

    #[test]
    fn every_folder_is_labelled_from_the_scope() {
        let files = sample();
        let labels = |scope: &str| -> Vec<String> {
            dirs(&files, &in_scope(&files, scope), scope, false)
                .into_iter()
                .map(|d| d.label)
                .collect()
        };
        assert_eq!(labels(""), ["docs/", "docs/api/", "web/src/components/"]);
        assert_eq!(labels("docs/"), ["api/"]);
    }

    #[test]
    fn the_folder_above_is_past_lone_ones() {
        let files = sample();
        assert_eq!(parent(&files, "docs/api/"), "docs/");
        assert_eq!(parent(&files, "docs/"), "");
        assert_eq!(parent(&files, "web/src/components/"), "");
    }

    #[test]
    fn every_file_follows_the_folders() {
        let files = sample();
        let rows = listing(&files, &in_scope(&files, ""), "", &HashSet::new(), false);
        let rule = rows.iter().position(|r| matches!(r, Row::Rule)).unwrap();
        assert_eq!((rule, rows.len()), (3, 8), "README.md is above it only");
    }
}
