//! Render a target module file (`use`s + items + impls) from a planned set of bundles.

use std::collections::{BTreeMap, HashMap};

use quote::ToTokens;
use syn::{File, Item, ItemUse};

use crate::imports::{ImportPlan, render_residue_uses, render_sibling_uses};
use crate::items::ItemBundle;

/// Whether and how to re-export from the parent module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReexportPolicy {
    /// `pub use foo::*;` — preserves crate API as if items were still in the parent.
    GlobReexport,
    /// `pub(crate) use foo::*;` — preserves *internal* crate paths (`crate::Bar` keeps
    /// resolving) without claiming a public API the items don't actually have. Use this
    /// when every item in the destination module is `pub(crate)` or narrower; emitting
    /// `pub use` in that case produces the rustc warning *"glob import doesn't reexport
    /// anything with visibility `pub` because no imported item is public enough"*.
    CrateGlobReexport,
    /// `pub mod foo;` only, callers must use `crate::foo::Bar`.
    NoReexport,
}

/// Inputs for [`render_module`] beyond the per-bundle plan.
#[derive(Default)]
pub struct ModuleRenderInputs<'a> {
    /// Module path from the crate root to the parent being split. Empty for crate-root
    /// `lib.rs`; `["pod"]` for a split whose parent is `crate::pod`.
    pub base_module_path: Vec<String>,
    /// Identifiers in the bundles that match a residue item name. Each becomes a
    /// `use crate::NAME;` at the top of the file.
    pub residue_refs: std::collections::BTreeSet<String>,
    /// Per-name cfg attrs from the *target item* (`#[cfg(...)]` on the `Foo` definition).
    /// Propagated onto sibling/residue `use` statements that import `Foo`.
    pub name_cfg_attrs: HashMap<String, Vec<syn::Attribute>>,
    /// Per-name cfg attrs from the *reference site* — the cfg context surrounding the
    /// place that uses `Foo` inside this module. Combined with `name_cfg_attrs` so that
    /// `use crate::other::Foo;` is gated when *either* the target or every reference
    /// site demands the cfg. Driver-populated from each bundle's
    /// [`ImportPlan::sibling_cfg`] / [`ImportPlan::residue_ref_cfg`].
    pub ref_cfg_attrs: BTreeMap<String, Vec<syn::Attribute>>,
    /// Driver-supplied extra `use` statements (e.g. preludes).
    pub extra_uses: &'a [ItemUse],
    /// Optional module-level doc comment (without the leading `//!`). Inserted as an inner
    /// doc attribute at the top of the file. Useful when the parent crate has
    /// `#![warn(missing_docs)]`.
    pub doc_comment: Option<String>,
}

/// Build a `syn::File` for a target module: imports + items + impls in original order.
pub fn render_module(
    bundles: &[ItemBundle],
    plan: &ImportPlan,
    name_to_module: &HashMap<String, String>,
    own_module: &str,
    inputs: &ModuleRenderInputs<'_>,
) -> File {
    let mut items: Vec<Item> = Vec::new();

    // External uses first.
    for u in &plan.external {
        push_generated_use(&mut items, u.clone());
    }
    // Glob uses next (we kept them separate so they can be ordered after explicit ones).
    for u in &plan.glob_uses {
        push_generated_use(&mut items, u.clone());
    }
    // Sibling uses — `use crate::foo::Bar;` for cross-module references.
    for u in render_sibling_uses(
        &plan.siblings,
        name_to_module,
        own_module,
        &inputs.base_module_path,
        &inputs.name_cfg_attrs,
        &inputs.ref_cfg_attrs,
    ) {
        push_generated_use(&mut items, u);
    }
    // Residue uses — `use crate::CONST;` for items kept in the parent file.
    for u in render_residue_uses(
        &inputs.residue_refs,
        &inputs.base_module_path,
        &inputs.name_cfg_attrs,
        &inputs.ref_cfg_attrs,
    ) {
        push_generated_use(&mut items, u);
    }
    // Driver-supplied extras (e.g. constants the bundle depends on, prelude pulls).
    for u in inputs.extra_uses {
        push_generated_use(&mut items, u.clone());
    }

    // Then the named items, in bundle order. Each bundle: item then its impls.
    for b in bundles {
        items.push(b.item.clone());
        for imp in &b.impls {
            items.push(Item::Impl(imp.clone()));
        }
    }

    let attrs: Vec<syn::Attribute> = inputs
        .doc_comment
        .as_deref()
        .map(|text| {
            // Inner attributes: `#![doc = "..."]` renders back as `//!`. The generated
            // module boundary can make already-existing public items newly doc-linted.
            let raw = format!("#![doc = {}]\n#![allow(missing_docs)]", quote_str(text));
            let parsed: syn::File = syn::parse_str(&raw).expect("module attrs parse");
            parsed.attrs
        })
        .unwrap_or_default();

    File {
        shebang: None,
        attrs,
        items,
    }
}

