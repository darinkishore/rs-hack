//! Cross-module visibility analysis and bumps.
//!
//! When a private (default-vis) top-level item is moved out of `lib.rs` into a sibling
//! module, but is still referenced from elsewhere in the crate, it needs at least
//! `pub(crate)` visibility to keep compiling. This module decides which items need a bump.
//!
//! The analysis is **name-based and heuristic** — it does not do real name resolution.
//! Identifier collisions (e.g. a local `Result` shadowing `std::result::Result`) would
//! produce false positives, which result in over-bumped visibility but never broken code.

use std::collections::{HashMap, HashSet};

use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use syn::{Item, Visibility};

use crate::items::ItemBundle;

/// What the analyzer decided for a given moved item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisVerdict {
    /// No external references found — leave visibility as-is.
    KeepPrivate,
    /// Referenced from another module in this crate — bump to at least `pub(crate)`.
    BumpToPubCrate,
    /// Already `pub`, `pub(crate)`, or wider — leave alone.
    AlreadyPub,
}

/// Read the visibility token off a top-level [`syn::Item`].
pub const fn item_visibility(item: &Item) -> Option<&Visibility> {
    match item {
        Item::Struct(s) => Some(&s.vis),
        Item::Enum(e) => Some(&e.vis),
        Item::Trait(t) => Some(&t.vis),
        Item::TraitAlias(t) => Some(&t.vis),
        Item::Fn(f) => Some(&f.vis),
        Item::Const(c) => Some(&c.vis),
        Item::Static(s) => Some(&s.vis),
        Item::Type(t) => Some(&t.vis),
        Item::Mod(m) => Some(&m.vis),
        Item::Union(u) => Some(&u.vis),
        Item::Use(u) => Some(&u.vis),
        Item::ExternCrate(c) => Some(&c.vis),
        _ => None,
    }
}

const fn item_visibility_mut(item: &mut Item) -> Option<&mut Visibility> {
    match item {
        Item::Struct(s) => Some(&mut s.vis),
        Item::Enum(e) => Some(&mut e.vis),
        Item::Trait(t) => Some(&mut t.vis),
        Item::TraitAlias(t) => Some(&mut t.vis),
        Item::Fn(f) => Some(&mut f.vis),
        Item::Const(c) => Some(&mut c.vis),
        Item::Static(s) => Some(&mut s.vis),
        Item::Type(t) => Some(&mut t.vis),
        Item::Mod(m) => Some(&mut m.vis),
        Item::Union(u) => Some(&mut u.vis),
        Item::Use(u) => Some(&mut u.vis),
        Item::ExternCrate(c) => Some(&mut c.vis),
        _ => None,
    }
}

/// `true` if the visibility is already at least `pub(crate)` or wider.
fn is_at_least_pub_crate(v: &Visibility) -> bool {
    match v {
        Visibility::Public(_) => true,
        Visibility::Restricted(r) => {
            // `pub(crate)` or `pub(in crate::...)` etc. We accept anything restricted to
            // `crate` or wider as "good enough".
            let path_segments: Vec<String> = r
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            matches!(path_segments.first().map(String::as_str), Some("crate"))
        }
        Visibility::Inherited => false,
    }
}

/// Items from the source file that aren't being moved (residue), addressable by name.
///
/// The driver supplies this so the analyzer can:
/// - bump residue items that bundles reference (so bundles can write `use crate::NAME`),
/// - and bump bundle items that residue references (so residue can keep calling them).
///
/// Each entry is `(name, tokens)` where `tokens` is the item's full token stream.
pub type ResidueItems<'a> = &'a [(String, proc_macro2::TokenStream)];

