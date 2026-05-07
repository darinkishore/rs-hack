//! Cross-module visibility analysis for **struct fields** and **impl-block methods**.
//!
//! Item-level visibility ([`crate::visibility`]) covers the case where the entire `struct`
//! or `fn` is private and needs `pub(crate)`. This module covers the next layer down: a
//! struct's *field* that's only accessed from inside `lib.rs` becomes inaccessible after the
//! struct moves to a sibling module — same for an inherent `impl` method that wasn't `pub`.
//!
//! The analysis is heuristic and name-based, like the rest of the kit: a `.foo` token after
//! a `.` punctuation is treated as either a field access (no following `(`) or a method
//! call (following `(`). Both classes are tracked and matched against the moving items.

use std::collections::{HashMap, HashSet};

use proc_macro2::{Spacing, TokenStream, TokenTree};
use quote::ToTokens;
use syn::{Fields, ImplItem, Item, ItemImpl, Visibility};

use crate::items::{ItemBundle, impl_owner_name};

/// Set of dot-access identifiers extracted from a token stream.
#[derive(Default, Debug, Clone)]
pub struct DotAccesses {
    pub fields: HashSet<String>,
    pub methods: HashSet<String>,
}

/// Walk a token stream, recognize `.IDENT` patterns. Distinguish method calls (followed by
/// a parenthesized group) from field accesses.
pub fn collect_dot_accesses(tokens: TokenStream) -> DotAccesses {
    let mut out = DotAccesses::default();
    walk(tokens, &mut out);
    out
}

fn walk(tokens: TokenStream, out: &mut DotAccesses) {
    let collected: Vec<TokenTree> = tokens.into_iter().collect();
    for i in 0..collected.len() {
        if let TokenTree::Punct(p) = &collected[i]
            && p.as_char() == '.'
            && p.spacing() == Spacing::Alone
            && let Some(TokenTree::Ident(ident)) = collected.get(i + 1)
        {
            // Don't pick up `..` (range) — that's two `.` puncts with Joint spacing.
            // Also skip `.0`, `.1` (tuple field) — those are Literal not Ident.
            let name = ident.to_string();
            if is_method_call_after_ident(&collected, i + 2) {
                out.methods.insert(name);
            } else {
                out.fields.insert(name);
            }
        }
        if let TokenTree::Ident(_) = &collected[i]
            && is_path_separator_at(&collected, i + 1)
            && let Some(TokenTree::Ident(method)) = collected.get(i + 3)
            && is_method_call_after_ident(&collected, i + 4)
        {
            out.methods.insert(method.to_string());
        }
        if let TokenTree::Ident(_) = &collected[i]
            && let Some(TokenTree::Group(group)) = collected.get(i + 1)
            && group.delimiter() == proc_macro2::Delimiter::Brace
        {
            collect_struct_literal_fields(group.stream(), out);
        }
        // Recurse into groups.
        if let TokenTree::Group(g) = &collected[i] {
            walk(g.stream(), out);
        }
    }
}

fn collect_struct_literal_fields(tokens: TokenStream, out: &mut DotAccesses) {
    let collected: Vec<TokenTree> = tokens.into_iter().collect();
    for i in 0..collected.len() {
        if let TokenTree::Ident(ident) = &collected[i] {
            match collected.get(i + 1) {
                Some(TokenTree::Punct(p)) if p.as_char() == ':' || p.as_char() == ',' => {
                    out.fields.insert(ident.to_string());
                }
                None => {
                    out.fields.insert(ident.to_string());
                }
                _ => {}
            }
        }
    }
}

fn is_path_separator_at(collected: &[TokenTree], i: usize) -> bool {
    matches!(
        (collected.get(i), collected.get(i + 1)),
        (Some(TokenTree::Punct(p1)), Some(TokenTree::Punct(p2)))
            if p1.as_char() == ':'
                && p1.spacing() == Spacing::Joint
                && p2.as_char() == ':'
    )
}

/// Whether the tokens following a `.IDENT` form a method call.
///
/// Handles two shapes:
/// * `.method(...)` — a `Group(Paren)` immediately after the ident.
/// * `.method::<T>(...)` — a `::` (two `Punct(:)` with `Joint` then `Alone` spacing) indicating
///   turbofish; the `(` may be several tokens away after the type args, but the `::` after a
///   method-position ident is enough to disambiguate from field access.
fn is_method_call_after_ident(collected: &[TokenTree], i: usize) -> bool {
    match collected.get(i) {
        Some(TokenTree::Group(g)) if g.delimiter() == proc_macro2::Delimiter::Parenthesis => true,
        Some(TokenTree::Punct(p1)) if p1.as_char() == ':' && p1.spacing() == Spacing::Joint => {
            matches!(collected.get(i + 1), Some(TokenTree::Punct(p2)) if p2.as_char() == ':')
        }
        _ => false,
    }
}

