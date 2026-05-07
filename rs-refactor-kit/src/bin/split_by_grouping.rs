//! `split-by-grouping` — driver binary that reads a TOML grouping file and applies a
//! structured module split using `rs-refactor-kit`.
//!
//! Usage:
//!
//! ```text
//! split-by-grouping --spec runtime-split.toml             # dry-run, prints unified diff
//! split-by-grouping --spec runtime-split.toml --apply     # writes files
//! split-by-grouping --spec runtime-split.toml --apply \
//!     --cargo-check crates/runtime --package firkin-runtime
//! ```
//!
//! Spec file shape:
//!
//! ```toml
//! [refactor]
//! input = "crates/runtime/src/lib.rs"
//! reexport_policy = "glob"     # "glob" (default) or "none"
//!
//! [modules.disk_pressure]
//! items = ["DiskPressureProbe", "HostDiskPressureProbe"]
//! extra_uses = ["use std::time::Duration;"]    # optional
//!
//! [modules.preflight]
//! items = ["RuntimePreflight", "RuntimePreflightReport"]
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use clap::Parser;
use quote::ToTokens;
use rs_refactor_kit::driver::{Refactor, read_or_empty};
use rs_refactor_kit::fs::{parse_file, render_file};
use rs_refactor_kit::imports::{collect_uses, plan_imports};
use rs_refactor_kit::items::{ItemBundle, extract_bundles, item_name};
use rs_refactor_kit::module::{ReexportPolicy, declare_submodule, render_module};
use rs_refactor_kit::oracle::{error_summary, errors_only, run_cargo_check_with_import_fixups};
use rs_refactor_kit::visibility::{analyze_visibility, apply_visibility_bumps};
use serde::Deserialize;
use syn::visit::Visit;
use syn::visit_mut::VisitMut;
use syn::{Item, ItemUse, UseTree};

#[derive(Parser, Debug)]
#[command(
    name = "split-by-grouping",
    about = "Split a monolithic .rs file into modules per a TOML grouping spec."
)]
struct Cli {
    /// Path to the grouping TOML spec.
    #[arg(long)]
    spec: PathBuf,

    /// Apply changes to disk. Without this flag, only a unified diff is printed.
    #[arg(long)]
    apply: bool,

    /// After applying, run `cargo check` in this crate dir.
    #[arg(long)]
    cargo_check: Option<PathBuf>,

    /// Optional `-p NAME` to pass to `cargo check`.
    #[arg(long)]
    package: Option<String>,

    /// Print module-by-module summaries (counts, visibility verdicts) before the diff.
    #[arg(long)]
    verbose: bool,
}

#[derive(Debug, Deserialize)]
struct Spec {
    refactor: RefactorSpec,
    #[serde(default)]
    modules: BTreeMap<String, ModuleSpec>,
}

#[derive(Debug, Deserialize)]
struct RefactorSpec {
    input: PathBuf,
    #[serde(default)]
    parent_output: Option<PathBuf>,
    #[serde(default)]
    output_dir: Option<PathBuf>,
    #[serde(default)]
    follow_referenced_items: bool,
    #[serde(default = "default_reexport")]
    reexport_policy: String,
}

fn default_reexport() -> String {
    "glob".into()
}

#[derive(Debug, Deserialize, Default)]
struct ModuleSpec {
    #[serde(default)]
    items: Vec<String>,
    #[serde(default)]
    extra_uses: Vec<String>,
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let spec_text = std::fs::read_to_string(&cli.spec)
        .with_context(|| format!("reading spec {}", cli.spec.display()))?;
    let spec: Spec = toml::from_str(&spec_text).context("parsing spec TOML")?;

    let policy = match spec.refactor.reexport_policy.as_str() {
        "glob" => ReexportPolicy::GlobReexport,
        "none" => ReexportPolicy::NoReexport,
        other => bail!("unknown reexport_policy {other:?} (expected \"glob\" or \"none\")"),
    };

