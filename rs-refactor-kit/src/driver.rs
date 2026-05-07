//! Refactor accumulator — collects pending file changes, prints unified diffs, applies on
//! demand.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use similar::{ChangeTag, TextDiff};

use crate::error::{Error, Result};

/// One staged file change.
#[derive(Debug, Clone)]
pub struct StagedChange {
    pub path: PathBuf,
    pub before: String,
    pub after: String,
    pub kind: ChangeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// File didn't exist before; `before` is empty.
    Create,
    /// File existed; replacing contents.
    Update,
    /// File existed; will be deleted; `after` is empty.
    Delete,
}

/// The accumulator. Stage changes, then `print_diff()` and/or `apply()`.
#[derive(Debug, Default)]
pub struct Refactor {
    changes: BTreeMap<PathBuf, StagedChange>,
}

impl Refactor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create(&mut self, path: PathBuf, after: String) {
        self.changes.insert(
            path.clone(),
            StagedChange {
                path,
                before: String::new(),
                after,
                kind: ChangeKind::Create,
            },
        );
    }

    pub fn update(&mut self, path: PathBuf, before: String, after: String) {
        if before == after {
            return; // no-op
        }
        self.changes.insert(
            path.clone(),
            StagedChange {
                path,
                before,
                after,
                kind: ChangeKind::Update,
            },
        );
    }

    pub fn delete(&mut self, path: PathBuf, before: String) {
        self.changes.insert(
            path.clone(),
            StagedChange {
                path,
                before,
                after: String::new(),
                kind: ChangeKind::Delete,
            },
        );
    }

    pub fn changes(&self) -> impl Iterator<Item = &StagedChange> {
        self.changes.values()
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.changes.len()
    }

    /// Print a unified diff for every staged change to stdout.
    pub fn print_diff(&self) {
        for change in self.changes() {
            print_one_diff(change);
        }
    }

    /// Build a single unified diff string for all staged changes.
    pub fn unified_diff(&self) -> String {
        let mut out = String::new();
        for change in self.changes() {
            out.push_str(&format_one_diff(change));
        }
        out
    }

    /// Write all staged changes to disk. Creates parent dirs as needed.
    pub fn apply(&self) -> Result<()> {
        let mut deleted_parents = Vec::new();
        for change in self.changes() {
            match change.kind {
                ChangeKind::Create | ChangeKind::Update => {
                    if let Some(parent) = change.path.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| Error::Io {
                            path: parent.to_path_buf(),
                            source: e,
                        })?;
                    }
                    std::fs::write(&change.path, &change.after).map_err(|e| Error::Io {
                        path: change.path.clone(),
                        source: e,
                    })?;
                }
                ChangeKind::Delete => {
                    if change.path.exists() {
                        std::fs::remove_file(&change.path).map_err(|e| Error::Io {
                            path: change.path.clone(),
                            source: e,
                        })?;
                    }
                    if let Some(parent) = change.path.parent() {
                        deleted_parents.push(parent.to_path_buf());
                    }
                }
            }
        }
        deleted_parents.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        deleted_parents.dedup();
        for dir in deleted_parents {
            let _ = std::fs::remove_dir(&dir);
        }
        Ok(())
    }
}

fn format_one_diff(change: &StagedChange) -> String {
    let header = match change.kind {
        ChangeKind::Create => format!("--- /dev/null\n+++ {}\n", change.path.display()),
        ChangeKind::Update => format!(
            "--- {}\n+++ {}\n",
            change.path.display(),
            change.path.display()
        ),
        ChangeKind::Delete => format!("--- {}\n+++ /dev/null\n", change.path.display()),
    };
    let diff = TextDiff::from_lines(&change.before, &change.after);
    let mut out = header;
    for op in diff.ops() {
        for change_line in diff.iter_changes(op) {
            let sign = match change_line.tag() {
                ChangeTag::Delete => '-',
                ChangeTag::Insert => '+',
                ChangeTag::Equal => ' ',
            };
            out.push(sign);
            out.push_str(change_line.value());
            if !change_line.value().ends_with('\n') {
                out.push('\n');
            }
        }
    }
    out
}

fn print_one_diff(change: &StagedChange) {
    print!("{}", format_one_diff(change));
}

/// Read a path's current contents, or return `String::new()` if it doesn't exist.
/// Useful when computing a "before" for staging.
pub fn read_or_empty(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn apply_creates_files() {
        let dir = tempdir().unwrap();
        let mut r = Refactor::new();
        r.create(dir.path().join("a.txt"), "hello".into());
        r.apply().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "hello"
        );
    }

    #[test]
    fn update_skips_no_op() {
        let mut r = Refactor::new();
        r.update("p".into(), "x".into(), "x".into());
        assert!(r.is_empty());
    }

    #[test]
    fn delete_removes_file() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("a.txt");
        std::fs::write(&p, "x").unwrap();
        let mut r = Refactor::new();
        r.delete(p.clone(), "x".into());
        r.apply().unwrap();
        assert!(!p.exists());
    }

    #[test]
    fn diff_includes_create_and_update_headers() {
        let dir = tempdir().unwrap();
        let mut r = Refactor::new();
        r.create(dir.path().join("new.rs"), "fn x() {}\n".into());
        r.update(
            dir.path().join("ex.rs"),
            "fn old() {}\n".into(),
            "fn new() {}\n".into(),
        );
        let d = r.unified_diff();
        assert!(d.contains("/dev/null"));
        assert!(d.contains("ex.rs"));
        assert!(d.contains("-fn old()"));
        assert!(d.contains("+fn new()"));
    }
}
