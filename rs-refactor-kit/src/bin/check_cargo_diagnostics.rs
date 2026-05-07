//! `check-cargo-diagnostics` — machine-readable `cargo check` warning/error counts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, anyhow};
use clap::Parser;
use serde::{Deserialize, Serialize};

#[derive(Parser, Debug)]
#[command(
    name = "check-cargo-diagnostics",
    about = "Run cargo check and print JSON diagnostic counts."
)]
struct Cli {
    /// Directory where cargo check should run.
    #[arg(long)]
    workspace_root: PathBuf,

    /// Check all workspace members.
    #[arg(long)]
    workspace: bool,

    /// Check all targets.
    #[arg(long)]
    all_targets: bool,

    /// Optional `-p NAME` to pass to `cargo check`.
    #[arg(long)]
    package: Option<String>,
}

#[derive(Debug, Serialize)]
struct Summary {
    success: bool,
    status: Option<i32>,
    errors: usize,
    warnings: usize,
    by_level_code: BTreeMap<String, usize>,
    diagnostic_identities: Vec<DiagnosticIdentity>,
    diagnostics: Vec<DiagnosticRecord>,
    stderr_tail: String,
}

#[derive(Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct DiagnosticRecord {
    level: String,
    code: String,
    primary_file: Option<String>,
    message: String,
}

#[derive(Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct DiagnosticIdentity {
    level: String,
    code: String,
    primary_file: Option<String>,
    message: String,
}

#[derive(Debug, Deserialize)]
struct CargoMessage {
    reason: Option<String>,
    message: Option<RustcMessage>,
}

#[derive(Debug, Deserialize)]
struct RustcMessage {
    level: String,
    message: String,
    code: Option<RustcCode>,
    spans: Vec<RustcSpan>,
}

#[derive(Debug, Deserialize)]
struct RustcCode {
    code: String,
}

#[derive(Debug, Deserialize)]
struct RustcSpan {
    file_name: String,
    is_primary: bool,
}

fn main() {
    if let Err(err) = real_main() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let mut cmd = Command::new("cargo");
    cmd.arg("check").arg("--message-format=json");
    if cli.workspace {
        cmd.arg("--workspace");
    }
    if cli.all_targets {
        cmd.arg("--all-targets");
    }
    if let Some(package) = &cli.package {
        cmd.arg("-p").arg(package);
    }
    clear_cargo_toolchain_overrides(&mut cmd);
    let output = cmd
        .current_dir(&cli.workspace_root)
        .output()
        .with_context(|| format!("running cargo check in {}", cli.workspace_root.display()))?;

    let stdout = String::from_utf8(output.stdout).context("cargo stdout was not UTF-8")?;
    let mut by_level_code = BTreeMap::<String, usize>::new();
    let mut errors = 0;
    let mut warnings = 0;
    let mut diagnostics = Vec::new();
    let mut diagnostic_identities = Vec::new();
    let canonical_root = cli
        .workspace_root
        .canonicalize()
        .unwrap_or_else(|_| cli.workspace_root.clone());
    for line in stdout.lines().filter(|line| line.starts_with('{')) {
        let Ok(message) = serde_json::from_str::<CargoMessage>(line) else {
            continue;
        };
        if message.reason.as_deref() != Some("compiler-message") {
            continue;
        }
        let Some(message) = message.message else {
            continue;
        };
        if message.level != "error" && message.level != "warning" {
            continue;
        }
        let code = message
            .code
            .map(|code| code.code)
            .unwrap_or_else(|| "<no-code>".to_owned());
        *by_level_code
            .entry(format!("{}:{code}", message.level))
            .or_insert(0) += 1;
        match message.level.as_str() {
            "error" => errors += 1,
            "warning" => warnings += 1,
            _ => return Err(anyhow!("unexpected diagnostic level")),
        }
        let primary_file = message
            .spans
            .iter()
            .find(|span| span.is_primary)
            .map(|span| normalize_span_path(&span.file_name, &canonical_root));
        diagnostic_identities.push(DiagnosticIdentity {
            level: message.level.clone(),
            code: code.clone(),
            primary_file: primary_file.clone(),
            message: diagnostic_identity_message(&code, &message.message),
        });
        diagnostics.push(DiagnosticRecord {
            level: message.level,
            code,
            primary_file,
            message: message.message,
        });
    }
    diagnostics.sort();
    diagnostic_identities.sort();

    let summary = Summary {
        success: output.status.success(),
        status: output.status.code(),
        errors,
        warnings,
        by_level_code,
        diagnostic_identities,
        diagnostics,
        stderr_tail: stderr_tail(&output.stderr),
    };
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

fn normalize_span_path(file_name: &str, workspace_root: &Path) -> String {
    let path = PathBuf::from(file_name);
    if path.is_absolute()
        && let Ok(stripped) = path.strip_prefix(workspace_root)
    {
        return stripped.to_string_lossy().replace('\\', "/");
    }
    file_name.replace('\\', "/")
}

fn diagnostic_identity_message(code: &str, message: &str) -> String {
    if code == "unused_imports" {
        normalize_unused_import_message(message)
    } else {
        message.to_owned()
    }
}

fn normalize_unused_import_message(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut chars = message.chars();
    while let Some(ch) = chars.next() {
        if ch != '`' {
            out.push(ch);
            continue;
        }
        let mut import = String::new();
        for inner in chars.by_ref() {
            if inner == '`' {
                break;
            }
            import.push(inner);
        }
        out.push('`');
        out.push_str(&normalize_import_binding(&import));
        out.push('`');
    }
    out
}

fn normalize_import_binding(import: &str) -> String {
    let binding = import
        .rsplit_once(" as ")
        .map(|(_, alias)| alias)
        .unwrap_or(import)
        .trim();
    binding
        .rsplit("::")
        .next()
        .unwrap_or(binding)
        .trim_matches(|ch| ch == '{' || ch == '}' || ch == ' ')
        .to_owned()
}

fn clear_cargo_toolchain_overrides(cmd: &mut Command) {
    for key in ["RUSTC", "RUSTDOC", "RUSTC_WRAPPER", "RUSTUP_TOOLCHAIN"] {
        cmd.env_remove(key);
    }
}

fn stderr_tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}