    let spec_dir = cli
        .spec
        .canonicalize()
        .with_context(|| format!("canonicalizing spec path {}", cli.spec.display()))?
        .parent()
        .ok_or_else(|| anyhow!("spec has no parent dir"))?
        .to_path_buf();
    let input_abs = if spec.refactor.input.is_absolute() {
        spec.refactor.input.clone()
    } else {
        spec_dir.join(&spec.refactor.input)
    };
    let input_abs = input_abs
        .canonicalize()
        .with_context(|| format!("resolving input path {}", input_abs.display()))?;
    let input_parent_dir = input_abs
        .parent()
        .ok_or_else(|| anyhow!("input has no parent dir"))?
        .to_path_buf();
    let parent_output_abs = spec
        .refactor
        .parent_output
        .as_ref()
        .map(|path| absolutize(&spec_dir, path))
        .unwrap_or_else(|| input_abs.clone());
    let module_dir = spec
        .refactor
        .output_dir
        .as_ref()
        .map(|path| absolutize(&spec_dir, path))
        .unwrap_or_else(|| {
            parent_output_abs
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| input_parent_dir.clone())
        });
    let base_module_path = infer_base_module_path(&parent_output_abs);
    let original_file = parse_file(&input_abs).map_err(|e| anyhow!("{e}"))?;
    let external_modules = load_external_modules(&original_file, &input_parent_dir)?;
    let external_residue_items: Vec<Item> = external_modules
        .iter()
        .flat_map(|module| module.file.items.iter().cloned())
        .collect();
    let external_module_exports: HashMap<String, HashSet<String>> = external_modules
        .iter()
        .map(|module| (module.name.clone(), module.public_names.clone()))
        .collect();

    let module_specs = &spec.modules;
    if module_specs.is_empty() {
        bail!("spec defines no modules");
    }

    // Build the name → module mapping.
    let mut name_to_module: HashMap<String, String> = HashMap::new();
    for (mod_name, ms) in module_specs {
        for item in &ms.items {
            if let Some(prior) = name_to_module.insert(item.clone(), mod_name.clone()) {
                bail!("item `{item}` listed in both `{prior}` and `{mod_name}`");
            }
        }
    }
    if spec.refactor.follow_referenced_items {
        expand_referenced_item_closure(&original_file, &mut name_to_module);
    }

    // Cross-check: every item the spec mentions must exist in the input file as a top-level
    // named item.
    let names_in_file: std::collections::HashSet<String> = original_file
        .items
        .iter()
        .filter_map(item_name)
        .map(|(n, _)| n)
        .collect();
    let mut missing: Vec<String> = name_to_module
        .keys()
        .filter(|n| !names_in_file.contains(n.as_str()))
        .cloned()
        .collect();
    missing.sort();
    if !missing.is_empty() {
        bail!(
            "spec lists {} item(s) not present in {}: {}",
            missing.len(),
            input_abs.display(),
            missing.join(", ")
        );
    }

    // Extract bundles for the union of all targeted items.
    let target_names: Vec<String> = name_to_module.keys().cloned().collect();
    let (mut bundles, mut residue_items) = extract_bundles(&original_file, Some(&target_names));
    if cli.verbose {
        eprintln!(
            "extracted {} bundle(s) ({} item(s) total); residue retains {} item(s)",
            bundles.len(),
            target_names.len(),
            residue_items.len()
        );
    }

    // Build residue (name, tokens) for visibility analysis. Named items use their own name;
    // anonymous items (impl blocks for external types like `impl Trait for ext::Foo`) get
    // a synthetic anchor name so the analyzer still scans their tokens and bumps any
    // bundle item they reference.
    use quote::ToTokens;
    let residue_named: Vec<(String, proc_macro2::TokenStream)> = residue_items
        .iter()
        .enumerate()
        .map(|(idx, i)| {
            let name = rs_refactor_kit::items::item_name(i)
                .map(|(n, _)| n)
                .unwrap_or_else(|| format!("__residue_anon_{idx}__"));
            (name, i.to_token_stream())
        })
        .collect();
    let mut visibility_residue_named = residue_named.clone();
    visibility_residue_named.extend(external_modules.iter().map(|module| {
        (
            format!("__external_mod_{}__", module.name),
            file_items_tokens(&module.file),
        )
    }));

    // Visibility analysis + bumps. Module-aware so intra-module sibling references don't
    // unnecessarily bump items to `pub(crate)`. Residue tokens are passed so:
    //   - bundle items referenced from residue get bumped (so the residue can keep calling them
    //     after the moved item is no longer in the parent file), and
    //   - residue items referenced from bundles get bumped (so the moved bundle can write `use
    //     crate::CONST_NAME;` to reach them).
    let verdicts = analyze_visibility(&bundles, Some(&name_to_module), &visibility_residue_named);
    apply_visibility_bumps(&mut bundles, &verdicts);
    rs_refactor_kit::visibility::apply_visibility_bumps_to_residue(&mut residue_items, &verdicts);

    // Member-visibility bumps: struct fields + inherent impl methods accessed cross-module.
    // Build a name → module map that includes residue items pointing at the empty-string
    // module sentinel that members.rs uses.
    let mut full_module_map: HashMap<String, String> = name_to_module.clone();
    for (rname, _) in &residue_named {
        full_module_map.entry(rname.clone()).or_default();
    }
    let member_report = rs_refactor_kit::members::apply_member_visibility_bumps_with_extra_residue(
        &mut bundles,
        &mut residue_items,
        &external_residue_items,
        &full_module_map,
    );
    if cli.verbose
        && (!member_report.fields_bumped.is_empty() || !member_report.methods_bumped.is_empty())
    {
        eprintln!(
            "member-visibility bumps: {} field(s), {} method(s)",
            member_report.fields_bumped.len(),
            member_report.methods_bumped.len()
        );
        for (s, f) in &member_report.fields_bumped {
            eprintln!("  field: {s}.{f}");
        }
        for (s, m) in &member_report.methods_bumped {
            eprintln!("  method: {s}::{m}");
        }
    }

    // Type-leak follow-pass: pub(crate) fields/fns may reference still-private types.
    // Run after the member bumps because that pass is what creates new pub(crate) fields.
    let leak_bumped = rs_refactor_kit::visibility::fix_type_leaks(&mut bundles, &mut residue_items);
    if cli.verbose && !leak_bumped.is_empty() {
        eprintln!(
            "type-leak follow-bumps to pub(crate): {} item(s)",
            leak_bumped.len()
        );
        for n in &leak_bumped {
            eprintln!("  - {n}");
        }
    }

    let bumped: Vec<&String> = verdicts
        .iter()
        .filter(|(_, v)| matches!(v, rs_refactor_kit::visibility::VisVerdict::BumpToPubCrate))
        .map(|(k, _)| k)
        .collect();
    if cli.verbose && !bumped.is_empty() {
        eprintln!("visibility-bumped to pub(crate): {} item(s)", bumped.len());
        for n in &bumped {
            eprintln!("  - {n}");
        }
    }

    // Plan imports per bundle.
    let source_uses = collect_uses(&original_file);
    let plans = plan_imports(&bundles, &source_uses, &bundles);

    // Group bundles per target module so we can render each module file once.
    let bundles_by_module: BTreeMap<String, Vec<usize>> = {
        let mut out: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (idx, b) in bundles.iter().enumerate() {
            let target = name_to_module
                .get(&b.name)
                .expect("we filtered the spec earlier");
            out.entry(target.clone()).or_default().push(idx);
        }
        out
    };

    // Build a name → cfg attrs lookup for sibling and residue uses. Items defined under
    // `#[cfg(feature = "X")]` need their imports gated the same way.
    let mut name_cfg_attrs: HashMap<String, Vec<syn::Attribute>> = HashMap::new();
    let mut ungated_names: HashSet<String> = HashSet::new();
    for b in &bundles {
        let cfgs = rs_refactor_kit::visibility::item_cfg_attrs(&b.item);
        record_name_cfg_attrs(
            &mut name_cfg_attrs,
            &mut ungated_names,
            b.name.clone(),
            cfgs,
        );
    }
    for item in &residue_items {
        if let Some((name, _)) = rs_refactor_kit::items::item_name(item) {
            let cfgs = rs_refactor_kit::visibility::item_cfg_attrs(item);
            record_name_cfg_attrs(&mut name_cfg_attrs, &mut ungated_names, name, cfgs);
        }
    }

    let residue_names: std::collections::HashSet<String> =
        residue_named.iter().map(|(n, _)| n.clone()).collect();
    // Modules can only be referenced via path syntax (`foo::Bar`). A bare ident `foo`
    // could be a function parameter or local binding that happens to share a name with
    // a residue module — we must not emit `use crate::foo;` for that. Track which
    // residue names are modules so the per-bundle pass can require path-prefix evidence
    // before emitting a use for them.
    let residue_module_names: std::collections::HashSet<String> = residue_items
        .iter()
        .filter_map(|i| match i {
            Item::Mod(m) => Some(m.ident.to_string()),
            _ => None,
        })
        .collect();
    let public_local_module_reexports =
        collect_public_local_module_reexports(&residue_items, &residue_module_names);

    // Per-bundle: the set of residue item names this bundle references.
    let bundle_residue_refs: Vec<std::collections::BTreeSet<String>> = bundles
        .iter()
        .map(|b| {
            let mut idents = std::collections::HashSet::new();
            collect_idents_in_bundle(b, &mut idents);
            let mut path_prefixes = std::collections::HashSet::new();
            collect_path_prefixes_in_bundle(b, &mut path_prefixes);
            residue_names
                .iter()
                .filter(|name| name.as_str() != b.name)
                .filter(|name| {
                    if residue_module_names.contains(name.as_str()) {
                        path_prefixes.contains(name.as_str())
                    } else {
                        idents.contains(name.as_str())
                    }
                })
                .cloned()
                .collect()
        })
        .collect();
    let bundle_local_module_refs: Vec<BTreeMap<String, std::collections::BTreeSet<String>>> =
        bundles
            .iter()
            .map(|b| {
                let refs = bundle_unqualified_reference_idents(b, &residue_module_names);
                external_module_exports
                    .iter()
                    .filter_map(|(module, names)| {
                        let needed: std::collections::BTreeSet<String> =
                            names.intersection(&refs).cloned().collect();
                        (!needed.is_empty()).then(|| (module.clone(), needed))
                    })
                    .collect()
            })
            .collect();

    // Stage changes.
    let mut refactor = Refactor::new();
    for (mod_name, idxs) in &bundles_by_module {
        let module_bundles: Vec<ItemBundle> = idxs.iter().map(|i| bundles[*i].clone()).collect();
        let module_plans: Vec<&rs_refactor_kit::imports::ImportPlan> =
            idxs.iter().map(|i| &plans[*i]).collect();
        // Merge plans: union siblings/residue refs; concat external in plan order then
        // deduplicate by *bound name* to avoid emitting `use foo::{A, B}; use foo::{B, C};`
        // when two bundles in this module each pruned the same source use to different
        // subsets. Globs are deduplicated by token-stream (they're opaque).
        let mut external_concat: Vec<ItemUse> = Vec::new();
        let mut sibs = std::collections::BTreeSet::new();
        let mut sibling_cfg: BTreeMap<String, Vec<syn::Attribute>> = BTreeMap::new();
        let mut globs_set: BTreeMap<String, ItemUse> = BTreeMap::new();
        let mut residue_refs: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut local_module_refs: BTreeMap<String, std::collections::BTreeSet<String>> =
            BTreeMap::new();
        let mut residue_ref_cfg: BTreeMap<String, Vec<syn::Attribute>> = BTreeMap::new();
        // Names referenced unconditionally in *any* bundle in this module. Used to drop
        // ref-cfg entries: if Foo is cfg-gated in bundle A but unconditional in bundle B,
        // the merged `use crate::other::Foo;` must be unconditional too.
        let mut module_unconditional: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for (idx_in_module, p) in module_plans.iter().enumerate() {
            external_concat.extend(
                p.external
                    .iter()
                    .filter(|u| local_module_use_target(u, &residue_module_names).is_none())
                    .cloned(),
            );
            for s in &p.siblings {
                sibs.insert(s.clone());
            }
            for n in &p.unconditional_refs {
                module_unconditional.insert(n.clone());
            }
            for (name, attrs) in &p.sibling_cfg {
                sibling_cfg
                    .entry(name.clone())
                    .or_insert_with(|| attrs.clone());
            }
            for (name, attrs) in &p.residue_ref_cfg {
                residue_ref_cfg
                    .entry(name.clone())
                    .or_insert_with(|| attrs.clone());
            }
            for u in &p.glob_uses {
                if local_module_use_target(u, &residue_module_names).is_some() {
                    continue;
                }
                globs_set.insert(use_key(u), u.clone());
            }
            let bundle_idx = idxs[idx_in_module];
            for r in &bundle_residue_refs[bundle_idx] {
                residue_refs.insert(r.clone());
            }
            for (module, names) in &bundle_local_module_refs[bundle_idx] {
                local_module_refs
                    .entry(module.clone())
                    .or_default()
                    .extend(names.iter().cloned());
            }
        }
        // If any bundle in this module references the name unconditionally, strip the
        // ref-cfg — the use must be unconditional.
        sibling_cfg.retain(|name, _| !module_unconditional.contains(name));
        residue_ref_cfg.retain(|name, _| !module_unconditional.contains(name));
        let merged_plan = rs_refactor_kit::imports::ImportPlan {
            external: rs_refactor_kit::imports::merge_external_uses(external_concat),
            siblings: sibs,
            sibling_cfg: sibling_cfg.clone(),
            residue_ref_cfg: residue_ref_cfg.clone(),
            unconditional_refs: module_unconditional.clone(),
            glob_uses: globs_set.into_values().collect(),
        };

        // Parse extra_uses from spec.
        let spec_extras = module_specs
            .get(mod_name)
            .map(|ms| &ms.extra_uses)
            .cloned()
            .unwrap_or_default();
        let mut extra_uses: Vec<ItemUse> = local_module_refs
            .iter()
            .filter_map(|(module, names)| {
                render_local_module_import(&base_module_path, module, names)
            })
            .collect();
        extra_uses.extend(
            spec_extras
                .iter()
                .map(|s| {
                    syn::parse_str::<ItemUse>(s)
                        .with_context(|| format!("invalid extra_uses entry: {s}"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
        );

        let pretty_mod_name = mod_name.replace('_', " ");
        // Combine sibling and residue ref-cfg into a single map for the renderer.
        let mut combined_ref_cfg: BTreeMap<String, Vec<syn::Attribute>> = sibling_cfg.clone();
        for (k, v) in &residue_ref_cfg {
            combined_ref_cfg
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
        let inputs = rs_refactor_kit::module::ModuleRenderInputs {
            base_module_path: base_module_path.clone(),
            residue_refs,
            name_cfg_attrs: name_cfg_attrs.clone(),
            ref_cfg_attrs: combined_ref_cfg,
            extra_uses: &extra_uses,
            doc_comment: Some(format!(
                " {pretty_mod_name} — auto-split from the parent module by `split-by-grouping`."
            )),
        };
        let rendered = render_module(
            &module_bundles,
            &merged_plan,
            &name_to_module,
            mod_name,
            &inputs,
        );
        let body = render_file(&rendered);
        let path = module_dir.join(format!("{mod_name}.rs"));
        let before = read_or_empty(&path);
        if before.is_empty() {
            refactor.create(path, body);
        } else {
            refactor.update(path, before, body);
        }
    }

    // Prune residue-side `use` statements: items that moved out of the parent file no
    // longer need their imports here.
    rs_refactor_kit::imports::prune_residue_uses_with_extra_items(
        &mut residue_items,
        &external_residue_items,
    );
    restore_public_local_module_reexports(
        &mut residue_items,
        public_local_module_reexports,
        &residue_module_names,
    );
    let new_module_names: HashSet<String> = bundles_by_module.keys().cloned().collect();
    alias_residue_imports_that_conflict_with_modules(&mut residue_items, &new_module_names);

    // Build the new parent file: original attrs + residue items + new mod decls + reexports.
    let syn::File { shebang, attrs, .. } = original_file;
    let mut new_parent = syn::File {
        shebang,
        attrs,
        items: residue_items,
    };

    // Don't double-declare: skip module names already present as `mod` items in residue.
    let already_declared: std::collections::HashSet<String> = new_parent
        .items
        .iter()
        .filter_map(|i| {
            if let Item::Mod(m) = i {
                Some(m.ident.to_string())
            } else {
                None
            }
        })
        .collect();
    for (mod_name, idxs) in &bundles_by_module {
        if already_declared.contains(mod_name) {
            bail!(
                "module `{mod_name}` is already declared in the parent file — refusing to clobber"
            );
        }
        // Per-module downgrade: if the user asked for `GlobReexport` but every bundle
        // in this module is at most `pub(crate)`, emit `pub(crate) use mod::*;` instead
        // of `pub use mod::*;` — otherwise rustc warns that the glob doesn't reexport
        // anything publicly. `NoReexport` is left alone.
        let module_policy = match policy {
            ReexportPolicy::GlobReexport => {
                let any_truly_pub = idxs.iter().any(|i| {
                    matches!(
                        rs_refactor_kit::visibility::item_visibility(&bundles[*i].item),
                        Some(syn::Visibility::Public(_))
                    )
                });
                if any_truly_pub {
                    ReexportPolicy::GlobReexport
                } else {
                    ReexportPolicy::CrateGlobReexport
                }
            }
            other => other,
        };
        declare_submodule(&mut new_parent, mod_name, module_policy);
    }

    let new_parent_text = render_file(&new_parent);
    if parent_output_abs == input_abs {
        let parent_before = std::fs::read_to_string(&input_abs)
            .with_context(|| format!("reading {}", input_abs.display()))?;
        refactor.update(input_abs, parent_before, new_parent_text);
    } else {
        refactor.create(parent_output_abs, new_parent_text);
        let input_before = std::fs::read_to_string(&input_abs)
            .with_context(|| format!("reading {}", input_abs.display()))?;
        refactor.delete(input_abs, input_before);
    }

    // Print diff (always) and apply if requested.
    if cli.verbose {
        eprintln!("staging {} file change(s)", refactor.len());
    }
    refactor.print_diff();

    if cli.apply {
        refactor.apply().map_err(|e| anyhow!("{e}"))?;
        eprintln!("applied {} file change(s)", refactor.len());
    } else {
        eprintln!("(dry-run; pass --apply to write)");
    }

    if let Some(crate_dir) = &cli.cargo_check {
        eprintln!("running cargo check in {} ...", crate_dir.display());
        let outcome =
            run_cargo_check_with_import_fixups(crate_dir, cli.package.as_deref(), cli.apply)
                .map_err(|e| anyhow!("{e}"))?;
        if outcome.suggested_imports_applied > 0 {
            eprintln!(
                "applied {} compiler-suggested import(s); reran cargo check",
                outcome.suggested_imports_applied
            );
        }
        let diags = outcome.diagnostics;
        let errs = errors_only(&diags);
        if errs.is_empty() {
            eprintln!(
                "✓ cargo check clean ({} warning(s))",
                diags.len() - errs.len()
            );
        } else {
            let summary = error_summary(&diags);
            eprintln!("✗ cargo check produced {} error(s):", errs.len());
            for (code, count) in summary {
                eprintln!("  {count:4}  {code}");
            }
            for e in errs.iter().take(20) {
                eprintln!(
                    "    {}:{}:{}  [{}] {}",
                    e.file.as_deref().unwrap_or("?"),
                    e.line.unwrap_or(0),
                    e.column.unwrap_or(0),
                    e.code.as_deref().unwrap_or("-"),
                    short(&e.message)
                );
            }
            std::process::exit(2);
        }
    }
    Ok(())
}

fn use_key(u: &ItemUse) -> String {
    u.to_token_stream().to_string()
}

fn record_name_cfg_attrs(
    name_cfg_attrs: &mut HashMap<String, Vec<syn::Attribute>>,
    ungated_names: &mut HashSet<String>,
    name: String,
    cfgs: Vec<syn::Attribute>,
) {
    if ungated_names.contains(&name) {
        return;
    }
    if cfgs.is_empty() {
        name_cfg_attrs.remove(&name);
        ungated_names.insert(name);
        return;
    }
    if let Some(existing) = name_cfg_attrs.get(&name) {
        if cfg_attr_key(existing) == cfg_attr_key(&cfgs) {
            return;
        }
        name_cfg_attrs.remove(&name);
        ungated_names.insert(name);
        return;
    }
    name_cfg_attrs.insert(name, cfgs);
}

fn cfg_attr_key(attrs: &[syn::Attribute]) -> String {
    attrs
        .iter()
        .map(|attr| attr.to_token_stream().to_string())
        .collect::<Vec<_>>()
        .join("|")
}

fn alias_residue_imports_that_conflict_with_modules(
    items: &mut [Item],
    module_names: &HashSet<String>,
) {
    if module_names.is_empty() {
        return;
    }

    let mut taken = module_names.clone();
    for item in items.iter() {
        if let Some((name, _)) = item_name(item) {
            taken.insert(name);
        }
        if let Item::Use(item) = item {
            taken.extend(use_tree_bound_names(&item.tree));
        }
    }

    let mut renames = Vec::<(String, String)>::new();
    for item in items.iter_mut() {
        let Item::Use(item) = item else {
            continue;
        };
        for name in use_tree_bound_names(&item.tree) {
            if !module_names.contains(&name) {
                continue;
            }
            let alias = unique_import_alias(&name, &mut taken);
            if alias_use_tree_binding(&mut item.tree, &name, &alias) {
                renames.push((name, alias));
            }
        }
    }

    if renames.is_empty() {
        return;
    }
    for item in items {
        if matches!(item, Item::Use(_)) {
            continue;
        }
        let mut visitor = LeadingPathRename { renames: &renames };
        visitor.visit_item_mut(item);
    }
}

fn unique_import_alias(name: &str, taken: &mut HashSet<String>) -> String {
    let base = format!("{name}_import");
    if taken.insert(base.clone()) {
        return base;
    }
    for idx in 2.. {
        let alias = format!("{base}_{idx}");
        if taken.insert(alias.clone()) {
            return alias;
        }
    }
    unreachable!("unbounded alias search must return")
}

fn use_tree_bound_names(tree: &UseTree) -> Vec<String> {
    fn walk(tree: &UseTree, out: &mut Vec<String>) {
        match tree {
            UseTree::Path(path) => walk(&path.tree, out),
            UseTree::Name(name) => out.push(name.ident.to_string()),
            UseTree::Rename(rename) => {
                let bound = rename.rename.to_string();
                if bound != "_" {
                    out.push(bound);
                }
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    walk(item, out);
                }
            }
            UseTree::Glob(_) => {}
        }
    }

    let mut out = Vec::new();
    walk(tree, &mut out);
    out
}

fn alias_use_tree_binding(tree: &mut UseTree, name: &str, alias: &str) -> bool {
    match tree {
        UseTree::Path(path) => alias_use_tree_binding(&mut path.tree, name, alias),
        UseTree::Name(use_name) if use_name.ident == name => {
            let source = use_name.ident.to_string();
            *tree = syn::parse_str::<UseTree>(&format!("{source} as {alias}"))
                .expect("generated use alias parses");
            true
        }
        UseTree::Rename(rename) if rename.rename == name => {
            rename.rename = syn::Ident::new(alias, rename.rename.span());
            true
        }
        UseTree::Group(group) => {
            let mut changed = false;
            for item in &mut group.items {
                changed |= alias_use_tree_binding(item, name, alias);
            }
            changed
        }
        _ => false,
    }
}

struct LeadingPathRename<'a> {
    renames: &'a [(String, String)],
}

impl VisitMut for LeadingPathRename<'_> {
    fn visit_path_mut(&mut self, path: &mut syn::Path) {
        if let Some(first) = path.segments.first_mut() {
            let current = first.ident.to_string();
            if let Some((_, replacement)) = self.renames.iter().find(|(name, _)| *name == current) {
                first.ident = syn::Ident::new(replacement, first.ident.span());
            }
        }
        syn::visit_mut::visit_path_mut(self, path);
    }
}

fn collect_public_local_module_reexports(
    items: &[Item],
    local_modules: &std::collections::HashSet<String>,
) -> Vec<(String, ItemUse)> {
    items
        .iter()
        .filter_map(|item| {
            let Item::Use(item) = item else {
                return None;
            };
            if !matches!(item.vis, syn::Visibility::Public(_)) {
                return None;
            }
            local_module_use_target(item, local_modules).map(|module| (module, item.clone()))
        })
        .collect()
}

fn restore_public_local_module_reexports(
    items: &mut Vec<Item>,
    reexports: Vec<(String, ItemUse)>,
    local_modules: &std::collections::HashSet<String>,
) {
    if reexports.is_empty() {
        return;
    }

    let restored_modules: std::collections::HashSet<String> =
        reexports.iter().map(|(module, _)| module.clone()).collect();
    items.retain(|item| {
        let Item::Use(item) = item else {
            return true;
        };
        if !matches!(item.vis, syn::Visibility::Public(_)) {
            return true;
        }
        local_module_use_target(item, local_modules)
            .is_none_or(|module| !restored_modules.contains(&module))
    });

    let mut existing: std::collections::HashSet<String> = items
        .iter()
        .filter_map(|item| match item {
            Item::Use(item) => Some(use_key(item)),
            _ => None,
        })
        .collect();
    let mut insert_at = items
        .iter()
        .rposition(|item| matches!(item, Item::Use(_)))
        .map_or(0, |idx| idx + 1);
    for (_, item) in reexports {
        if existing.insert(use_key(&item)) {
            items.insert(insert_at, Item::Use(item));
            insert_at += 1;
        }
    }
}

fn absolutize(base: &std::path::Path, path: &std::path::Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn infer_base_module_path(parent_output_abs: &Path) -> Vec<String> {
    let components: Vec<String> = parent_output_abs
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => value.to_str().map(ToOwned::to_owned),
            _ => None,
        })
        .collect();
    let Some(src_idx) = components.iter().rposition(|part| part == "src") else {
        return Vec::new();
    };
    let Some(file_name) = components.last() else {
        return Vec::new();
    };
    let mut module_path = components[src_idx + 1..components.len().saturating_sub(1)].to_vec();
    match file_name.as_str() {
        "lib.rs" | "main.rs" | "mod.rs" => {}
        other if other.ends_with(".rs") => {
            module_path.push(other.trim_end_matches(".rs").to_owned());
        }
        _ => {}
    }
    module_path
}

