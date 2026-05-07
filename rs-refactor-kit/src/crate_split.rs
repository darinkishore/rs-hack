//! Cross-crate extraction helpers.
//!
//! This is the crate-level counterpart to `split-by-grouping`: move named item
//! bundles out of one source crate into fresh workspace crates, hard-cut the old
//! crate dependency, and rewrite consumers to import the new crates directly.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use quote::ToTokens;
use syn::visit::Visit;
use syn::{Item, ItemUse, UseGroup, UsePath, UseTree, Visibility};
use toml_edit::{DocumentMut, Item as TomlItem, Value};
use walkdir::WalkDir;

use crate::crate_ingest::ingest_crate;
use crate::driver::Refactor;
use crate::fs::{parse_file, render_file, walk_rs_files};
use crate::imports::{collect_uses, merge_external_uses, plan_imports};
use crate::items::{ItemBundle, extract_bundles, item_name};

/// A cross-crate extraction plan.
#[derive(Debug, Clone)]
pub struct CrateSplitSpec {
    /// Workspace root containing the root `Cargo.toml`.
    pub workspace_root: PathBuf,
    /// Source crate path, relative to `workspace_root`.
    pub source_crate_path: PathBuf,
    /// Source package name, e.g. `firkin-substrate`.
    pub source_package: String,
    /// Source lib identifier, e.g. `firkin_substrate`.
    pub source_lib_ident: String,
    /// Delete the source crate files and remove it from workspace members.
    pub delete_source_crate: bool,
    /// Destination crates.
    pub targets: Vec<TargetCrateSpec>,
}

/// One destination crate in a cross-crate extraction plan.
#[derive(Debug, Clone)]
pub struct TargetCrateSpec {
    /// Destination package name.
    pub package: String,
    /// Destination lib identifier used in Rust paths.
    pub lib_ident: String,
    /// Destination crate path, relative to `workspace_root`.
    pub path: PathBuf,
    /// Top-level source item names that should move into this crate.
    pub items: Vec<String>,
    /// Additional dependency package names to include.
    pub dependencies: Vec<String>,
    /// Additional dev-dependency package names to include.
    pub dev_dependencies: Vec<String>,
    /// Additional imports to insert at the top of the generated target crate.
    pub extra_uses: Vec<String>,
}

