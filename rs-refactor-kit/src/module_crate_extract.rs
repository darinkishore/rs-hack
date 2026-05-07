//! Directory/module-subtree crate extraction.
//!
//! This is the Op C primitive: take an external module subtree such as
//! `src/single_node/mod.rs`, make it the root of a fresh workspace crate, remove
//! the old module declaration/files, and hard-cut consumers to the new crate.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use proc_macro2::Span;
use quote::ToTokens;
use syn::{Attribute, Ident, Item, ItemMod, ItemUse, LitStr, Meta, Visibility};
use toml_edit::{DocumentMut, Item as TomlItem, Value};
use walkdir::WalkDir;

use crate::driver::Refactor;
use crate::fs::{parse_file, render_file, walk_rs_files};

/// A module-subtree extraction plan.
#[derive(Debug, Clone)]
pub struct ModuleCrateExtractSpec {
    /// Workspace root containing the root `Cargo.toml`.
    pub workspace_root: PathBuf,
    /// Source crate path, relative to `workspace_root`.
    pub source_crate_path: PathBuf,
    /// Source package name, e.g. `firkin-runtime`.
    pub source_package: String,
    /// Source lib identifier, e.g. `firkin_runtime`.
    pub source_lib_ident: String,
    /// Module path to extract, e.g. `["single_node"]`.
    pub module_path: Vec<String>,
    /// Destination crate.
    pub target: TargetModuleCrateSpec,
}

/// Destination crate for a module-subtree extraction.
#[derive(Debug, Clone)]
pub struct TargetModuleCrateSpec {
    /// Destination package name.
    pub package: String,
    /// Destination lib identifier used in Rust paths.
    pub lib_ident: String,
    /// Destination crate path, relative to `workspace_root`.
    pub path: PathBuf,
    /// Additional dependency package names to include.
    pub dependencies: Vec<String>,
    /// Additional dev-dependency package names to include.
    pub dev_dependencies: Vec<String>,
}

/// Plan a hard module-subtree extraction without writing it.
pub fn plan_module_crate_extract(spec: &ModuleCrateExtractSpec) -> anyhow::Result<Refactor> {
    validate_spec(spec)?;

    let root = spec
        .workspace_root
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", spec.workspace_root.display()))?;
    let source_dir = root.join(&spec.source_crate_path);
    let source_manifest_path = source_dir.join("Cargo.toml");
    let source_lib_path = source_dir.join("src/lib.rs");
    let source_manifest_text = std::fs::read_to_string(&source_manifest_path)
        .with_context(|| format!("reading {}", source_manifest_path.display()))?;
    let source_manifest = source_manifest_text
        .parse::<DocumentMut>()
        .context("parsing source Cargo.toml")?;
    let module = resolve_module(&source_lib_path, &spec.module_path)?;

    let target_dir = root.join(&spec.target.path);
    let target_src_dir = target_dir.join("src");
    let target_manifest_path = target_dir.join("Cargo.toml");
    let target_lib_path = target_src_dir.join("lib.rs");

    let mut refactor = Refactor::new();

    stage_target_crate(
        &mut refactor,
        spec,
        &module,
        &target_lib_path,
        &target_src_dir,
    )?;
    stage_consumer_rewrites(&mut refactor, spec, &root, &module, &target_dir)?;
    stage_parent_module_update(&mut refactor, spec, &module)?;
    stage_source_module_deletes(&mut refactor, &module)?;
    stage_workspace_manifest(&mut refactor, &root, spec)?;

    if target_manifest_path.exists() {
        let before = std::fs::read_to_string(&target_manifest_path)
            .with_context(|| format!("reading {}", target_manifest_path.display()))?;
        let after = update_manifest_dependencies(
            &before,
            target_manifest_path
                .parent()
                .expect("target manifest has parent"),
            &root,
            spec,
            true,
            false,
            false,
        )?;
        refactor.update(target_manifest_path, before, after);
    } else {
        let manifest = render_target_manifest(
            spec,
            &source_manifest,
            source_manifest_path.parent().unwrap_or(&source_dir),
            &target_dir,
            &root,
        )?;
        refactor.create(target_manifest_path, manifest);
    }

    Ok(refactor)
}