#[derive(Debug, Clone)]
struct ExternalModule {
    name: String,
    file: syn::File,
    public_names: HashSet<String>,
}

fn load_external_modules(
    file: &syn::File,
    parent_dir: &Path,
) -> anyhow::Result<Vec<ExternalModule>> {
    let mut modules = Vec::new();
    for item in &file.items {
        let Item::Mod(module) = item else {
            continue;
        };
        if module.content.is_some() {
            continue;
        }
        let name = module.ident.to_string();
        let Some(path) = resolve_external_module_file(parent_dir, &name) else {
            continue;
        };
        let file = parse_file(&path).map_err(|e| anyhow!("{e}"))?;
        let public_names = file
            .items
            .iter()
            .filter_map(rs_refactor_kit::items::item_name)
            .map(|(name, _)| name)
            .collect();
        modules.push(ExternalModule {
            name,
            file,
            public_names,
        });
    }
    Ok(modules)
}

fn resolve_external_module_file(parent_dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = parent_dir.join(format!("{name}.rs"));
    if direct.exists() {
        return Some(direct);
    }
    let nested = parent_dir.join(name).join("mod.rs");
    nested.exists().then_some(nested)
}

fn file_items_tokens(file: &syn::File) -> proc_macro2::TokenStream {
    let mut tokens = proc_macro2::TokenStream::new();
    for item in &file.items {
        tokens.extend(item.to_token_stream());
    }
    tokens
}