/// Plan a hard cross-crate split without writing it.
pub fn plan_crate_split(spec: &CrateSplitSpec) -> anyhow::Result<Refactor> {
    validate_spec(spec)?;

    let root = spec
        .workspace_root
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", spec.workspace_root.display()))?;
    let source_dir = root.join(&spec.source_crate_path);
    let source_manifest_path = source_dir.join("Cargo.toml");
    let source_lib_path = source_dir.join("src/lib.rs");
    let source = ingest_crate(&source_lib_path)?;
    let source_file = source.file;
    let item_modules = source.item_modules;
    let source_manifest_text = std::fs::read_to_string(&source_manifest_path)
        .with_context(|| format!("reading {}", source_manifest_path.display()))?;
    let source_manifest = source_manifest_text
        .parse::<DocumentMut>()
        .context("parsing source Cargo.toml")?;

    let mut name_to_target = HashMap::<String, usize>::new();
    for (target_idx, target) in spec.targets.iter().enumerate() {
        for name in &target.items {
            if let Some(prior) = name_to_target.insert(name.clone(), target_idx) {
                bail!(
                    "item `{name}` listed in both `{}` and `{}`",
                    spec.targets[prior].package,
                    target.package
                );
            }
        }
    }

    let names_in_file: HashSet<String> = source_file
        .items
        .iter()
        .filter_map(item_name)
        .map(|(name, _)| name)
        .collect();
    let mut missing: Vec<_> = name_to_target
        .keys()
        .filter(|name| !names_in_file.contains(name.as_str()))
        .cloned()
        .collect();
    missing.sort();
    if !missing.is_empty() {
        bail!(
            "split spec lists {} item(s) missing from {}: {}",
            missing.len(),
            source_lib_path.display(),
            missing.join(", ")
        );
    }
    expand_referenced_item_closure(&source_file, &mut name_to_target, spec)?;

    let target_names: Vec<String> = name_to_target.keys().cloned().collect();
    let (mut bundles, mut residue_items) = extract_bundles(&source_file, Some(&target_names));
    let mut bundle_index = HashMap::<String, Vec<usize>>::new();
    for (idx, bundle) in bundles.iter().enumerate() {
        bundle_index
            .entry(bundle.name.clone())
            .or_default()
            .push(idx);
    }
    let bundle_target: HashMap<usize, usize> = bundles
        .iter()
        .enumerate()
        .map(|(idx, bundle)| (idx, name_to_target[&bundle.name]))
        .collect();
    let member_target_map: HashMap<String, String> = bundles
        .iter()
        .enumerate()
        .map(|(idx, bundle)| (bundle.name.clone(), bundle_target[&idx].to_string()))
        .collect();
    crate::members::apply_member_visibility_bumps_to_pub(
        &mut bundles,
        &mut residue_items,
        &member_target_map,
    );
    let target_item_names = target_item_names(&name_to_target, spec.targets.len());
    let plans = plan_imports(&bundles, &collect_uses(&source_file), &bundles);

    let name_to_lib_ident: HashMap<String, String> = name_to_target
        .iter()
        .map(|(name, target_idx)| (name.clone(), spec.targets[*target_idx].lib_ident.clone()))
        .collect();
    let name_to_package: HashMap<String, String> = name_to_target
        .iter()
        .map(|(name, target_idx)| (name.clone(), spec.targets[*target_idx].package.clone()))
        .collect();

    let mut cross_refs_by_target: Vec<BTreeMap<String, BTreeSet<String>>> =
        vec![BTreeMap::new(); spec.targets.len()];
    let mut must_be_pub = HashSet::<String>::new();
    for (idx, bundle) in bundles.iter().enumerate() {
        let own_target = bundle_target[&idx];
        let refs = bundle_referenced_idents(bundle);
        for ref_name in refs {
            let Some(ref_target) = name_to_target.get(&ref_name).copied() else {
                continue;
            };
            if ref_target == own_target || ref_name == bundle.name {
                continue;
            }
            let target_lib = spec.targets[ref_target].lib_ident.clone();
            cross_refs_by_target[own_target]
                .entry(target_lib)
                .or_default()
                .insert(ref_name.clone());
            must_be_pub.insert(ref_name);
        }

        // If this bundle's plan already recognized sibling references, trust that too.
        for sib in &plans[idx].siblings {
            let Some(ref_target) = name_to_target.get(sib).copied() else {
                continue;
            };
            if ref_target == own_target {
                continue;
            }
            let target_lib = spec.targets[ref_target].lib_ident.clone();
            cross_refs_by_target[own_target]
                .entry(target_lib)
                .or_default()
                .insert(sib.clone());
            must_be_pub.insert(sib.clone());
        }
    }
    for bundle in &mut bundles {
        if must_be_pub.contains(&bundle.name) {
            bump_item_to_pub(&mut bundle.item);
        }
    }
    let mut no_residue = Vec::new();
    crate::visibility::fix_type_leaks_to_pub(&mut bundles, &mut no_residue);

    let mut refactor = Refactor::new();

    for (target_idx, target) in spec.targets.iter().enumerate() {
        let target_dir = root.join(&target.path);
        let mut idxs: Vec<usize> = target_item_names[target_idx]
            .iter()
            .filter_map(|name| bundle_index.get(name))
            .flatten()
            .copied()
            .collect();
        idxs.sort_unstable();
        idxs.dedup();

        let mut items = Vec::<Item>::new();
        let mut external_concat = Vec::<ItemUse>::new();
        let mut globs = BTreeMap::<String, ItemUse>::new();
        for idx in &idxs {
            external_concat.extend(plans[*idx].external.iter().cloned());
            for u in &plans[*idx].glob_uses {
                globs.insert(u.to_token_stream().to_string(), u.clone());
            }
        }
        for import in merge_external_uses(external_concat) {
            items.push(Item::Use(import));
        }
        for import in globs.into_values() {
            items.push(Item::Use(import));
        }
        for (target_lib, names) in &cross_refs_by_target[target_idx] {
            items.push(Item::Use(parse_group_use(target_lib, names)?));
        }
        for extra_use in &target.extra_uses {
            items.push(Item::Use(
                syn::parse_str::<ItemUse>(extra_use)
                    .with_context(|| format!("invalid extra_uses entry: {extra_use}"))?,
            ));
        }
        for idx in idxs {
            let bundle = &bundles[idx];
            items.push(bundle.item.clone());
            for imp in &bundle.impls {
                items.push(Item::Impl(imp.clone()));
            }
        }
        let mut rendered_file = syn::File {
            shebang: None,
            attrs: target_crate_attrs(&source_file.attrs, &target.package),
            items,
        };
        let target_manifest_path = target_dir.join("Cargo.toml");
        let target_lib_path = target_dir.join("src/lib.rs");
        let target_exists = target_manifest_path.exists() || target_lib_path.exists();
        if target_exists && target_lib_path.exists() {
            let existing_file = parse_file(&target_lib_path).map_err(|e| anyhow!("{e}"))?;
            reject_duplicate_existing_items(target, &rendered_file, &existing_file)?;
            let mut merged_items = rendered_file.items;
            merged_items.extend(existing_file.items);
            rendered_file = syn::File {
                shebang: existing_file.shebang,
                attrs: existing_file.attrs,
                items: merged_items,
            };
        }
        dedupe_top_level_uses(&mut rendered_file);
        let rendered = render_file(&rendered_file);
        let rendered = rewrite_rust_text_for_crate(
            &rendered,
            &spec.source_lib_ident,
            &name_to_lib_ident,
            Some(&item_modules),
            Some(&target.lib_ident),
        );
        if target_exists {
            if target_lib_path.exists() {
                let before = std::fs::read_to_string(&target_lib_path)
                    .with_context(|| format!("reading {}", target_lib_path.display()))?;
                refactor.update(target_lib_path.clone(), before, rendered.clone());
            } else {
                refactor.create(target_lib_path.clone(), rendered.clone());
            }
            if target_manifest_path.exists() {
                let manifest_before = std::fs::read_to_string(&target_manifest_path)
                    .with_context(|| format!("reading {}", target_manifest_path.display()))?;
                let manifest_after = update_manifest_dependencies(
                    &manifest_before,
                    target_manifest_path
                        .parent()
                        .expect("target manifest has parent"),
                    &root,
                    spec,
                    &rendered,
                    &target.dependencies,
                )?;
                refactor.update(target_manifest_path, manifest_before, manifest_after);
            } else {
                let manifest = render_target_manifest(TargetManifestRender {
                    target,
                    source_manifest: &source_manifest,
                    rust_text: &rendered,
                    source_manifest_dir: source_manifest_path.parent().unwrap_or(&source_dir),
                    target_manifest_dir: &target_dir,
                    cross_refs: &cross_refs_by_target[target_idx],
                    name_to_package: &name_to_package,
                    spec,
                    root: &root,
                })?;
                refactor.create(target_manifest_path, manifest);
            }
        } else {
            let manifest = render_target_manifest(TargetManifestRender {
                target,
                source_manifest: &source_manifest,
                rust_text: &rendered,
                source_manifest_dir: source_manifest_path.parent().unwrap_or(&source_dir),
                target_manifest_dir: &target_dir,
                cross_refs: &cross_refs_by_target[target_idx],
                name_to_package: &name_to_package,
                spec,
                root: &root,
            })?;
            refactor.create(target_lib_path, rendered);
            refactor.create(target_manifest_path, manifest);
        }
    }

    stage_workspace_manifest(
        &mut refactor,
        &root,
        &spec.source_crate_path,
        spec.delete_source_crate,
        &spec.targets,
    )?;
    stage_consumer_rewrites(
        &mut refactor,
        spec,
        &root,
        &name_to_lib_ident,
        &item_modules,
    )?;
    if spec.delete_source_crate {
        stage_source_crate_deletes(&mut refactor, &source_dir)?;
    } else {
        stage_source_crate_residue(&mut refactor, &source_lib_path, &source_file, residue_items);
    }

    Ok(refactor)
}

