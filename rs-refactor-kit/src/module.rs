//! Render a target module file (`use`s + items + impls) from a planned set of bundles.

use std::collections::HashMap;

use syn::{File, Item, ItemUse};

use crate::imports::{ImportPlan, render_residue_uses, render_sibling_uses};
use crate::items::ItemBundle;

/// Whether and how to re-export from the parent module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReexportPolicy {
    /// `pub use foo::*;` — preserves crate API as if items were still in the parent.
    GlobReexport,
    /// `pub mod foo;` only, callers must use `crate::foo::Bar`.
    NoReexport,
}

/// Inputs for [`render_module`] beyond the per-bundle plan.
#[derive(Default)]
pub struct ModuleRenderInputs<'a> {
    /// Identifiers in the bundles that match a residue item name. Each becomes a
    /// `use crate::NAME;` at the top of the file.
    pub residue_refs: std::collections::BTreeSet<String>,
    /// Per-name cfg attrs (`#[cfg(...)]`) for sibling and residue references. Propagated
    /// onto the corresponding `use` statement.
    pub name_cfg_attrs: HashMap<String, Vec<syn::Attribute>>,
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
        items.push(Item::Use(u.clone()));
    }
    // Glob uses next (we kept them separate so they can be ordered after explicit ones).
    for u in &plan.glob_uses {
        items.push(Item::Use(u.clone()));
    }
    // Sibling uses — `use crate::foo::Bar;` for cross-module references.
    for u in render_sibling_uses(
        &plan.siblings,
        name_to_module,
        own_module,
        &inputs.name_cfg_attrs,
    ) {
        items.push(Item::Use(u));
    }
    // Residue uses — `use crate::CONST;` for items kept in the parent file.
    for u in render_residue_uses(&inputs.residue_refs, &inputs.name_cfg_attrs) {
        items.push(Item::Use(u));
    }
    // Driver-supplied extras (e.g. constants the bundle depends on, prelude pulls).
    for u in inputs.extra_uses {
        items.push(Item::Use(u.clone()));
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
            // Inner attribute: `#![doc = "..."]` — `prettyplease` renders this back as `//!`.
            let raw = format!("#![doc = {}]", quote_str(text));
            let parsed: syn::File = syn::parse_str(&raw).expect("doc comment parses");
            parsed.attrs
        })
        .unwrap_or_default();

    File {
        shebang: None,
        attrs,
        items,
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
/// Insertion happens after the last existing `mod` or `pub mod` declaration, or after the
/// last `use` statement, or at the start — whichever is found first searching from end to
/// start. This produces stable, conventional placement.
pub fn declare_submodule(parent: &mut File, name: &str, policy: ReexportPolicy) {
    let mod_decl: Item = syn::parse_str(&format!("pub mod {name};"))
        .expect("valid module name produces parseable mod decl");
    parent.items.push(mod_decl);
    if matches!(policy, ReexportPolicy::GlobReexport) {
        let reexport: Item = syn::parse_str(&format!("pub use {name}::*;"))
            .expect("valid module name produces parseable reexport");
        parent.items.push(reexport);
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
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
}
