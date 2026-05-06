//! Print a single-file inventory: name → kind → line number, plus impl counts.
//!
//! Usage: `cargo run -p rs-refactor-kit --example inventory -- <path/to/file.rs>`

use std::collections::HashMap;
use std::path::PathBuf;

use rs_refactor_kit::fs::parse_file;
use rs_refactor_kit::items::{ItemKind, collect_top_level, impl_owner_name};
use syn::Item;

fn main() -> anyhow::Result<()> {
    let path: PathBuf = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: inventory <file.rs>"))?
        .into();
    let file = parse_file(&path).map_err(|e| anyhow::anyhow!("{e}"))?;
    let items = collect_top_level(&file);

    // Count impls per owner.
    let mut impl_counts: HashMap<String, usize> = HashMap::new();
    for item in &file.items {
        if let Item::Impl(im) = item
            && let Some(owner) = impl_owner_name(im)
        {
            *impl_counts.entry(owner).or_insert(0) += 1;
        }
    }

    println!("# inventory of {}", path.display());
    println!("# {} top-level named items", items.len());
    println!();
    for t in &items {
        let kind = match t.kind {
            ItemKind::Struct => "struct",
            ItemKind::Enum => "enum",
            ItemKind::Trait => "trait",
            ItemKind::TraitAlias => "trait-alias",
            ItemKind::Fn => "fn",
            ItemKind::Const => "const",
            ItemKind::Static => "static",
            ItemKind::TypeAlias => "type",
            ItemKind::Mod => "mod",
            ItemKind::Union => "union",
            ItemKind::Macro => "macro",
            ItemKind::UseOrExtern => "use",
        };
        let impls = impl_counts.get(&t.name).copied().unwrap_or(0);
        let impl_tag = if impls > 0 {
            format!(" [{impls} impl{s}]", s = if impls == 1 { "" } else { "s" })
        } else {
            String::new()
        };
        println!("{:>14}  {}{}", kind, t.name, impl_tag);
    }
    Ok(())
}
