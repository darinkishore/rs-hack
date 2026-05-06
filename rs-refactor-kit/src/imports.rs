//! Per-target-module `use` statement inference.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use syn::{File, Item, ItemImpl, ItemUse, UseTree};

use crate::items::ItemBundle;

/// All identifiers referenced inside a single bundle's body (item + impls).
///
/// This walks the **entire token stream** of each item, which captures identifiers inside
/// attribute macros (`#[derive(ThisError)]`), helper attributes (`#[error("...")]`), and
/// any other macro-input that the AST visitor wouldn't recurse into.
fn referenced_idents(bundle: &ItemBundle) -> HashSet<String> {
    let mut idents = HashSet::new();
    collect_idents_from_tokens(bundle.item.to_token_stream(), &mut idents);
    for imp in &bundle.impls {
        collect_idents_from_tokens(imp.to_token_stream(), &mut idents);
    }
    idents
}

fn collect_idents_from_tokens(tokens: TokenStream, out: &mut HashSet<String>) {
    for tt in tokens {
        match tt {
            TokenTree::Ident(i) => {
                out.insert(i.to_string());
            }
            TokenTree::Group(g) => collect_idents_from_tokens(g.stream(), out),
            TokenTree::Literal(lit) => {
                // Format strings like `format!("...{IDENT}...")` capture IDENT as a
                // variable, but at the AST level the string is opaque. Scan string-shaped
                // literals for `{ident}` interpolations and surface each as a reference.
                let s = lit.to_string();
                if s.starts_with('"') {
                    extract_format_idents(&s, out);
                }
            }
            TokenTree::Punct(_) => {}
        }
    }
}

/// Surface identifiers captured by format-string interpolation (`format!("{IDENT}")`).
///
/// Pub helper for callers that maintain their own ident-collector — the visibility module
/// internally, plus external drivers that walk token streams.
pub fn extract_format_idents_for_visibility(s: &str, out: &mut HashSet<String>) {
    extract_format_idents(s, out);
}

fn extract_format_idents(literal_with_quotes: &str, out: &mut HashSet<String>) {
    // Scan for `{` not immediately preceded by `{` (which would be the `{{` escape) and
    // followed by a valid identifier start. Stop at `}`, `:`, or whitespace.
    let bytes = literal_with_quotes.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            // Skip `{{`.
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                i += 2;
                continue;
            }
            // Skip past `{`.
            let start = i + 1;
            if start >= bytes.len() {
                break;
            }
            let first = bytes[start];
            if !(first.is_ascii_alphabetic() || first == b'_') {
                i += 1;
                continue;
            }
            let mut end = start + 1;
            while end < bytes.len() {
                let c = bytes[end];
                if c.is_ascii_alphanumeric() || c == b'_' {
                    end += 1;
                } else {
                    break;
                }
            }
            // Must be terminated by `}`, `:`, or `?` (rust format spec separators).
            if end < bytes.len()
                && matches!(bytes[end], b'}' | b':' | b'?')
                && let Ok(name) = std::str::from_utf8(&bytes[start..end])
            {
                out.insert(name.to_string());
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

/// Top-level identifiers defined by a `use` tree, with their bound name.
///
/// `use foo::bar::Baz;` → `{"Baz"}`
/// `use foo::bar::Baz as Q;` → `{"Q"}`
/// `use foo::{A, B as C};` → `{"A", "C"}`
/// `use foo::*;` → `{}` (no bound name; treat specially as a glob)
fn use_bound_names(tree: &UseTree) -> Vec<String> {
    fn walk(tree: &UseTree, out: &mut Vec<String>) {
        match tree {
            UseTree::Path(p) => walk(&p.tree, out),
            UseTree::Name(n) => out.push(n.ident.to_string()),
            UseTree::Rename(r) => out.push(r.rename.to_string()),
            UseTree::Group(g) => {
                for t in &g.items {
                    walk(t, out);
                }
            }
            UseTree::Glob(_) => { /* glob — no bound name */ }
        }
    }
    let mut out = Vec::new();
    walk(tree, &mut out);
    out
}

/// Whether a `use` tree contains any glob — these always travel along since we can't tell
/// what they bind.
fn use_contains_glob(tree: &UseTree) -> bool {
    fn walk(tree: &UseTree) -> bool {
        match tree {
            UseTree::Path(p) => walk(&p.tree),
            UseTree::Name(_) | UseTree::Rename(_) => false,
            UseTree::Group(g) => g.items.iter().any(walk),
            UseTree::Glob(_) => true,
        }
    }
    walk(tree)
}

/// Per-bundle import inference output.
///
/// `external` = `use` statements from the source file that should travel along (because the
/// bundle references something they bind).
///
/// `siblings` = names of *other* bundles in the same refactor that this bundle references —
/// the driver maps these to `use crate::other_module::Name;` based on the grouping.
#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub external: Vec<ItemUse>,
    pub siblings: BTreeSet<String>,
    pub glob_uses: Vec<ItemUse>,
}