fn local_module_use_target(
    item: &ItemUse,
    local_modules: &std::collections::HashSet<String>,
) -> Option<String> {
    let segments = use_path_prefix_segments(&item.tree)?;
    let is_local = match segments.as_slice() {
        [name] => local_modules.contains(name),
        [prefix, name, ..] if prefix == "self" || prefix == "crate" => local_modules.contains(name),
        [name, ..] => local_modules.contains(name),
        _ => false,
    };
    is_local.then(|| {
        if segments
            .first()
            .is_some_and(|prefix| prefix == "self" || prefix == "crate")
        {
            segments[1].clone()
        } else {
            segments[0].clone()
        }
    })
}

fn use_path_prefix_segments(tree: &UseTree) -> Option<Vec<String>> {
    match tree {
        UseTree::Path(path) => {
            let mut segments = vec![path.ident.to_string()];
            segments.extend(use_path_prefix_segments(&path.tree)?);
            Some(segments)
        }
        UseTree::Name(_) | UseTree::Rename(_) | UseTree::Group(_) | UseTree::Glob(_) => {
            Some(Vec::new())
        }
    }
}

fn render_local_module_import(
    base_module_path: &[String],
    module: &str,
    names: &std::collections::BTreeSet<String>,
) -> Option<ItemUse> {
    if names.is_empty() {
        return None;
    }
    let module_path = crate_relative_module_path(base_module_path, module);
    let src = if names.len() == 1 {
        format!("use {module_path}::{};", names.iter().next()?)
    } else {
        format!(
            "use {module_path}::{{{}}};",
            names.iter().cloned().collect::<Vec<_>>().join(", ")
        )
    };
    syn::parse_str(&src).ok()
}