/// Decide a verdict per bundle by scanning the other bundles for references to its name.
///
/// The scope is just the items in the refactor. `name_to_module` maps every bundle name to
/// its target module so the analyzer can tell intra-module references (don't bump — siblings
/// in the same module can see each other's private items) from cross-module ones (bump).
///
/// If `name_to_module` is `None`, every bundle is treated as living in its own module — the
/// most conservative reading. Pass `Some(_)` whenever module assignments are known.
///
/// `residue` is the list of `(name, tokens)` for items left in the parent file. References
/// from residue tokens to a bundle name count as cross-module (the residue lives in a
/// distinct module — the parent file). Pass an empty slice when not relevant.
pub fn analyze_visibility(
    bundles: &[ItemBundle],
    name_to_module: Option<&HashMap<String, String>>,
    residue: ResidueItems<'_>,
) -> HashMap<String, VisVerdict> {
    // For every bundle, the set of identifiers it references in its body.
    let refs_per_bundle: Vec<(String, HashSet<String>)> = bundles
        .iter()
        .map(|b| (b.name.clone(), bundle_referenced_idents(b)))
        .collect();

    // Residue tokens, parallel to refs_per_bundle. Residue's effective module is "" — the
    // parent file is treated as its own module distinct from any bundle target.
    let residue_refs: Vec<HashSet<String>> = residue
        .iter()
        .map(|(_, ts)| {
            let mut set = HashSet::new();
            collect_idents(ts.clone(), &mut set);
            set
        })
        .collect();
    let mut out = HashMap::new();
    for b in bundles {
        let cur_vis = item_visibility(&b.item);
        if let Some(v) = cur_vis
            && is_at_least_pub_crate(v)
        {
            out.insert(b.name.clone(), VisVerdict::AlreadyPub);
            continue;
        }
        let own_module: &str = name_to_module
            .and_then(|m| m.get(b.name.as_str()).map(String::as_str))
            .unwrap_or(b.name.as_str());
        let referenced_from_other_bundle = refs_per_bundle.iter().any(|(other_name, refs)| {
            if other_name == &b.name {
                return false;
            }
            let other_module: &str = name_to_module
                .and_then(|m| m.get(other_name.as_str()).map(String::as_str))
                .unwrap_or(other_name.as_str());
            other_module != own_module && refs.contains(b.name.as_str())
        });
        let referenced_from_residue = residue_refs
            .iter()
            .any(|refs| refs.contains(b.name.as_str()));
        out.insert(
            b.name.clone(),
            if referenced_from_other_bundle || referenced_from_residue {
                VisVerdict::BumpToPubCrate
            } else {
                VisVerdict::KeepPrivate
            },
        );
    }
    // Verdicts for residue items: bump if any bundle's body references them by name.
    for (rname, _) in residue {
        let referenced_by_bundle = refs_per_bundle
            .iter()
            .any(|(_, refs)| refs.contains(rname.as_str()));
        out.insert(
            rname.clone(),
            if referenced_by_bundle {
                VisVerdict::BumpToPubCrate
            } else {
                VisVerdict::KeepPrivate
            },
        );
    }
    out
}

/// All identifiers used in a bundle (item + every impl block).
///
/// Walks the full token stream so identifiers inside attribute macros (`#[derive(...)]`)
/// and helper attributes (`#[error("...")]`) are caught.
fn bundle_referenced_idents(b: &ItemBundle) -> HashSet<String> {
    let mut all = HashSet::new();
    collect_idents(b.item.to_token_stream(), &mut all);
    for imp in &b.impls {
        collect_idents(imp.to_token_stream(), &mut all);
    }
    all
}

fn collect_idents(tokens: TokenStream, out: &mut HashSet<String>) {
    for tt in tokens {
        match tt {
            TokenTree::Ident(i) => {
                out.insert(i.to_string());
            }
            TokenTree::Group(g) => collect_idents(g.stream(), out),
            TokenTree::Literal(lit) => {
                let s = lit.to_string();
                if s.starts_with('"') {
                    crate::imports::extract_format_idents_for_visibility(&s, out);
                }
            }
            TokenTree::Punct(_) => {}
        }
    }
}

/// Apply verdicts to bundles in-place: bump visibility on any item with `BumpToPubCrate`.
pub fn apply_visibility_bumps(bundles: &mut [ItemBundle], verdicts: &HashMap<String, VisVerdict>) {
    let pub_crate: Visibility =
        syn::parse_str("pub(crate)").expect("pub(crate) is a valid visibility");
    for b in bundles {
        let Some(verdict) = verdicts.get(&b.name) else {
            continue;
        };
        if !matches!(verdict, VisVerdict::BumpToPubCrate) {
            continue;
        }
        if let Some(v) = item_visibility_mut(&mut b.item)
            && matches!(v, Visibility::Inherited)
        {
            *v = pub_crate.clone();
        }
    }
}

/// Apply verdicts to residue items in-place. Same logic as bundles, but operating on
/// `Vec<Item>` since residue isn't bundled.
pub fn apply_visibility_bumps_to_residue(
    residue: &mut [Item],
    verdicts: &HashMap<String, VisVerdict>,
) {
    let pub_crate: Visibility =
        syn::parse_str("pub(crate)").expect("pub(crate) is a valid visibility");
    for item in residue {
        let Some((name, _)) = crate::items::item_name(item) else {
            continue;
        };
        let Some(verdict) = verdicts.get(&name) else {
            continue;
        };
        if !matches!(verdict, VisVerdict::BumpToPubCrate) {
            continue;
        }
        if let Some(v) = item_visibility_mut(item)
            && matches!(v, Visibility::Inherited)
        {
            *v = pub_crate.clone();
        }
    }
}

/// Extract `#[cfg(...)]` attributes from a list of attributes. Useful when propagating cfg
/// gating to a `use` statement that imports an item.
pub fn extract_cfg_attrs(attrs: &[syn::Attribute]) -> Vec<syn::Attribute> {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("cfg"))
        .cloned()
        .collect()
}