/// For a set of bundles being moved into target modules, figure out per-bundle which existing
/// `use` statements travel with it and which sibling bundles it references.
///
/// `source_uses` should be all `Item::Use` items from the original file, in their original
/// order. `all_bundles` is every bundle in this refactor (used to detect sibling references).
pub fn plan_imports(
    bundles: &[ItemBundle],
    source_uses: &[ItemUse],
    all_bundles: &[ItemBundle],
) -> Vec<ImportPlan> {
    let bundle_names: HashSet<&str> = all_bundles.iter().map(|b| b.name.as_str()).collect();

    // Index source uses by every name they bind.
    let mut by_name: BTreeMap<String, Vec<&ItemUse>> = BTreeMap::new();
    let mut globs: Vec<&ItemUse> = Vec::new();
    for u in source_uses {
        if use_contains_glob(&u.tree) {
            globs.push(u);
            continue;
        }
        for name in use_bound_names(&u.tree) {
            by_name.entry(name).or_default().push(u);
        }
    }

    bundles
        .iter()
        .map(|b| {
            let refs = referenced_idents(b);
            let mut external_set: HashMap<*const ItemUse, ItemUse> = HashMap::new();
            let mut siblings = BTreeSet::new();
            for ident in &refs {
                if b.name == *ident {
                    continue; // self-reference
                }
                if bundle_names.contains(ident.as_str()) && ident != &b.name {
                    siblings.insert(ident.clone());
                    continue;
                }
                if let Some(uses) = by_name.get(ident) {
                    for u in uses {
                        external_set.insert(*u as *const ItemUse, (*u).clone());
                    }
                }
            }
            let mut external: Vec<ItemUse> = external_set.into_values().collect();
            // Stable order — match original source ordering.
            external.sort_by_key(|u| {
                source_uses
                    .iter()
                    .position(|src| std::ptr::eq(src as *const ItemUse, u as *const ItemUse))
                    .unwrap_or(usize::MAX)
            });
            // Glob uses always travel (we can't prove they're unused without name resolution,
            // and false-positive globs at worst trigger an unused-imports lint, not a bug).
            let glob_uses: Vec<ItemUse> = globs.iter().map(|u| (*u).clone()).collect();
            ImportPlan {
                external,
                siblings,
                glob_uses,
            }
        })
        .collect()
}