fn crate_relative_module_path(base_module_path: &[String], module: &str) -> String {
    let mut parts = Vec::with_capacity(base_module_path.len() + 2);
    parts.push("crate".to_owned());
    parts.extend(base_module_path.iter().cloned());
    parts.push(module.to_owned());
    parts.join("::")
}

fn expand_referenced_item_closure(file: &syn::File, name_to_module: &mut HashMap<String, String>) {
    let (all_bundles, _) = extract_bundles(file, None);
    let assignable_names: HashSet<String> = all_bundles
        .iter()
        .filter(|bundle| !matches!(bundle.item, Item::Mod(_)))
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
        let mut needed = BTreeMap::<String, std::collections::BTreeSet<String>>::new();
        for (name, module) in name_to_module.iter() {
            let Some(refs) = refs_by_name.get(name) else {
                continue;
            };
            for ref_name in refs {
                if !assignable_names.contains(ref_name) || name_to_module.contains_key(ref_name) {
                    continue;
                }
                needed
                    .entry(ref_name.clone())
                    .or_default()
                    .insert(module.clone());
            }
        }
        if needed.is_empty() {
            return;
        }

        let mut changed = false;
        for (name, modules) in needed {
            if modules.len() != 1 {
                continue;
            }
            let module = modules.iter().next().expect("len checked").clone();
            if name_to_module.insert(name, module).is_none() {
                changed = true;
            }
        }
        if !changed {
            return;
        }
    }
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