/// What was bumped, for reporting.
#[derive(Debug, Default)]
pub struct MemberBumpReport {
    pub fields_bumped: Vec<(String, String)>, // (struct_name, field_name)
    pub methods_bumped: Vec<(String, String)>, // (struct_name, method_name)
}

/// Apply field+method visibility bumps across bundles and residue.
///
/// Logic:
/// 1. Walk every bundle's tokens, collect dot-accesses, annotate with the bundle's own target
///    module.
/// 2. Walk residue tokens (treated as a single synthetic module named `""`).
/// 3. For each struct/enum-with-named-fields in bundles + residue, check each of its fields against
///    accesses from *other modules*. Bump if any cross-module field access.
/// 4. For each inherent `impl` block, check each of its method idents against cross-module method
///    calls. Bump any matched.
///
/// `name_to_module` should map every bundle name to its target module, plus residue items
/// to a sentinel like `""`.
pub fn apply_member_visibility_bumps(
    bundles: &mut [ItemBundle],
    residue: &mut [Item],
    name_to_module: &HashMap<String, String>,
) -> MemberBumpReport {
    let pub_crate: Visibility = syn::parse_str("pub(crate)").expect("pub(crate) parses");
    apply_member_visibility_bumps_with(bundles, residue, &[], name_to_module, pub_crate)
}

/// Like [`apply_member_visibility_bumps`], but also scans read-only residue items that
/// live outside the parent file, such as `mod child;` declarations backed by child files.
///
/// These extra items can force visibility bumps on moved bundle members without being
/// mutated themselves.
pub fn apply_member_visibility_bumps_with_extra_residue(
    bundles: &mut [ItemBundle],
    residue: &mut [Item],
    extra_residue_scan_items: &[Item],
    name_to_module: &HashMap<String, String>,
) -> MemberBumpReport {
    let pub_crate: Visibility = syn::parse_str("pub(crate)").expect("pub(crate) parses");
    apply_member_visibility_bumps_with(
        bundles,
        residue,
        extra_residue_scan_items,
        name_to_module,
        pub_crate,
    )
}

/// Cross-crate counterpart to [`apply_member_visibility_bumps`].
///
/// When an extracted crate calls an inherent method or touches a field owned by another
/// extracted crate, `pub(crate)` is still private to the wrong crate. This variant bumps
/// matched fields and inherent methods all the way to `pub`.
pub fn apply_member_visibility_bumps_to_pub(
    bundles: &mut [ItemBundle],
    residue: &mut [Item],
    name_to_module: &HashMap<String, String>,
) -> MemberBumpReport {
    let pub_vis: Visibility = syn::parse_str("pub").expect("pub parses");
    apply_member_visibility_bumps_with(bundles, residue, &[], name_to_module, pub_vis)
}