/// Render `use crate::<module>::<name>;` for each sibling reference, given a name → module
/// mapping.
///
/// `name_cfg_attrs` is a per-name lookup of `#[cfg(...)]` attributes that should be
/// propagated onto the `use` statement (so a `#[cfg(feature = "X")] fn foo` referenced from
/// another module produces a `#[cfg(feature = "X")] use crate::other::foo;`). Pass an empty
/// map when no cfg propagation is needed.
///
/// Sibling references that share a target module *and* share their cfg-attr set are
/// grouped: `use crate::foo::{A, B};`. References with differing cfgs each get their own
/// statement so the cfg attribution stays correct.
pub fn render_sibling_uses(
    siblings: &BTreeSet<String>,
    name_to_module: &HashMap<String, String>,
    own_module: &str,
    name_cfg_attrs: &HashMap<String, Vec<syn::Attribute>>,
) -> Vec<ItemUse> {
    use quote::ToTokens;

    let mut out = Vec::new();
    // Group by (target module, cfg-attr-fingerprint). Same cfg → single grouped use.
    let mut by_bucket: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for s in siblings {
        let Some(m) = name_to_module.get(s) else {
            continue;
        };
        if m == own_module {
            continue;
        }
        let cfg_fingerprint = name_cfg_attrs
            .get(s)
            .map(|attrs| {
                attrs
                    .iter()
                    .map(|a| a.to_token_stream().to_string())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .unwrap_or_default();
        by_bucket
            .entry((m.clone(), cfg_fingerprint))
            .or_default()
            .insert(s.clone());
    }
    for ((module, _fingerprint), names) in by_bucket {
        let names_vec: Vec<String> = names.iter().cloned().collect();
        let src = if names_vec.len() == 1 {
            format!("use crate::{module}::{};", names_vec[0])
        } else {
            format!(
                "use crate::{module}::{{{}}};",
                names_vec
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let mut parsed: ItemUse = match syn::parse_str(&src) {
            Ok(u) => u,
            Err(_) => continue,
        };
        // Find a representative sibling to copy cfg attrs from. (All names in this bucket
        // share the same cfg fingerprint by construction.)
        if let Some(first) = names_vec.first()
            && let Some(attrs) = name_cfg_attrs.get(first)
        {
            parsed.attrs.extend(attrs.iter().cloned());
        }
        out.push(parsed);
    }
    out
}

/// Render `use crate::<name>;` for each residue reference, propagating cfg attrs.
pub fn render_residue_uses(
    refs: &BTreeSet<String>,
    name_cfg_attrs: &HashMap<String, Vec<syn::Attribute>>,
) -> Vec<ItemUse> {
    let mut out = Vec::new();
    for r in refs {
        let src = format!("use crate::{r};");
        let mut parsed: ItemUse = match syn::parse_str(&src) {
            Ok(u) => u,
            Err(_) => continue,
        };
        if let Some(attrs) = name_cfg_attrs.get(r) {
            parsed.attrs.extend(attrs.iter().cloned());
        }
        out.push(parsed);
    }
    out
}

/// Used by the driver: pull every `Item::Use` out of a file, return them as a vec.
pub fn collect_uses(file: &File) -> Vec<ItemUse> {
    file.items
        .iter()
        .filter_map(|i| {
            if let Item::Use(u) = i {
                Some(u.clone())
            } else {
                None
            }
        })
        .collect()
}

/// Helper for use by [`crate::visibility`]: every identifier in a raw [`ItemImpl`]'s tokens.
pub fn impl_referenced_idents(imp: &ItemImpl) -> HashSet<String> {
    let mut idents = HashSet::new();
    collect_idents_from_tokens(imp.to_token_stream(), &mut idents);
    idents
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use syn::parse_file;

    use super::*;
    use crate::items::extract_bundles;

    #[test]
    fn use_bound_names_handles_grouped_renames_and_globs() {
        let u: ItemUse = syn::parse_str("use foo::{A, B as C, sub::*};").unwrap();
        let names = use_bound_names(&u.tree);
        assert_eq!(names, vec!["A", "C"]);
        assert!(use_contains_glob(&u.tree));
    }

    #[test]
    fn plan_imports_attaches_referenced_uses() {
        let f = parse_file(indoc! {"
            use std::collections::HashMap;
            use std::sync::Arc;

            pub struct Cache { map: HashMap<String, Arc<u8>> }
            impl Cache {
                pub fn new() -> Self { Cache { map: HashMap::new() } }
            }

            pub struct Other;
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let cache_plan = &plans[bundles.iter().position(|b| b.name == "Cache").unwrap()];
        let names: Vec<String> = cache_plan
            .external
            .iter()
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();
        assert!(names.contains(&"HashMap".to_string()), "{names:?}");
        assert!(names.contains(&"Arc".to_string()), "{names:?}");
    }

    #[test]
    fn plan_imports_detects_siblings() {
        let f = parse_file(indoc! {"
            pub struct Engine;
            pub struct Driver { engine: Engine }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let driver = &plans[bundles.iter().position(|b| b.name == "Driver").unwrap()];
        assert!(driver.siblings.contains("Engine"));
    }

    #[test]
    fn plan_imports_skips_self_reference() {
        let f = parse_file(indoc! {"
            pub struct Node { next: Option<Box<Node>> }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        assert!(plans[0].siblings.is_empty());
    }

    #[test]
    fn glob_uses_are_carried_along() {
        let f = parse_file(indoc! {"
            use crate::prelude::*;
            pub struct Foo;
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        assert_eq!(plans[0].glob_uses.len(), 1);
    }
}