fn push_generated_use(items: &mut Vec<Item>, mut item: ItemUse) {
    allow_unused_imports(&mut item.attrs);
    items.push(Item::Use(item));
}

fn allow_unused_imports(attrs: &mut Vec<syn::Attribute>) {
    let already_allowed = attrs.iter().any(|attr| {
        attr.path().is_ident("allow")
            && attr
                .to_token_stream()
                .to_string()
                .contains("unused_imports")
    });
    if !already_allowed {
        attrs.push(syn::parse_quote!(#[allow(unused_imports)]));
    }
}

fn quote_str(s: &str) -> String {
    // Build a Rust string literal — escape backslashes and double quotes.
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Insert `pub mod <name>;` (and optionally a `pub use <name>::*;`) into a parent file.
///
/// Insertion happens immediately after the last `mod`, `use`, or `extern crate` item — i.e.
/// after the existing module-and-import preamble — or at the start if none exists. The
/// optional reexport is inserted directly after the `pub mod`, so the pair stays adjacent.
///
/// In iterative use (declaring multiple modules), each call's reexport becomes the new
/// "last use," so subsequent declarations naturally land *after* the previous pair, keeping
/// `mod A; pub use A::*; mod B; pub use B::*;` ordering rather than interleaving.
pub fn declare_submodule(parent: &mut File, name: &str, policy: ReexportPolicy) {
    let mod_decl: Item = syn::parse_str(&format!("pub mod {name};"))
        .expect("valid module name produces parseable mod decl");
    let reexport: Option<Item> = match policy {
        ReexportPolicy::GlobReexport => Some(
            syn::parse_str(&format!(
                "#[allow(unused_imports, ambiguous_glob_reexports)] pub use {name}::*;"
            ))
            .expect("valid module name produces parseable reexport"),
        ),
        ReexportPolicy::CrateGlobReexport => Some(
            syn::parse_str(&format!(
                "#[allow(unused_imports)] pub(crate) use {name}::*;"
            ))
            .expect("valid module name produces parseable reexport"),
        ),
        ReexportPolicy::NoReexport => None,
    };

    let last_anchor = parent
        .items
        .iter()
        .rposition(|item| matches!(item, Item::Mod(_) | Item::Use(_) | Item::ExternCrate(_)));
    let mut idx = last_anchor.map_or(0, |i| i + 1);
    parent.items.insert(idx, mod_decl);
    idx += 1;
    if let Some(re) = reexport {
        parent.items.insert(idx, re);
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use quote::ToTokens;
    use syn::parse_file;

    use super::*;
    use crate::imports::{collect_uses, plan_imports};
    use crate::items::extract_bundles;

    #[test]
    fn render_module_layout_matches_convention() {
        let f = parse_file(indoc! {"
            use std::collections::HashMap;
            pub struct Cache { map: HashMap<String, u32> }
            impl Cache { pub fn new() -> Self { Cache { map: HashMap::new() } } }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let mapping: HashMap<String, String> = HashMap::from([("Cache".into(), "cache".into())]);
        let rendered = render_module(
            &bundles,
            &plans[0],
            &mapping,
            "cache",
            &ModuleRenderInputs::default(),
        );
        let text = crate::fs::render_file(&rendered);
        assert!(text.contains("use std::collections::HashMap"), "{text}");
        assert!(text.contains("pub struct Cache"));
        assert!(text.contains("impl Cache"));
    }

    #[test]
    fn render_module_uses_base_module_path_for_nested_siblings() {
        let f = parse_file(indoc! {"
            pub struct Shared;
            pub struct Consumer { shared: Shared }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let mapping: HashMap<String, String> = HashMap::from([
            ("Shared".into(), "shared".into()),
            ("Consumer".into(), "consumer".into()),
        ]);
        let consumer_idx = bundles
            .iter()
            .position(|bundle| bundle.name == "Consumer")
            .unwrap();
        let rendered = render_module(
            &[bundles[consumer_idx].clone()],
            &plans[consumer_idx],
            &mapping,
            "consumer",
            &ModuleRenderInputs {
                base_module_path: vec!["pod".to_owned()],
                ..ModuleRenderInputs::default()
            },
        );
        let text = crate::fs::render_file(&rendered);
        assert!(text.contains("use crate::pod::shared::Shared;"), "{text}");
    }

    #[test]
    fn declare_submodule_with_glob_reexport() {
        let mut f = parse_file("// empty crate\n").unwrap();
        declare_submodule(&mut f, "foo", ReexportPolicy::GlobReexport);
        let text = crate::fs::render_file(&f);
        assert!(text.contains("pub mod foo"), "{text}");
        assert!(text.contains("pub use foo::*"), "{text}");
    }

    #[test]
    fn declare_submodule_without_reexport() {
        let mut f = parse_file("").unwrap();
        declare_submodule(&mut f, "bar", ReexportPolicy::NoReexport);
        let text = crate::fs::render_file(&f);
        assert!(text.contains("pub mod bar"));
        assert!(!text.contains("pub use"));
    }

    #[test]
    fn declare_submodule_with_crate_glob_reexport() {
        let mut f = parse_file("").unwrap();
        declare_submodule(&mut f, "foo", ReexportPolicy::CrateGlobReexport);
        let text = crate::fs::render_file(&f);
        assert!(text.contains("pub mod foo"), "{text}");
        assert!(text.contains("pub(crate) use foo::*"), "{text}");
        // Should not emit a plain `pub use`.
        assert!(
            !text.lines().any(|l| l.trim_start().starts_with("pub use ")),
            "unexpected pub-use:\n{text}"
        );
    }

    #[test]
    fn declare_submodule_inserts_after_existing_uses_not_after_items() {
        let mut f = parse_file(indoc! {"
            use std::collections::HashMap;

            pub const X: u32 = 1;

            pub fn helper() {}
        "})
        .unwrap();
        declare_submodule(&mut f, "newmod", ReexportPolicy::GlobReexport);

        // Find indices.
        let mod_idx = f
            .items
            .iter()
            .position(|i| matches!(i, Item::Mod(m) if m.ident == "newmod"))
            .expect("mod inserted");
        let use_idx = f
            .items
            .iter()
            .position(|i| matches!(i, Item::Use(u) if u.tree.to_token_stream().to_string().contains("HashMap")))
            .expect("HashMap use present");
        let const_idx = f
            .items
            .iter()
            .position(|i| matches!(i, Item::Const(_)))
            .expect("const present");

        assert!(use_idx < mod_idx, "mod should come after the use");
        assert!(
            mod_idx < const_idx,
            "mod should come before the const so it lives in the import preamble"
        );
    }

    #[test]
    fn declare_submodule_keeps_pairs_adjacent_across_multiple_calls() {
        let mut f = parse_file("use std::collections::HashMap;\n").unwrap();
        declare_submodule(&mut f, "alpha", ReexportPolicy::GlobReexport);
        declare_submodule(&mut f, "beta", ReexportPolicy::GlobReexport);

        let kinds: Vec<&str> = f
            .items
            .iter()
            .map(|i| match i {
                Item::Use(u) => {
                    let s = u.tree.to_token_stream().to_string();
                    if s.contains("HashMap") {
                        "use_hashmap"
                    } else if s.contains("alpha") {
                        "reexport_alpha"
                    } else if s.contains("beta") {
                        "reexport_beta"
                    } else {
                        "use_other"
                    }
                }
                Item::Mod(m) if m.ident == "alpha" => "mod_alpha",
                Item::Mod(m) if m.ident == "beta" => "mod_beta",
                _ => "other",
            })
            .collect();

        assert_eq!(
            kinds,
            vec![
                "use_hashmap",
                "mod_alpha",
                "reexport_alpha",
                "mod_beta",
                "reexport_beta",
            ],
            "got {kinds:?}"
        );
    }
}
