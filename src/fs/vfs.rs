//! Virtual directory tree built from a flat list of archive entries.

use std::collections::HashMap;
use std::time::SystemTime;

use super::{Row, RowTarget, kind_of};
use crate::core::names::{entry_file_name, entry_parent};
use crate::core::{EntryInfo, attr_string};

#[derive(Clone, Debug)]
struct Node {
    name: String,
    path: String,
    is_dir: bool,
    /// Index into the entry list (synthesised folders have none).
    entry: Option<usize>,
}

#[derive(Clone, Debug, Default)]
struct DirAgg {
    size: u64,
    packed: u64,
    packed_known: bool,
    modified: Option<SystemTime>,
}

#[derive(Clone, Debug, Default)]
pub struct Vfs {
    children: HashMap<String, Vec<Node>>,
    dir_index: HashMap<String, (String, usize)>,
    agg: HashMap<String, DirAgg>,
}

impl Vfs {
    pub fn build(entries: &[EntryInfo]) -> Vfs {
        let mut v = Vfs::default();
        v.children.insert(String::new(), Vec::new());
        for (i, e) in entries.iter().enumerate() {
            if e.is_dir {
                v.ensure_dir(&e.path, Some(i));
                continue;
            }
            let parent = entry_parent(&e.path).to_owned();
            v.ensure_dir(&parent, None);
            v.children.entry(parent.clone()).or_default().push(Node {
                name: entry_file_name(&e.path).to_owned(),
                path: e.path.clone(),
                is_dir: false,
                entry: Some(i),
            });
            // Aggregate sizes into every ancestor (including root).
            let mut p = parent.as_str();
            loop {
                let a = v.agg.entry(p.to_owned()).or_default();
                a.size += e.size;
                if let Some(ps) = e.packed_size {
                    a.packed += ps;
                    a.packed_known = true;
                }
                if e.modified > a.modified {
                    a.modified = e.modified;
                }
                if p.is_empty() {
                    break;
                }
                p = entry_parent(p);
            }
        }
        v
    }

    fn ensure_dir(&mut self, path: &str, entry: Option<usize>) {
        if path.is_empty() {
            return;
        }
        if let Some((parent, idx)) = self.dir_index.get(path).cloned() {
            if entry.is_some()
                && let Some(n) = self.children.get_mut(&parent).and_then(|c| c.get_mut(idx))
            {
                n.entry = entry;
            }
            return;
        }
        let parent = entry_parent(path).to_owned();
        self.ensure_dir(&parent, None);
        let list = self.children.entry(parent.clone()).or_default();
        list.push(Node {
            name: entry_file_name(path).to_owned(),
            path: path.to_owned(),
            is_dir: true,
            entry,
        });
        let idx = list.len() - 1;
        self.dir_index.insert(path.to_owned(), (parent, idx));
        self.children.entry(path.to_owned()).or_default();
    }

    pub fn has_dir(&self, path: &str) -> bool {
        self.children.contains_key(path)
    }

    /// Sub-folders of `path` (name, full path), sorted.
    pub fn subdirs(&self, path: &str) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .children
            .get(path)
            .map(|c| {
                c.iter()
                    .filter(|n| n.is_dir)
                    .map(|n| (n.name.clone(), n.path.clone()))
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|(n, _)| n.to_lowercase());
        out
    }

    /// Total unpacked / packed size of everything (for the status bar / properties).
    pub fn totals(&self, path: &str) -> (u64, Option<u64>) {
        self.agg
            .get(path)
            .map(|a| (a.size, a.packed_known.then_some(a.packed)))
            .unwrap_or((0, None))
    }

    pub fn rows(&self, path: &str, entries: &[EntryInfo]) -> Vec<Row> {
        let Some(children) = self.children.get(path) else {
            return Vec::new();
        };
        children
            .iter()
            .map(|n| {
                let e = n.entry.and_then(|i| entries.get(i));
                if n.is_dir {
                    let agg = self.agg.get(&n.path).cloned().unwrap_or_default();
                    Row {
                        name: n.name.clone(),
                        is_dir: true,
                        size: Some(agg.size),
                        packed: agg.packed_known.then_some(agg.packed),
                        kind: kind_of(&n.name, true),
                        modified: e.and_then(|e| e.modified).or(agg.modified),
                        attributes: e
                            .map(|e| attr_string(e.attributes, e.unix_mode, true))
                            .unwrap_or_else(|| "D".into()),
                        crc32: None,
                        encrypted: false,
                        target: RowTarget::Entry(n.path.clone()),
                    }
                } else {
                    let (size, packed, modified, attrs, crc, enc) = match e {
                        Some(e) => (
                            Some(e.size),
                            e.packed_size,
                            e.modified,
                            attr_string(e.attributes, e.unix_mode, false),
                            e.crc32,
                            e.encrypted,
                        ),
                        None => (None, None, None, String::new(), None, false),
                    };
                    Row {
                        name: n.name.clone(),
                        is_dir: false,
                        size,
                        packed,
                        kind: kind_of(&n.name, false),
                        modified,
                        attributes: attrs,
                        crc32: crc,
                        encrypted: enc,
                        target: RowTarget::Entry(n.path.clone()),
                    }
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(path: &str, is_dir: bool, size: u64) -> EntryInfo {
        EntryInfo {
            index: 0,
            path: path.into(),
            is_dir,
            size,
            packed_size: Some(size / 2),
            modified: None,
            attributes: None,
            unix_mode: None,
            crc32: None,
            encrypted: false,
            method: String::new(),
        }
    }

    #[test]
    fn builds_tree_with_synthetic_dirs() {
        let entries = vec![e("a/b/c.txt", false, 10), e("a/d.txt", false, 4), e("a", true, 0), e("z.txt", false, 1)];
        let v = Vfs::build(&entries);
        let root = v.rows("", &entries);
        assert_eq!(root.len(), 2);
        let a = root.iter().find(|r| r.name == "a").expect("a");
        assert!(a.is_dir);
        assert_eq!(a.size, Some(14));
        assert_eq!(v.rows("a", &entries).len(), 2);
        assert!(v.has_dir("a/b"));
        assert_eq!(v.subdirs("a"), vec![("b".to_string(), "a/b".to_string())]);
        assert_eq!(v.totals(""), (15, Some(7)));
    }
}
