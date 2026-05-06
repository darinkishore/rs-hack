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

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use anyhow::{Context, anyhow, bail};
use clap::Parser;
use rs_refactor_kit::driver::{Refactor, read_or_empty};
use rs_refactor_kit::fs::{parse_file, render_file};
use rs_refactor_kit::imports::{collect_uses, plan_imports};
use rs_refactor_kit::items::{ItemBundle, extract_bundles, item_name};
use rs_refactor_kit::module::{ReexportPolicy, declare_submodule, render_module};
use rs_refactor_kit::oracle::{error_summary, errors_only, run_cargo_check};
use rs_refactor_kit::visibility::{analyze_visibility, apply_visibility_bumps};
use serde::Deserialize;
use syn::{Item, ItemUse};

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
    let parent_dir = input_abs
        .parent()
        .ok_or_else(|| anyhow!("input has no parent dir"))?
        .to_path_buf();
    let original_file = parse_file(&input_abs).map_err(|e| anyhow!("{e}"))?;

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

    // Visibility analysis + bumps. Module-aware so intra-module sibling references don't
    // unnecessarily bump items to `pub(crate)`. Residue tokens are passed so:
    //   - bundle items referenced from residue get bumped (so the residue can keep calling them
    //     after the moved item is no longer in the parent file), and
    //   - residue items referenced from bundles get bumped (so the moved bundle can write `use
    //     crate::CONST_NAME;` to reach them).
    let verdicts = analyze_visibility(&bundles, Some(&name_to_module), &residue_named);
    apply_visibility_bumps(&mut bundles, &verdicts);
    rs_refactor_kit::visibility::apply_visibility_bumps_to_residue(&mut residue_items, &verdicts);

    // Member-visibility bumps: struct fields + inherent impl methods accessed cross-module.
    // Build a name → module map that includes residue items pointing at the empty-string
    // module sentinel that members.rs uses.
    let mut full_module_map: HashMap<String, String> = name_to_module.clone();
    for (rname, _) in &residue_named {
        full_module_map.entry(rname.clone()).or_default();
    }
    let member_report = rs_refactor_kit::members::apply_member_visibility_bumps(
        &mut bundles,
        &mut residue_items,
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
    for b in &bundles {
        let cfgs = rs_refactor_kit::visibility::item_cfg_attrs(&b.item);
        if !cfgs.is_empty() {
            name_cfg_attrs.insert(b.name.clone(), cfgs);
        }
    }
    for item in &residue_items {
        if let Some((name, _)) = rs_refactor_kit::items::item_name(item) {
            let cfgs = rs_refactor_kit::visibility::item_cfg_attrs(item);
            if !cfgs.is_empty() {
                name_cfg_attrs.insert(name, cfgs);
            }
        }
    }

    let residue_names: std::collections::HashSet<String> =
        residue_named.iter().map(|(n, _)| n.clone()).collect();

    // Per-bundle: the set of residue item names this bundle references.
    let bundle_residue_refs: Vec<std::collections::BTreeSet<String>> = bundles
        .iter()
        .map(|b| {
            let mut idents = std::collections::HashSet::new();
            collect_idents_in_bundle(b, &mut idents);
            idents
                .into_iter()
                .filter(|i| residue_names.contains(i) && i != &b.name)
                .collect()
        })
        .collect();

    // Stage changes.
    let mut refactor = Refactor::new();
    for (mod_name, idxs) in &bundles_by_module {
        let module_bundles: Vec<ItemBundle> = idxs.iter().map(|i| bundles[*i].clone()).collect();
        let module_plans: Vec<&rs_refactor_kit::imports::ImportPlan> =
            idxs.iter().map(|i| &plans[*i]).collect();
        // Merge plans: union external uses (dedup by tokens), union siblings, union globs.
        let mut external_set: BTreeMap<String, ItemUse> = BTreeMap::new();
        let mut sibs = std::collections::BTreeSet::new();
        let mut globs_set: BTreeMap<String, ItemUse> = BTreeMap::new();
        let mut residue_refs: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for (idx_in_module, p) in module_plans.iter().enumerate() {
            for u in &p.external {
                external_set.insert(use_key(u), u.clone());
            }
            for s in &p.siblings {
                sibs.insert(s.clone());
            }
            for u in &p.glob_uses {
                globs_set.insert(use_key(u), u.clone());
            }
            let bundle_idx = idxs[idx_in_module];
            for r in &bundle_residue_refs[bundle_idx] {
                residue_refs.insert(r.clone());
            }
        }
        let merged_plan = rs_refactor_kit::imports::ImportPlan {
            external: external_set.into_values().collect(),
            siblings: sibs,
            glob_uses: globs_set.into_values().collect(),
        };

        // Parse extra_uses from spec.
        let spec_extras = module_specs
            .get(mod_name)
            .map(|ms| &ms.extra_uses)
            .cloned()
            .unwrap_or_default();
        let extra_uses: Vec<ItemUse> = spec_extras
            .iter()
            .map(|s| {
                syn::parse_str::<ItemUse>(s)
                    .with_context(|| format!("invalid extra_uses entry: {s}"))
            })
            .collect::<anyhow::Result<_>>()?;

        let pretty_mod_name = mod_name.replace('_', " ");
        let inputs = rs_refactor_kit::module::ModuleRenderInputs {
            residue_refs,
            name_cfg_attrs: name_cfg_attrs.clone(),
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
        let path = parent_dir.join(format!("{mod_name}.rs"));
        let before = read_or_empty(&path);
        if before.is_empty() {
            refactor.create(path, body);
        } else {
            refactor.update(path, before, body);
        }
    }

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
    for mod_name in bundles_by_module.keys() {
        if already_declared.contains(mod_name) {
            bail!(
                "module `{mod_name}` is already declared in the parent file — refusing to clobber"
            );
        }
        declare_submodule(&mut new_parent, mod_name, policy);
    }

    let new_parent_text = render_file(&new_parent);
    let parent_before = std::fs::read_to_string(&input_abs)
        .with_context(|| format!("reading {}", input_abs.display()))?;
    refactor.update(input_abs, parent_before, new_parent_text);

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
        let diags =
            run_cargo_check(crate_dir, cli.package.as_deref()).map_err(|e| anyhow!("{e}"))?;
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
    use quote::ToTokens;
    u.to_token_stream().to_string()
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
