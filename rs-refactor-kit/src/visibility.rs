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
use syn::{Item, ItemImpl, Visibility};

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
        Visibility::Restricted(r) => is_exact_crate_restricted(r),
        Visibility::Inherited => false,
    }
}

fn is_exact_crate_restricted(r: &syn::VisRestricted) -> bool {
    r.path.segments.len() == 1
        && r.path
            .segments
            .first()
            .is_some_and(|segment| segment.ident == "crate")
}

const fn is_pub(v: &Visibility) -> bool {
    matches!(v, Visibility::Public(_))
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
            && !is_at_least_pub_crate(v)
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
            && !is_at_least_pub_crate(v)
        {
            *v = pub_crate.clone();
        }
    }
}

/// Iteratively bump item visibility for private type leaks.
///
/// Any `Inherited`-vis bundle or residue item whose name appears in a reachable type
/// position of a `pub`/`pub(crate)` item is bumped. This catches the
/// `private_in_public` (warned-only, not error) case: `pub(crate) field: T` where `T`
/// is otherwise private.
///
/// Reachable type positions:
/// * named or tuple struct fields whose own vis is ≥ `pub(crate)`,
/// * union fields whose own vis is ≥ `pub(crate)`,
/// * variants of an enum whose own vis is ≥ `pub(crate)` (variants inherit enum vis),
/// * function signatures (params + return type) when the fn vis is ≥ `pub(crate)`,
/// * `const`/`static`/`type` declarations whose vis is ≥ `pub(crate)`,
/// * inherent-impl method signatures when the method vis is ≥ `pub(crate)`.
///
/// Iterates to fixpoint so newly-bumped items can themselves expose further leaks.
/// Returns the list of bumped names. Like the rest of the kit, the analysis is name-based:
/// over-bumping is safe; missed bumps would surface as `private_interfaces` warnings.
pub fn fix_type_leaks(bundles: &mut [ItemBundle], residue: &mut [Item]) -> Vec<String> {
    let target: Visibility = syn::parse_str("pub(crate)").expect("pub(crate) is valid");
    fix_type_leaks_with_visibility(bundles, residue, &target, is_at_least_pub_crate)
}

/// Like [`fix_type_leaks`], but leaked names are promoted to full `pub`.
///
/// This is the cross-crate extraction variant: once a type appears in a public
/// field or signature, downstream crates need that type to be public too.
pub fn fix_type_leaks_to_pub(bundles: &mut [ItemBundle], residue: &mut [Item]) -> Vec<String> {
    let target: Visibility = syn::parse_str("pub").expect("pub is valid");
    fix_type_leaks_with_visibility(bundles, residue, &target, is_pub)
}

fn fix_type_leaks_with_visibility(
    bundles: &mut [ItemBundle],
    residue: &mut [Item],
    target_visibility: &Visibility,
    visibility_reaches: fn(&Visibility) -> bool,
) -> Vec<String> {
    let mut bumped = Vec::new();
    loop {
        let mut leaked: HashSet<String> = HashSet::new();
        for b in bundles.iter() {
            collect_leaks_from_item(&b.item, &mut leaked, visibility_reaches);
            for imp in &b.impls {
                collect_leaks_from_impl(imp, &mut leaked, visibility_reaches);
            }
        }
        for item in residue.iter() {
            collect_leaks_from_item(item, &mut leaked, visibility_reaches);
            if let Item::Impl(imp) = item {
                collect_leaks_from_impl(imp, &mut leaked, visibility_reaches);
            }
        }

        let mut changed = false;
        for b in bundles.iter_mut() {
            if !leaked.contains(b.name.as_str()) {
                continue;
            }
            if item_visibility(&b.item).is_some_and(|v| !visibility_reaches(v)) {
                if matches!(target_visibility, Visibility::Public(_)) {
                    allow_missing_docs_on_item(&mut b.item);
                    allow_private_interfaces_on_item(&mut b.item);
                }
                let Some(v) = item_visibility_mut(&mut b.item) else {
                    continue;
                };
                *v = target_visibility.clone();
                bumped.push(b.name.clone());
                changed = true;
            }
        }
        for item in residue.iter_mut() {
            let Some((name, _)) = crate::items::item_name(item) else {
                continue;
            };
            if !leaked.contains(name.as_str()) {
                continue;
            }
            if item_visibility(item).is_some_and(|v| !visibility_reaches(v)) {
                if matches!(target_visibility, Visibility::Public(_)) {
                    allow_missing_docs_on_item(item);
                    allow_private_interfaces_on_item(item);
                }
                let Some(v) = item_visibility_mut(item) else {
                    continue;
                };
                *v = target_visibility.clone();
                bumped.push(name);
                changed = true;
            }
        }

        if !changed {
            break;
        }
    }
    bumped
}

