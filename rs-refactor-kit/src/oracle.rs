//! `cargo check` integration — drive the compiler as a name-resolution oracle.
//!
//! Heuristic syn-based refactors are correct on the easy 80% of cases. For the remaining
//! 20% (method dispatch, generic inference, macro hygiene), we shell out to `cargo check
//! --message-format=json` and read structured diagnostics back to guide a fix-up loop.

use std::path::Path;
use std::process::Command;

use quote::ToTokens;
use serde::Deserialize;

use crate::error::{Error, Result};

/// One compiler diagnostic, simplified.
#[derive(Debug, Clone)]
pub struct CompilerError {
    pub code: Option<String>,
    pub message: String,
    pub file: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub level: String,
    pub suggested_imports: Vec<SuggestedImport>,
}

/// A rustc-suggested `use ...;` import for a source file.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct SuggestedImport {
    pub file: String,
    pub replacement: String,
}

/// Run `cargo check --message-format=json` in `crate_dir`, return a flat list of
/// errors+warnings with file/line metadata.
///
/// `package` is the optional `-p NAME` argument. Pass `None` to check the default selection.
pub fn run_cargo_check(crate_dir: &Path, package: Option<&str>) -> Result<Vec<CompilerError>> {
    let mut cmd = Command::new("cargo");
    cmd.arg("check")
        .arg("--message-format=json")
        .current_dir(crate_dir);
    if let Some(p) = package {
        cmd.arg("-p").arg(p);
    }
    clear_cargo_toolchain_overrides(&mut cmd);
    let output = cmd
        .output()
        .map_err(|e| Error::CargoCheck(format!("spawn failed: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_cargo_check_stdout(&stdout))
}

fn parse_cargo_check_stdout(stdout: &str) -> Vec<CompilerError> {
    let mut errors = Vec::new();
    for line in stdout.lines() {
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        let raw: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if raw.get("reason").and_then(|r| r.as_str()) != Some("compiler-message") {
            continue;
        }
        let Some(msg) = raw.get("message") else {
            continue;
        };
        let Ok(rust_msg) = serde_json::from_value::<RustcMessage>(msg.clone()) else {
            continue;
        };
        let level = rust_msg.level.clone();
        if level != "error" && level != "warning" {
            continue;
        }
        let primary_span = rust_msg.spans.iter().find(|s| s.is_primary).cloned();
        let mut suggested_imports = Vec::new();
        collect_suggested_imports(&rust_msg, &mut suggested_imports);
        suggested_imports.sort();
        suggested_imports.dedup();
        errors.push(CompilerError {
            code: rust_msg.code.as_ref().map(|c| c.code.clone()),
            message: rust_msg.message,
            file: primary_span.as_ref().map(|s| s.file_name.clone()),
            line: primary_span.as_ref().map(|s| s.line_start),
            column: primary_span.as_ref().map(|s| s.column_start),
            level,
            suggested_imports,
        });
    }
    errors
}

fn clear_cargo_toolchain_overrides(cmd: &mut Command) {
    for key in ["RUSTC", "RUSTDOC", "RUSTC_WRAPPER", "RUSTUP_TOOLCHAIN"] {
        cmd.env_remove(key);
    }
}

/// Result of a cargo-check run that may have applied compiler-suggested imports.
#[derive(Debug, Clone)]
pub struct CargoCheckOutcome {
    pub diagnostics: Vec<CompilerError>,
    pub suggested_imports_applied: usize,
}

/// Run cargo check, apply rustc-suggested import fixes, then rerun until either the
/// check is clean, no suggested imports remain, or the bounded fixup budget is exhausted.
pub fn run_cargo_check_with_import_fixups(
    crate_dir: &Path,
    package: Option<&str>,
    apply_fixups: bool,
) -> Result<CargoCheckOutcome> {
    let mut total_applied = 0;
    let mut rounds = 0;
    let mut diagnostics = run_cargo_check(crate_dir, package)?;
    while apply_fixups && !errors_only(&diagnostics).is_empty() && rounds < 4 {
        let suggestions = suggested_imports(&diagnostics);
        let applied = apply_suggested_imports(crate_dir, &suggestions)?;
        if applied == 0 {
            break;
        }
        total_applied += applied;
        rounds += 1;
        diagnostics = run_cargo_check(crate_dir, package)?;
    }
    Ok(CargoCheckOutcome {
        diagnostics,
        suggested_imports_applied: total_applied,
    })
}

/// Return all unique rustc-suggested `use ...;` imports from compiler diagnostics.
pub fn suggested_imports(diags: &[CompilerError]) -> Vec<SuggestedImport> {
    let mut out: Vec<SuggestedImport> = diags
        .iter()
        .flat_map(|diag| diag.suggested_imports.iter().cloned())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn collect_suggested_imports(msg: &RustcMessage, out: &mut Vec<SuggestedImport>) {
    for span in &msg.spans {
        let Some(replacement) = &span.suggested_replacement else {
            continue;
        };
        let replacement = normalize_suggested_import(replacement.trim(), &msg.message);
        if replacement.starts_with("use ")
            && replacement.ends_with(';')
            && syn::parse_str::<syn::ItemUse>(&replacement).is_ok()
        {
            out.push(SuggestedImport {
                file: span.file_name.clone(),
                replacement,
            });
        }
    }
    for child in &msg.children {
        collect_suggested_imports(child, out);
    }
}

fn normalize_suggested_import(replacement: &str, message: &str) -> String {
    if message.starts_with("trait `")
        && message.contains(" is implemented but not in scope; perhaps you want to import it")
        && !replacement.contains(" as ")
        && !replacement.contains('{')
        && replacement.starts_with("use ")
        && replacement.ends_with(';')
    {
        let without_semicolon = replacement.trim_end_matches(';');
        return format!("{without_semicolon} as _;");
    }
    replacement.to_owned()
}

/// Insert rustc-suggested imports into Rust files under `crate_dir`.
///
/// The suggestions are intentionally narrow: only syntactically valid `use ...;` items are
/// inserted, and duplicate imports are skipped.
pub fn apply_suggested_imports(crate_dir: &Path, suggestions: &[SuggestedImport]) -> Result<usize> {
    let mut by_file = std::collections::BTreeMap::<std::path::PathBuf, Vec<syn::ItemUse>>::new();
    for suggestion in suggestions {
        let Ok(item) = syn::parse_str::<syn::ItemUse>(&suggestion.replacement) else {
            continue;
        };
        let file = std::path::Path::new(&suggestion.file);
        let path = if file.is_absolute() {
            file.to_path_buf()
        } else {
            crate_dir.join(file)
        };
        by_file.entry(path).or_default().push(item);
    }

    let mut inserted = 0;
    for (path, mut imports) in by_file {
        imports.sort_by_key(|item| item.to_token_stream().to_string());
        imports.dedup_by(|a, b| a.to_token_stream().to_string() == b.to_token_stream().to_string());
        let before = std::fs::read_to_string(&path).map_err(|source| Error::Io {
            path: path.clone(),
            source,
        })?;
        let mut file: syn::File = syn::parse_file(&before).map_err(|source| Error::Parse {
            path: path.clone(),
            source,
        })?;
        let mut existing: std::collections::HashSet<String> = file
            .items
            .iter()
            .filter_map(|item| match item {
                syn::Item::Use(item) => Some(item.to_token_stream().to_string()),
                _ => None,
            })
            .collect();
        let mut existing_bound_names = file_bound_names(&file);

        let mut new_imports = Vec::new();
        for item in imports {
            let key = item.to_token_stream().to_string();
            if !existing.insert(key) {
                continue;
            }
            let bound_names = import_bound_names(&item.tree);
            if bound_names
                .iter()
                .any(|name| existing_bound_names.contains(name))
            {
                continue;
            }
            for name in bound_names {
                existing_bound_names.insert(name);
            }
            new_imports.push(syn::Item::Use(item));
        }
        if new_imports.is_empty() {
            continue;
        }

        let insert_at = file
            .items
            .iter()
            .position(|item| !matches!(item, syn::Item::Use(_)))
            .unwrap_or(file.items.len());
        inserted += new_imports.len();
        file.items.splice(insert_at..insert_at, new_imports);
        std::fs::write(&path, crate::fs::render_file(&file))
            .map_err(|source| Error::Io { path, source })?;
    }
    Ok(inserted)
}

fn file_bound_names(file: &syn::File) -> std::collections::HashSet<String> {
    file.items
        .iter()
        .flat_map(|item| match item {
            syn::Item::Use(item) => import_bound_names(&item.tree),
            _ => crate::items::item_name(item)
                .map(|(name, _)| vec![name])
                .unwrap_or_default(),
        })
        .collect()
}

fn import_bound_names(tree: &syn::UseTree) -> Vec<String> {
    fn walk(tree: &syn::UseTree, out: &mut Vec<String>) {
        match tree {
            syn::UseTree::Path(path) => walk(&path.tree, out),
            syn::UseTree::Name(name) => out.push(name.ident.to_string()),
            syn::UseTree::Rename(rename) => {
                let bound = rename.rename.to_string();
                if bound != "_" {
                    out.push(bound);
                }
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    walk(item, out);
                }
            }
            syn::UseTree::Glob(_) => {}
        }
    }

    let mut out = Vec::new();
    walk(tree, &mut out);
    out
}

#[derive(Deserialize)]
struct RustcMessage {
    message: String,
    code: Option<RustcCode>,
    level: String,
    #[serde(default)]
    spans: Vec<RustcSpan>,
    #[serde(default)]
    children: Vec<Self>,
}

#[derive(Deserialize)]
struct RustcCode {
    code: String,
}

#[derive(Deserialize, Clone)]
struct RustcSpan {
    file_name: String,
    line_start: usize,
    column_start: usize,
    is_primary: bool,
    #[serde(default)]
    suggested_replacement: Option<String>,
}

/// Convenience: filter to errors only.
pub fn errors_only(diags: &[CompilerError]) -> Vec<&CompilerError> {
    diags.iter().filter(|d| d.level == "error").collect()
}

/// Convenience: count distinct error codes seen.
pub fn error_summary(diags: &[CompilerError]) -> std::collections::BTreeMap<String, usize> {
    let mut out = std::collections::BTreeMap::new();
    for d in diags.iter().filter(|d| d.level == "error") {
        let key = d.code.clone().unwrap_or_else(|| "<no-code>".into());
        *out.entry(key).or_insert(0) += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_rustc_import_suggestions() {
        let message = serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "message": "no method named `read` found",
                "code": { "code": "E0599" },
                "level": "error",
                "spans": [{
                    "file_name": "src/lib.rs",
                    "line_start": 10,
                    "column_start": 5,
                    "is_primary": true,
                    "suggested_replacement": null
                }],
                "children": [{
                    "message": "trait `AsyncReadExt` which provides `read` is implemented but not in scope; perhaps you want to import it",
                    "code": null,
                    "level": "help",
                    "spans": [{
                        "file_name": "src/lib.rs",
                        "line_start": 1,
                        "column_start": 1,
                        "is_primary": true,
                        "suggested_replacement": "use tokio::io::AsyncReadExt;\n"
                    }],
                    "children": []
                }]
            }
        })
        .to_string();

        let diagnostics = parse_cargo_check_stdout(&message);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code.as_deref(), Some("E0599"));
        assert_eq!(
            diagnostics[0].suggested_imports,
            vec![SuggestedImport {
                file: "src/lib.rs".to_owned(),
                replacement: "use tokio::io::AsyncReadExt as _;".to_owned(),
            }]
        );
    }

    #[test]
    fn apply_suggested_imports_inserts_and_dedupes() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("lib.rs");
        std::fs::write(&file, "//! crate docs\nfn f() {}\n").unwrap();

        let suggestion = SuggestedImport {
            file: "src/lib.rs".to_owned(),
            replacement: "use tokio::io::AsyncReadExt;".to_owned(),
        };
        let inserted =
            apply_suggested_imports(dir.path(), &[suggestion.clone(), suggestion.clone()]).unwrap();
        assert_eq!(inserted, 1);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("use tokio::io::AsyncReadExt;"), "{text}");
        assert_eq!(
            text.matches("use tokio::io::AsyncReadExt;").count(),
            1,
            "{text}"
        );

        let inserted_again = apply_suggested_imports(dir.path(), &[suggestion]).unwrap();
        assert_eq!(inserted_again, 0);
    }

    #[test]
    fn apply_suggested_imports_skips_same_name_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("lib.rs");
        std::fs::write(&file, "use crate::StatCategory;\nfn f() {}\n").unwrap();

        let inserted = apply_suggested_imports(
            dir.path(),
            &[SuggestedImport {
                file: "src/lib.rs".to_owned(),
                replacement: "use crate::pb::StatCategory;".to_owned(),
            }],
        )
        .unwrap();

        assert_eq!(inserted, 0);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("use crate::StatCategory;"), "{text}");
        assert!(!text.contains("use crate::pb::StatCategory;"), "{text}");
    }
}
