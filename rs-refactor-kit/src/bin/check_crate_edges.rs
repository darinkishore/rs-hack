//! `check-crate-edges` — verify direct workspace dependency refusals.

use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use rs_refactor_kit::crate_graph::{check_forbidden_edges, load_edge_policy};

#[derive(Parser, Debug)]
#[command(
    name = "check-crate-edges",
    about = "Check workspace crates against forbidden direct dependency edges."
)]
struct Cli {
    /// Path to an edge-policy TOML file.
    #[arg(long)]
    policy: PathBuf,
}

fn main() {
    if let Err(err) = real_main() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let policy = load_edge_policy(&cli.policy)
        .with_context(|| format!("loading {}", cli.policy.display()))?;
    let violations = check_forbidden_edges(&policy)?;
    if violations.is_empty() {
        eprintln!("crate edge policy clean");
        return Ok(());
    }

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
    std::process::exit(2);
}