fn allow_missing_docs_on_item(item: &mut Item) {
    let Some(attrs) = item_attrs_mut(item) else {
        return;
    };
    let already_allowed = attrs.iter().any(|attr| {
        attr.path().is_ident("allow") && attr.to_token_stream().to_string().contains("missing_docs")
    });
    let has_docs = attrs.iter().any(|attr| attr.path().is_ident("doc"));
    if !already_allowed && !has_docs {
        attrs.push(syn::parse_quote!(#[allow(missing_docs)]));
    }
}

fn allow_private_interfaces_on_item(item: &mut Item) {
    let Some(attrs) = item_attrs_mut(item) else {
        return;
    };
    let already_allowed = attrs.iter().any(|attr| {
        attr.path().is_ident("allow")
            && attr
                .to_token_stream()
                .to_string()
                .contains("private_interfaces")
    });
    if !already_allowed {
        attrs.push(syn::parse_quote!(#[allow(private_interfaces)]));
    }
}

const fn item_attrs_mut(item: &mut Item) -> Option<&mut Vec<syn::Attribute>> {
    let attrs = match item {
        Item::Struct(item) => &mut item.attrs,
        Item::Enum(item) => &mut item.attrs,
        Item::Trait(item) => &mut item.attrs,
        Item::TraitAlias(item) => &mut item.attrs,
        Item::Fn(item) => &mut item.attrs,
        Item::Const(item) => &mut item.attrs,
        Item::Static(item) => &mut item.attrs,
        Item::Type(item) => &mut item.attrs,
        Item::Mod(item) => &mut item.attrs,
        Item::Union(item) => &mut item.attrs,
        _ => return None,
    };
    Some(attrs)
}

fn collect_leaks_from_item(
    item: &Item,
    out: &mut HashSet<String>,
    visibility_reaches: fn(&Visibility) -> bool,
) {
    let item_pub = item_visibility(item).is_some_and(visibility_reaches);
    match item {
        Item::Struct(s) => match &s.fields {
            syn::Fields::Named(named) => {
                for f in &named.named {
                    if visibility_reaches(&f.vis) {
                        walk_type_idents(f.ty.to_token_stream(), out);
                    }
                }
            }
            syn::Fields::Unnamed(unnamed) => {
                for f in &unnamed.unnamed {
                    if visibility_reaches(&f.vis) {
                        walk_type_idents(f.ty.to_token_stream(), out);
                    }
                }
            }
            syn::Fields::Unit => {}
        },
        Item::Enum(e) if item_pub => {
            for variant in &e.variants {
                for f in variant.fields.iter() {
                    walk_type_idents(f.ty.to_token_stream(), out);
                }
            }
        }
        Item::Union(u) => {
            for f in &u.fields.named {
                if visibility_reaches(&f.vis) {
                    walk_type_idents(f.ty.to_token_stream(), out);
                }
            }
        }
        Item::Fn(f) if item_pub => {
            collect_leaks_from_signature(&f.sig, out);
        }
        Item::Const(c) if item_pub => {
            walk_type_idents(c.ty.to_token_stream(), out);
        }
        Item::Static(s) if item_pub => {
            walk_type_idents(s.ty.to_token_stream(), out);
        }
        Item::Type(t) if item_pub => {
            collect_leaks_from_generics(&t.generics, out);
            walk_type_idents(t.ty.to_token_stream(), out);
        }
        Item::Use(u) if item_pub => collect_leaks_from_use_tree(&u.tree, out),
        Item::Trait(t) if item_pub => {
            collect_leaks_from_generics(&t.generics, out);
            for bound in &t.supertraits {
                walk_type_idents(bound.to_token_stream(), out);
            }
            for item in &t.items {
                match item {
                    syn::TraitItem::Fn(f) => collect_leaks_from_signature(&f.sig, out),
                    syn::TraitItem::Type(t) => {
                        collect_leaks_from_generics(&t.generics, out);
                        for bound in &t.bounds {
                            walk_type_idents(bound.to_token_stream(), out);
                        }
                    }
                    syn::TraitItem::Const(c) => walk_type_idents(c.ty.to_token_stream(), out),
                    _ => {}
                }
            }
        }
        Item::TraitAlias(t) if item_pub => {
            collect_leaks_from_generics(&t.generics, out);
            for bound in &t.bounds {
                walk_type_idents(bound.to_token_stream(), out);
            }
        }
        _ => {}
    }
    if item_pub {
        match item {
            Item::Struct(s) => collect_leaks_from_generics(&s.generics, out),
            Item::Enum(e) => collect_leaks_from_generics(&e.generics, out),
            Item::Union(u) => collect_leaks_from_generics(&u.generics, out),
            _ => {}
        }
    }
}

fn collect_leaks_from_impl(
    imp: &ItemImpl,
    out: &mut HashSet<String>,
    visibility_reaches: fn(&Visibility) -> bool,
) {
    // Trait impl methods inherit visibility from the trait — bumping won't help.
    if imp.trait_.is_some() {
        return;
    }
    for impl_item in &imp.items {
        if let syn::ImplItem::Fn(f) = impl_item
            && visibility_reaches(&f.vis)
        {
            collect_leaks_from_signature(&f.sig, out);
        }
    }
}

fn collect_leaks_from_signature(sig: &syn::Signature, out: &mut HashSet<String>) {
    collect_leaks_from_generics(&sig.generics, out);
    for arg in &sig.inputs {
        if let syn::FnArg::Typed(pt) = arg {
            walk_type_idents(pt.ty.to_token_stream(), out);
        }
    }
    if let syn::ReturnType::Type(_, ty) = &sig.output {
        walk_type_idents(ty.to_token_stream(), out);
    }
}

fn collect_leaks_from_generics(generics: &syn::Generics, out: &mut HashSet<String>) {
    for param in &generics.params {
        match param {
            syn::GenericParam::Type(param) => {
                for bound in &param.bounds {
                    walk_type_idents(bound.to_token_stream(), out);
                }
                if let Some(default) = &param.default {
                    walk_type_idents(default.to_token_stream(), out);
                }
            }
            syn::GenericParam::Const(param) => {
                walk_type_idents(param.ty.to_token_stream(), out);
                if let Some(default) = &param.default {
                    walk_type_idents(default.to_token_stream(), out);
                }
            }
            syn::GenericParam::Lifetime(param) => {
                for bound in &param.bounds {
                    walk_type_idents(bound.to_token_stream(), out);
                }
            }
        }
    }
    if let Some(where_clause) = &generics.where_clause {
        for predicate in &where_clause.predicates {
            walk_type_idents(predicate.to_token_stream(), out);
        }
    }
}

fn collect_leaks_from_use_tree(tree: &syn::UseTree, out: &mut HashSet<String>) {
    match tree {
        syn::UseTree::Path(path) => {
            out.insert(path.ident.to_string());
            collect_leaks_from_use_tree(&path.tree, out);
        }
        syn::UseTree::Name(name) => {
            out.insert(name.ident.to_string());
        }
        syn::UseTree::Rename(rename) => {
            out.insert(rename.ident.to_string());
        }
        syn::UseTree::Group(group) => {
            for tree in &group.items {
                collect_leaks_from_use_tree(tree, out);
            }
        }
        syn::UseTree::Glob(_) => {}
    }
}

fn walk_type_idents(ts: TokenStream, out: &mut HashSet<String>) {
    for tt in ts {
        match tt {
            TokenTree::Ident(i) => {
                out.insert(i.to_string());
            }
            TokenTree::Group(g) => walk_type_idents(g.stream(), out),
            _ => {}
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
    fn apply_bumps_widens_pub_super_to_pub_crate() {
        let f = parse_file(indoc! {"
            pub(super) fn helper() {}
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
    fn apply_bumps_widens_pub_in_crate_submodule_to_pub_crate() {
        let f = parse_file(indoc! {"
            pub(in crate::narrow) fn helper() {}
            pub struct User;
            impl User { fn x(&self) { helper() } }
        "})
        .unwrap();
        let (mut bundles, _) = extract_bundles(&f, None);
        let verdicts = analyze_visibility(&bundles, None, &[]);
        apply_visibility_bumps(&mut bundles, &verdicts);
        let helper = bundles.iter().find(|b| b.name == "helper").unwrap();
        let vis = item_visibility(&helper.item).unwrap();
        assert_eq!(vis.to_token_stream().to_string(), "pub (crate)");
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
    fn type_leak_through_pub_crate_field_gets_bumped() {
        // The `state` field is pub(crate) on a public Adapter, but its type Inner is
        // private. Without the leak pass that's a `private_interfaces` warning.
        let f = parse_file(indoc! {"
            struct Inner;
            pub struct Adapter {
                pub(crate) state: Inner,
            }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks(&mut bundles, &mut residue);
        assert!(bumped.contains(&"Inner".to_string()), "{bumped:?}");
        let inner = bundles.iter().find(|b| b.name == "Inner").unwrap();
        assert!(matches!(
            item_visibility(&inner.item).unwrap(),
            Visibility::Restricted(_)
        ));
    }

    #[test]
    fn type_leak_through_generics_gets_bumped() {
        // The leak might be nested inside a generic: pub(crate) field: Arc<Mutex<Inner>>.
        let f = parse_file(indoc! {"
            struct Inner;
            pub struct Adapter {
                pub(crate) state: std::sync::Arc<std::sync::Mutex<Inner>>,
            }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks(&mut bundles, &mut residue);
        assert!(bumped.contains(&"Inner".to_string()), "{bumped:?}");
    }

    #[test]
    fn type_leak_pass_iterates_to_fixpoint() {
        // A→B→C chain. A is public, A's pub(crate) field is B, B's pub(crate) field is C.
        // After the first iteration B is bumped; after the second, C is bumped.
        let f = parse_file(indoc! {"
            struct C;
            struct B { pub(crate) inner: C }
            pub struct A { pub(crate) inner: B }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks(&mut bundles, &mut residue);
        assert!(bumped.contains(&"B".to_string()), "{bumped:?}");
        assert!(bumped.contains(&"C".to_string()), "{bumped:?}");
    }

    #[test]
    fn type_leak_pass_skips_private_struct_with_private_field() {
        // Private struct with private field — no leak, no bump.
        let f = parse_file(indoc! {"
            struct Hidden;
            struct Container { x: Hidden }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks(&mut bundles, &mut residue);
        assert!(bumped.is_empty(), "{bumped:?}");
    }

    #[test]
    fn type_leak_through_pub_fn_signature() {
        let f = parse_file(indoc! {"
            struct Hidden;
            pub fn make() -> Hidden { Hidden }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks(&mut bundles, &mut residue);
        assert!(bumped.contains(&"Hidden".to_string()), "{bumped:?}");
    }

    #[test]
    fn pub_crate_type_leak_is_promoted_to_pub_for_cross_crate_split() {
        let f = parse_file(indoc! {"
            pub(crate) struct Hidden;
            pub struct Api {
                pub value: Hidden,
            }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks_to_pub(&mut bundles, &mut residue);
        assert!(bumped.contains(&"Hidden".to_string()), "{bumped:?}");
        let hidden = bundles.iter().find(|b| b.name == "Hidden").unwrap();
        assert!(matches!(
            item_visibility(&hidden.item).unwrap(),
            Visibility::Public(_)
        ));
    }

    #[test]
    fn type_leak_through_pub_const_type() {
        let f = parse_file(indoc! {"
            struct Hidden;
            pub const X: Option<Hidden> = None;
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks(&mut bundles, &mut residue);
        assert!(bumped.contains(&"Hidden".to_string()), "{bumped:?}");
    }

    #[test]
    fn type_leak_through_inherent_impl_method() {
        let f = parse_file(indoc! {"
            struct Hidden;
            pub struct Owner;
            impl Owner {
                pub fn make() -> Hidden { Hidden }
            }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks(&mut bundles, &mut residue);
        assert!(bumped.contains(&"Hidden".to_string()), "{bumped:?}");
    }

    #[test]
    fn type_leak_through_pub_where_clause() {
        let f = parse_file(indoc! {"
            trait Hidden {}
            pub fn make<T>() where T: Hidden {}
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks(&mut bundles, &mut residue);
        assert!(bumped.contains(&"Hidden".to_string()), "{bumped:?}");
    }

    #[test]
    fn type_leak_through_pub_use_reexport() {
        let f = parse_file(indoc! {"
            struct Hidden;
            pub use Hidden as PublicHidden;
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let bumped = fix_type_leaks(&mut bundles, &mut residue);
        assert!(bumped.contains(&"Hidden".to_string()), "{bumped:?}");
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
