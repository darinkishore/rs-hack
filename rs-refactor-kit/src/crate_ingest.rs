//! Crate-source ingest for workspace-scale refactors.
//!
//! This module follows external `mod foo;` declarations from a crate root into
//! sibling `foo.rs` / `foo/mod.rs` files and returns one flattened `syn::File`
//! for item-table construction. It intentionally preserves item syntax rather
//! than trying to resolve names semantically.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use syn::{Attribute, Item, ItemMod, LitStr, Meta};

use crate::fs::parse_file;
use crate::items::item_name;

/// A flattened crate source plus source-module ownership metadata.
#[derive(Debug, Clone)]
pub struct IngestedCrate {
    /// Flattened root and external-module items.
    pub file: syn::File,
    /// Named item to source module paths. Root-level items have an empty path.
    pub item_modules: BTreeMap<String, BTreeSet<Vec<String>>>,
}

/// Ingest a crate root and its external module files into one flattened source.
pub fn ingest_crate(lib_path: &Path) -> anyhow::Result<IngestedCrate> {
    let root_file = parse_file(lib_path).map_err(|e| anyhow!("{e}"))?;
    let mut items = Vec::new();
    let mut seen = HashSet::<PathBuf>::new();
    let mut item_modules = BTreeMap::<String, BTreeSet<Vec<String>>>::new();
    let base_dir = lib_path
        .parent()
        .ok_or_else(|| anyhow!("source lib path has no parent: {}", lib_path.display()))?;
    append_ingested_items(
        &root_file.items,
        base_dir,
        &[],
        &mut seen,
        &mut item_modules,
        &mut items,
    )?;
    Ok(IngestedCrate {
        file: syn::File {
            shebang: root_file.shebang,
            attrs: root_file.attrs,
            items,
        },
        item_modules,
    })
}

fn append_ingested_items(
    source_items: &[Item],
    module_search_dir: &Path,
    module_path: &[String],
    seen: &mut HashSet<PathBuf>,
    item_modules: &mut BTreeMap<String, BTreeSet<Vec<String>>>,
    out: &mut Vec<Item>,
) -> anyhow::Result<()> {
    for item in source_items {
        if let Item::Mod(module) = item
            && module.content.is_none()
            && let Some(path) = resolve_external_module_file(module_search_dir, module)?
        {
            let canonical = path
                .canonicalize()
                .with_context(|| format!("canonicalizing module file {}", path.display()))?;
            if !seen.insert(canonical.clone()) {
                continue;
            }
            let module_file = parse_file(&canonical).map_err(|e| anyhow!("{e}"))?;
            let nested_search_dir = nested_module_search_dir(&canonical);
            let mut nested_module_path = module_path.to_vec();
            nested_module_path.push(module.ident.to_string());
            append_ingested_items(
                &module_file.items,
                &nested_search_dir,
                &nested_module_path,
                seen,
                item_modules,
                out,
            )?;
            continue;
        }
        if let Some((name, _)) = item_name(item) {
            item_modules
                .entry(name)
                .or_default()
                .insert(module_path.to_vec());
        }
        out.push(item.clone());
    }
    Ok(())
}

fn resolve_external_module_file(
    module_search_dir: &Path,
    module: &ItemMod,
) -> anyhow::Result<Option<PathBuf>> {
    if module.content.is_some() {
        return Ok(None);
    }
    if let Some(path_attr) = path_attr_value(&module.attrs)? {
        let path = module_search_dir.join(path_attr.value());
        if path.exists() {
            return Ok(Some(path));
        }
        bail!(
            "module `{}` uses #[path = {:?}] but {} does not exist",
            module.ident,
            path_attr.value(),
            path.display()
        );
    }

    let ident = module.ident.to_string();
    let flat = module_search_dir.join(format!("{ident}.rs"));
    if flat.exists() {
        return Ok(Some(flat));
    }
    let nested = module_search_dir.join(&ident).join("mod.rs");
    if nested.exists() {
        return Ok(Some(nested));
    }
    bail!(
        "module `{}` declared without inline body, but neither {} nor {} exists",
        module.ident,
        flat.display(),
        nested.display()
    );
}

fn nested_module_search_dir(module_file: &Path) -> PathBuf {
    if module_file.file_name().and_then(|name| name.to_str()) == Some("mod.rs") {
        module_file
            .parent()
            .expect("mod.rs module file has parent")
            .to_path_buf()
    } else {
        module_file.with_extension("")
    }
}

fn path_attr_value(attrs: &[Attribute]) -> anyhow::Result<Option<LitStr>> {
    for attr in attrs {
        if !attr.path().is_ident("path") {
            continue;
        }
        let Meta::NameValue(name_value) = &attr.meta else {
            bail!("expected #[path = \"...\"] attribute");
        };
        let syn::Expr::Lit(expr_lit) = &name_value.value else {
            bail!("expected string literal in #[path = \"...\"] attribute");
        };
        let syn::Lit::Str(lit) = &expr_lit.lit else {
            bail!("expected string literal in #[path = \"...\"] attribute");
        };
        return Ok(Some(lit.clone()));
    }
    Ok(None)
}
