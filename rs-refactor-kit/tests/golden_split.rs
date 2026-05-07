//! End-to-end check: drive the kit through a small monolith and assert structural
//! properties of the rendered modules.
//!
//! Locks in the regressions fixed in this pass: group-`use` pruning, source-order use
//! emission, turbofish method classification, and the type-leak follow-pass. A failure
//! here means a fix regressed in a way the per-module unit tests would miss.

use std::collections::HashMap;

use indoc::indoc;
use quote::ToTokens;
use rs_refactor_kit::fs::render_file;
use rs_refactor_kit::imports::{ImportPlan, collect_uses, plan_imports};
use rs_refactor_kit::items::{ItemBundle, extract_bundles, item_name};
use rs_refactor_kit::members::apply_member_visibility_bumps;
use rs_refactor_kit::module::{ModuleRenderInputs, render_module};
use rs_refactor_kit::visibility::{
    analyze_visibility, apply_visibility_bumps, apply_visibility_bumps_to_residue, fix_type_leaks,
    item_visibility,
};
use syn::Visibility;

const MONOLITH: &str = indoc! {r#"
    use std::collections::{BTreeMap, HashMap};
    use std::sync::{Arc, Mutex};
    use std::fmt::Display;

    fn helper(x: u32) -> u32 { x + 1 }

    struct Inner;

    pub struct Reader {
        pub(crate) inner: Inner,
    }

    impl Reader {
        pub fn new() -> Self { Reader { inner: Inner } }
        pub fn read(&self) -> HashMap<String, u32> { HashMap::new() }
    }

    pub struct Coordinator {
        state: Arc<Mutex<u32>>,
    }

    impl Coordinator {
        pub fn run(&self, _r: &Reader) -> u32 { helper(0) }
    }
"#};

fn split_into_modules(monolith: &str) -> (HashMap<String, String>, String) {
    let file = syn::parse_file(monolith).expect("parses");

    // Spec: reader_mod gets {Reader, Inner, helper}; coordinator_mod gets {Coordinator}.
    let mut name_to_module: HashMap<String, String> = HashMap::new();
    name_to_module.insert("Reader".into(), "reader_mod".into());
    name_to_module.insert("Inner".into(), "reader_mod".into());
    name_to_module.insert("helper".into(), "reader_mod".into());
    name_to_module.insert("Coordinator".into(), "coordinator_mod".into());

    let target_names: Vec<String> = name_to_module.keys().cloned().collect();
    let (mut bundles, mut residue) = extract_bundles(&file, Some(&target_names));

    // Visibility passes.
    use quote::ToTokens as _;
    let residue_named: Vec<(String, proc_macro2::TokenStream)> = residue
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let name = item_name(it)
                .map(|(n, _)| n)
                .unwrap_or_else(|| format!("__residue_{i}__"));
            (name, it.to_token_stream())
        })
        .collect();
    let verdicts = analyze_visibility(&bundles, Some(&name_to_module), &residue_named);
    apply_visibility_bumps(&mut bundles, &verdicts);
    apply_visibility_bumps_to_residue(&mut residue, &verdicts);

    let mut full_module_map = name_to_module.clone();
    for (rname, _) in &residue_named {
        full_module_map.entry(rname.clone()).or_default();
    }
    let _ = apply_member_visibility_bumps(&mut bundles, &mut residue, &full_module_map);
    let _ = fix_type_leaks(&mut bundles, &mut residue);

    let source_uses = collect_uses(&file);
    let plans = plan_imports(&bundles, &source_uses, &bundles);

    // Group bundles by target module.
    let mut by_module: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, b) in bundles.iter().enumerate() {
        let m = name_to_module.get(&b.name).unwrap();
        by_module.entry(m.clone()).or_default().push(i);
    }

    let mut rendered = HashMap::new();
    for (mod_name, idxs) in &by_module {
        let module_bundles: Vec<ItemBundle> = idxs.iter().map(|i| bundles[*i].clone()).collect();
        // Merge per-module plans.
        let mut external = Vec::new();
        let mut siblings = std::collections::BTreeSet::new();
        let mut globs = Vec::new();
        for &i in idxs {
            external.extend(plans[i].external.clone());
            siblings.extend(plans[i].siblings.clone());
            globs.extend(plans[i].glob_uses.clone());
        }
        let merged = ImportPlan {
            external,
            siblings,
            sibling_cfg: Default::default(),
            residue_ref_cfg: Default::default(),
            unconditional_refs: Default::default(),
            glob_uses: globs,
        };
        let inputs = ModuleRenderInputs::default();
        let file = render_module(&module_bundles, &merged, &name_to_module, mod_name, &inputs);
        rendered.insert(mod_name.clone(), render_file(&file));
    }

    // Track residue bumps for assertions.
    let inner_bundle = bundles
        .iter()
        .find(|b| b.name == "Inner")
        .expect("Inner extracted");
    let inner_vis_text = match item_visibility(&inner_bundle.item) {
        Some(Visibility::Restricted(_)) => "pub(crate)".to_string(),
        Some(Visibility::Public(_)) => "pub".into(),
        Some(Visibility::Inherited) => "private".into(),
        None => "?".into(),
    };
    let helper_bundle = bundles
        .iter()
        .find(|b| b.name == "helper")
        .expect("helper extracted");
    let helper_vis_text: String = match item_visibility(&helper_bundle.item) {
        Some(Visibility::Restricted(_)) => "pub(crate)".into(),
        Some(Visibility::Public(_)) => "pub".into(),
        Some(Visibility::Inherited) => "private".into(),
        None => "?".into(),
    };

    let mut meta = String::new();
    meta.push_str(&format!("Inner.vis={inner_vis_text};"));
    meta.push_str(&format!("helper.vis={helper_vis_text};"));

    (rendered, meta)
}

