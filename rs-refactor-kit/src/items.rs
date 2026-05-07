//! Top-level item identification and bundle extraction.
//!
//! An [`ItemBundle`] is the *logical unit* a refactor moves around: the named definition
//! (struct/enum/trait/fn/const/type/static) plus every `impl` block whose self-type points
//! at that name. Bundles travel together so a `struct` and its inherent `impl` plus its
//! `impl Display for ...` always end up in the same destination module.

use std::collections::HashMap;

use syn::{File, Item, ItemImpl, Type, TypePath};

/// What kind of named item we're tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Struct,
    Enum,
    Trait,
    TraitAlias,
    Fn,
    Const,
    Static,
    TypeAlias,
    Macro,
    Mod,
    Union,
    /// Free `extern crate` / `use` — extracted but not bundled with impls.
    UseOrExtern,
}

/// The minimum-viable info needed to decide where a top-level item lives.
#[derive(Debug, Clone)]
pub struct TopLevel {
    pub name: String,
    pub kind: ItemKind,
    pub index: usize,
}

/// A named item plus every `impl` attached to it.
///
/// `impls` are sorted by their original position in the source file, which keeps generated
/// modules diff-friendly with respect to the original layout.
#[derive(Debug, Clone)]
pub struct ItemBundle {
    pub name: String,
    pub kind: ItemKind,
    pub item: Item,
    pub impls: Vec<ItemImpl>,
}

/// Return the primary name of a top-level item, if it has one.
///
/// Returns `None` for items without a stable name (anonymous `impl` blocks, attribute macros
/// not bound to a name, etc.).
pub fn item_name(item: &Item) -> Option<(String, ItemKind)> {
    match item {
        Item::Struct(s) => Some((s.ident.to_string(), ItemKind::Struct)),
        Item::Enum(e) => Some((e.ident.to_string(), ItemKind::Enum)),
        Item::Trait(t) => Some((t.ident.to_string(), ItemKind::Trait)),
        Item::TraitAlias(t) => Some((t.ident.to_string(), ItemKind::TraitAlias)),
        Item::Fn(f) => Some((f.sig.ident.to_string(), ItemKind::Fn)),
        Item::Const(c) => Some((c.ident.to_string(), ItemKind::Const)),
        Item::Static(s) => Some((s.ident.to_string(), ItemKind::Static)),
        Item::Type(t) => Some((t.ident.to_string(), ItemKind::TypeAlias)),
        Item::Mod(m) => Some((m.ident.to_string(), ItemKind::Mod)),
        Item::Union(u) => Some((u.ident.to_string(), ItemKind::Union)),
        Item::Macro(m) => m.ident.as_ref().map(|i| (i.to_string(), ItemKind::Macro)),
        Item::ExternCrate(c) => Some((c.ident.to_string(), ItemKind::UseOrExtern)),
        Item::Use(_) => None,
        Item::ForeignMod(_) | Item::Impl(_) | Item::Verbatim(_) => None,
        _ => None,
    }
}

/// List every named top-level item in a file, paired with its index in `file.items`.
pub fn collect_top_level(file: &File) -> Vec<TopLevel> {
    file.items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            item_name(item).map(|(name, kind)| TopLevel { name, kind, index })
        })
        .collect()
}

/// Return the "owning name" of an `impl` block — the last segment of its self-type path.
///
/// `impl Foo {}` → `Some("Foo")`
/// `impl<T> Foo<T> {}` → `Some("Foo")`
/// `impl<T> Display for Foo<T> {}` → `Some("Foo")`
/// `impl Trait for std::collections::HashMap<K, V> {}` → `Some("HashMap")`
/// `impl Trait for (A, B) {}` → `None` (tuple self-type — not name-attributable)
pub fn impl_owner_name(item: &ItemImpl) -> Option<String> {
    let self_ty: &Type = &item.self_ty;
    type_last_ident(self_ty)
}

/// Return the trait name implemented by an `impl Trait for Type` block, if any.
///
/// Inherent impls return `None`.
///
/// `impl std::fmt::Debug for Foo {}` -> `Some("Debug")`
/// `impl<T> PortProxyIo for T where ... {}` -> `Some("PortProxyIo")`
pub fn impl_trait_name(item: &ItemImpl) -> Option<String> {
    item.trait_
        .as_ref()
        .and_then(|(_, path, _)| path.segments.last())
        .map(|segment| segment.ident.to_string())
}

fn type_last_ident(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(TypePath { path, qself: _ }) => {
            path.segments.last().map(|s| s.ident.to_string())
        }
        Type::Reference(r) => type_last_ident(&r.elem),
        Type::Paren(p) => type_last_ident(&p.elem),
        Type::Group(g) => type_last_ident(&g.elem),
        _ => None,
    }
}

