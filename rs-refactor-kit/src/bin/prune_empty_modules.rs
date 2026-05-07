//! `prune-empty-modules` — remove external `mod foo;` entries whose files have no items.

use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use clap::Parser;
use rs_refactor_kit::driver::Refactor;
use rs_refactor_kit::fs::{parse_file, render_file};
use syn::{Item, ItemMod};

#[derive(Parser, Debug)]
#[command(
    name = "prune-empty-modules",
    about = "Delete empty external module files and remove matching mod declarations."
)]
struct Cli {
    /// Root Rust file containing external `mod foo;` declarations.
    #[arg(long)]
    root_file: PathBuf,

    /// Apply changes to disk. Without this flag, only a unified diff is printed.
    #[arg(long)]
    apply: bool,
}

fn main() {
    if let Err(err) = real_main() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let root_file = cli
        .root_file
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", cli.root_file.display()))?;
    let before = std::fs::read_to_string(&root_file)
        .with_context(|| format!("reading {}", root_file.display()))?;
    let mut parsed = parse_file(&root_file).map_err(|err| anyhow!("{err}"))?;
    let root_dir = root_file
        .parent()
        .ok_or_else(|| anyhow!("root file has no parent"))?;

    let mut remove_names = Vec::new();
    let mut delete_files = Vec::new();
    for item in &parsed.items {
        let Item::Mod(item_mod) = item else {
            continue;
        };
        if item_mod.content.is_some() {
            continue;
        }
        let Some(module_path) = module_file(root_dir, item_mod) else {
            continue;
        };
        if !module_path.exists() {
            continue;
        }
        let child = parse_file(&module_path).map_err(|err| anyhow!("{err}"))?;
        if child.items.is_empty() {
            remove_names.push(item_mod.ident.to_string());
            delete_files.push(module_path);
        }
    }

    if remove_names.is_empty() {
        eprintln!("no empty external modules found");
        return Ok(());
    }

    parsed.items.retain(|item| {
        !matches!(
            item,
            Item::Mod(item_mod)
                if item_mod.content.is_none()
                    && remove_names.iter().any(|name| name == &item_mod.ident.to_string())
        )
    });

    let mut refactor = Refactor::new();
    refactor.update(root_file.clone(), before, render_file(&parsed));
    for path in delete_files {
        let before = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        refactor.delete(path, before);
    }
    refactor.print_diff();
    if cli.apply {
        let len = refactor.len();
        refactor.apply().map_err(|err| anyhow!("{err}"))?;
        eprintln!("applied {len} file change(s)");
    } else {
        eprintln!("(dry-run; pass --apply to write)");
    }
    Ok(())
}

fn module_file(root_dir: &Path, item_mod: &ItemMod) -> Option<PathBuf> {
    let name = item_mod.ident.to_string();
    let flat = root_dir.join(format!("{name}.rs"));
    if flat.exists() {
        return Some(flat);
    }
    let nested = root_dir.join(name).join("mod.rs");
    nested.exists().then_some(nested)
}
