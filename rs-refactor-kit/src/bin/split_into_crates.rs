//! `split-into-crates` — hard-cut named items from one crate into new workspace crates.

use std::path::PathBuf;

use anyhow::{Context, anyhow};
use clap::Parser;
use rs_refactor_kit::crate_graph::{check_forbidden_edges, load_edge_policy};
use rs_refactor_kit::crate_split::{CrateSplitSpec, TargetCrateSpec, plan_crate_split};
use rs_refactor_kit::oracle::{error_summary, errors_only, run_cargo_check_with_import_fixups};
use serde::Deserialize;

#[derive(Parser, Debug)]
#[command(
    name = "split-into-crates",
    about = "Move named top-level items from one source crate into fresh workspace crates."
)]
struct Cli {
    /// Path to the crate split TOML spec.
    #[arg(long)]
    spec: PathBuf,

    /// Apply changes to disk. Without this flag, only a unified diff is printed.
    #[arg(long)]
    apply: bool,

    /// After applying, run `cargo check` in this directory.
    #[arg(long)]
    cargo_check: Option<PathBuf>,

    /// Optional `-p NAME` to pass to `cargo check`.
    #[arg(long)]
    package: Option<String>,

    /// After applying, check a forbidden-edge policy TOML file.
    #[arg(long)]
    edge_policy: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct TomlSpec {
    split: TomlSplit,
    targets: Vec<TomlTarget>,
}

#[derive(Debug, Deserialize)]
struct TomlSplit {
    workspace_root: PathBuf,
    source_crate_path: PathBuf,
    source_package: String,
    source_lib_ident: String,
    #[serde(default = "default_true")]
    delete_source_crate: bool,
}

#[derive(Debug, Deserialize)]
struct TomlTarget {
    package: String,
    lib_ident: String,
    path: PathBuf,
    items: Vec<String>,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    dev_dependencies: Vec<String>,
    #[serde(default)]
    extra_uses: Vec<String>,
}

const fn default_true() -> bool {
    true
}

fn main() {
    if let Err(err) = real_main() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let spec_text = std::fs::read_to_string(&cli.spec)
        .with_context(|| format!("reading {}", cli.spec.display()))?;
    let raw: TomlSpec = toml::from_str(&spec_text).context("parsing spec TOML")?;
    let spec_dir = cli
        .spec
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", cli.spec.display()))?
        .parent()
        .ok_or_else(|| anyhow!("spec path has no parent"))?
        .to_path_buf();

    let workspace_root = absolutize(&spec_dir, raw.split.workspace_root);
    let spec = CrateSplitSpec {
        workspace_root,
        source_crate_path: raw.split.source_crate_path,
        source_package: raw.split.source_package,
        source_lib_ident: raw.split.source_lib_ident,
        delete_source_crate: raw.split.delete_source_crate,
        targets: raw
            .targets
            .into_iter()
            .map(|target| TargetCrateSpec {
                package: target.package,
                lib_ident: target.lib_ident,
                path: target.path,
                items: target.items,
                dependencies: target.dependencies,
                dev_dependencies: target.dev_dependencies,
                extra_uses: target.extra_uses,
            })
            .collect(),
    };

    let refactor = plan_crate_split(&spec)?;
    refactor.print_diff();
    if cli.apply {
        let len = refactor.len();
        refactor.apply().map_err(|e| anyhow!("{e}"))?;
        eprintln!("applied {len} file change(s)");
    } else {
        eprintln!("(dry-run; pass --apply to write)");
    }

    if let Some(crate_dir) = &cli.cargo_check {
        eprintln!("running cargo check in {} ...", crate_dir.display());
        let outcome =
            run_cargo_check_with_import_fixups(crate_dir, cli.package.as_deref(), cli.apply)
                .map_err(|e| anyhow!("{e}"))?;
        if outcome.suggested_imports_applied > 0 {
            eprintln!(
                "applied {} compiler-suggested import(s); reran cargo check",
                outcome.suggested_imports_applied
            );
        }
        let diags = outcome.diagnostics;
        let errs = errors_only(&diags);
        if errs.is_empty() {
            eprintln!(
                "cargo check clean ({} warning(s))",
                diags.len() - errs.len()
            );
        } else {
            eprintln!("cargo check produced {} error(s):", errs.len());
            for (code, count) in error_summary(&diags) {
                eprintln!("  {count:4}  {code}");
            }
            for e in errs.iter().take(20) {
                eprintln!(
                    "    {}:{}:{} [{}] {}",
                    e.file.as_deref().unwrap_or("?"),
                    e.line.unwrap_or(0),
                    e.column.unwrap_or(0),
                    e.code.as_deref().unwrap_or("-"),
                    e.message.lines().next().unwrap_or("")
                );
            }
            std::process::exit(2);
        }
    }

    if let Some(policy_path) = &cli.edge_policy {
        eprintln!("checking crate edge policy {} ...", policy_path.display());
        let policy = load_edge_policy(policy_path)?;
        let violations = check_forbidden_edges(&policy)?;
        if violations.is_empty() {
            eprintln!("crate edge policy clean");
        } else {
            eprintln!("crate edge policy found {} violation(s):", violations.len());
            for violation in violations {
                eprintln!(
                    "  {} -> {} (matched {} forbids {})",
                    violation.package,
                    violation.dependency,
                    violation.package_pattern,
                    violation.dependency_pattern
                );
            }
            std::process::exit(3);
        }
    }

    Ok(())
}

fn absolutize(base: &std::path::Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}