fn validate_spec(spec: &ModuleCrateExtractSpec) -> anyhow::Result<()> {
    if spec.module_path.is_empty() {
        bail!("module extraction spec must include a module_path");
    }
    if spec.source_package == spec.target.package {
        bail!("target package must differ from source package");
    }
    if spec.source_lib_ident == spec.target.lib_ident {
        bail!("target lib ident must differ from source lib ident");
    }
    Ok(())
}

fn stage_target_crate(
    refactor: &mut Refactor,
    spec: &ModuleCrateExtractSpec,
    module: &ResolvedModule,
    target_lib_path: &Path,
    target_src_dir: &Path,
) -> anyhow::Result<()> {
    if target_lib_path.exists() {
        bail!(
            "target crate lib already exists; module extraction is a hard create: {}",
            target_lib_path.display()
        );
    }

    let root_text = std::fs::read_to_string(&module.module_file)
        .with_context(|| format!("reading {}", module.module_file.display()))?;
    let root_text = rewrite_for_target_crate(&root_text, spec);
    refactor.create(target_lib_path.to_path_buf(), root_text);

    for source_path in module_files_to_move(module) {
        if source_path == module.module_file {
            continue;
        }
        let rel = source_path
            .strip_prefix(&module.copy_root)
            .with_context(|| {
                format!(
                    "computing module-relative path for {} under {}",
                    source_path.display(),
                    module.copy_root.display()
                )
            })?;
        if rel == Path::new("mod.rs") {
            continue;
        }
        let before = std::fs::read_to_string(&source_path)
            .with_context(|| format!("reading {}", source_path.display()))?;
        let after = rewrite_for_target_crate(&before, spec);
        refactor.create(target_src_dir.join(rel), after);
    }

    Ok(())
}

fn stage_parent_module_update(
    refactor: &mut Refactor,
    spec: &ModuleCrateExtractSpec,
    module: &ResolvedModule,
) -> anyhow::Result<()> {
    let before = std::fs::read_to_string(&module.parent_file)
        .with_context(|| format!("reading {}", module.parent_file.display()))?;
    let mut file = parse_file(&module.parent_file).map_err(|e| anyhow!("{e}"))?;
    let extracted = module.extracted_segment.as_str();
    file.items
        .retain(|item| !removes_parent_item(item, extracted));
    let mut after = render_file(&file);
    after = rewrite_for_consumer(&after, spec, true);
    refactor.update(module.parent_file.clone(), before, after);
    Ok(())
}

fn removes_parent_item(item: &Item, extracted: &str) -> bool {
    matches!(item, Item::Mod(module) if module.ident == extracted)
}

fn stage_source_module_deletes(
    refactor: &mut Refactor,
    module: &ResolvedModule,
) -> anyhow::Result<()> {
    for path in module_files_to_move(module) {
        let before = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        refactor.delete(path, before);
    }
    Ok(())
}