fn apply_member_visibility_bumps_with(
    bundles: &mut [ItemBundle],
    residue: &mut [Item],
    extra_residue_scan_items: &[Item],
    name_to_module: &HashMap<String, String>,
    target_vis: Visibility,
) -> MemberBumpReport {
    // Pass 1: per-module accesses.
    let mut accesses_per_module: HashMap<String, DotAccesses> = HashMap::new();
    for b in bundles.iter() {
        let module = name_to_module
            .get(&b.name)
            .cloned()
            .unwrap_or_else(|| b.name.clone());
        let entry = accesses_per_module.entry(module).or_default();
        let from_item = collect_dot_accesses(b.item.to_token_stream());
        entry.fields.extend(from_item.fields);
        entry.methods.extend(from_item.methods);
        for imp in &b.impls {
            let from_impl = collect_dot_accesses(imp.to_token_stream());
            entry.fields.extend(from_impl.fields);
            entry.methods.extend(from_impl.methods);
        }
    }
    // Residue lives in module "" (empty sentinel).
    let residue_entry = accesses_per_module.entry(String::new()).or_default();
    for item in residue.iter() {
        let from = collect_dot_accesses(item.to_token_stream());
        residue_entry.fields.extend(from.fields);
        residue_entry.methods.extend(from.methods);
    }
    for item in extra_residue_scan_items {
        let from = collect_dot_accesses(item.to_token_stream());
        residue_entry.fields.extend(from.fields);
        residue_entry.methods.extend(from.methods);
    }

    let mut report = MemberBumpReport::default();
    // Helper: bump fields/methods on a single Item, assuming this item lives in `own_module`.
    let mut bump_item = |item: &mut Item, owner_name: &str, own_module: &str| {
        // Field bumping (struct, enum-variant fields, union).
        bump_fields(
            item,
            owner_name,
            own_module,
            &accesses_per_module,
            &target_vis,
            &mut report,
        );
    };

    // Pass 2: bump struct/enum/union fields.
    for b in bundles.iter_mut() {
        let module = name_to_module
            .get(&b.name)
            .cloned()
            .unwrap_or_else(|| b.name.clone());
        let owner_name = b.name.clone();
        bump_item(&mut b.item, &owner_name, &module);
    }
    for item in residue.iter_mut() {
        let owner_name = match crate::items::item_name(item) {
            Some((n, _)) => n,
            None => continue,
        };
        bump_item(item, &owner_name, "");
    }

    // Pass 3: bump inherent impl methods.
    for b in bundles.iter_mut() {
        let own_module = name_to_module
            .get(&b.name)
            .cloned()
            .unwrap_or_else(|| b.name.clone());
        for imp in b.impls.iter_mut() {
            // Only inherent impls (no `trait_`) — methods on a trait impl can't be
            // visibility-bumped (their visibility is fixed by the trait declaration).
            if imp.trait_.is_some() {
                continue;
            }
            bump_impl_methods(
                imp,
                &own_module,
                &accesses_per_module,
                &target_vis,
                &mut report,
            );
        }
    }
    // Residue may also contain impl blocks. Bump their methods if accessed cross-module.
    for item in residue.iter_mut() {
        let Item::Impl(imp) = item else { continue };
        if imp.trait_.is_some() {
            continue;
        }
        bump_impl_methods(imp, "", &accesses_per_module, &target_vis, &mut report);
    }

    report
}

fn bump_fields(
    item: &mut Item,
    owner_name: &str,
    own_module: &str,
    accesses: &HashMap<String, DotAccesses>,
    pub_crate: &Visibility,
    report: &mut MemberBumpReport,
) {
    match item {
        Item::Struct(s) => match &mut s.fields {
            Fields::Named(named) => {
                bump_named_fields(
                    &mut named.named,
                    owner_name,
                    own_module,
                    accesses,
                    pub_crate,
                    report,
                );
            }
            Fields::Unnamed(_) | Fields::Unit => {
                // Tuple struct fields are accessed by `.0`, `.1` — those tokenize as
                // Literals and our walker doesn't surface them. Skip for now.
            }
        },
        Item::Union(u) => {
            bump_named_fields(
                &mut u.fields.named,
                owner_name,
                own_module,
                accesses,
                pub_crate,
                report,
            );
        }
        _ => {}
    }
}

fn bump_named_fields(
    named: &mut syn::punctuated::Punctuated<syn::Field, syn::Token![,]>,
    owner_name: &str,
    own_module: &str,
    accesses: &HashMap<String, DotAccesses>,
    pub_crate: &Visibility,
    report: &mut MemberBumpReport,
) {
    for f in named.iter_mut() {
        if let Some(name) = f.ident.as_ref().map(|i| i.to_string())
            && accessed_from_other_module(&name, own_module, accesses, AccessKind::Field)
            && matches!(f.vis, Visibility::Inherited)
        {
            if matches!(pub_crate, Visibility::Public(_)) {
                allow_missing_docs(&mut f.attrs);
            }
            f.vis = pub_crate.clone();
            report.fields_bumped.push((owner_name.to_string(), name));
        }
    }
}

fn bump_impl_methods(
    imp: &mut ItemImpl,
    own_module: &str,
    accesses: &HashMap<String, DotAccesses>,
    pub_crate: &Visibility,
    report: &mut MemberBumpReport,
) {
    let owner = impl_owner_name(imp).unwrap_or_default();
    for item in imp.items.iter_mut() {
        let ImplItem::Fn(f) = item else { continue };
        let name = f.sig.ident.to_string();
        if !matches!(f.vis, Visibility::Inherited) {
            continue;
        }
        if accessed_from_other_module(&name, own_module, accesses, AccessKind::Method) {
            if matches!(pub_crate, Visibility::Public(_)) {
                allow_missing_docs(&mut f.attrs);
            }
            f.vis = pub_crate.clone();
            report.methods_bumped.push((owner.clone(), name));
        }
    }
}