/// Bundle every top-level item with its attached impls. Items with no impls are bundled solo.
///
/// Items not present in `targets` (when `targets` is `Some`) are left in the residue.
/// Returns `(bundles, residue_items)` where `residue_items` is the original items minus
/// everything that got bundled. The residue preserves original order.
pub fn extract_bundles(file: &File, targets: Option<&[String]>) -> (Vec<ItemBundle>, Vec<Item>) {
    let target_set: Option<std::collections::HashSet<&str>> =
        targets.map(|t| t.iter().map(String::as_str).collect());

    // Pass 1 — index named items.
    let mut by_name: HashMap<String, (usize, ItemKind)> = HashMap::new();
    for (i, item) in file.items.iter().enumerate() {
        if let Some((name, kind)) = item_name(item) {
            // First occurrence wins; later duplicates are kept in the file but won't be
            // attributed to this bundle. Real duplicate items are a Rust compile error
            // anyway.
            by_name.entry(name).or_insert((i, kind));
        }
    }

    // Pass 2 — for each impl, find the owning index (if any) that's in our target set.
    // index → list of impl indices that should travel with it.
    let mut attached: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut consumed: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (i, item) in file.items.iter().enumerate() {
        if let Item::Impl(imp) = item
            && let Some(owner) = impl_bundle_owner(imp, &by_name, target_set.as_ref())
        {
            attached.entry(owner).or_default().push(i);
            consumed.insert(i);
        }
    }

    // Pass 3 — build bundles and the residue.
    let mut bundles = Vec::new();
    let mut residue: Vec<Item> = Vec::new();
    let mut taken: std::collections::HashSet<usize> = std::collections::HashSet::new();

    for (i, item) in file.items.iter().enumerate() {
        if taken.contains(&i) {
            continue;
        }
        let Some((name, kind)) = item_name(item) else {
            // Non-named item (use, foreign-mod, raw impl that didn't attach): residue.
            // Free `impl Foo` blocks where Foo isn't in our file land here too. The driver
            // can decide to surface those as a warning.
            if !consumed.contains(&i) {
                residue.push(item.clone());
            }
            continue;
        };
        let in_target = target_set
            .as_ref()
            .is_none_or(|set| set.contains(name.as_str()));
        if !in_target {
            residue.push(item.clone());
            continue;
        }
        // It's a target. Build the bundle.
        let mut impls: Vec<ItemImpl> = Vec::new();
        if let Some(impl_idxs) = attached.get(&i) {
            for &j in impl_idxs {
                if let Item::Impl(imp) = &file.items[j] {
                    impls.push(imp.clone());
                    taken.insert(j);
                }
            }
        }
        bundles.push(ItemBundle {
            name,
            kind,
            item: item.clone(),
            impls,
        });
        taken.insert(i);
    }

    // Anything that was an impl attached to a target but lived after the def in residue order:
    // we already removed those from residue via `consumed`. But unattached impls stay.
    let _ = consumed; // explicit no-op for clarity
    (bundles, residue)
}

fn impl_bundle_owner(
    imp: &ItemImpl,
    by_name: &HashMap<String, (usize, ItemKind)>,
    target_set: Option<&std::collections::HashSet<&str>>,
) -> Option<usize> {
    if let Some(owner) = impl_owner_name(imp)
        && let Some(owner_idx) = eligible_owner(&owner, by_name, target_set)
    {
        return Some(owner_idx);
    }

    if let Some(owner) = impl_trait_name(imp)
        && let Some(owner_idx) = eligible_owner(&owner, by_name, target_set)
    {
        return Some(owner_idx);
    }

    None
}