fn stage_workspace_manifest(
    refactor: &mut Refactor,
    root: &Path,
    spec: &ModuleCrateExtractSpec,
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
    for member in members.iter().filter_map(|item| item.as_str()) {
        if !next
            .iter()
            .any(|m| normalize_member(m) == normalize_member(member))
        {
            next.push(member.to_string());
        }
    }
    let target_member = spec.target.path.to_string_lossy().replace('\\', "/");
    if !next
        .iter()
        .any(|member| normalize_member(member) == normalize_member(&target_member))
    {
        next.push(target_member);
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
    spec: &ModuleCrateExtractSpec,
    root: &Path,
    module: &ResolvedModule,
    target_dir: &Path,
) -> anyhow::Result<()> {
    let mut rewritten_files = BTreeSet::<PathBuf>::new();
    for path in walk_rs_files(root, &[]) {
        if path.starts_with(target_dir) || module.contains_source_path(&path) {
            continue;
        }
        let before = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let in_source_crate = path.starts_with(
            root.join(&spec.source_crate_path)
                .canonicalize()
                .unwrap_or_else(|_| root.join(&spec.source_crate_path)),
        );
        let after = rewrite_for_consumer(&before, spec, in_source_crate);
        if before != after {
            rewritten_files.insert(path.clone());
            refactor.update(path, before, after);
        }
    }

    for manifest_path in find_package_manifests(root) {
        if manifest_path == root.join("Cargo.toml") || manifest_path.starts_with(target_dir) {
            continue;
        }
        let manifest_dir = manifest_path.parent().expect("manifest has parent");
        let mut uses_source = false;
        let mut uses_target = false;
        let mut uses_target_dev = false;
        for rs_path in walk_rs_files(manifest_dir, &[]) {
            if rs_path.starts_with(target_dir) || module.contains_source_path(&rs_path) {
                continue;
            }
            let text = if rewritten_files.contains(&rs_path) {
                rewrite_for_consumer(
                    &std::fs::read_to_string(&rs_path).unwrap_or_default(),
                    spec,
                    rs_path.starts_with(root.join(&spec.source_crate_path)),
                )
            } else {
                std::fs::read_to_string(&rs_path).unwrap_or_default()
            };
            uses_source |= text.contains(&spec.source_lib_ident);
            if text.contains(&spec.target.lib_ident) {
                if is_dev_target_file(manifest_dir, &rs_path) {
                    uses_target_dev = true;
                } else {
                    uses_target = true;
                }
            }
        }

        let before = std::fs::read_to_string(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?;
        let after = update_manifest_dependencies(
            &before,
            manifest_dir,
            root,
            spec,
            uses_target,
            uses_target_dev && !uses_target,
            uses_source,
        )?;
        refactor.update(manifest_path, before, after);
    }

    Ok(())
}

fn render_target_manifest(
    spec: &ModuleCrateExtractSpec,
    source_manifest: &DocumentMut,
    source_manifest_dir: &Path,
    target_manifest_dir: &Path,
    root: &Path,
) -> anyhow::Result<String> {
    let mut doc = DocumentMut::new();
    doc["package"] = source_manifest["package"].clone();
    doc["package"]["name"] = toml_edit::value(&spec.target.package);
    let mut lib = toml_edit::Table::new();
    lib["name"] = toml_edit::value(&spec.target.lib_ident);
    lib["path"] = toml_edit::value("src/lib.rs");
    doc["lib"] = TomlItem::Table(lib);
    if let Some(features) = source_manifest.get("features") {
        doc["features"] = features.clone();
    }

    let source_deps = source_manifest
        .get("dependencies")
        .and_then(TomlItem::as_table);
    let mut deps = toml_edit::Table::new();
    for package in &spec.target.dependencies {
        insert_dependency_from_source_or_workspace(
            &mut deps,
            package,
            source_deps,
            source_manifest_dir,
            target_manifest_dir,
            root,
        );
    }
    doc["dependencies"] = TomlItem::Table(deps);

    let source_dev_deps = source_manifest
        .get("dev-dependencies")
        .and_then(TomlItem::as_table);
    if !spec.target.dev_dependencies.is_empty() {
        let mut dev_deps = toml_edit::Table::new();
        for package in &spec.target.dev_dependencies {
            insert_dependency_from_source_or_workspace(
                &mut dev_deps,
                package,
                source_dev_deps,
                source_manifest_dir,
                target_manifest_dir,
                root,
            );
        }
        doc["dev-dependencies"] = TomlItem::Table(dev_deps);
    }

    Ok(doc.to_string())
}

fn update_manifest_dependencies(
    before: &str,
    manifest_dir: &Path,
    root: &Path,
    spec: &ModuleCrateExtractSpec,
    needs_target: bool,
    needs_target_dev: bool,
    keep_source: bool,
) -> anyhow::Result<String> {
    let mut doc = before
        .parse::<DocumentMut>()
        .context("parsing Cargo.toml")?;
    if !keep_source {
        for table_name in ["dependencies", "dev-dependencies"] {
            if let Some(table) = doc.get_mut(table_name).and_then(TomlItem::as_table_mut) {
                table.remove(&spec.source_package);
            }
        }
    }
    if needs_target {
        if !doc.get("dependencies").is_some_and(|item| item.is_table()) {
            doc["dependencies"] = toml_edit::table();
        }
        let deps = doc["dependencies"]
            .as_table_mut()
            .ok_or_else(|| anyhow!("Cargo.toml has non-table [dependencies]"))?;
        let dep_path = dependency_path(manifest_dir, root.join(&spec.target.path));
        deps.insert(&spec.target.package, path_dependency_value(&dep_path));
    }
    if needs_target_dev {
        if !doc
            .get("dev-dependencies")
            .is_some_and(|item| item.is_table())
        {
            doc["dev-dependencies"] = toml_edit::table();
        }
        let dev_deps = doc["dev-dependencies"]
            .as_table_mut()
            .ok_or_else(|| anyhow!("Cargo.toml has non-table [dev-dependencies]"))?;
        let dep_path = dependency_path(manifest_dir, root.join(&spec.target.path));
        dev_deps.insert(&spec.target.package, path_dependency_value(&dep_path));
    }
    Ok(doc.to_string())
}

fn is_dev_target_file(manifest_dir: &Path, rs_path: &Path) -> bool {
    let Ok(rel) = rs_path.strip_prefix(manifest_dir) else {
        return false;
    };
    matches!(
        rel.components().next(),
        Some(Component::Normal(name))
            if name == "tests" || name == "benches" || name == "examples"
    )
}

fn rewrite_for_target_crate(text: &str, spec: &ModuleCrateExtractSpec) -> String {
    let module_path = spec.module_path.join("::");
    let mut out = text.replace(&format!("crate::{module_path}::"), "crate::");
    out = out.replace(
        &format!("{}::{module_path}::", spec.source_lib_ident),
        &format!("{}::", spec.target.lib_ident),
    );
    out
}

fn rewrite_for_consumer(
    text: &str,
    spec: &ModuleCrateExtractSpec,
    in_source_crate: bool,
) -> String {
    let module_path = spec.module_path.join("::");
    let module_segment = spec
        .module_path
        .last()
        .expect("validated module path is non-empty");
    let mut out = text.replace(
        &format!("{}::{module_path}::", spec.source_lib_ident),
        &format!("{}::", spec.target.lib_ident),
    );
    out = replace_bounded_path(
        &out,
        &format!("{}::{module_path}", spec.source_lib_ident),
        &spec.target.lib_ident,
    );
    if in_source_crate {
        out = out.replace(
            &format!("crate::{module_path}::"),
            &format!("{}::", spec.target.lib_ident),
        );
        out = replace_bounded_path(
            &out,
            &format!("crate::{module_path}"),
            &spec.target.lib_ident,
        );
        out = out.replace(
            &format!("use {module_segment}::"),
            &format!("use {}::", spec.target.lib_ident),
        );
    }
    if text.contains(&format!("{}::{module_path}", spec.source_lib_ident)) {
        out = replace_bounded_path(
            &out,
            &format!("{module_segment}::"),
            &format!("{}::", spec.target.lib_ident),
        );
    }
    restore_source_glob_facades(&out, spec)
}

fn restore_source_glob_facades(text: &str, spec: &ModuleCrateExtractSpec) -> String {
    let Ok(mut file) = syn::parse_file(text) else {
        return text.to_owned();
    };
    if insert_source_glob_facades(&mut file.items, spec) {
        render_file(&file)
    } else {
        text.to_owned()
    }
}

fn insert_source_glob_facades(items: &mut Vec<Item>, spec: &ModuleCrateExtractSpec) -> bool {
    let module_segment = spec
        .module_path
        .last()
        .expect("validated module path is non-empty");
    let has_facade = items
        .iter()
        .any(|item| matches!(item, Item::Mod(module) if module.ident == module_segment));
    let mut changed = false;
    let mut out = Vec::with_capacity(items.len());
    for mut item in std::mem::take(items) {
        if let Item::Mod(module) = &mut item
            && let Some((_, inner)) = &mut module.content
            && insert_source_glob_facades(inner, spec)
        {
            changed = true;
        }
        if !has_facade
            && let Item::Use(item_use) = &item
            && is_visible_source_glob_reexport(item_use, &spec.source_lib_ident)
        {
            out.push(render_source_glob_facade(item_use, spec));
            changed = true;
        }
        out.push(item);
    }
    *items = out;
    changed
}

fn is_visible_source_glob_reexport(item: &ItemUse, source_lib_ident: &str) -> bool {
    if !matches!(item.vis, Visibility::Public(_) | Visibility::Restricted(_)) {
        return false;
    }
    let syn::UseTree::Path(path) = &item.tree else {
        return false;
    };
    path.ident == source_lib_ident && matches!(&*path.tree, syn::UseTree::Glob(_))
}

fn render_source_glob_facade(item: &ItemUse, spec: &ModuleCrateExtractSpec) -> Item {
    let module_ident = Ident::new(
        spec.module_path
            .last()
            .expect("validated module path is non-empty"),
        Span::call_site(),
    );
    let target_ident = Ident::new(&spec.target.lib_ident, Span::call_site());
    let vis = &item.vis;
    let mut facade: Item = syn::parse_quote! {
        #vis mod #module_ident {
            #[allow(unused_imports, ambiguous_glob_reexports)]
            #vis use #target_ident::*;
        }
    };
    if let Item::Mod(module) = &mut facade {
        let mut attrs = item.attrs.clone();
        if !attrs.iter().any(|attr| {
            attr.path().is_ident("allow")
                && attr.to_token_stream().to_string().contains("missing_docs")
        }) {
            attrs.push(syn::parse_quote!(#[allow(missing_docs)]));
        }
        module.attrs = attrs;
    }
    facade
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
        let from_is_path_prefix = from.ends_with("::");
        if before.is_some_and(is_ident_or_colon)
            || (!from_is_path_prefix
                && after.is_some_and(is_ident_or_colon)
                && !after_is_path_continuation)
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

fn resolve_module(lib_path: &Path, module_path: &[String]) -> anyhow::Result<ResolvedModule> {
    let mut parent_file = lib_path.to_path_buf();
    let mut search_dir = lib_path
        .parent()
        .ok_or_else(|| anyhow!("source lib path has no parent: {}", lib_path.display()))?
        .to_path_buf();
    let mut module_file = None;
    for segment in module_path {
        let parent = parse_file(&parent_file).map_err(|e| anyhow!("{e}"))?;
        let module = parent
            .items
            .iter()
            .find_map(|item| match item {
                Item::Mod(module) if module.ident == segment => Some(module),
                _ => None,
            })
            .ok_or_else(|| {
                anyhow!(
                    "module `{segment}` is not declared in {}",
                    parent_file.display()
                )
            })?;
        let resolved = resolve_external_module_file(&search_dir, module)?;
        module_file = Some(resolved.clone());
        search_dir = nested_module_search_dir(&resolved);
        if segment != module_path.last().expect("non-empty module path") {
            parent_file = resolved;
        }
    }
    let module_file = module_file.expect("non-empty module path resolves a file");
    let copy_root = module_copy_root(&module_file);
    Ok(ResolvedModule {
        parent_file,
        module_file,
        copy_root,
        extracted_segment: module_path.last().expect("non-empty module path").clone(),
    })
}

fn resolve_external_module_file(
    module_search_dir: &Path,
    module: &ItemMod,
) -> anyhow::Result<PathBuf> {
    if module.content.is_some() {
        bail!(
            "module `{}` is inline; module-crate extraction currently requires an external module file",
            module.ident
        );
    }
    if let Some(path_attr) = path_attr_value(&module.attrs)? {
        let path = module_search_dir.join(path_attr.value());
        if path.exists() {
            return Ok(path);
        }
        bail!(
            "module `{}` uses #[path = {:?}] but {} does not exist",
            module.ident,
            path_attr.value(),
            path.display()
        );
    }

    let ident = module.ident.to_string();
    let flat = module_search_dir.join(format!("{ident}.rs"));
    if flat.exists() {
        return Ok(flat);
    }
    let nested = module_search_dir.join(&ident).join("mod.rs");
    if nested.exists() {
        return Ok(nested);
    }
    bail!(
        "module `{}` declared without inline body, but neither {} nor {} exists",
        module.ident,
        flat.display(),
        nested.display()
    );
}

fn nested_module_search_dir(module_file: &Path) -> PathBuf {
    if module_file.file_name().and_then(|name| name.to_str()) == Some("mod.rs") {
        module_file
            .parent()
            .expect("mod.rs module file has parent")
            .to_path_buf()
    } else {
        module_file.with_extension("")
    }
}

fn module_copy_root(module_file: &Path) -> PathBuf {
    if module_file.file_name().and_then(|name| name.to_str()) == Some("mod.rs") {
        module_file
            .parent()
            .expect("mod.rs module file has parent")
            .to_path_buf()
    } else {
        module_file.with_extension("")
    }
}

fn module_files_to_move(module: &ResolvedModule) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if module.module_file.exists() {
        out.push(module.module_file.clone());
    }
    if module.copy_root.exists() {
        for entry in WalkDir::new(&module.copy_root)
            .into_iter()
            .filter_map(|entry| entry.ok())
        {
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                out.push(path.to_path_buf());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn path_attr_value(attrs: &[Attribute]) -> anyhow::Result<Option<LitStr>> {
    for attr in attrs {
        if !attr.path().is_ident("path") {
            continue;
        }
        let Meta::NameValue(name_value) = &attr.meta else {
            bail!("expected #[path = \"...\"] attribute");
        };
        let syn::Expr::Lit(expr_lit) = &name_value.value else {
            bail!("expected string literal in #[path = \"...\"] attribute");
        };
        let syn::Lit::Str(lit) = &expr_lit.lit else {
            bail!("expected string literal in #[path = \"...\"] attribute");
        };
        return Ok(Some(lit.clone()));
    }
    Ok(None)
}

fn find_package_manifests(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root)
        .into_iter()
        .filter_map(|entry| entry.ok())
    {
        let path = entry.path();
        if path.file_name().and_then(|name| name.to_str()) == Some("Cargo.toml") {
            out.push(path.to_path_buf());
        }
    }
    out.sort();
    out
}

fn insert_dependency_from_source_or_workspace(
    table: &mut toml_edit::Table,
    package: &str,
    source_table: Option<&toml_edit::Table>,
    source_manifest_dir: &Path,
    target_manifest_dir: &Path,
    root: &Path,
) {
    if table.contains_key(package) {
        return;
    }
    if let Some(item) = source_table.and_then(|source| source.get(package)) {
        table.insert(
            package,
            rebase_source_dependency(item, source_manifest_dir, target_manifest_dir),
        );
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

fn workspace_dependency_value() -> TomlItem {
    let mut table = toml_edit::InlineTable::new();
    table.insert("workspace", Value::from(true));
    TomlItem::Value(Value::InlineTable(table))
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

fn path_dependency_value(path: &str) -> TomlItem {
    let mut table = toml_edit::InlineTable::new();
    table.insert("path", Value::from(path));
    table.insert("version", Value::from("0.1.0"));
    TomlItem::Value(Value::InlineTable(table))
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

#[derive(Debug, Clone)]
struct ResolvedModule {
    parent_file: PathBuf,
    module_file: PathBuf,
    copy_root: PathBuf,
    extracted_segment: String,
}

impl ResolvedModule {
    fn contains_source_path(&self, path: &Path) -> bool {
        path == self.module_file || path.starts_with(&self.copy_root)
    }
}