#[test]
fn split_renders_two_modules() {
    let (modules, _meta) = split_into_modules(MONOLITH);
    assert!(modules.contains_key("reader_mod"));
    assert!(modules.contains_key("coordinator_mod"));
}

#[test]
fn coordinator_module_does_not_carry_unused_imports() {
    // The monolith has `use std::collections::{BTreeMap, HashMap};` — the coordinator
    // module uses neither (only Arc, Mutex). The pre-fix behavior would copy the whole
    // group; the post-fix should prune it away entirely from coordinator_mod.
    let (modules, _) = split_into_modules(MONOLITH);
    let coord = modules.get("coordinator_mod").expect("module rendered");
    assert!(
        !coord.contains("BTreeMap"),
        "BTreeMap leaked into coordinator_mod:\n{coord}"
    );
    assert!(
        !coord.contains("HashMap"),
        "HashMap leaked into coordinator_mod:\n{coord}"
    );
    assert!(
        !coord.contains("Display"),
        "Display leaked into coordinator_mod:\n{coord}"
    );
    // It should still have the Arc + Mutex it needs.
    assert!(coord.contains("Arc"), "Arc missing:\n{coord}");
    assert!(coord.contains("Mutex"), "Mutex missing:\n{coord}");
}

#[test]
fn reader_module_only_keeps_used_collection_name() {
    // reader_mod uses HashMap but not BTreeMap. Check that pruning hits this case too.
    let (modules, _) = split_into_modules(MONOLITH);
    let reader = modules.get("reader_mod").expect("module rendered");
    assert!(reader.contains("HashMap"), "HashMap missing:\n{reader}");
    assert!(
        !reader.contains("BTreeMap"),
        "BTreeMap should be pruned from reader_mod:\n{reader}"
    );
}

#[test]
fn coordinator_imports_reader_via_sibling_use() {
    let (modules, _) = split_into_modules(MONOLITH);
    let coord = modules.get("coordinator_mod").expect("module rendered");
    // The kit may group sibling refs that share a target module:
    // `use crate::reader_mod::{Reader, helper};` is fine; so is a bare
    // `use crate::reader_mod::Reader;`. Just make sure Reader is reachable
    // via a `crate::reader_mod` path.
    assert!(
        coord.contains("crate :: reader_mod") || coord.contains("crate::reader_mod"),
        "expected sibling use of crate::reader_mod:\n{coord}"
    );
    assert!(
        coord.contains("Reader"),
        "expected Reader referenced:\n{coord}"
    );
}

