//! File I/O and directory walking primitives.

use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::error::{Error, Result};

/// Read a file from disk and parse it as a Rust syntax tree.
pub fn parse_file(path: &Path) -> Result<syn::File> {
    let src = std::fs::read_to_string(path).map_err(|e| Error::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    syn::parse_file(&src).map_err(|e| Error::Parse {
        path: path.to_path_buf(),
        source: e,
    })
}

/// Render a [`syn::File`] back to a string using `prettyplease`.
///
/// `prettyplease` produces stable, deterministic output but with its own opinions on layout.
/// For projects with their own `rustfmt.toml`, run `cargo fmt` after writing.
pub fn render_file(file: &syn::File) -> String {
    prettyplease::unparse(file)
}

/// Write a [`syn::File`] to disk, formatting via `prettyplease`. Creates parent dirs as needed.
pub fn write_file(path: &Path, file: &syn::File) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::Io {
            path: parent.to_path_buf(),
            source: e,
        })?;
    }
    std::fs::write(path, render_file(file)).map_err(|e| Error::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    Ok(())
}

/// Write raw text to disk. Used when we want to preserve hand-authored formatting that
/// `prettyplease` would mangle (e.g. macros, token-level constructs).
pub fn write_text(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::Io {
            path: parent.to_path_buf(),
            source: e,
        })?;
    }
    std::fs::write(path, text).map_err(|e| Error::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    Ok(())
}

/// Iterate `.rs` files under `root`, skipping anything matching `exclude_globs`.
///
/// Globs are matched against the path *relative to `root`*, with platform-native separators
/// normalized to `/`.
pub fn walk_rs_files(root: &Path, exclude_globs: &[glob::Pattern]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        let rel = match path.strip_prefix(root) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        if exclude_globs.iter().any(|g| g.matches(&rel)) {
            continue;
        }
        out.push(path.to_path_buf());
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn parses_round_trips_writes() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("a.rs");
        std::fs::write(&p, "pub fn hello() -> u32 { 42 }").unwrap();
        let f = parse_file(&p).unwrap();
        assert_eq!(f.items.len(), 1);
        let p2 = dir.path().join("out.rs");
        write_file(&p2, &f).unwrap();
        let parsed_again = parse_file(&p2).unwrap();
        assert_eq!(parsed_again.items.len(), 1);
    }

    #[test]
    fn walk_excludes_globs() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "// a").unwrap();
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();
        std::fs::write(dir.path().join("tests/t.rs"), "// t").unwrap();
        let files = walk_rs_files(dir.path(), &[glob::Pattern::new("tests/**").unwrap()]);
        assert_eq!(files.len(), 1);
        assert!(files[0].ends_with("a.rs"));
    }

    #[test]
    fn parse_error_carries_path() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("bad.rs");
        std::fs::write(&p, "this is not rust").unwrap();
        let err = parse_file(&p).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("bad.rs"), "{msg}");
    }

    // silence "unused" warning on indoc when no test uses it
    #[allow(dead_code)]
    fn _indoc_used() -> String {
        indoc! {"x"}.to_string()
    }
}