/// Read the cfg attrs off any [`syn::Item`] variant that carries `attrs`.
pub fn item_cfg_attrs(item: &Item) -> Vec<syn::Attribute> {
    let attrs: &[syn::Attribute] = match item {
        Item::Struct(s) => &s.attrs,
        Item::Enum(e) => &e.attrs,
        Item::Trait(t) => &t.attrs,
        Item::TraitAlias(t) => &t.attrs,
        Item::Fn(f) => &f.attrs,
        Item::Const(c) => &c.attrs,
        Item::Static(s) => &s.attrs,
        Item::Type(t) => &t.attrs,
        Item::Mod(m) => &m.attrs,
        Item::Union(u) => &u.attrs,
        Item::Use(u) => &u.attrs,
        Item::ExternCrate(c) => &c.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(m) => &m.attrs,
        Item::ForeignMod(f) => &f.attrs,
        _ => return Vec::new(),
    };
    extract_cfg_attrs(attrs)
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use syn::parse_file;

    use super::*;
    use crate::items::extract_bundles;

    #[test]
    fn private_helper_called_externally_gets_bumped() {
        let f = parse_file(indoc! {"
            fn helper() -> u32 { 42 }
            pub struct User;
            impl User { fn id(&self) -> u32 { helper() } }
        "})
        .unwrap();
        let (bundles, _) = extract_bundles(&f, None);
        let verdicts = analyze_visibility(&bundles, None, &[]);
        assert_eq!(verdicts.get("helper"), Some(&VisVerdict::BumpToPubCrate));
        assert_eq!(verdicts.get("User"), Some(&VisVerdict::AlreadyPub));
    }

    #[test]
    fn private_helper_used_only_inside_self_keeps_private() {
        let f = parse_file(indoc! {"
            fn helper() -> u32 { 42 }
            fn other() {} // doesn't reference helper
        "})
        .unwrap();
        let (bundles, _) = extract_bundles(&f, None);
        let verdicts = analyze_visibility(&bundles, None, &[]);
        assert_eq!(verdicts.get("helper"), Some(&VisVerdict::KeepPrivate));
    }

    #[test]
    fn already_pub_crate_recognized() {
        let f = parse_file(indoc! {"
            pub(crate) fn helper() {}
            pub struct User;
            impl User { fn id(&self) -> u32 { helper(); 0 } }
        "})
        .unwrap();
        let (bundles, _) = extract_bundles(&f, None);
        let verdicts = analyze_visibility(&bundles, None, &[]);
        assert_eq!(verdicts.get("helper"), Some(&VisVerdict::AlreadyPub));
    }

    #[test]
    fn apply_bumps_changes_inherited_to_pub_crate() {
        let f = parse_file(indoc! {"
            fn helper() {}
            pub struct User;
            impl User { fn x(&self) { helper() } }
        "})
        .unwrap();
        let (mut bundles, _) = extract_bundles(&f, None);
        let verdicts = analyze_visibility(&bundles, None, &[]);
        apply_visibility_bumps(&mut bundles, &verdicts);
        let helper = bundles.iter().find(|b| b.name == "helper").unwrap();
        let vis = item_visibility(&helper.item).unwrap();
        assert!(matches!(vis, Visibility::Restricted(_)));
        assert!(is_at_least_pub_crate(vis));
    }

    #[test]
    fn intra_module_reference_does_not_bump() {
        // helper and entry both go to module `utils` — helper should stay private.
        let f = parse_file(indoc! {"
            fn helper() -> u32 { 42 }
            pub fn entry() -> u32 { helper() }
        "})
        .unwrap();
        let (bundles, _) = extract_bundles(&f, None);
        let mapping: std::collections::HashMap<String, String> = std::collections::HashMap::from([
            ("helper".into(), "utils".into()),
            ("entry".into(), "utils".into()),
        ]);
        let verdicts = analyze_visibility(&bundles, Some(&mapping), &[]);
        assert_eq!(verdicts.get("helper"), Some(&VisVerdict::KeepPrivate));
    }

    #[test]
    fn cross_module_reference_does_bump() {
        let f = parse_file(indoc! {"
            fn helper() -> u32 { 42 }
            pub struct User;
            impl User { fn id(&self) -> u32 { helper() } }
        "})
        .unwrap();
        let (bundles, _) = extract_bundles(&f, None);
        let mapping: std::collections::HashMap<String, String> = std::collections::HashMap::from([
            ("helper".into(), "utils".into()),
            ("User".into(), "user".into()),
        ]);
        let verdicts = analyze_visibility(&bundles, Some(&mapping), &[]);
        assert_eq!(verdicts.get("helper"), Some(&VisVerdict::BumpToPubCrate));
    }

    #[test]
    fn pub_visibility_is_left_alone() {
        let f = parse_file(indoc! {"
            pub fn already_public() {}
            pub struct User;
            impl User { fn x(&self) { already_public() } }
        "})
        .unwrap();
        let (mut bundles, _) = extract_bundles(&f, None);
        let verdicts = analyze_visibility(&bundles, None, &[]);
        let pre = matches!(
            item_visibility(&bundles[0].item).unwrap(),
            Visibility::Public(_)
        );
        assert!(pre);
        apply_visibility_bumps(&mut bundles, &verdicts);
        let post = matches!(
            item_visibility(&bundles[0].item).unwrap(),
            Visibility::Public(_)
        );
        assert!(post);
    }
}