#[test]
fn type_leak_pass_bumps_inner_to_pub_crate() {
    // `Inner` was private; since `Reader.inner: Inner` is pub(crate), Inner has to
    // become pub(crate) too or we get private_interfaces warnings.
    let (_modules, meta) = split_into_modules(MONOLITH);
    assert!(
        meta.contains("Inner.vis=pub(crate)"),
        "Inner should be bumped to pub(crate); meta: {meta}"
    );
}

#[test]
fn cross_module_helper_is_bumped_to_pub_crate() {
    // `helper` is called from coordinator_mod but defined in reader_mod — must be
    // pub(crate) for compilation.
    let (_modules, meta) = split_into_modules(MONOLITH);
    assert!(
        meta.contains("helper.vis=pub(crate)"),
        "helper should be bumped to pub(crate); meta: {meta}"
    );
}

#[test]
fn rendered_modules_parse_back() {
    // Parseability is the cheapest sanity check that the rendered output is valid Rust.
    let (modules, _) = split_into_modules(MONOLITH);
    for (name, body) in &modules {
        syn::parse_file(body).unwrap_or_else(|e| panic!("module {name} doesn't parse: {e}"));
    }
}

#[test]
fn external_uses_in_source_order() {
    // Reader bundle references HashMap (from `use std::collections::{BTreeMap, HashMap};`)
    // which is the *first* source use, then Display / Mutex etc come after. The pruned
    // result for reader_mod should still respect that source ordering.
    let (modules, _) = split_into_modules(MONOLITH);
    let reader = modules.get("reader_mod").expect("module rendered");
    let lines: Vec<&str> = reader.lines().collect();
    let collections_line = lines
        .iter()
        .position(|l| l.contains("std::collections"))
        .expect("collections use present");
    if let Some(sync_line) = lines.iter().position(|l| l.contains("std::sync")) {
        assert!(
            collections_line < sync_line,
            "collections should come before sync (source order):\n{reader}"
        );
    }
}

/// A separate small monolith for the turbofish regression: ensure cross-module method
/// access via `.cast::<T>()` still triggers a method-vis bump on Foo::cast.
#[test]
fn turbofish_method_is_bumped_cross_module() {
    let src = indoc! {"
        pub struct Foo;
        impl Foo {
            fn cast<T>(&self) -> T { unimplemented!() }
        }
        pub struct Bar;
        impl Bar {
            pub fn use_it(f: &Foo) -> u32 { f.cast::<u32>() }
        }
    "};
    let file = syn::parse_file(src).unwrap();
    let (mut bundles, mut residue) = extract_bundles(&file, None);
    let mapping: HashMap<String, String> =
        HashMap::from([("Foo".into(), "foo".into()), ("Bar".into(), "bar".into())]);
    let report = apply_member_visibility_bumps(&mut bundles, &mut residue, &mapping);
    assert!(
        report
            .methods_bumped
            .iter()
            .any(|(s, m)| s == "Foo" && m == "cast"),
        "cast should be detected as a method call across modules: {report:?}"
    );
}

/// Smoke check that rendering a module that ends up needing nothing external doesn't
/// produce stray imports.
#[test]
fn module_without_external_refs_has_no_external_uses() {
    let src = indoc! {"
        pub struct Lonely;
        impl Lonely { pub fn ping() -> u32 { 0 } }
    "};
    let file = syn::parse_file(src).unwrap();
    let (bundles, _) = extract_bundles(&file, None);
    let plans = plan_imports(&bundles, &collect_uses(&file), &bundles);
    assert!(plans[0].external.is_empty(), "{:?}", plans[0].external);
    let rendered = render_module(
        &bundles,
        &plans[0],
        &HashMap::from([("Lonely".into(), "lonely".into())]),
        "lonely",
        &ModuleRenderInputs::default(),
    );
    let body = render_file(&rendered);
    let import_count = body
        .lines()
        .filter(|l| l.trim_start().starts_with("use "))
        .count();
    assert_eq!(import_count, 0, "unexpected imports:\n{body}");
}

// keep ToTokens used somewhere so the import doesn't trigger an unused warning.
#[allow(dead_code)]
fn _to_tokens_used(b: &ItemBundle) -> proc_macro2::TokenStream {
    b.item.to_token_stream()
}
