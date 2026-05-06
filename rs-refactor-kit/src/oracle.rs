//! `cargo check` integration — drive the compiler as a name-resolution oracle.
//!
//! Heuristic syn-based refactors are correct on the easy 80% of cases. For the remaining
//! 20% (method dispatch, generic inference, macro hygiene), we shell out to `cargo check
//! --message-format=json` and read structured diagnostics back to guide a fix-up loop.

use std::path::Path;
use std::process::Command;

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
    let output = cmd
        .output()
        .map_err(|e| Error::CargoCheck(format!("spawn failed: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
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
        errors.push(CompilerError {
            code: rust_msg.code.as_ref().map(|c| c.code.clone()),
            message: rust_msg.message,
            file: primary_span.as_ref().map(|s| s.file_name.clone()),
            line: primary_span.as_ref().map(|s| s.line_start),
            column: primary_span.as_ref().map(|s| s.column_start),
            level,
        });
    }
    Ok(errors)
}

#[derive(Deserialize)]
struct RustcMessage {
    message: String,
    code: Option<RustcCode>,
    level: String,
    #[serde(default)]
    spans: Vec<RustcSpan>,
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