fn bundle_unqualified_reference_idents(
    bundle: &ItemBundle,
    local_modules: &HashSet<String>,
) -> HashSet<String> {
    let mut visitor = UnqualifiedReferenceIdentVisitor {
        out: HashSet::new(),
        bindings: HashSet::new(),
        local_modules,
    };
    visitor.visit_item(&bundle.item);
    for imp in &bundle.impls {
        visitor.visit_item_impl(imp);
    }
    visitor.out.remove(&bundle.name);
    for binding in visitor.bindings {
        visitor.out.remove(&binding);
    }
    for keyword in ["self", "Self", "crate", "super"] {
        visitor.out.remove(keyword);
    }
    visitor.out
}

struct UnqualifiedReferenceIdentVisitor<'a> {
    out: HashSet<String>,
    bindings: HashSet<String>,
    local_modules: &'a HashSet<String>,
}

impl<'ast> syn::visit::Visit<'ast> for UnqualifiedReferenceIdentVisitor<'_> {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        if let Some(segment) = path.segments.first() {
            let ident = segment.ident.to_string();
            if !matches!(ident.as_str(), "self" | "Self" | "crate" | "super")
                && !self.local_modules.contains(&ident)
            {
                self.out.insert(ident);
            }
        }
        syn::visit::visit_path(self, path);
    }

    fn visit_pat_ident(&mut self, pat: &'ast syn::PatIdent) {
        self.bindings.insert(pat.ident.to_string());
        syn::visit::visit_pat_ident(self, pat);
    }
}