fn eligible_owner(
    owner: &str,
    by_name: &HashMap<String, (usize, ItemKind)>,
    target_set: Option<&std::collections::HashSet<&str>>,
) -> Option<usize> {
    if let Some(set) = target_set
        && !set.contains(owner)
    {
        return None;
    }

    by_name.get(owner).map(|(owner_idx, _)| *owner_idx)
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use syn::parse_str;

    use super::*;

    fn parse(src: &str) -> File {
        parse_str(src).unwrap()
    }

    #[test]
    fn names_basic_items() {
        let f = parse(indoc! {"
            pub struct A;
            enum B { X, Y }
            fn c() {}
            const D: u32 = 1;
            type E = u32;
            mod f {}
            trait G {}
        "});
        let names: Vec<_> = collect_top_level(&f)
            .into_iter()
            .map(|t| (t.name, t.kind))
            .collect();
        assert_eq!(
            names,
            vec![
                ("A".into(), ItemKind::Struct),
                ("B".into(), ItemKind::Enum),
                ("c".into(), ItemKind::Fn),
                ("D".into(), ItemKind::Const),
                ("E".into(), ItemKind::TypeAlias),
                ("f".into(), ItemKind::Mod),
                ("G".into(), ItemKind::Trait),
            ]
        );
    }

    #[test]
    fn impl_owner_handles_generics_and_trait_impls() {
        let f = parse(indoc! {"
            struct Foo<T> { x: T }
            impl<T> Foo<T> { fn new(x: T) -> Self { Self { x } } }
            impl<T: std::fmt::Display> std::fmt::Display for Foo<T> {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }
            }
        "});
        let impls: Vec<_> = f
            .items
            .iter()
            .filter_map(|i| {
                if let Item::Impl(im) = i {
                    Some(im)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(impl_owner_name(impls[0]).as_deref(), Some("Foo"));
        assert_eq!(impl_owner_name(impls[1]).as_deref(), Some("Foo"));
        assert_eq!(impl_trait_name(impls[0]).as_deref(), None);
        assert_eq!(impl_trait_name(impls[1]).as_deref(), Some("Display"));
    }

    #[test]
    fn extract_bundles_attaches_impls() {
        let f = parse(indoc! {"
            pub struct Foo;
            impl Foo { fn a(&self) {} }
            impl std::fmt::Debug for Foo {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) }
            }
            pub struct Bar;
            impl Bar { fn b(&self) {} }
        "});
        let (bundles, residue) = extract_bundles(&f, None);
        assert_eq!(bundles.len(), 2);
        assert_eq!(bundles[0].name, "Foo");
        assert_eq!(bundles[0].impls.len(), 2);
        assert_eq!(bundles[1].name, "Bar");
        assert_eq!(bundles[1].impls.len(), 1);
        assert!(residue.is_empty());
    }

    #[test]
    fn extract_bundles_respects_target_filter() {
        let f = parse(indoc! {"
            pub struct Foo;
            impl Foo { fn a(&self) {} }
            pub struct Bar;
            impl Bar { fn b(&self) {} }
            pub fn helper() {}
        "});
        let (bundles, residue) = extract_bundles(&f, Some(&["Foo".into()]));
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].name, "Foo");
        // Bar + its impl + helper stay in residue.
        assert_eq!(residue.len(), 3);
    }

    #[test]
    fn impl_for_external_type_lands_in_residue() {
        // impl external::Trait for HashMap — neither the self type nor trait is defined
        // here, so this impl can't bundle.
        let f = parse(indoc! {"
            pub struct Foo;
            impl external::Marker for std::collections::HashMap<String, u32> {}
        "});
        let (bundles, residue) = extract_bundles(&f, None);
        // `Foo` bundles solo. The impl for HashMap stays in residue (its owners aren't here).
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].name, "Foo");
        assert_eq!(bundles[0].impls.len(), 0);
        assert_eq!(residue.len(), 1);
        assert!(matches!(residue[0], Item::Impl(_)));
    }

    #[test]
    fn impl_for_local_trait_blanket_impl_attaches_to_trait_bundle() {
        let f = parse(indoc! {"
            pub trait PortProxyIo: AsyncRead + AsyncWrite + Send + Unpin {}
            impl<T> PortProxyIo for T where T: AsyncRead + AsyncWrite + Send + Unpin {}
        "});
        let (bundles, residue) = extract_bundles(&f, Some(&["PortProxyIo".into()]));
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].name, "PortProxyIo");
        assert_eq!(bundles[0].impls.len(), 1);
        assert!(residue.is_empty());
    }

    #[test]
    fn trait_impl_prefers_local_self_type_over_local_trait() {
        let f = parse(indoc! {"
            pub trait Marker {}
            pub struct Foo;
            impl Marker for Foo {}
        "});
        let (bundles, residue) = extract_bundles(&f, None);
        assert_eq!(bundles.len(), 2);
        assert_eq!(bundles[0].name, "Marker");
        assert_eq!(bundles[0].impls.len(), 0);
        assert_eq!(bundles[1].name, "Foo");
        assert_eq!(bundles[1].impls.len(), 1);
        assert!(residue.is_empty());
    }

    #[test]
    fn use_statements_stay_in_residue() {
        let f = parse(indoc! {"
            use std::collections::HashMap;
            pub struct Foo;
        "});
        let (bundles, residue) = extract_bundles(&f, None);
        assert_eq!(bundles.len(), 1);
        assert_eq!(residue.len(), 1);
        assert!(matches!(residue[0], Item::Use(_)));
    }
}