fn validate_spec(spec: &CrateSplitSpec) -> anyhow::Result<()> {
    if spec.targets.is_empty() {
        bail!("crate split spec must define at least one target crate");
    }
    let mut packages = HashSet::new();
    let mut lib_idents = HashSet::new();
    for target in &spec.targets {
        if target.items.is_empty() {
            bail!("target crate `{}` has no items", target.package);
        }
        if !packages.insert(target.package.as_str()) {
            bail!("duplicate target package `{}`", target.package);
        }
        if !lib_idents.insert(target.lib_ident.as_str()) {
            bail!("duplicate target lib ident `{}`", target.lib_ident);
        }
    }
    Ok(())
}

fn expand_referenced_item_closure(
    source_file: &syn::File,
    name_to_target: &mut HashMap<String, usize>,
    spec: &CrateSplitSpec,
) -> anyhow::Result<()> {
    let (all_bundles, _) = extract_bundles(source_file, None);
    let all_names: HashSet<String> = all_bundles
        .iter()
        .map(|bundle| bundle.name.clone())
        .collect();
    let mut refs_by_name = HashMap::<String, HashSet<String>>::new();
    for bundle in &all_bundles {
        refs_by_name
            .entry(bundle.name.clone())
            .or_default()
            .extend(bundle_referenced_idents(bundle));
    }

    loop {
        let mut needed = BTreeMap::<String, BTreeSet<usize>>::new();
        for (name, target_idx) in name_to_target.iter() {
            let Some(refs) = refs_by_name.get(name) else {
                continue;
            };
            for ref_name in refs {
                if !all_names.contains(ref_name) || name_to_target.contains_key(ref_name) {
                    continue;
                }
                needed
                    .entry(ref_name.clone())
                    .or_default()
                    .insert(*target_idx);
            }
        }
        if needed.is_empty() {
            return Ok(());
        }

        let mut changed = false;
        for (name, targets) in needed {
            if targets.len() != 1 {
                let packages = targets
                    .iter()
                    .map(|idx| spec.targets[*idx].package.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "top-level item `{name}` is referenced by multiple targets but is not assigned; add it explicitly to one target ({packages})"
                );
            }
            let target_idx = *targets.iter().next().expect("len checked");
            if name_to_target.insert(name, target_idx).is_none() {
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
    }
}

fn target_item_names(
    name_to_target: &HashMap<String, usize>,
    target_count: usize,
) -> Vec<Vec<String>> {
    let mut out = vec![Vec::new(); target_count];
    for (name, target_idx) in name_to_target {
        out[*target_idx].push(name.clone());
    }
    for names in &mut out {
        names.sort();
    }
    out
}

fn reject_duplicate_existing_items(
    target: &TargetCrateSpec,
    new_file: &syn::File,
    existing_file: &syn::File,
) -> anyhow::Result<()> {
    let existing: HashSet<String> = existing_file
        .items
        .iter()
        .filter_map(item_name)
        .map(|(name, _)| name)
        .collect();
    let mut duplicates: Vec<String> = new_file
        .items
        .iter()
        .filter_map(item_name)
        .map(|(name, _)| name)
        .filter(|name| existing.contains(name))
        .collect();
    duplicates.sort();
    duplicates.dedup();
    if !duplicates.is_empty() {
        bail!(
            "target crate `{}` already defines item(s): {}",
            target.package,
            duplicates.join(", ")
        );
    }
    Ok(())
}

fn dedupe_top_level_uses(file: &mut syn::File) {
    let mut uses = Vec::<ItemUse>::new();
    let mut rest = Vec::<Item>::new();
    for item in std::mem::take(&mut file.items) {
        match item {
            Item::Use(item_use) => uses.push(item_use),
            other => rest.push(other),
        }
    }
    file.items = merge_external_uses(uses)
        .into_iter()
        .map(Item::Use)
        .chain(rest)
        .collect();
}

fn target_crate_attrs(source_attrs: &[syn::Attribute], package: &str) -> Vec<syn::Attribute> {
    let mut attrs = Vec::new();
    let mut replaced_nonportable_doc = false;
    for attr in source_attrs {
        if attr.path().is_ident("doc") && attr.to_token_stream().to_string().contains("include_str")
        {
            replaced_nonportable_doc = true;
            continue;
        }
        attrs.push(attr.clone());
    }
    if replaced_nonportable_doc || !attrs.iter().any(|attr| attr.path().is_ident("doc")) {
        let doc = syn::LitStr::new(
            &format!("Generated `{package}` crate extracted by rs-refactor-kit."),
            proc_macro2::Span::call_site(),
        );
        attrs.insert(0, syn::parse_quote!(#![doc = #doc]));
    }
    attrs
}

fn bundle_referenced_idents(bundle: &ItemBundle) -> HashSet<String> {
    let mut visitor = ReferenceIdentVisitor::default();
    visitor.visit_item(&bundle.item);
    for imp in &bundle.impls {
        visitor.visit_item_impl(imp);
    }
    visitor.out.remove(&bundle.name);
    for binding in visitor.bindings {
        visitor.out.remove(&binding);
    }
    visitor.out.extend(visitor.forced_refs);
    for keyword in ["self", "Self", "crate", "super"] {
        visitor.out.remove(keyword);
    }
    visitor.out
}

#[derive(Default)]
struct ReferenceIdentVisitor {
    out: HashSet<String>,
    bindings: HashSet<String>,
    forced_refs: HashSet<String>,
}

impl<'ast> Visit<'ast> for ReferenceIdentVisitor {
    fn visit_expr_call(&mut self, expr: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*expr.func
            && let Some(segment) = path.path.segments.last()
        {
            self.forced_refs.insert(segment.ident.to_string());
        }
        syn::visit::visit_expr_call(self, expr);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        for segment in &path.segments {
            self.out.insert(segment.ident.to_string());
        }
        if let Some(segment) = path.segments.last() {
            self.out.insert(segment.ident.to_string());
        }
        syn::visit::visit_path(self, path);
    }

    fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
        crate::imports::extract_format_idents_for_visibility(
            &lit.token().to_string(),
            &mut self.out,
        );
    }

    fn visit_pat_ident(&mut self, pat: &'ast syn::PatIdent) {
        self.bindings.insert(pat.ident.to_string());
        syn::visit::visit_pat_ident(self, pat);
    }

    fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
        syn::visit::visit_attribute(self, attr);
        collect_attr_path_idents(attr.to_token_stream(), &mut self.out);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        collect_token_idents(mac.tokens.clone(), &mut self.out);
        syn::visit::visit_macro(self, mac);
    }
}

fn collect_attr_path_idents(tokens: proc_macro2::TokenStream, out: &mut HashSet<String>) {
    collect_token_idents(tokens, out);
}

fn collect_token_idents(tokens: proc_macro2::TokenStream, out: &mut HashSet<String>) {
    for tt in tokens {
        match tt {
            proc_macro2::TokenTree::Group(group) => collect_token_idents(group.stream(), out),
            proc_macro2::TokenTree::Ident(ident) => {
                out.insert(ident.to_string());
            }
            proc_macro2::TokenTree::Literal(literal) => {
                collect_identifier_like_text(&literal.to_string(), out);
            }
            proc_macro2::TokenTree::Punct(_) => {}
        }
    }
}

fn collect_identifier_like_text(text: &str, out: &mut HashSet<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !is_ident_start(b) {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && is_ident_continue(bytes[i]) {
            i += 1;
        }
        out.insert(text[start..i].to_owned());
    }
}

const fn is_ident_start(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphabetic()
}

const fn is_ident_continue(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric()
}

fn bump_item_to_pub(item: &mut Item) {
    let pub_vis: Visibility = syn::parse_str("pub").expect("pub is valid visibility");
    allow_missing_docs_on_item(item);
    allow_private_interfaces_on_item(item);
    let Some(vis) = item_visibility_mut(item) else {
        return;
    };
    if !matches!(vis, Visibility::Public(_)) {
        *vis = pub_vis;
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
        _ => None,
    }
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

struct TargetManifestRender<'a> {
    target: &'a TargetCrateSpec,
    source_manifest: &'a DocumentMut,
    rust_text: &'a str,
    source_manifest_dir: &'a Path,
    target_manifest_dir: &'a Path,
    cross_refs: &'a BTreeMap<String, BTreeSet<String>>,
    name_to_package: &'a HashMap<String, String>,
    spec: &'a CrateSplitSpec,
    root: &'a Path,
}

fn parse_group_use(target_lib: &str, names: &BTreeSet<String>) -> anyhow::Result<ItemUse> {
    let names = names.iter().cloned().collect::<Vec<_>>().join(", ");
    syn::parse_str::<ItemUse>(&format!("use {target_lib}::{{{names}}};"))
        .with_context(|| format!("rendering cross-crate use for {target_lib}"))
}

fn render_target_manifest(ctx: TargetManifestRender<'_>) -> anyhow::Result<String> {
    let mut doc = DocumentMut::new();
    doc["package"] = ctx.source_manifest["package"].clone();
    doc["package"]["name"] = toml_edit::value(&ctx.target.package);
    if let Some(table) = doc["package"].as_table_mut() {
        table.remove("description");
    }
    let mut lib = toml_edit::Table::new();
    lib["name"] = toml_edit::value(&ctx.target.lib_ident);
    lib["path"] = toml_edit::value("src/lib.rs");
    doc["lib"] = TomlItem::Table(lib);

    let source_deps = ctx
        .source_manifest
        .get("dependencies")
        .and_then(TomlItem::as_table);
    let mut deps = toml_edit::Table::new();
    if let Some(source_deps) = source_deps {
        for (package, item) in source_deps.iter() {
            if ctx.target.dependencies.iter().any(|dep| dep == package)
                || ctx
                    .rust_text
                    .contains(&dependency_key_to_crate_ident(package))
            {
                deps.insert(
                    package,
                    rebase_source_dependency(
                        item,
                        ctx.source_manifest_dir,
                        ctx.target_manifest_dir,
                    ),
                );
            }
        }
    }
    doc["dependencies"] = TomlItem::Table(deps);
    if let Some(table) = doc["dependencies"].as_table_mut() {
        for package in &ctx.target.dependencies {
            insert_dependency_from_source_or_workspace(
                table,
                package,
                source_deps,
                ctx.source_manifest_dir,
                ctx.target_manifest_dir,
                ctx.root,
                ctx.spec,
            );
        }
        for names in ctx.cross_refs.values() {
            for name in names {
                let Some(package) = ctx.name_to_package.get(name) else {
                    continue;
                };
                if package == &ctx.target.package || table.contains_key(package) {
                    continue;
                }
                let dep_target = ctx
                    .spec
                    .targets
                    .iter()
                    .find(|target| &target.package == package)
                    .ok_or_else(|| anyhow!("missing target package `{package}`"))?;
                let dep_path =
                    dependency_path(ctx.target_manifest_dir, ctx.root.join(&dep_target.path));
                table.insert(package, path_dependency_value(&dep_path));
            }
        }
    }
    let source_dev_deps = ctx
        .source_manifest
        .get("dev-dependencies")
        .and_then(TomlItem::as_table);
    if !ctx.target.dev_dependencies.is_empty() {
        let mut dev_deps = toml_edit::Table::new();
        for package in &ctx.target.dev_dependencies {
            insert_dependency_from_source_or_workspace(
                &mut dev_deps,
                package,
                source_dev_deps,
                ctx.source_manifest_dir,
                ctx.target_manifest_dir,
                ctx.root,
                ctx.spec,
            );
        }
        doc["dev-dependencies"] = TomlItem::Table(dev_deps);
    }
    Ok(doc.to_string())
}

fn dependency_key_to_crate_ident(package: &str) -> String {
    package.replace('-', "_")
}

fn insert_dependency_from_source_or_workspace(
    table: &mut toml_edit::Table,
    package: &str,
    source_table: Option<&toml_edit::Table>,
    source_manifest_dir: &Path,
    target_manifest_dir: &Path,
    root: &Path,
    spec: &CrateSplitSpec,
) {
    if table.contains_key(package) {
        return;
    }
    if let Some(item) = source_table.and_then(|source| source.get(package)) {
        table.insert(
            package,
            rebase_source_dependency(item, source_manifest_dir, target_manifest_dir),
        );
    } else if let Some(target) = spec.targets.iter().find(|target| target.package == package) {
        let dep_path = dependency_path(target_manifest_dir, root.join(&target.path));
        table.insert(package, path_dependency_value(&dep_path));
    } else if let Some(path) = workspace_package_path(root, package) {
        let dep_path = dependency_path(target_manifest_dir, path);
        table.insert(package, path_dependency_value(&dep_path));
    } else {
        table.insert(package, workspace_dependency_value());
    }
}

fn workspace_package_path(root: &Path, package: &str) -> Option<PathBuf> {
    for manifest_path in find_package_manifests(root) {
        let Ok(manifest_text) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(doc) = manifest_text.parse::<DocumentMut>() else {
            continue;
        };
        if doc
            .get("package")
            .and_then(TomlItem::as_table)
            .and_then(|table| table.get("name"))
            .and_then(TomlItem::as_str)
            == Some(package)
        {
            return manifest_path.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn rebase_source_dependency(
    item: &TomlItem,
    source_manifest_dir: &Path,
    target_manifest_dir: &Path,
) -> TomlItem {
    let mut item = item.clone();
    rebase_dependency_path(&mut item, source_manifest_dir, target_manifest_dir);
    item
}

fn rebase_dependency_path(
    item: &mut TomlItem,
    source_manifest_dir: &Path,
    target_manifest_dir: &Path,
) {
    match item {
        TomlItem::Value(Value::InlineTable(table)) => {
            let Some(value) = table.get_mut("path") else {
                return;
            };
            let Some(path) = value.as_str() else {
                return;
            };
            let absolute = normalize_path(source_manifest_dir.join(path));
            *value = Value::from(dependency_path(target_manifest_dir, absolute));
        }
        TomlItem::Table(table) => {
            let Some(path_item) = table.get_mut("path") else {
                return;
            };
            let Some(path) = path_item.as_str() else {
                return;
            };
            let absolute = normalize_path(source_manifest_dir.join(path));
            *path_item = toml_edit::value(dependency_path(target_manifest_dir, absolute));
        }
        _ => {}
    }
}

fn normalize_path(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

fn workspace_dependency_value() -> TomlItem {
    let mut table = toml_edit::InlineTable::new();
    table.insert("workspace", Value::from(true));
    TomlItem::Value(Value::InlineTable(table))
}

fn path_dependency_value(path: &str) -> TomlItem {
    let mut table = toml_edit::InlineTable::new();
    table.insert("path", Value::from(path));
    table.insert("version", Value::from("0.1.0"));
    TomlItem::Value(Value::InlineTable(table))
}

fn stage_workspace_manifest(
    refactor: &mut Refactor,
    root: &Path,
    source_crate_path: &Path,
    delete_source: bool,
    targets: &[TargetCrateSpec],
) -> anyhow::Result<()> {
    let manifest_path = root.join("Cargo.toml");
    let before = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let mut doc = before
        .parse::<DocumentMut>()
        .context("parsing workspace Cargo.toml")?;
    let members = doc["workspace"]["members"]
        .as_array()
        .ok_or_else(|| anyhow!("workspace Cargo.toml has no [workspace].members array"))?;
    let mut next = Vec::<String>::new();
    let source_member = normalize_member(source_crate_path);
    for member in members.iter().filter_map(|item| item.as_str()) {
        if delete_source && normalize_member(member) == source_member {
            continue;
        }
        if !next.iter().any(|m| m == member) {
            next.push(member.to_string());
        }
    }
    for target in targets {
        let member = normalize_member(&target.path);
        if !next.iter().any(|m| normalize_member(m) == member) {
            next.push(target.path.to_string_lossy().replace('\\', "/"));
        }
    }
    next.sort();
    let mut arr = toml_edit::Array::default();
    for member in next {
        arr.push(member);
    }
    doc["workspace"]["members"] = TomlItem::Value(Value::Array(arr));
    refactor.update(manifest_path, before, doc.to_string());
    Ok(())
}

fn stage_consumer_rewrites(
    refactor: &mut Refactor,
    spec: &CrateSplitSpec,
    root: &Path,
    name_to_lib_ident: &HashMap<String, String>,
    item_modules: &BTreeMap<String, BTreeSet<Vec<String>>>,
) -> anyhow::Result<()> {
    let source_dir = root.join(&spec.source_crate_path);
    let target_dirs: Vec<PathBuf> = spec.targets.iter().map(|t| root.join(&t.path)).collect();
    let mut rewritten_by_file = BTreeMap::<PathBuf, String>::new();
    for path in walk_rs_files(root, &[]) {
        if path.starts_with(&source_dir) || target_dirs.iter().any(|dir| path.starts_with(dir)) {
            continue;
        }
        let before = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        if !before.contains(&spec.source_lib_ident) {
            continue;
        }
        let after = rewrite_rust_text(
            &before,
            &spec.source_lib_ident,
            name_to_lib_ident,
            item_modules,
        );
        if before != after {
            rewritten_by_file.insert(path.clone(), after.clone());
            refactor.update(path, before, after);
        }
    }
    for target_dir in &target_dirs {
        for support_dir in ["tests", "benches", "examples"] {
            let dir = target_dir.join(support_dir);
            for path in walk_rs_files(&dir, &[]) {
                let before = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                if !before.contains(&spec.source_lib_ident) {
                    continue;
                }
                let after = rewrite_rust_text(
                    &before,
                    &spec.source_lib_ident,
                    name_to_lib_ident,
                    item_modules,
                );
                if before != after {
                    rewritten_by_file.insert(path.clone(), after.clone());
                    refactor.update(path, before, after);
                }
            }
        }
    }

    let target_by_lib: HashMap<&str, &TargetCrateSpec> = spec
        .targets
        .iter()
        .map(|target| (target.lib_ident.as_str(), target))
        .collect();
    for manifest_path in find_package_manifests(root) {
        if manifest_path == root.join("Cargo.toml") || manifest_path.starts_with(&source_dir) {
            continue;
        }
        if target_dirs
            .iter()
            .any(|dir| manifest_path.starts_with(dir.join("Cargo.toml")))
        {
            continue;
        }
        let manifest_dir = manifest_path.parent().expect("manifest has parent");
        let mut needed = BTreeSet::<String>::new();
        for rs_path in walk_rs_files(manifest_dir, &[]) {
            let text = rewritten_by_file
                .get(&rs_path)
                .cloned()
                .unwrap_or_else(|| std::fs::read_to_string(&rs_path).unwrap_or_default());
            for (lib_ident, target) in &target_by_lib {
                if text.contains(lib_ident) {
                    needed.insert(target.package.clone());
                }
            }
        }
        if needed.is_empty() {
            continue;
        }
        let before = std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?;
        if !before.contains(&spec.source_package) {
            continue;
        }
        let after = update_manifest_dependencies(&before, manifest_dir, root, spec, "", &[])?;
        let after = add_needed_packages_to_manifest(after, manifest_dir, root, spec, needed)?;
        refactor.update(manifest_path, before, after);
    }
    Ok(())
}

fn update_manifest_dependencies(
    before: &str,
    manifest_dir: &Path,
    root: &Path,
    spec: &CrateSplitSpec,
    rust_text: &str,
    extra_packages: &[String],
) -> anyhow::Result<String> {
    let target_by_lib: HashMap<&str, &TargetCrateSpec> = spec
        .targets
        .iter()
        .map(|target| (target.lib_ident.as_str(), target))
        .collect();
    let mut needed = BTreeSet::<String>::new();
    for (lib_ident, target) in &target_by_lib {
        if rust_text.contains(lib_ident) {
            needed.insert(target.package.clone());
        }
    }
    for package in extra_packages {
        needed.insert(package.clone());
    }
    let after = if spec.delete_source_crate {
        remove_source_dependency(before, spec)?
    } else {
        before.to_owned()
    };
    add_needed_packages_to_manifest(after, manifest_dir, root, spec, needed)
}

fn remove_source_dependency(before: &str, spec: &CrateSplitSpec) -> anyhow::Result<String> {
    let mut doc = before
        .parse::<DocumentMut>()
        .context("parsing Cargo.toml")?;
    for table_name in ["dependencies", "dev-dependencies"] {
        if let Some(table) = doc.get_mut(table_name).and_then(TomlItem::as_table_mut) {
            table.remove(&spec.source_package);
        }
    }
    Ok(doc.to_string())
}

fn add_needed_packages_to_manifest(
    text: String,
    manifest_dir: &Path,
    root: &Path,
    spec: &CrateSplitSpec,
    needed: BTreeSet<String>,
) -> anyhow::Result<String> {
    let mut doc = text.parse::<DocumentMut>().context("parsing Cargo.toml")?;
    if !doc.get("dependencies").is_some_and(|item| item.is_table()) {
        doc["dependencies"] = toml_edit::table();
    }
    let deps = doc["dependencies"]
        .as_table_mut()
        .ok_or_else(|| anyhow!("Cargo.toml has non-table [dependencies]"))?;
    for package in needed {
        if package == spec.source_package || deps.contains_key(&package) {
            continue;
        }
        let target = spec
            .targets
            .iter()
            .find(|target| target.package == package)
            .ok_or_else(|| anyhow!("needed package `{package}` is not a target"))?;
        let dep_path = dependency_path(manifest_dir, root.join(&target.path));
        deps.insert(&package, path_dependency_value(&dep_path));
    }
    Ok(doc.to_string())
}

fn find_package_manifests(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.file_name().and_then(|s| s.to_str()) == Some("Cargo.toml") {
            out.push(path.to_path_buf());
        }
    }
    out.sort();
    out
}

fn stage_source_crate_deletes(refactor: &mut Refactor, source_dir: &Path) -> anyhow::Result<()> {
    for entry in WalkDir::new(source_dir).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let before = std::fs::read_to_string(path).unwrap_or_default();
        refactor.delete(path.to_path_buf(), before);
    }
    Ok(())
}

fn stage_source_crate_residue(
    refactor: &mut Refactor,
    source_lib_path: &Path,
    source_file: &syn::File,
    residue_items: Vec<Item>,
) {
    let mut rendered_file = syn::File {
        shebang: source_file.shebang.clone(),
        attrs: source_file.attrs.clone(),
        items: residue_items,
    };
    dedupe_top_level_uses(&mut rendered_file);
    let rendered = render_file(&rendered_file);
    let before = std::fs::read_to_string(source_lib_path).unwrap_or_default();
    refactor.update(source_lib_path.to_path_buf(), before, rendered);
}

fn rewrite_rust_text(
    text: &str,
    old_lib_ident: &str,
    name_to_lib_ident: &HashMap<String, String>,
    item_modules: &BTreeMap<String, BTreeSet<Vec<String>>>,
) -> String {
    rewrite_rust_text_for_crate(
        text,
        old_lib_ident,
        name_to_lib_ident,
        Some(item_modules),
        None,
    )
}

fn rewrite_rust_text_for_crate(
    text: &str,
    old_lib_ident: &str,
    name_to_lib_ident: &HashMap<String, String>,
    item_modules: Option<&BTreeMap<String, BTreeSet<Vec<String>>>>,
    own_lib_ident: Option<&str>,
) -> String {
    let mut out = rewrite_old_use_items(
        text,
        old_lib_ident,
        name_to_lib_ident,
        item_modules,
        own_lib_ident,
    );
    if let Some(item_modules) = item_modules {
        out = rewrite_source_module_paths(
            &out,
            old_lib_ident,
            name_to_lib_ident,
            item_modules,
            own_lib_ident,
        );
    }
    for (name, target_lib) in name_to_lib_ident {
        let replacement = if own_lib_ident == Some(target_lib.as_str()) {
            name.clone()
        } else {
            format!("{target_lib}::{name}")
        };
        out = replace_bounded_path(&out, &format!("{old_lib_ident}::{name}"), &replacement);
    }
    out
}

fn rewrite_source_module_paths(
    text: &str,
    old_lib_ident: &str,
    name_to_lib_ident: &HashMap<String, String>,
    item_modules: &BTreeMap<String, BTreeSet<Vec<String>>>,
    own_lib_ident: Option<&str>,
) -> String {
    let mut out = text.to_owned();
    for (name, module_paths) in item_modules {
        let Some(target_lib) = name_to_lib_ident.get(name) else {
            continue;
        };
        let replacement = if own_lib_ident == Some(target_lib.as_str()) {
            name.clone()
        } else {
            format!("{target_lib}::{name}")
        };
        for module_path in module_paths {
            if module_path.is_empty() {
                continue;
            }
            let path = module_path.join("::");
            out = replace_bounded_path(&out, &format!("crate::{path}::{name}"), &replacement);
            out = replace_bounded_path(
                &out,
                &format!("{old_lib_ident}::{path}::{name}"),
                &replacement,
            );
        }
    }
    out
}

fn replace_bounded_path(text: &str, from: &str, to: &str) -> String {
    let mut out = String::new();
    let mut cursor = 0;
    while let Some(relative) = text[cursor..].find(from) {
        let start = cursor + relative;
        let end = start + from.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        let after_is_path_continuation = text[end..].starts_with("::");
        if before.is_some_and(is_ident_or_colon)
            || (after.is_some_and(is_ident_or_colon) && !after_is_path_continuation)
        {
            out.push_str(&text[cursor..end]);
        } else {
            out.push_str(&text[cursor..start]);
            out.push_str(to);
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

const fn is_ident_or_colon(ch: char) -> bool {
    ch == ':' || ch == '_' || ch.is_ascii_alphanumeric()
}

fn rewrite_old_use_items(
    text: &str,
    old_lib_ident: &str,
    name_to_lib_ident: &HashMap<String, String>,
    item_modules: Option<&BTreeMap<String, BTreeSet<Vec<String>>>>,
    own_lib_ident: Option<&str>,
) -> String {
    let needle = format!("use {old_lib_ident}::");
    let mut out = String::new();
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find(&needle) {
        let use_pos = cursor + rel;
        let stmt_start = text[..use_pos].rfind('\n').map_or(0, |idx| idx + 1);
        let Some(stmt_end_rel) = text[use_pos..].find(';') else {
            break;
        };
        let stmt_end = use_pos + stmt_end_rel + 1;
        let stmt = &text[stmt_start..stmt_end];
        let indent: String = stmt.chars().take_while(|c| c.is_whitespace()).collect();
        let trimmed = stmt.trim();
        let replacement = syn::parse_str::<ItemUse>(trimmed)
            .ok()
            .and_then(|u| {
                render_rewritten_use(
                    &u,
                    old_lib_ident,
                    name_to_lib_ident,
                    item_modules,
                    own_lib_ident,
                )
            })
            .map(|rendered| {
                rendered
                    .lines()
                    .map(|line| format!("{indent}{line}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        out.push_str(&text[cursor..stmt_start]);
        if let Some(replacement) = replacement {
            out.push_str(&replacement);
        } else {
            out.push_str(stmt);
        }
        cursor = stmt_end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn render_rewritten_use(
    item: &ItemUse,
    old_lib_ident: &str,
    name_to_lib_ident: &HashMap<String, String>,
    item_modules: Option<&BTreeMap<String, BTreeSet<Vec<String>>>>,
    own_lib_ident: Option<&str>,
) -> Option<String> {
    let UseTree::Path(root) = &item.tree else {
        return None;
    };
    if root.ident != old_lib_ident {
        return None;
    }
    let force_single_name_groups = use_tree_contains_group(&root.tree);
    let mut by_crate = BTreeMap::<String, BTreeSet<String>>::new();
    let mut mentions_moved = false;
    collect_use_leaf_specs_with_kind(&root.tree, &mut |source_name, rendered_leaf, renamed| {
        if let Some(target) = name_to_lib_ident.get(&source_name) {
            mentions_moved = true;
            if own_lib_ident == Some(target.as_str()) {
                if renamed {
                    by_crate
                        .entry("crate".to_owned())
                        .or_default()
                        .insert(rendered_leaf);
                }
                return;
            }
            by_crate
                .entry(target.clone())
                .or_default()
                .insert(rendered_leaf);
        }
    });

    let mut glob_paths = BTreeSet::<String>::new();
    let mut glob_prefixes = Vec::<Vec<String>>::new();
    collect_use_glob_prefixes(&root.tree, &mut Vec::new(), &mut glob_prefixes);
    for prefix in glob_prefixes {
        let targets = glob_targets_for_prefix(&prefix, name_to_lib_ident, item_modules);
        if !targets.is_empty() {
            mentions_moved = true;
        }
        for target in targets {
            if own_lib_ident == Some(target.as_str()) {
                continue;
            }
            glob_paths.insert(format!("{target}::*"));
        }
    }

    if by_crate.is_empty() && glob_paths.is_empty() && mentions_moved {
        return Some(String::new());
    }
    if by_crate.is_empty() && glob_paths.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    for (target, names) in by_crate {
        paths.push(if names.len() == 1 {
            let name = names.iter().next().unwrap();
            if force_single_name_groups {
                format!("{target}::{{{name}}}")
            } else {
                format!("{target}::{name}")
            }
        } else {
            format!(
                "{target}::{{{}}}",
                names.iter().cloned().collect::<Vec<_>>().join(", ")
            )
        });
    }
    paths.extend(glob_paths);
    if paths.len() == 1 {
        Some(render_use_line(item, &paths[0]))
    } else {
        Some(render_use_line(item, &format!("{{{}}}", paths.join(", "))))
    }
}

fn use_tree_contains_group(tree: &UseTree) -> bool {
    match tree {
        UseTree::Path(path) => use_tree_contains_group(&path.tree),
        UseTree::Group(_) => true,
        UseTree::Name(_) | UseTree::Rename(_) | UseTree::Glob(_) => false,
    }
}

fn collect_use_leaf_specs_with_kind(tree: &UseTree, f: &mut impl FnMut(String, String, bool)) {
    match tree {
        UseTree::Path(p) => collect_use_leaf_specs_with_kind(&p.tree, f),
        UseTree::Name(n) => {
            let name = n.ident.to_string();
            f(name.clone(), name, false);
        }
        UseTree::Rename(r) => f(
            r.ident.to_string(),
            format!("{} as {}", r.ident, r.rename),
            true,
        ),
        UseTree::Group(g) => {
            for item in &g.items {
                collect_use_leaf_specs_with_kind(item, f);
            }
        }
        UseTree::Glob(_) => {}
    }
}

fn collect_use_glob_prefixes(tree: &UseTree, prefix: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
    match tree {
        UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            collect_use_glob_prefixes(&path.tree, prefix, out);
            prefix.pop();
        }
        UseTree::Group(group) => {
            for item in &group.items {
                collect_use_glob_prefixes(item, prefix, out);
            }
        }
        UseTree::Glob(_) => out.push(prefix.clone()),
        UseTree::Name(_) | UseTree::Rename(_) => {}
    }
}

fn glob_targets_for_prefix(
    prefix: &[String],
    name_to_lib_ident: &HashMap<String, String>,
    item_modules: Option<&BTreeMap<String, BTreeSet<Vec<String>>>>,
) -> BTreeSet<String> {
    if prefix.is_empty() {
        return name_to_lib_ident.values().cloned().collect();
    }
    let Some(item_modules) = item_modules else {
        return BTreeSet::new();
    };
    item_modules
        .iter()
        .filter(|(name, module_paths)| {
            name_to_lib_ident.contains_key(name.as_str())
                && module_paths
                    .iter()
                    .any(|module_path| module_path.starts_with(prefix))
        })
        .filter_map(|(name, _)| name_to_lib_ident.get(name).cloned())
        .collect()
}

fn render_use_line(template: &ItemUse, path: &str) -> String {
    let mut attrs = template
        .attrs
        .iter()
        .map(|a| format!("{}\n", a.to_token_stream()))
        .collect::<String>();
    if path.contains("::*") && !attrs.contains("ambiguous_glob_reexports") {
        attrs.push_str("#[allow(unused_imports, ambiguous_glob_reexports)]\n");
    }
    let vis = template.vis.to_token_stream().to_string();
    if vis.is_empty() {
        format!("{attrs}use {path};")
    } else {
        format!("{attrs}{vis} use {path};")
    }
}

fn dependency_path(from_dir: &Path, to_dir: PathBuf) -> String {
    diff_paths(from_dir, &to_dir)
        .unwrap_or(to_dir)
        .to_string_lossy()
        .replace('\\', "/")
}

fn diff_paths(from_dir: &Path, to_dir: &Path) -> Option<PathBuf> {
    let from = from_dir.components().collect::<Vec<_>>();
    let to = to_dir.components().collect::<Vec<_>>();
    let mut common = 0;
    while common < from.len() && common < to.len() && from[common] == to[common] {
        common += 1;
    }
    if common == 0 {
        return None;
    }
    let mut out = PathBuf::new();
    for component in &from[common..] {
        match component {
            Component::Normal(_) => out.push(".."),
            Component::CurDir => {}
            _ => return None,
        }
    }
    for component in &to[common..] {
        out.push(component.as_os_str());
    }
    if out.as_os_str().is_empty() {
        Some(PathBuf::from("."))
    } else {
        Some(out)
    }
}

fn normalize_member(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().replace('\\', "/")
}

#[allow(dead_code)]
fn _keep_syn_use_tree_imports(_: UseGroup, _: UsePath) {}