fn allow_missing_docs(attrs: &mut Vec<syn::Attribute>) {
    let already_allowed = attrs.iter().any(|attr| {
        attr.path().is_ident("allow") && attr.to_token_stream().to_string().contains("missing_docs")
    });
    let has_docs = attrs.iter().any(|attr| attr.path().is_ident("doc"));
    if !already_allowed && !has_docs {
        attrs.push(syn::parse_quote!(#[allow(missing_docs)]));
    }
}

#[derive(Copy, Clone)]
enum AccessKind {
    Field,
    Method,
}

fn accessed_from_other_module(
    name: &str,
    own_module: &str,
    accesses: &HashMap<String, DotAccesses>,
    kind: AccessKind,
) -> bool {
    accesses.iter().any(|(module, set)| {
        if module == own_module {
            return false;
        }
        match kind {
            AccessKind::Field => set.fields.contains(name),
            AccessKind::Method => set.methods.contains(name),
        }
    })
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use syn::parse_file;

    use super::*;
    use crate::items::extract_bundles;

    #[test]
    fn collect_dot_accesses_distinguishes_fields_and_methods() {
        let f: syn::File = syn::parse_str(indoc! {"
            fn x(c: Foo) {
                let y = c.bar;
                c.baz();
                c.thing.inner = 5;
            }
        "})
        .unwrap();
        let acc = collect_dot_accesses(f.to_token_stream());
        assert!(acc.fields.contains("bar"), "{:?}", acc);
        assert!(acc.methods.contains("baz"), "{:?}", acc);
        // `.thing` followed by `.inner` — both are field accesses.
        assert!(acc.fields.contains("thing"), "{:?}", acc);
        assert!(acc.fields.contains("inner"), "{:?}", acc);
    }

    #[test]
    fn cross_module_field_access_bumps() {
        let f: syn::File = parse_file(indoc! {"
            pub struct Report {
                count: u32,
            }
            pub struct Reader;
            impl Reader { pub fn read(r: &Report) -> u32 { r.count } }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let mapping: HashMap<String, String> = HashMap::from([
            ("Report".into(), "report".into()),
            ("Reader".into(), "reader".into()),
        ]);
        let report = apply_member_visibility_bumps(&mut bundles, &mut residue, &mapping);
        assert!(
            report
                .fields_bumped
                .iter()
                .any(|(s, f)| s == "Report" && f == "count"),
            "{report:?}"
        );
        // Verify the field's vis actually changed.
        let report_bundle = bundles.iter().find(|b| b.name == "Report").unwrap();
        if let Item::Struct(s) = &report_bundle.item
            && let Fields::Named(named) = &s.fields
        {
            let count_field = named
                .named
                .iter()
                .find(|f| f.ident.as_ref().map(|i| i.to_string()) == Some("count".into()))
                .unwrap();
            assert!(matches!(count_field.vis, Visibility::Restricted(_)));
        } else {
            panic!("expected named struct");
        }
    }

    #[test]
    fn cross_crate_struct_literal_field_bumps_to_pub() {
        let f: syn::File = parse_file(indoc! {"
            pub struct Stream {
                receiver: u32,
            }
            pub struct Adapter;
            impl Adapter { pub fn use_it(&self, receiver: u32) { let _ = Stream { receiver }; } }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let mapping: HashMap<String, String> = HashMap::from([
            ("Stream".into(), "contract".into()),
            ("Adapter".into(), "server".into()),
        ]);
        let report = apply_member_visibility_bumps_to_pub(&mut bundles, &mut residue, &mapping);
        assert!(
            report
                .fields_bumped
                .iter()
                .any(|(s, f)| s == "Stream" && f == "receiver"),
            "{report:?}"
        );
        let stream = bundles.iter().find(|b| b.name == "Stream").unwrap();
        if let Item::Struct(s) = &stream.item
            && let Fields::Named(named) = &s.fields
        {
            let receiver = named
                .named
                .iter()
                .find(|f| f.ident.as_ref().map(|i| i.to_string()) == Some("receiver".into()))
                .unwrap();
            assert!(matches!(receiver.vis, Visibility::Public(_)));
        } else {
            panic!("expected named struct");
        }
    }

    #[test]
    fn intra_module_field_access_does_not_bump() {
        let f: syn::File = parse_file(indoc! {"
            pub struct Report {
                count: u32,
            }
            pub fn read(r: &Report) -> u32 { r.count }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let mapping: HashMap<String, String> = HashMap::from([
            ("Report".into(), "shared".into()),
            ("read".into(), "shared".into()),
        ]);
        let report = apply_member_visibility_bumps(&mut bundles, &mut residue, &mapping);
        assert!(report.fields_bumped.is_empty(), "{report:?}");
    }

    #[test]
    fn turbofish_method_call_classified_as_method() {
        let f: syn::File = syn::parse_str(indoc! {"
            fn x(c: Foo) {
                c.cast::<u32>();
                c.into::<String>().push_str(\"y\");
                Foo::from_output();
            }
        "})
        .unwrap();
        let acc = collect_dot_accesses(f.to_token_stream());
        assert!(
            acc.methods.contains("cast"),
            "cast should be method (turbofish): {acc:?}"
        );
        assert!(
            acc.methods.contains("into"),
            "into should be method (turbofish): {acc:?}"
        );
        assert!(
            acc.methods.contains("push_str"),
            "push_str should be method: {acc:?}"
        );
        assert!(
            acc.methods.contains("from_output"),
            "associated function should be classified as method: {acc:?}"
        );
        assert!(
            !acc.fields.contains("cast"),
            "cast should not be classified as field: {acc:?}"
        );
    }

    #[test]
    fn cross_module_method_call_bumps() {
        let f: syn::File = parse_file(indoc! {"
            pub struct Config;
            impl Config {
                fn into_runtime(self) -> u32 { 0 }
            }
            pub struct Adapter;
            impl Adapter { pub fn use_it(&self, c: Config) { c.into_runtime(); } }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let mapping: HashMap<String, String> = HashMap::from([
            ("Config".into(), "cfg".into()),
            ("Adapter".into(), "adapter".into()),
        ]);
        let report = apply_member_visibility_bumps(&mut bundles, &mut residue, &mapping);
        assert!(
            report
                .methods_bumped
                .iter()
                .any(|(s, m)| s == "Config" && m == "into_runtime"),
            "{report:?}"
        );
    }

    #[test]
    fn external_residue_method_call_bumps_bundle_method() {
        let f: syn::File = parse_file(indoc! {"
            pub struct Runtime;
            impl Runtime {
                fn stop_with_grace(&mut self) {}
            }
        "})
        .unwrap();
        let extra: syn::File = parse_file(indoc! {"
            pub fn stop(runtime: &mut Runtime) {
                runtime.stop_with_grace();
            }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let mapping: HashMap<String, String> =
            HashMap::from([("Runtime".into(), "runtime".into())]);
        let report = apply_member_visibility_bumps_with_extra_residue(
            &mut bundles,
            &mut residue,
            &extra.items,
            &mapping,
        );
        assert!(
            report
                .methods_bumped
                .iter()
                .any(|(s, m)| s == "Runtime" && m == "stop_with_grace"),
            "{report:?}"
        );
    }

    #[test]
    fn cross_crate_method_call_bumps_to_pub() {
        let f: syn::File = parse_file(indoc! {"
            pub struct Stream;
            impl Stream {
                fn from_output() -> Self { Stream }
            }
            pub struct Adapter;
            impl Adapter { pub fn use_it(&self) { let _ = Stream::from_output(); } }
        "})
        .unwrap();
        let (mut bundles, mut residue) = extract_bundles(&f, None);
        let mapping: HashMap<String, String> = HashMap::from([
            ("Stream".into(), "contract".into()),
            ("Adapter".into(), "server".into()),
        ]);
        let report = apply_member_visibility_bumps_to_pub(&mut bundles, &mut residue, &mapping);
        assert!(
            report
                .methods_bumped
                .iter()
                .any(|(s, m)| s == "Stream" && m == "from_output"),
            "{report:?}"
        );
        let stream = bundles.iter().find(|b| b.name == "Stream").unwrap();
        let method = stream.impls[0]
            .items
            .iter()
            .find_map(|item| {
                if let ImplItem::Fn(f) = item {
                    Some(f)
                } else {
                    None
                }
            })
            .unwrap();
        assert!(matches!(method.vis, Visibility::Public(_)));
    }
}