#[derive(Default)]
struct ReferenceIdentVisitor {
    out: HashSet<String>,
    bindings: HashSet<String>,
    forced_refs: HashSet<String>,
}

impl<'ast> syn::visit::Visit<'ast> for ReferenceIdentVisitor {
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
        rs_refactor_kit::imports::extract_format_idents_for_visibility(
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

fn collect_identifier_like_text(text: &str, out: &mut std::collections::HashSet<String>) {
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

/// Collect every `IDENT` token immediately followed by `::` (path-prefix position) in the
/// bundle's tokens. Used to filter residue *module* references, since modules can only be
/// addressed via path syntax — a bare `foo` could be a parameter binding sharing the
/// module's name and would produce a spurious `use crate::foo;`.
fn collect_path_prefixes_in_bundle(b: &ItemBundle, out: &mut std::collections::HashSet<String>) {
    use proc_macro2::{Spacing, TokenTree};
    use quote::ToTokens;
    fn walk(ts: proc_macro2::TokenStream, out: &mut std::collections::HashSet<String>) {
        let collected: Vec<TokenTree> = ts.into_iter().collect();
        for i in 0..collected.len() {
            if let TokenTree::Ident(id) = &collected[i]
                && let Some(TokenTree::Punct(p1)) = collected.get(i + 1)
                && p1.as_char() == ':'
                && p1.spacing() == Spacing::Joint
                && let Some(TokenTree::Punct(p2)) = collected.get(i + 2)
                && p2.as_char() == ':'
            {
                out.insert(id.to_string());
            }
            if let TokenTree::Group(g) = &collected[i] {
                walk(g.stream(), out);
            }
        }
    }
    walk(b.item.to_token_stream(), out);
    for imp in &b.impls {
        walk(imp.to_token_stream(), out);
    }
}

fn collect_idents_in_bundle(b: &ItemBundle, out: &mut std::collections::HashSet<String>) {
    use proc_macro2::TokenTree;
    use quote::ToTokens;
    fn walk(ts: proc_macro2::TokenStream, out: &mut std::collections::HashSet<String>) {
        for tt in ts {
            match tt {
                TokenTree::Ident(i) => {
                    out.insert(i.to_string());
                }
                TokenTree::Group(g) => walk(g.stream(), out),
                TokenTree::Literal(lit) => {
                    let s = lit.to_string();
                    if s.starts_with('"') {
                        rs_refactor_kit::imports::extract_format_idents_for_visibility(&s, out);
                    }
                }
                TokenTree::Punct(_) => {}
            }
        }
    }
    walk(b.item.to_token_stream(), out);
    for imp in &b.impls {
        walk(imp.to_token_stream(), out);
    }
}

fn short(s: &str) -> String {
    let line = s.lines().next().unwrap_or("");
    if line.len() > 120 {
        format!("{}…", &line[..120])
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_local_module_named_and_glob_uses() {
        let local_modules = HashSet::from(["image_config".to_owned(), "pod".to_owned()]);
        let named: ItemUse = syn::parse_str("pub use image_config::{Image, ImageConfig};").unwrap();
        let glob: ItemUse = syn::parse_str("pub use pod::*;").unwrap();
        let external: ItemUse = syn::parse_str("use std::io::Read;").unwrap();
        assert_eq!(
            local_module_use_target(&named, &local_modules).as_deref(),
            Some("image_config")
        );
        assert_eq!(
            local_module_use_target(&glob, &local_modules).as_deref(),
            Some("pod")
        );
        assert!(local_module_use_target(&external, &local_modules).is_none());
    }

    #[test]
    fn restores_public_local_module_reexports_after_residue_pruning() {
        let local_modules = HashSet::from(["runtime_spec".to_owned()]);
        let mut items = syn::parse_file(
            r#"
            use std::fs;
            mod runtime_spec;
            pub use runtime_spec::{Mount, Spec};
            pub struct Error;
            "#,
        )
        .unwrap()
        .items;
        let reexports = collect_public_local_module_reexports(&items, &local_modules);

        rs_refactor_kit::imports::prune_residue_uses(&mut items);
        assert!(
            !items.iter().any(
                |item| matches!(item, Item::Use(item) if use_key(item).contains("runtime_spec"))
            )
        );

        restore_public_local_module_reexports(&mut items, reexports, &local_modules);
        assert!(
            items.iter().any(|item| matches!(
                item,
                Item::Use(item)
                    if use_key(item) == "pub use runtime_spec :: { Mount , Spec } ;"
            )),
            "{:#?}",
            items
        );
    }

    #[test]
    fn local_module_refs_ignore_module_qualified_paths_and_docs() {
        let file = syn::parse_file(
            r#"
            mod vz;
            pub struct Vm;
            impl Vm {
                /// A snapshot restore helper.
                pub fn boot(&self) {
                    vz::restore();
                }
            }
            "#,
        )
        .unwrap();
        let (bundles, _) = extract_bundles(&file, Some(&["Vm".to_owned()]));
        let local_modules = HashSet::from(["vz".to_owned()]);

        let refs = bundle_unqualified_reference_idents(&bundles[0], &local_modules);
        assert!(!refs.contains("vz"), "{refs:?}");
        assert!(!refs.contains("restore"), "{refs:?}");
    }

    #[test]
    fn duplicate_cfg_variants_make_import_cfg_unconditional() {
        let mut cfgs = HashMap::new();
        let mut ungated = HashSet::new();
        record_name_cfg_attrs(
            &mut cfgs,
            &mut ungated,
            "default_network_macs".to_owned(),
            vec![syn::parse_quote!(#[cfg(target_vendor = "apple")])],
        );
        record_name_cfg_attrs(
            &mut cfgs,
            &mut ungated,
            "default_network_macs".to_owned(),
            vec![syn::parse_quote!(#[cfg(not(target_vendor = "apple"))])],
        );

        assert!(!cfgs.contains_key("default_network_macs"));
        assert!(ungated.contains("default_network_macs"));
    }

    #[test]
    fn aliases_residue_imports_that_conflict_with_new_modules() {
        let mut items = syn::parse_file(
            r#"
            use std::io;
            mod tests {
                use super::*;
                fn assert_writer<W: io::Write>(_: &mut W) {}
            }
            "#,
        )
        .unwrap()
        .items;
        let module_names = HashSet::from(["io".to_owned()]);

        alias_residue_imports_that_conflict_with_modules(&mut items, &module_names);
        let rendered = render_file(&syn::File {
            shebang: None,
            attrs: Vec::new(),
            items,
        });

        assert!(rendered.contains("use std::io as io_import;"), "{rendered}");
        assert!(
            rendered.contains("fn assert_writer<W: io_import::Write>"),
            "{rendered}"
        );
    }

    #[test]
    fn infers_nested_parent_module_path() {
        let path = Path::new("/repo/crates/core/src/pod/mod.rs");
        assert_eq!(infer_base_module_path(path), vec!["pod".to_owned()]);
        let root = Path::new("/repo/crates/core/src/lib.rs");
        assert!(infer_base_module_path(root).is_empty());
    }
}
