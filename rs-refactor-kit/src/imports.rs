//! Per-target-module `use` statement inference.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use syn::visit::Visit;
use syn::{
    Attribute, Field, File, Ident, ImplItem, Item, ItemImpl, ItemUse, UseGroup, UsePath, UseTree,
    Variant,
};

use crate::items::ItemBundle;

/// Top-level identifiers — idents that appear *not* immediately preceded by `::`. These
/// are the names we'd actually need to import. Used for import inference: `std::io::Error`
/// has `std` at top-level but `io` and `Error` are path segments and shouldn't be
/// confused with same-named local bindings or imports.
fn top_level_idents(bundle: &ItemBundle) -> HashSet<String> {
    let mut idents = HashSet::new();
    collect_top_level_idents_from_item_scope(&bundle.item, &mut idents);
    for imp in &bundle.impls {
        collect_top_level_idents_from_tokens(imp.to_token_stream(), &mut idents);
    }
    // Format-string interpolation: `format!("{x}")` — these *are* references, treat as
    // top-level since they bind the local name `x`.
    let mut format_idents = HashSet::new();
    extract_format_idents_in_tokens(bundle.item.to_token_stream(), &mut format_idents);
    for imp in &bundle.impls {
        extract_format_idents_in_tokens(imp.to_token_stream(), &mut format_idents);
    }
    idents.extend(format_idents);
    idents
}

fn collect_top_level_idents_from_item_scope(item: &Item, out: &mut HashSet<String>) {
    if let Item::Mod(module) = item {
        collect_inline_module_parent_scope_idents(module, out);
        return;
    }
    collect_top_level_idents_from_tokens(item.to_token_stream(), out);
}

fn collect_top_level_idents_from_tokens(tokens: TokenStream, out: &mut HashSet<String>) {
    let collected: Vec<TokenTree> = tokens.into_iter().collect();
    for i in 0..collected.len() {
        match &collected[i] {
            TokenTree::Ident(id) => {
                // An ident is "top-level" if it isn't immediately preceded by `::`. The
                // preceding two tokens should not be `Punct(:) (Joint)` then `Punct(:)`.
                let preceded_by_dbl_colon = i >= 2
                    && matches!(&collected[i - 1], TokenTree::Punct(p) if p.as_char() == ':')
                    && matches!(&collected[i - 2], TokenTree::Punct(p) if p.as_char() == ':' && p.spacing() == proc_macro2::Spacing::Joint);
                if !preceded_by_dbl_colon {
                    out.insert(id.to_string());
                }
            }
            TokenTree::Group(g) => collect_top_level_idents_from_tokens(g.stream(), out),
            _ => {}
        }
    }
}

fn collect_crate_root_path_idents_from_tokens(tokens: TokenStream, out: &mut HashSet<String>) {
    let collected: Vec<TokenTree> = tokens.into_iter().collect();
    for i in 0..collected.len() {
        if let TokenTree::Ident(id) = &collected[i]
            && id == "crate"
            && let Some(TokenTree::Punct(p1)) = collected.get(i + 1)
            && p1.as_char() == ':'
            && p1.spacing() == proc_macro2::Spacing::Joint
            && let Some(TokenTree::Punct(p2)) = collected.get(i + 2)
            && p2.as_char() == ':'
            && let Some(TokenTree::Ident(root_name)) = collected.get(i + 3)
        {
            out.insert(root_name.to_string());
        }
        if let TokenTree::Group(g) = &collected[i] {
            collect_crate_root_path_idents_from_tokens(g.stream(), out);
        }
    }
}

/// Per-ident map of cfg-context fingerprints, with one representative `Vec<Attribute>`
/// per fingerprint. The fingerprint is a sorted/joined string of the active
/// `#[cfg(...)]` attributes at each occurrence of the ident; `""` means unconditional.
type CfgFingerprintMap = BTreeMap<String, BTreeMap<String, Vec<Attribute>>>;

/// AST walker that tracks the active `#[cfg(...)]` stack while visiting a bundle,
/// recording every ident occurrence with its cfg context. Used to decide whether an
/// emitted external `use` should be cfg-gated.
struct CfgIdentVisitor {
    cfg_stack: Vec<Vec<Attribute>>,
    out: CfgFingerprintMap,
    descend_into_mods: bool,
}

impl CfgIdentVisitor {
    const fn without_nested_modules() -> Self {
        Self {
            cfg_stack: Vec::new(),
            out: BTreeMap::new(),
            descend_into_mods: false,
        }
    }

    fn current_fingerprint(&self) -> (String, Vec<Attribute>) {
        let mut attrs: Vec<Attribute> = self.cfg_stack.iter().flatten().cloned().collect();
        // Stable order: sort by the textual form of each attribute.
        attrs.sort_by_key(|a| a.to_token_stream().to_string());
        attrs.dedup_by(|a, b| a.to_token_stream().to_string() == b.to_token_stream().to_string());
        let fp = attrs
            .iter()
            .map(|a| a.to_token_stream().to_string())
            .collect::<Vec<_>>()
            .join("|");
        (fp, attrs)
    }

    fn record_ident(&mut self, ident: &Ident) {
        self.record_name(&ident.to_string());
    }

    fn record_name(&mut self, name: &str) {
        let (fp, attrs) = self.current_fingerprint();
        let entry = self.out.entry(name.to_owned()).or_default();
        entry.entry(fp).or_insert(attrs);
    }

    fn record_inline_module_parent_scope_idents(&mut self, module: &syn::ItemMod) {
        if inline_module_uses_super_glob(module) {
            if let Some((_, items)) = &module.content {
                for item in items {
                    self.visit_item(item);
                }
            }
            return;
        }

        let mut names = HashSet::new();
        collect_explicit_parent_scope_idents_from_tokens(module.to_token_stream(), &mut names);
        for name in names {
            self.record_name(&name);
        }
    }
}

impl<'ast> Visit<'ast> for CfgIdentVisitor {
    fn visit_ident(&mut self, ident: &'ast Ident) {
        self.record_ident(ident);
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        syn::visit::visit_attribute(self, attr);
        // syn's default visit doesn't recurse into the raw tokens of `Meta::List`
        // attributes — so idents inside `#[derive(Debug, ThisError)]` or helper-attribute
        // macros never get a cfg fingerprint. Walk those tokens too, attributing every
        // ident to the current cfg stack. This is what makes propagation work for types
        // referenced only via `#[derive(...)]` on a cfg-gated item.
        if let syn::Meta::List(ml) = &attr.meta {
            let mut inside = HashSet::new();
            collect_idents_from_tokens(ml.tokens.clone(), &mut inside);
            let (fp, cfg_attrs) = self.current_fingerprint();
            for n in inside {
                self.out
                    .entry(n)
                    .or_default()
                    .entry(fp.clone())
                    .or_insert_with(|| cfg_attrs.clone());
            }
        }
    }

    fn visit_item(&mut self, i: &'ast Item) {
        if !self.descend_into_mods
            && let Item::Mod(module) = i
        {
            let cfgs = crate::visibility::item_cfg_attrs(i);
            let pushed = !cfgs.is_empty();
            if pushed {
                self.cfg_stack.push(cfgs);
            }
            self.record_inline_module_parent_scope_idents(module);
            if pushed {
                self.cfg_stack.pop();
            }
            return;
        }
        let cfgs = crate::visibility::item_cfg_attrs(i);
        let pushed = !cfgs.is_empty();
        if pushed {
            self.cfg_stack.push(cfgs);
        }
        syn::visit::visit_item(self, i);
        if pushed {
            self.cfg_stack.pop();
        }
    }

    fn visit_impl_item(&mut self, i: &'ast ImplItem) {
        let attrs: &[Attribute] = match i {
            ImplItem::Const(c) => &c.attrs,
            ImplItem::Fn(f) => &f.attrs,
            ImplItem::Type(t) => &t.attrs,
            ImplItem::Macro(m) => &m.attrs,
            _ => &[],
        };
        let cfgs = crate::visibility::extract_cfg_attrs(attrs);
        let pushed = !cfgs.is_empty();
        if pushed {
            self.cfg_stack.push(cfgs);
        }
        syn::visit::visit_impl_item(self, i);
        if pushed {
            self.cfg_stack.pop();
        }
    }

    fn visit_field(&mut self, f: &'ast Field) {
        let cfgs = crate::visibility::extract_cfg_attrs(&f.attrs);
        let pushed = !cfgs.is_empty();
        if pushed {
            self.cfg_stack.push(cfgs);
        }
        syn::visit::visit_field(self, f);
        if pushed {
            self.cfg_stack.pop();
        }
    }

    fn visit_variant(&mut self, v: &'ast Variant) {
        let cfgs = crate::visibility::extract_cfg_attrs(&v.attrs);
        let pushed = !cfgs.is_empty();
        if pushed {
            self.cfg_stack.push(cfgs);
        }
        syn::visit::visit_variant(self, v);
        if pushed {
            self.cfg_stack.pop();
        }
    }

    fn visit_expr_block(&mut self, e: &'ast syn::ExprBlock) {
        // `#[cfg(...)] { ... }` blocks inside function bodies — common in residue/bundles
        // that conditionally enable feature-gated code paths.
        let cfgs = crate::visibility::extract_cfg_attrs(&e.attrs);
        let pushed = !cfgs.is_empty();
        if pushed {
            self.cfg_stack.push(cfgs);
        }
        syn::visit::visit_expr_block(self, e);
        if pushed {
            self.cfg_stack.pop();
        }
    }

    fn visit_local(&mut self, l: &'ast syn::Local) {
        let cfgs = crate::visibility::extract_cfg_attrs(&l.attrs);
        let pushed = !cfgs.is_empty();
        if pushed {
            self.cfg_stack.push(cfgs);
        }
        syn::visit::visit_local(self, l);
        if pushed {
            self.cfg_stack.pop();
        }
    }

    fn visit_arm(&mut self, a: &'ast syn::Arm) {
        let cfgs = crate::visibility::extract_cfg_attrs(&a.attrs);
        let pushed = !cfgs.is_empty();
        if pushed {
            self.cfg_stack.push(cfgs);
        }
        syn::visit::visit_arm(self, a);
        if pushed {
            self.cfg_stack.pop();
        }
    }
}

/// Compute the per-ident cfg map for a bundle. Adds `""` (unconditional) entries for
/// idents surfaced only via format-string interpolation, since those never carry cfg
/// information that we can reliably recover.
fn collect_idents_with_cfg(bundle: &ItemBundle) -> CfgFingerprintMap {
    let mut visitor = CfgIdentVisitor::without_nested_modules();
    visitor.visit_item(&bundle.item);
    for imp in &bundle.impls {
        // Push the impl's own cfg before the descent (visit_item_impl doesn't run our
        // visit_item override, so we do this by hand).
        let cfgs = crate::visibility::extract_cfg_attrs(&imp.attrs);
        let pushed = !cfgs.is_empty();
        if pushed {
            visitor.cfg_stack.push(cfgs);
        }
        syn::visit::visit_item_impl(&mut visitor, imp);
        if pushed {
            visitor.cfg_stack.pop();
        }
    }
    let mut format_idents = HashSet::new();
    extract_format_idents_in_tokens(bundle.item.to_token_stream(), &mut format_idents);
    for imp in &bundle.impls {
        extract_format_idents_in_tokens(imp.to_token_stream(), &mut format_idents);
    }
    for n in format_idents {
        visitor
            .out
            .entry(n)
            .or_default()
            .entry(String::new())
            .or_default();
    }
    visitor.out
}

/// Walk a token stream extracting only format-string interpolation idents (skipping the
/// regular `Ident` tokens, which the AST visitor handles with cfg context). Used by
/// [`collect_idents_with_cfg`] to ensure format idents are recorded as unconditional.
fn extract_format_idents_in_tokens(tokens: TokenStream, out: &mut HashSet<String>) {
    for tt in tokens {
        match tt {
            TokenTree::Group(g) => extract_format_idents_in_tokens(g.stream(), out),
            TokenTree::Literal(lit) => {
                let s = lit.to_string();
                if s.starts_with('"') {
                    extract_format_idents(&s, out);
                }
            }
            _ => {}
        }
    }
}

/// Decide the reference-site cfg for a single name: every occurrence must share exactly
/// one non-empty cfg fingerprint. Used for sibling/residue-ref cfg propagation.
fn cfg_for_single_name(name: &str, cfg_map: &CfgFingerprintMap) -> Option<Vec<Attribute>> {
    let per = cfg_map.get(name)?;
    if per.contains_key("") {
        return None;
    }
    if per.len() != 1 {
        return None;
    }
    let (fp, attrs) = per.iter().next().unwrap();
    if fp.is_empty() {
        return None;
    }
    Some(attrs.clone())
}

/// Compute the cfg fingerprint and attribute list for an individual name. Returns
/// `("", [])` when the name is unconditionally referenced or referenced under multiple
/// distinct cfg contexts (in which case no cfg attribution is safe). Otherwise returns
/// the single cfg's fingerprint + attrs.
fn name_cfg_fingerprint(name: &str, cfg_map: &CfgFingerprintMap) -> (String, Vec<Attribute>) {
    let Some(per) = cfg_map.get(name) else {
        return (String::new(), Vec::new());
    };
    if per.contains_key("") || per.len() != 1 {
        return (String::new(), Vec::new());
    }
    let (fp, attrs) = per.iter().next().unwrap();
    (fp.clone(), attrs.clone())
}

fn collect_idents_from_tokens(tokens: TokenStream, out: &mut HashSet<String>) {
    for tt in tokens {
        match tt {
            TokenTree::Ident(i) => {
                out.insert(i.to_string());
            }
            TokenTree::Group(g) => collect_idents_from_tokens(g.stream(), out),
            TokenTree::Literal(lit) => {
                // Format strings like `format!("...{IDENT}...")` capture IDENT as a
                // variable, but at the AST level the string is opaque. Scan string-shaped
                // literals for `{ident}` interpolations and surface each as a reference.
                let s = lit.to_string();
                if s.starts_with('"') {
                    extract_format_idents(&s, out);
                }
            }
            TokenTree::Punct(_) => {}
        }
    }
}

fn collect_parent_residue_idents_from_item(item: &Item, out: &mut HashSet<String>) {
    if let Item::Mod(module) = item {
        collect_inline_module_parent_scope_idents(module, out);
        return;
    }
    collect_top_level_idents_from_tokens(item.to_token_stream(), out);
    collect_crate_root_path_idents_from_tokens(item.to_token_stream(), out);
    let mut fmt = HashSet::new();
    extract_format_idents_in_tokens(item.to_token_stream(), &mut fmt);
    out.extend(fmt);
}

fn inline_module_uses_super_glob(module: &syn::ItemMod) -> bool {
    let Some((_, items)) = &module.content else {
        return false;
    };
    items.iter().any(|item| {
        let Item::Use(item) = item else {
            return false;
        };
        use_tree_contains_super_glob(&item.tree)
    })
}

fn collect_inline_module_parent_scope_idents(module: &syn::ItemMod, out: &mut HashSet<String>) {
    collect_explicit_parent_scope_idents_from_tokens(module.to_token_stream(), out);
    if inline_module_uses_super_glob(module)
        && let Some((_, items)) = &module.content
    {
        for item in items {
            collect_top_level_idents_from_item_scope(item, out);
        }
    }
}

fn collect_explicit_parent_scope_idents_from_tokens(
    tokens: TokenStream,
    out: &mut HashSet<String>,
) {
    collect_crate_root_path_idents_from_tokens(tokens.clone(), out);
    collect_super_path_idents_from_tokens(tokens, out);
}

fn collect_super_path_idents_from_tokens(tokens: TokenStream, out: &mut HashSet<String>) {
    let collected: Vec<TokenTree> = tokens.into_iter().collect();
    for i in 0..collected.len() {
        if let TokenTree::Ident(id) = &collected[i]
            && id == "super"
            && let Some(TokenTree::Punct(p1)) = collected.get(i + 1)
            && p1.as_char() == ':'
            && p1.spacing() == proc_macro2::Spacing::Joint
            && let Some(TokenTree::Punct(p2)) = collected.get(i + 2)
            && p2.as_char() == ':'
            && let Some(next) = collected.get(i + 3)
        {
            collect_parent_path_head_from_token(next, out);
        }
        if let TokenTree::Group(g) = &collected[i] {
            collect_super_path_idents_from_tokens(g.stream(), out);
        }
    }
}

fn collect_parent_path_head_from_token(token: &TokenTree, out: &mut HashSet<String>) {
    match token {
        TokenTree::Ident(id) if id != "self" && id != "super" && id != "crate" && id != "Self" => {
            out.insert(id.to_string());
        }
        TokenTree::Group(group) => collect_parent_path_heads_from_group(group.stream(), out),
        _ => {}
    }
}

fn collect_parent_path_heads_from_group(tokens: TokenStream, out: &mut HashSet<String>) {
    let collected: Vec<TokenTree> = tokens.into_iter().collect();
    for i in 0..collected.len() {
        let Some(TokenTree::Ident(id)) = collected.get(i) else {
            if let Some(TokenTree::Group(group)) = collected.get(i) {
                collect_parent_path_heads_from_group(group.stream(), out);
            }
            continue;
        };
        if matches!(
            id.to_string().as_str(),
            "as" | "self" | "super" | "crate" | "Self"
        ) {
            continue;
        }
        let preceded_by_dbl_colon = i >= 2
            && matches!(&collected[i - 1], TokenTree::Punct(p) if p.as_char() == ':')
            && matches!(&collected[i - 2], TokenTree::Punct(p) if p.as_char() == ':' && p.spacing() == proc_macro2::Spacing::Joint);
        let preceded_by_as =
            i >= 1 && matches!(&collected[i - 1], TokenTree::Ident(prev) if prev == "as");
        if !preceded_by_dbl_colon && !preceded_by_as {
            out.insert(id.to_string());
        }
    }
}

fn use_tree_contains_super_glob(tree: &UseTree) -> bool {
    match tree {
        UseTree::Path(path) if path.ident == "super" => {
            matches!(&*path.tree, UseTree::Glob(_)) || use_tree_contains_group_glob(&path.tree)
        }
        UseTree::Path(path) => use_tree_contains_super_glob(&path.tree),
        UseTree::Group(group) => group.items.iter().any(use_tree_contains_super_glob),
        UseTree::Name(_) | UseTree::Rename(_) | UseTree::Glob(_) => false,
    }
}

fn use_tree_contains_group_glob(tree: &UseTree) -> bool {
    match tree {
        UseTree::Glob(_) => true,
        UseTree::Group(group) => group.items.iter().any(use_tree_contains_group_glob),
        UseTree::Path(path) => use_tree_contains_group_glob(&path.tree),
        UseTree::Name(_) | UseTree::Rename(_) => false,
    }
}

/// Surface identifiers captured by format-string interpolation (`format!("{IDENT}")`).
///
/// Pub helper for callers that maintain their own ident-collector — the visibility module
/// internally, plus external drivers that walk token streams.
pub fn extract_format_idents_for_visibility(s: &str, out: &mut HashSet<String>) {
    extract_format_idents(s, out);
}

fn extract_format_idents(literal_with_quotes: &str, out: &mut HashSet<String>) {
    // Scan for `{` not immediately preceded by `{` (which would be the `{{` escape) and
    // followed by a valid identifier start. Stop at `}`, `:`, or whitespace.
    let bytes = literal_with_quotes.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            // Skip `{{`.
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                i += 2;
                continue;
            }
            // Skip past `{`.
            let start = i + 1;
            if start >= bytes.len() {
                break;
            }
            let first = bytes[start];
            if !(first.is_ascii_alphabetic() || first == b'_') {
                i += 1;
                continue;
            }
            let mut end = start + 1;
            while end < bytes.len() {
                let c = bytes[end];
                if c.is_ascii_alphanumeric() || c == b'_' {
                    end += 1;
                } else {
                    break;
                }
            }
            // Must be terminated by `}`, `:`, or `?` (rust format spec separators).
            if end < bytes.len()
                && matches!(bytes[end], b'}' | b':' | b'?')
                && let Ok(name) = std::str::from_utf8(&bytes[start..end])
            {
                out.insert(name.to_string());
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

/// Top-level identifiers defined by a `use` tree, with their bound name.
///
/// `use foo::bar::Baz;` → `{"Baz"}`
/// `use foo::bar::Baz as Q;` → `{"Q"}`
/// `use foo::{A, B as C};` → `{"A", "C"}`
/// `use foo::*;` → `{}` (no bound name; treat specially as a glob)
/// `use foo::Trait as _;` → `{}` (anonymous trait import — binds no name; the trait is
/// only accessible through method-call resolution, which the kit can't infer. These
/// belong in `[modules.<name>] extra_uses = [...]`.)
fn use_bound_names(tree: &UseTree) -> Vec<String> {
    fn walk(tree: &UseTree, out: &mut Vec<String>) {
        match tree {
            UseTree::Path(p) => walk(&p.tree, out),
            UseTree::Name(n) => out.push(n.ident.to_string()),
            UseTree::Rename(r) => {
                let name = r.rename.to_string();
                // `as _` is the anonymous-trait-import form. It binds no usable local
                // name; treating the literal `_` as a key would produce false positives
                // against every wildcard pattern (`let _ = ...`, `fn f(_: T)`, etc.) in
                // bundle code.
                if name != "_" {
                    out.push(name);
                }
            }
            UseTree::Group(g) => {
                for t in &g.items {
                    walk(t, out);
                }
            }
            UseTree::Glob(_) => { /* glob — no bound name */ }
        }
    }
    let mut out = Vec::new();
    walk(tree, &mut out);
    out
}

/// Whether a `use` tree contains any glob — these always travel along since we can't tell
/// what they bind.
fn use_contains_glob(tree: &UseTree) -> bool {
    fn walk(tree: &UseTree) -> bool {
        match tree {
            UseTree::Path(p) => walk(&p.tree),
            UseTree::Name(_) | UseTree::Rename(_) => false,
            UseTree::Group(g) => g.items.iter().any(walk),
            UseTree::Glob(_) => true,
        }
    }
    walk(tree)
}

fn use_contains_anonymous_rename(tree: &UseTree) -> bool {
    fn walk(tree: &UseTree) -> bool {
        match tree {
            UseTree::Path(p) => walk(&p.tree),
            UseTree::Name(_) | UseTree::Glob(_) => false,
            UseTree::Rename(r) => r.rename == "_",
            UseTree::Group(g) => g.items.iter().any(walk),
        }
    }
    walk(tree)
}

/// Per-bundle import inference output.
///
/// `external` = `use` statements from the source file that should travel along (because the
/// bundle references something they bind). Each [`ItemUse`] in this list already carries
/// any `#[cfg(...)]` attributes that should gate it (per reference-site cfg context).
///
/// `siblings` = names of *other* bundles in the same refactor that this bundle references —
/// the driver maps these to `use crate::other_module::Name;` based on the grouping.
///
/// `sibling_cfg` and `residue_ref_cfg` — per-name cfg attributes capturing the *reference
/// site* cfg context (i.e., when the bundle only mentions `Foo` inside a
/// `#[cfg(feature = "X")]` block, the entry maps `"Foo"` to that cfg). The driver
/// merges this with the *target item's* own cfg attrs when emitting sibling/residue
/// `use` statements, so feature-gated uses don't surface as `unused_imports` warnings
/// in builds where the feature is off.
///
/// `referenced_residue` — names bound to residue items (parent-file items) that this
/// bundle mentions. The driver historically computed this independently; it's now
/// surfaced from the kit so per-bundle cfg analysis is consistent.
#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub external: Vec<ItemUse>,
    pub siblings: BTreeSet<String>,
    pub sibling_cfg: BTreeMap<String, Vec<Attribute>>,
    pub residue_ref_cfg: BTreeMap<String, Vec<Attribute>>,
    /// Names this bundle references *at least once* outside any `#[cfg(...)]` context.
    /// Used by the module-level merger: when one bundle has Foo cfg-gated and another
    /// uses Foo unconditionally, the unconditional reference must win — otherwise the
    /// generated `use crate::other::Foo;` would be cfg-gated and Foo's unconditional
    /// site fails to resolve.
    pub unconditional_refs: BTreeSet<String>,
    pub glob_uses: Vec<ItemUse>,
}

/// For a set of bundles being moved into target modules, figure out per-bundle which existing
/// `use` statements travel with it and which sibling bundles it references.
///
/// `source_uses` should be all `Item::Use` items from the original file, in their original
/// order. `all_bundles` is every bundle in this refactor (used to detect sibling references).
///
/// Group-form uses (`use foo::{A, B, C}`) are pruned per-bundle to only the names that
/// bundle actually references. A bundle that only needs `B` gets `use foo::B;`, not the
/// full triple — this keeps generated modules from inheriting tens of unused names from
/// large grouped imports in the source file.
pub fn plan_imports(
    bundles: &[ItemBundle],
    source_uses: &[ItemUse],
    all_bundles: &[ItemBundle],
) -> Vec<ImportPlan> {
    let bundle_names: HashSet<&str> = all_bundles.iter().map(|b| b.name.as_str()).collect();

    // Index source uses by every name they bind, storing the source index so dedup +
    // ordering is deterministic without pointer comparisons.
    let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut glob_indices: Vec<usize> = Vec::new();
    for (idx, u) in source_uses.iter().enumerate() {
        if use_contains_glob(&u.tree) {
            glob_indices.push(idx);
            continue;
        }
        for name in use_bound_names(&u.tree) {
            by_name.entry(name).or_default().push(idx);
        }
    }

    bundles
        .iter()
        .map(|b| {
            // For import inference, only count idents at "top-level" — idents not
            // immediately preceded by `::`. This stops the kit from attaching
            // `use std::io;` when the bundle only mentions `std::io::Error` (where `io`
            // is a path segment, not a top-level reference).
            let refs = top_level_idents(b);
            let cfg_map = collect_idents_with_cfg(b);
            // BTreeSet keeps insertion order keyed on source index → deterministic, in
            // source order, and naturally deduplicated.
            let mut keep: BTreeSet<usize> = BTreeSet::new();
            let mut siblings = BTreeSet::new();
            let mut sibling_cfg: BTreeMap<String, Vec<Attribute>> = BTreeMap::new();
            for ident in &refs {
                if b.name == *ident {
                    continue; // self-reference
                }
                if bundle_names.contains(ident.as_str()) {
                    siblings.insert(ident.clone());
                    if let Some(attrs) = cfg_for_single_name(ident, &cfg_map) {
                        sibling_cfg.insert(ident.clone(), attrs);
                    }
                    continue;
                }
                if let Some(idxs) = by_name.get(ident) {
                    for &idx in idxs {
                        keep.insert(idx);
                    }
                }
            }
            // Reference-site cfg for *every* ident we tracked — the driver intersects
            // this with its residue name list to compute residue-use cfg gating.
            let mut residue_ref_cfg: BTreeMap<String, Vec<Attribute>> = BTreeMap::new();
            let mut unconditional_refs: BTreeSet<String> = BTreeSet::new();
            for (name, fps) in &cfg_map {
                if fps.contains_key("") {
                    unconditional_refs.insert(name.clone());
                } else if let Some(attrs) = cfg_for_single_name(name, &cfg_map) {
                    residue_ref_cfg.insert(name.clone(), attrs);
                }
            }
            // Per-bundle pruning + per-cfg partitioning. Each source `use` we keep is
            // split into one emission per cfg fingerprint so that
            // `use firkin_e2b::{Always, OnlyOnSnapshot};` becomes
            //   `use firkin_e2b::Always;`
            //   `#[cfg(feature = "snapshot")] use firkin_e2b::OnlyOnSnapshot;`
            // when `OnlyOnSnapshot` is referenced exclusively from cfg-gated code.
            // Names already covered by an earlier emission are dropped (handles the
            // case where two source uses share a name).
            let refs_str: HashSet<&str> = refs.iter().map(String::as_str).collect();
            let mut already_bound: HashSet<String> = HashSet::new();
            let mut external: Vec<ItemUse> = Vec::new();
            for &idx in &keep {
                let u = &source_uses[idx];
                let bound = use_bound_names(&u.tree);
                // Bucket the still-needed names by their per-name cfg fingerprint.
                // Empty fingerprint = unconditional.
                let mut by_cfg: BTreeMap<String, (Vec<String>, Vec<Attribute>)> = BTreeMap::new();
                if matches!(u.vis, syn::Visibility::Public(_))
                    && bound.iter().any(|n| refs_str.contains(n.as_str()))
                {
                    let names = bound
                        .iter()
                        .filter(|n| !already_bound.contains(n.as_str()))
                        .cloned()
                        .collect::<Vec<_>>();
                    if !names.is_empty() {
                        by_cfg.insert(String::new(), (names, Vec::new()));
                    }
                } else {
                    for n in &bound {
                        if !refs_str.contains(n.as_str()) || already_bound.contains(n.as_str()) {
                            continue;
                        }
                        let (fp, attrs) = name_cfg_fingerprint(n.as_str(), &cfg_map);
                        let entry = by_cfg.entry(fp).or_insert_with(|| (Vec::new(), attrs));
                        entry.0.push(n.clone());
                    }
                }
                for (fp, (names, cfg_attrs)) in by_cfg {
                    let needed: HashSet<&str> = names.iter().map(String::as_str).collect();
                    if let Some(mut pruned) = prune_use_to_keep(u, &needed) {
                        for n in &needed {
                            already_bound.insert((*n).to_string());
                        }
                        if !fp.is_empty() {
                            let existing: HashSet<String> = pruned
                                .attrs
                                .iter()
                                .map(|a| a.to_token_stream().to_string())
                                .collect();
                            for a in cfg_attrs {
                                if !existing.contains(&a.to_token_stream().to_string()) {
                                    pruned.attrs.push(a);
                                }
                            }
                        }
                        external.push(pruned);
                    }
                }
            }
            // Glob uses always travel (we can't prove they're unused without name resolution,
            // and false-positive globs at worst trigger an unused-imports lint, not a bug).
            let glob_uses: Vec<ItemUse> = glob_indices
                .iter()
                .map(|&i| source_uses[i].clone())
                .collect();
            ImportPlan {
                external,
                siblings,
                sibling_cfg,
                residue_ref_cfg,
                unconditional_refs,
                glob_uses,
            }
        })
        .collect()
}

/// Clone an [`ItemUse`], pruning its tree to only names present in `keep`.
///
/// Returns `None` if pruning leaves nothing. Renames are matched on their *bound* (output)
/// name. Globs inside otherwise-non-glob trees are preserved (they're rare and ambiguous).
#[derive(Clone, Copy)]
enum PruneUseMode {
    Strict,
    PreserveGroupRenames,
}

fn prune_use_to_keep(u: &ItemUse, keep: &HashSet<&str>) -> Option<ItemUse> {
    prune_use_to_keep_with_mode(u, keep, PruneUseMode::Strict)
}

fn prune_use_to_keep_preserving_group_renames(
    u: &ItemUse,
    keep: &HashSet<&str>,
) -> Option<ItemUse> {
    prune_use_to_keep_with_mode(u, keep, PruneUseMode::PreserveGroupRenames)
}

fn prune_use_to_keep_with_mode(
    u: &ItemUse,
    keep: &HashSet<&str>,
    mode: PruneUseMode,
) -> Option<ItemUse> {
    let pruned_tree = prune_use_tree(&u.tree, keep, mode)?;
    let mut new_use = u.clone();
    new_use.tree = pruned_tree;
    Some(new_use)
}

fn prune_use_tree(tree: &UseTree, keep: &HashSet<&str>, mode: PruneUseMode) -> Option<UseTree> {
    match tree {
        UseTree::Path(p) => {
            let inner = prune_use_tree(&p.tree, keep, mode)?;
            Some(UseTree::Path(UsePath {
                ident: p.ident.clone(),
                colon2_token: p.colon2_token,
                tree: Box::new(inner),
            }))
        }
        UseTree::Name(n) => keep
            .contains(n.ident.to_string().as_str())
            .then(|| UseTree::Name(n.clone())),
        UseTree::Rename(r) => keep
            .contains(r.rename.to_string().as_str())
            .then(|| UseTree::Rename(r.clone()))
            .or_else(|| (r.rename == "_").then(|| UseTree::Rename(r.clone()))),
        UseTree::Glob(g) => Some(UseTree::Glob(g.clone())),
        UseTree::Group(g) => {
            let mut pruned: Vec<UseTree> = g
                .items
                .iter()
                .filter_map(|t| prune_use_tree(t, keep, mode))
                .collect();
            if matches!(mode, PruneUseMode::PreserveGroupRenames) && !pruned.is_empty() {
                let existing = pruned
                    .iter()
                    .flat_map(use_bound_names)
                    .collect::<HashSet<_>>();
                for item in &g.items {
                    if let UseTree::Rename(rename) = item
                        && rename.rename != "_"
                        && !existing.contains(&rename.rename.to_string())
                    {
                        pruned.push(UseTree::Rename(rename.clone()));
                    }
                }
            }
            match pruned.len() {
                0 => None,
                1 => Some(pruned.into_iter().next().unwrap()),
                _ => Some(UseTree::Group(UseGroup {
                    brace_token: g.brace_token,
                    items: pruned.into_iter().collect(),
                })),
            }
        }
    }
}

/// Render `use crate::<module>::<name>;` for each sibling reference, given a name → module
/// mapping.
///
/// `name_cfg_attrs` is a per-name lookup of `#[cfg(...)]` attributes that should be
/// propagated onto the `use` statement (so a `#[cfg(feature = "X")] fn foo` referenced from
/// another module produces a `#[cfg(feature = "X")] use crate::other::foo;`). Pass an empty
/// map when no cfg propagation is needed.
///
/// Sibling references that share a target module *and* share their cfg-attr set are
/// grouped: `use crate::foo::{A, B};`. References with differing cfgs each get their own
/// statement so the cfg attribution stays correct.
pub fn render_sibling_uses(
    siblings: &BTreeSet<String>,
    name_to_module: &HashMap<String, String>,
    own_module: &str,
    base_module_path: &[String],
    name_cfg_attrs: &HashMap<String, Vec<syn::Attribute>>,
    ref_cfg_attrs: &BTreeMap<String, Vec<syn::Attribute>>,
) -> Vec<ItemUse> {
    use quote::ToTokens;

    let mut out = Vec::new();
    // Per-name combined cfg = (target item's cfg) ∪ (reference site cfg). Both sources
    // gate the use; multiple #[cfg(...)] attrs are AND-ed by rustc.
    let combined_cfgs: BTreeMap<&String, Vec<syn::Attribute>> = siblings
        .iter()
        .map(|s| (s, combine_cfgs(name_cfg_attrs.get(s), ref_cfg_attrs.get(s))))
        .collect();
    // Group by (target module, combined-cfg-fingerprint). Same cfg → single grouped use.
    let mut by_bucket: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for s in siblings {
        let Some(m) = name_to_module.get(s) else {
            continue;
        };
        if m == own_module {
            continue;
        }
        let attrs = combined_cfgs.get(s);
        let cfg_fingerprint = attrs
            .map(|v| {
                v.iter()
                    .map(|a| a.to_token_stream().to_string())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .unwrap_or_default();
        by_bucket
            .entry((m.clone(), cfg_fingerprint))
            .or_default()
            .insert(s.clone());
    }
    for ((module, _fingerprint), names) in by_bucket {
        let names_vec: Vec<String> = names.iter().cloned().collect();
        let module_path = crate_relative_path(base_module_path, &module);
        let src = if names_vec.len() == 1 {
            format!("use {module_path}::{};", names_vec[0])
        } else {
            format!(
                "use {module_path}::{{{}}};",
                names_vec
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let mut parsed: ItemUse = match syn::parse_str(&src) {
            Ok(u) => u,
            Err(_) => continue,
        };
        if let Some(first) = names_vec.first()
            && let Some(attrs) = combined_cfgs.get(first)
        {
            parsed.attrs.extend(attrs.iter().cloned());
        }
        out.push(parsed);
    }
    out
}

/// Concatenate two optional cfg-attribute lists, deduplicating by their textual form so
/// the same cfg isn't attached twice when both target-item and reference-site agree.
fn combine_cfgs(
    target: Option<&Vec<syn::Attribute>>,
    refsite: Option<&Vec<syn::Attribute>>,
) -> Vec<syn::Attribute> {
    let mut out: Vec<syn::Attribute> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for attr in target.into_iter().chain(refsite).flatten() {
        let key = attr.to_token_stream().to_string();
        if seen.insert(key) {
            out.push(attr.clone());
        }
    }
    out
}

/// Render `use crate::<name>;` for each residue reference, combining target-item cfg
/// attrs (`name_cfg_attrs`) with reference-site cfg attrs (`ref_cfg_attrs`).
pub fn render_residue_uses(
    refs: &BTreeSet<String>,
    base_module_path: &[String],
    name_cfg_attrs: &HashMap<String, Vec<syn::Attribute>>,
    ref_cfg_attrs: &BTreeMap<String, Vec<syn::Attribute>>,
) -> Vec<ItemUse> {
    let mut out = Vec::new();
    let parent_path = crate_relative_path(base_module_path, "");
    for r in refs {
        let src = if parent_path == "crate" {
            format!("use crate::{r};")
        } else {
            format!("use {parent_path}::{r};")
        };
        let mut parsed: ItemUse = match syn::parse_str(&src) {
            Ok(u) => u,
            Err(_) => continue,
        };
        let combined = combine_cfgs(name_cfg_attrs.get(r), ref_cfg_attrs.get(r));
        parsed.attrs.extend(combined);
        out.push(parsed);
    }
    out
}

fn crate_relative_path(base_module_path: &[String], tail: &str) -> String {
    let mut parts = Vec::with_capacity(base_module_path.len() + 2);
    parts.push("crate".to_owned());
    parts.extend(base_module_path.iter().cloned());
    if !tail.is_empty() {
        parts.push(tail.to_owned());
    }
    parts.join("::")
}

/// Dedup a list of pruned `ItemUse`s by bound name.
///
/// When multiple bundles in the same target module each pruned the same source `use` to
/// a different subset, naïve concatenation emits `use foo::{A, B}; use foo::{B, C};` —
/// `B` is bound twice and the compiler refuses to build. This deduplicates by bound
/// name: the first emission to bind a name keeps it; later emissions are pruned to drop
/// the duplicate name.
///
/// Unconditional uses (no `#[cfg(...)]` attribute) are processed *before* cfg-gated
/// ones, so a name needed both unconditionally and inside a cfg block always settles
/// to the unconditional emission — otherwise the cfg-gated version would win whenever
/// it happened to come earlier in the input, silently disabling the import in feature
/// builds. Within each partition, original order is preserved. Glob trees pass through
/// unchanged (we treat them as opaque).
pub fn merge_external_uses(uses: Vec<ItemUse>) -> Vec<ItemUse> {
    // Stable partition: unconditional first, cfg-gated after.
    let (unconditional, conditional): (Vec<ItemUse>, Vec<ItemUse>) =
        uses.into_iter().partition(|u| !has_cfg_attr(u));
    let mut already_bound_unconditional: HashSet<String> = HashSet::new();
    let mut already_bound_conditional: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();
    for u in unconditional.into_iter().chain(conditional) {
        if use_contains_glob(&u.tree) {
            // Globs always emit (we can't enumerate what they bind).
            out.push(u);
            continue;
        }
        let bound = use_bound_names(&u.tree);
        let cfg_fp = cfg_fingerprint(&u);
        let still_needed: HashSet<&str> = bound
            .iter()
            .filter(|n| {
                if already_bound_unconditional.contains(n.as_str()) {
                    return false;
                }
                cfg_fp.as_ref().is_none_or(|fp| {
                    !already_bound_conditional.contains(&(n.to_string(), fp.clone()))
                })
            })
            .map(String::as_str)
            .collect();
        if still_needed.is_empty() {
            if use_contains_anonymous_rename(&u.tree) {
                // `use Trait as _;` binds no local name, but the trait may be
                // required for method dispatch or macros. Keep only the anonymous
                // leaves so mixed groups do not reintroduce duplicate named imports.
                let empty = HashSet::new();
                if let Some(pruned) = prune_use_to_keep(&u, &empty) {
                    out.push(pruned);
                }
            }
            continue;
        }
        if let Some(pruned) = prune_use_to_keep(&u, &still_needed) {
            for n in &still_needed {
                if let Some(fp) = &cfg_fp {
                    already_bound_conditional.insert(((*n).to_string(), fp.clone()));
                } else {
                    already_bound_unconditional.insert((*n).to_string());
                }
            }
            out.push(pruned);
        }
    }
    out
}

fn has_cfg_attr(u: &ItemUse) -> bool {
    u.attrs.iter().any(|a| a.path().is_ident("cfg"))
}

fn cfg_fingerprint(u: &ItemUse) -> Option<String> {
    let mut cfgs: Vec<String> = u
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("cfg"))
        .map(ToTokens::to_token_stream)
        .map(|tokens| tokens.to_string())
        .collect();
    if cfgs.is_empty() {
        return None;
    }
    cfgs.sort();
    Some(cfgs.join("|"))
}

/// Heuristically detect names that look like Rust trait extension types — by convention
/// they end in `Ext` (e.g., `AsyncReadExt`, `IteratorExt`). Such traits are typically
/// only used via their methods (`.read(...)`), so the token walker won't see the name
/// directly, and naïve pruning would drop them.
fn looks_like_trait_extension(name: &str) -> bool {
    name.ends_with("Ext") && name.len() > 3
}

/// Prune every `Item::Use` in `residue` so it binds only names that the *non-Use* residue
/// items actually reference. Drops uses that have nothing left after pruning.
///
/// Trait-extension imports (names ending in `Ext` like `AsyncReadExt`) are kept even when
/// they don't appear by name in the residue's tokens — they're typically only invoked via
/// method calls (e.g., `reader.read_to_end(...)`), which the kit can't see without type
/// resolution. This is the same gap that `[modules.<name>] extra_uses` solves for moved
/// bundles; for the residue, the heuristic is the kit-side default. Anonymous-trait
/// imports (`use foo::Trait as _;`) bind no name we can match, so they're always kept too.
///
/// This is the residue-side counterpart to per-bundle pruning in [`plan_imports`]. After
/// items move out of the parent file into modules, many of the parent's original `use`
/// statements only existed for now-moved items — leaving them produces a flood of
/// `unused_imports` warnings.
pub fn prune_residue_uses(residue: &mut Vec<Item>) {
    prune_residue_uses_with_extra_items(residue, &[]);
}

/// Like [`prune_residue_uses`], but also treats `extra_items` as residue consumers.
///
/// This is used when the parent module has existing out-of-line child modules that remain in
/// place after the split. Those child modules can still reference crate-root public reexports
/// with paths like `crate::Foo`; pruning the parent without seeing those references breaks
/// the unchanged child module.
pub fn prune_residue_uses_with_extra_items(residue: &mut Vec<Item>, extra_items: &[Item]) {
    // Top-level idents (not preceded by `::`) — only these are real references that need
    // an import. Path-segment occurrences (`std::io::Error`) don't.
    let mut top_level: HashSet<String> = HashSet::new();
    for item in residue.iter() {
        if matches!(item, Item::Use(_)) {
            continue;
        }
        collect_parent_residue_idents_from_item(item, &mut top_level);
    }
    for item in extra_items {
        collect_crate_root_path_idents_from_tokens(item.to_token_stream(), &mut top_level);
    }

    // Per-ident cfg context: walk the residue's AST tracking the active `#[cfg(...)]`
    // stack so we can attribute each top-level reference to its cfg context.
    let mut visitor = CfgIdentVisitor::without_nested_modules();
    for item in residue.iter() {
        if matches!(item, Item::Use(_)) {
            continue;
        }
        visitor.visit_item(item);
    }
    let cfg_map = visitor.out;

    // Track names already covered by an emitted residue use, so two source uses that
    // both bind the same name don't both survive.
    let mut already_bound: HashSet<String> = HashSet::new();
    let mut new_items: Vec<Item> = Vec::with_capacity(residue.len());
    for item in residue.drain(..) {
        let Item::Use(u) = &item else {
            new_items.push(item);
            continue;
        };
        if use_contains_glob(&u.tree) {
            // Globs are opaque — we can't enumerate what they bind, so we keep them.
            let mut kept = u.clone();
            allow_unused_imports_on_use(&mut kept);
            new_items.push(Item::Use(kept));
            continue;
        }
        let bound = use_bound_names(&u.tree);
        if bound.is_empty() {
            // `use foo::Trait as _;` — bound names empty under our `_`-skipping rule.
            // The trait is in scope for method dispatch only; we can't tell if it's
            // still needed, so keep it as-is.
            let mut kept = u.clone();
            allow_unused_imports_on_use(&mut kept);
            new_items.push(Item::Use(kept));
            continue;
        }
        let is_public_reexport = matches!(u.vis, syn::Visibility::Public(_));

        // Partition still-needed names by their cfg fingerprint, so a use that binds a
        // mix of unconditional and cfg-gated names emits one statement per cfg.
        let mut by_cfg: BTreeMap<String, (Vec<String>, Vec<Attribute>)> = BTreeMap::new();
        for n in &bound {
            if already_bound.contains(n.as_str()) {
                continue;
            }
            let referenced = top_level.contains(n.as_str()) || looks_like_trait_extension(n);
            if !referenced {
                continue;
            }
            let (fp, attrs) = if is_public_reexport {
                (String::new(), Vec::new())
            } else {
                name_cfg_fingerprint(n.as_str(), &cfg_map)
            };
            let entry = by_cfg.entry(fp).or_insert_with(|| (Vec::new(), attrs));
            entry.0.push(n.clone());
        }
        for (fp, (names, cfg_attrs)) in by_cfg {
            let needed: HashSet<&str> = names.iter().map(String::as_str).collect();
            if let Some(mut pruned) = prune_use_to_keep_preserving_group_renames(u, &needed) {
                for n in &needed {
                    already_bound.insert((*n).to_string());
                }
                if !fp.is_empty() {
                    let existing: HashSet<String> = pruned
                        .attrs
                        .iter()
                        .map(|a| a.to_token_stream().to_string())
                        .collect();
                    for a in cfg_attrs {
                        if !existing.contains(&a.to_token_stream().to_string()) {
                            pruned.attrs.push(a);
                        }
                    }
                }
                allow_unused_imports_on_use(&mut pruned);
                new_items.push(Item::Use(pruned));
            }
        }
    }
    *residue = new_items;
}

fn allow_unused_imports_on_use(item: &mut ItemUse) {
    let already_allowed = item.attrs.iter().any(|attr| {
        attr.path().is_ident("allow")
            && attr
                .to_token_stream()
                .to_string()
                .contains("unused_imports")
    });
    if !already_allowed {
        item.attrs.push(syn::parse_quote!(#[allow(unused_imports)]));
    }
}

/// Used by the driver: pull every `Item::Use` out of a file, return them as a vec.
pub fn collect_uses(file: &File) -> Vec<ItemUse> {
    file.items
        .iter()
        .filter_map(|i| {
            if let Item::Use(u) = i {
                Some(u.clone())
            } else {
                None
            }
        })
        .collect()
}

/// Helper for use by [`crate::visibility`]: every identifier in a raw [`ItemImpl`]'s tokens.
pub fn impl_referenced_idents(imp: &ItemImpl) -> HashSet<String> {
    let mut idents = HashSet::new();
    collect_idents_from_tokens(imp.to_token_stream(), &mut idents);
    idents
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use syn::parse_file;

    use super::*;
    use crate::items::extract_bundles;

    #[test]
    fn use_bound_names_handles_grouped_renames_and_globs() {
        let u: ItemUse = syn::parse_str("use foo::{A, B as C, sub::*};").unwrap();
        let names = use_bound_names(&u.tree);
        assert_eq!(names, vec!["A", "C"]);
        assert!(use_contains_glob(&u.tree));
    }

    #[test]
    fn plan_imports_attaches_referenced_uses() {
        let f = parse_file(indoc! {"
            use std::collections::HashMap;
            use std::sync::Arc;

            pub struct Cache { map: HashMap<String, Arc<u8>> }
            impl Cache {
                pub fn new() -> Self { Cache { map: HashMap::new() } }
            }

            pub struct Other;
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let cache_plan = &plans[bundles.iter().position(|b| b.name == "Cache").unwrap()];
        let names: Vec<String> = cache_plan
            .external
            .iter()
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();
        assert!(names.contains(&"HashMap".to_string()), "{names:?}");
        assert!(names.contains(&"Arc".to_string()), "{names:?}");
    }

    #[test]
    fn plan_imports_detects_siblings() {
        let f = parse_file(indoc! {"
            pub struct Engine;
            pub struct Driver { engine: Engine }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let driver = &plans[bundles.iter().position(|b| b.name == "Driver").unwrap()];
        assert!(driver.siblings.contains("Engine"));
    }

    #[test]
    fn plan_imports_skips_self_reference() {
        let f = parse_file(indoc! {"
            pub struct Node { next: Option<Box<Node>> }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        assert!(plans[0].siblings.is_empty());
    }

    #[test]
    fn glob_uses_are_carried_along() {
        let f = parse_file(indoc! {"
            use crate::prelude::*;
            pub struct Foo;
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        assert_eq!(plans[0].glob_uses.len(), 1);
    }

    #[test]
    fn group_use_is_pruned_to_referenced_names() {
        let f = parse_file(indoc! {"
            use foo::{A, B, C};

            pub struct Holder { x: B }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        assert_eq!(plans[0].external.len(), 1);
        let names: Vec<String> = plans[0]
            .external
            .iter()
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();
        assert_eq!(names, vec!["B"], "expected only B, got {names:?}");
    }

    #[test]
    fn nested_group_use_is_pruned_recursively() {
        let f = parse_file(indoc! {"
            use foo::{a::{X, Y}, b::Z};
            pub struct Holder { x: Y, y: Z }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        // The pruned use should keep Y and Z but drop X.
        assert_eq!(plans[0].external.len(), 1);
        let rendered = plans[0].external[0].to_token_stream().to_string();
        assert!(rendered.contains('Y'), "{rendered}");
        assert!(rendered.contains('Z'), "{rendered}");
        assert!(!rendered.contains('X'), "{rendered}");
    }

    #[test]
    fn renamed_use_pruned_by_bound_name() {
        let f = parse_file(indoc! {"
            use foo::{Bar as Baz, Quux};
            pub struct Holder { x: Baz }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let rendered = plans[0].external[0].to_token_stream().to_string();
        assert!(rendered.contains("Bar as Baz"), "{rendered}");
        assert!(!rendered.contains("Quux"), "{rendered}");
    }

    #[test]
    fn grouped_anonymous_trait_import_travels_with_referenced_group_member() {
        let f = parse_file(indoc! {"
            use sha2::{Digest as _, Sha256};

            pub struct Hash;
            impl Hash {
                pub fn digest(bytes: &[u8]) -> Vec<u8> {
                    Sha256::digest(bytes).to_vec()
                }
            }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let rendered = plans[0].external[0].to_token_stream().to_string();
        assert!(rendered.contains("Digest as _"), "{rendered}");
        assert!(rendered.contains("Sha256"), "{rendered}");
    }

    #[test]
    fn public_reexport_group_travels_whole_when_one_name_is_referenced() {
        let f = parse_file(indoc! {"
            pub use external::{ApiA, ApiB, ApiC};

            pub struct Holder {
                value: ApiA,
            }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let rendered = plans[0].external[0].to_token_stream().to_string();

        assert!(rendered.contains("pub use"), "{rendered}");
        assert!(rendered.contains("ApiA"), "{rendered}");
        assert!(rendered.contains("ApiB"), "{rendered}");
        assert!(rendered.contains("ApiC"), "{rendered}");
    }

    #[test]
    fn plan_imports_ignores_inline_child_module_import_scope() {
        let f = parse_file(indoc! {"
            use std::path::{Path, PathBuf};

            pub struct Preflight;

            pub mod signing {
                use std::path::Path;

                pub fn check(path: &Path) {
                    let _ = path;
                }
            }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let names: Vec<String> = plans
            .iter()
            .flat_map(|plan| plan.external.iter())
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();

        assert!(!names.contains(&"Path".to_owned()), "{names:?}");
        assert!(!names.contains(&"PathBuf".to_owned()), "{names:?}");
    }

    #[test]
    fn plan_imports_keeps_parent_imports_for_super_glob_inline_modules() {
        let f = parse_file(indoc! {"
            use std::marker::PhantomData;

            pub mod tests {
                use super::*;

                pub fn marker<T>() -> PhantomData<T> {
                    PhantomData
                }
            }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let names: Vec<String> = plans
            .iter()
            .flat_map(|plan| plan.external.iter())
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();

        assert!(names.contains(&"PhantomData".to_owned()), "{names:?}");
    }

    #[test]
    fn plan_imports_keeps_parent_imports_for_explicit_super_inline_modules() {
        let f = parse_file(indoc! {"
            use std::marker::PhantomData;

            pub mod tests {
                use super::PhantomData as Marker;

                pub fn marker<T>() -> Marker<T> {
                    super::PhantomData
                }
            }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let names: Vec<String> = plans
            .iter()
            .flat_map(|plan| plan.external.iter())
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();

        assert!(names.contains(&"PhantomData".to_owned()), "{names:?}");
        assert!(!names.contains(&"Marker".to_owned()), "{names:?}");
    }

    #[test]
    fn overlapping_source_uses_dedup_by_bound_name() {
        // Two source uses both bind `BackendError`; the bundle uses BackendError + A + C.
        // Naive pruning would emit `use foo::BackendError;` twice. Dedup by name should
        // keep only one.
        let f = parse_file(indoc! {"
            use foo::{BackendError, A, B};
            use foo::{BackendError, C, D};
            pub struct Holder { a: A, c: C, e: BackendError }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let names: Vec<String> = plans[0]
            .external
            .iter()
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();
        let backend_count = names.iter().filter(|n| *n == "BackendError").count();
        assert_eq!(
            backend_count, 1,
            "BackendError emitted {backend_count} times: {names:?}"
        );
        // A and C should each appear exactly once.
        assert_eq!(names.iter().filter(|n| *n == "A").count(), 1, "{names:?}");
        assert_eq!(names.iter().filter(|n| *n == "C").count(), 1, "{names:?}");
    }

    #[test]
    fn merge_external_uses_dedupes_overlap() {
        // Two pruned uses from different bundles that share `B`. After merging, B should
        // appear exactly once.
        let u1: ItemUse = syn::parse_str("use foo::{A, B};").unwrap();
        let u2: ItemUse = syn::parse_str("use foo::{B, C};").unwrap();
        let merged = merge_external_uses(vec![u1, u2]);
        let names: Vec<String> = merged
            .iter()
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();
        assert_eq!(names.iter().filter(|n| *n == "A").count(), 1, "{names:?}");
        assert_eq!(names.iter().filter(|n| *n == "B").count(), 1, "{names:?}");
        assert_eq!(names.iter().filter(|n| *n == "C").count(), 1, "{names:?}");
    }

    #[test]
    fn merge_external_uses_prunes_renamed_duplicates_strictly() {
        let u1: ItemUse = syn::parse_str(
            "use firkin_oci::{ImageConfig, LinuxCapabilities as OciLinuxCapabilities, Process as OciProcess};",
        )
        .unwrap();
        let u2: ItemUse = syn::parse_str(
            "use firkin_oci::{Linux, LinuxCapabilities as OciLinuxCapabilities, Process as OciProcess};",
        )
        .unwrap();

        let merged = merge_external_uses(vec![u1, u2]);
        let names: Vec<String> = merged
            .iter()
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();

        assert_eq!(
            names
                .iter()
                .filter(|n| *n == "OciLinuxCapabilities")
                .count(),
            1,
            "{names:?}"
        );
        assert_eq!(
            names.iter().filter(|n| *n == "OciProcess").count(),
            1,
            "{names:?}"
        );
        assert_eq!(
            names.iter().filter(|n| *n == "Linux").count(),
            1,
            "{names:?}"
        );
    }

    #[test]
    fn merge_external_uses_drops_fully_redundant_uses() {
        // The second use is a strict subset of the first; should be dropped entirely.
        let u1: ItemUse = syn::parse_str("use foo::{A, B, C};").unwrap();
        let u2: ItemUse = syn::parse_str("use foo::B;").unwrap();
        let merged = merge_external_uses(vec![u1, u2]);
        assert_eq!(merged.len(), 1);
    }

    #[test]
    fn merge_external_uses_keeps_anonymous_trait_imports() {
        let u1: ItemUse = syn::parse_str("use std::fmt::Write as _;").unwrap();
        let merged = merge_external_uses(vec![u1]);
        let rendered = merged
            .iter()
            .map(ToTokens::to_token_stream)
            .map(|tokens| tokens.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Write as _"), "{rendered}");
    }

    #[test]
    fn merge_external_uses_prunes_named_parts_from_redundant_anonymous_groups() {
        let u1: ItemUse =
            syn::parse_str("use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};").unwrap();
        let u2: ItemUse = syn::parse_str("use tokio::io::{AsyncRead, AsyncReadExt as _};").unwrap();
        let merged = merge_external_uses(vec![u1, u2]);
        let rendered = merged
            .iter()
            .map(ToTokens::to_token_stream)
            .map(|tokens| tokens.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(rendered.matches("AsyncRead ,").count(), 1, "{rendered}");
        assert!(rendered.contains("AsyncReadExt as _"), "{rendered}");
    }

    #[test]
    fn merge_external_uses_keeps_distinct_cfg_imports_for_same_name() {
        let u1: ItemUse =
            syn::parse_str("#[cfg(feature = \"a\")] use foo::PlatformThing;").unwrap();
        let u2: ItemUse =
            syn::parse_str("#[cfg(feature = \"b\")] use foo::PlatformThing;").unwrap();
        let merged = merge_external_uses(vec![u1, u2]);
        assert_eq!(merged.len(), 2, "{merged:#?}");
        let cfgs: Vec<String> = merged
            .iter()
            .flat_map(|u| u.attrs.iter().map(|a| a.to_token_stream().to_string()))
            .collect();
        assert!(cfgs.iter().any(|cfg| cfg.contains("\"a\"")), "{cfgs:?}");
        assert!(cfgs.iter().any(|cfg| cfg.contains("\"b\"")), "{cfgs:?}");
    }

    #[test]
    fn prune_residue_uses_drops_uses_with_no_remaining_consumer() {
        // After splitting, the residue file still contains old `use` statements but the
        // items they supported have moved out. We expect those uses to be dropped.
        let f = parse_file(indoc! {"
            use std::collections::HashMap;
            use std::sync::Arc;

            pub const KEEP: u32 = 1;

            // BTreeMap is referenced — keep that use alive.
            use std::collections::BTreeMap;
            pub static MAP: Option<BTreeMap<String, u32>> = None;
        "})
        .unwrap();
        let mut items: Vec<Item> = f.items;
        prune_residue_uses(&mut items);
        let names: Vec<String> = items
            .iter()
            .filter_map(|i| {
                if let Item::Use(u) = i {
                    Some(use_bound_names(&u.tree))
                } else {
                    None
                }
            })
            .flatten()
            .collect();
        assert!(
            names.contains(&"BTreeMap".to_string()),
            "BTreeMap should survive: {names:?}"
        );
        assert!(
            !names.contains(&"HashMap".to_string()),
            "HashMap should be pruned: {names:?}"
        );
        assert!(
            !names.contains(&"Arc".to_string()),
            "Arc should be pruned: {names:?}"
        );
    }

    #[test]
    fn prune_residue_uses_prunes_groups() {
        let f = parse_file(indoc! {"
            use std::path::{Component, Path, PathBuf};
            pub fn make() -> PathBuf { PathBuf::new() }
        "})
        .unwrap();
        let mut items: Vec<Item> = f.items;
        prune_residue_uses(&mut items);
        let names: Vec<String> = items
            .iter()
            .filter_map(|i| {
                if let Item::Use(u) = i {
                    Some(use_bound_names(&u.tree))
                } else {
                    None
                }
            })
            .flatten()
            .collect();
        assert_eq!(names, vec!["PathBuf"], "{names:?}");
    }

    #[test]
    fn prune_residue_uses_keeps_trait_extension_imports() {
        // AsyncReadExt is never named in the residue body (only its `.read()` method is
        // called), but the heuristic should keep it — extension traits are by convention
        // only invoked via method dispatch.
        let f = parse_file(indoc! {r#"
            use std::collections::HashMap;
            use tokio::io::{AsyncRead, AsyncReadExt};
            pub async fn read_all<R: AsyncRead + Unpin>(mut r: R) -> std::io::Result<Vec<u8>> {
                let mut buf = Vec::new();
                r.read_to_end(&mut buf).await?;
                Ok(buf)
            }
        "#})
        .unwrap();
        let mut items: Vec<Item> = f.items;
        prune_residue_uses(&mut items);
        let names: Vec<String> = items
            .iter()
            .filter_map(|i| {
                if let Item::Use(u) = i {
                    Some(use_bound_names(&u.tree))
                } else {
                    None
                }
            })
            .flatten()
            .collect();
        assert!(
            names.contains(&"AsyncReadExt".to_string()),
            "AsyncReadExt should survive: {names:?}"
        );
        assert!(
            !names.contains(&"HashMap".to_string()),
            "HashMap should be pruned: {names:?}"
        );
    }

    #[test]
    fn prune_residue_uses_keeps_anonymous_trait_imports() {
        // `use base64::Engine as _;` brings the trait into scope without binding a name.
        // We must keep it; we have no way to tell if it's still needed.
        let f = parse_file(indoc! {r#"
            use base64::Engine as _;
            pub fn enc(b: &[u8]) -> String {
                base64::engine::general_purpose::STANDARD.encode(b)
            }
        "#})
        .unwrap();
        let mut items: Vec<Item> = f.items;
        prune_residue_uses(&mut items);
        let kept_anon = items.iter().any(|i| {
            if let Item::Use(u) = i {
                let s = u.to_token_stream().to_string();
                s.contains("Engine") && s.contains("as _")
            } else {
                false
            }
        });
        assert!(kept_anon, "anon trait import should survive");
    }

    #[test]
    fn prune_residue_uses_keeps_globs() {
        let f = parse_file(indoc! {"
            use crate::prelude::*;
            pub const X: u32 = 1;
        "})
        .unwrap();
        let mut items: Vec<Item> = f.items;
        prune_residue_uses(&mut items);
        let glob_count = items
            .iter()
            .filter(|i| matches!(i, Item::Use(u) if use_contains_glob(&u.tree)))
            .count();
        assert_eq!(glob_count, 1);
    }

    #[test]
    fn prune_residue_uses_with_extra_items_keeps_crate_root_reexports() {
        let f = parse_file(indoc! {"
            pub use firkin_vsock::{VsockListener, VsockPeer};
            use serde::Serialize;
            pub struct Vm;
        "})
        .unwrap();
        let extra = parse_file(indoc! {"
            fn accept(peer: crate::VsockPeer) {
                let _ = peer;
            }

            fn child_local_serde(_: Serialize) {}
        "})
        .unwrap();
        let mut items: Vec<Item> = f.items;

        prune_residue_uses_with_extra_items(&mut items, &extra.items);

        let uses: Vec<Vec<String>> = items
            .iter()
            .filter_map(|item| match item {
                Item::Use(item) => Some(use_bound_names(&item.tree)),
                _ => None,
            })
            .collect();
        assert_eq!(uses, vec![vec!["VsockPeer".to_owned()]]);
    }

    #[test]
    fn prune_residue_uses_keeps_grouped_rename_when_sibling_is_referenced() {
        let f = parse_file(indoc! {"
            use sha2::{Digest as ShaDigest, Sha256};
            pub fn test_digest(bytes: &[u8]) -> String {
                format!(\"sha256:{:x}\", Sha256::digest(bytes))
            }
        "})
        .unwrap();
        let mut items: Vec<Item> = f.items;

        prune_residue_uses(&mut items);

        let uses: Vec<Vec<String>> = items
            .iter()
            .filter_map(|item| match item {
                Item::Use(item) => Some(use_bound_names(&item.tree)),
                _ => None,
            })
            .collect();
        assert_eq!(
            uses,
            vec![vec!["Sha256".to_owned(), "ShaDigest".to_owned()]]
        );
    }

    #[test]
    fn prune_residue_uses_does_not_cfg_gate_public_reexports_from_local_refs() {
        let f = parse_file(indoc! {"
            pub use foo::{ApiType, OtherType};

            #[cfg(test)]
            fn local_test_only(_: ApiType) {}
        "})
        .unwrap();
        let mut items: Vec<Item> = f.items;

        prune_residue_uses(&mut items);

        let rendered = items
            .iter()
            .filter_map(|item| match item {
                Item::Use(item) => Some(item.to_token_stream().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("pub use"), "{rendered}");
        assert!(rendered.contains("ApiType"), "{rendered}");
        assert!(!rendered.contains("cfg"), "{rendered}");
        assert!(!rendered.contains("OtherType"), "{rendered}");
    }

    #[test]
    fn prune_residue_uses_ignores_inline_child_module_import_scope() {
        let f = parse_file(indoc! {"
            pub use api::{PublicApi, OtherApi};
            use serde::Serialize;

            pub struct Parent;

            #[cfg(test)]
            mod tests {
                use serde::Serialize;

                fn child_local(_: Serialize) {}
                fn public_reexport(_: crate::PublicApi) {}
            }
        "})
        .unwrap();
        let mut items: Vec<Item> = f.items;

        prune_residue_uses(&mut items);

        let rendered = items
            .iter()
            .filter_map(|item| match item {
                Item::Use(item) => Some(item.to_token_stream().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("PublicApi"), "{rendered}");
        assert!(!rendered.contains("OtherApi"), "{rendered}");
        assert!(!rendered.contains("Serialize"), "{rendered}");
    }

    #[test]
    fn prune_residue_uses_keeps_parent_imports_for_super_glob_inline_tests() {
        let f = parse_file(indoc! {"
            use std::fs;
            use sha2::{Digest as ShaDigest, Sha256};

            #[cfg(test)]
            mod tests {
                use super::*;

                fn digest(bytes: &[u8]) -> String {
                    let _ = fs::read(\"/tmp/missing\");
                    format!(\"sha256:{:x}\", Sha256::digest(bytes))
                }
            }
        "})
        .unwrap();
        let mut items: Vec<Item> = f.items;

        prune_residue_uses(&mut items);

        let rendered = items
            .iter()
            .filter_map(|item| match item {
                Item::Use(item) => Some(item.to_token_stream().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("std :: fs"), "{rendered}");
        assert!(rendered.contains("Sha256"), "{rendered}");
        assert!(rendered.contains("ShaDigest"), "{rendered}");
        assert!(rendered.contains("cfg (test)"), "{rendered}");
    }

    #[test]
    fn prune_residue_uses_keeps_parent_imports_for_explicit_super_inline_tests() {
        let f = parse_file(indoc! {"
            use std::fs;
            use sha2::{Digest as ShaDigest, Sha256};

            #[cfg(test)]
            mod tests {
                use super::{Sha256, fs};

                fn digest(bytes: &[u8]) -> String {
                    let _ = fs::read(\"/tmp/missing\");
                    format!(\"sha256:{:x}\", super::Sha256::digest(bytes))
                }
            }
        "})
        .unwrap();
        let mut items: Vec<Item> = f.items;

        prune_residue_uses(&mut items);

        let rendered = items
            .iter()
            .filter_map(|item| match item {
                Item::Use(item) => Some(item.to_token_stream().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("std :: fs"), "{rendered}");
        assert!(rendered.contains("Sha256"), "{rendered}");
        assert!(rendered.contains("ShaDigest"), "{rendered}");
    }

    #[test]
    fn cfg_attr_on_item_propagates_to_external_use() {
        // PathBuf is referenced only inside the cfg-gated function body. The emitted
        // `use std::path::PathBuf;` should carry the same cfg attribute.
        let f = parse_file(indoc! {r#"
            use std::path::PathBuf;

            #[cfg(feature = "snapshot")]
            pub fn make() -> PathBuf { PathBuf::new() }
        "#})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        assert_eq!(plans[0].external.len(), 1);
        let attrs_text: Vec<String> = plans[0].external[0]
            .attrs
            .iter()
            .map(|a| a.to_token_stream().to_string())
            .collect();
        assert!(
            attrs_text
                .iter()
                .any(|s| s.contains("cfg") && s.contains("snapshot")),
            "expected cfg propagation, got attrs: {attrs_text:?}"
        );
    }

    #[test]
    fn unconditional_reference_blocks_cfg_propagation_after_merge() {
        // Two bundles in the same logical module: one references PathBuf
        // unconditionally, the other only under cfg. Each bundle's *own* plan reflects
        // its own cfg context — but the driver-level merge (`merge_external_uses`)
        // collapses them, and the unconditional use must win (because it's needed even
        // when the feature is off).
        let f = parse_file(indoc! {r#"
            use std::path::PathBuf;

            pub fn always() -> PathBuf { PathBuf::new() }

            #[cfg(feature = "snapshot")]
            pub fn cond() -> PathBuf { PathBuf::new() }
        "#})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        // Concatenate every bundle's external in source order, then merge.
        let mut concat: Vec<ItemUse> = Vec::new();
        for p in &plans {
            concat.extend(p.external.iter().cloned());
        }
        let merged = merge_external_uses(concat);
        let pathbuf_use = merged
            .iter()
            .find(|u| use_bound_names(&u.tree).iter().any(|n| n == "PathBuf"))
            .expect("PathBuf use survives merge");
        let cfg_count = pathbuf_use
            .attrs
            .iter()
            .filter(|a| a.to_token_stream().to_string().contains("cfg"))
            .count();
        assert_eq!(
            cfg_count, 0,
            "merged PathBuf use should not be cfg-gated (referenced unconditionally too)"
        );
    }

    #[test]
    fn cfg_attr_on_impl_method_propagates() {
        let f = parse_file(indoc! {r#"
            use std::path::PathBuf;

            pub struct Owner;
            impl Owner {
                #[cfg(feature = "snapshot")]
                pub fn make(&self) -> PathBuf { PathBuf::new() }
            }
        "#})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let owner_idx = bundles.iter().position(|b| b.name == "Owner").unwrap();
        let attrs_text: Vec<String> = plans[owner_idx]
            .external
            .iter()
            .flat_map(|u| u.attrs.iter().map(|a| a.to_token_stream().to_string()))
            .collect();
        assert!(
            attrs_text
                .iter()
                .any(|s| s.contains("cfg") && s.contains("snapshot")),
            "expected cfg propagation from impl method, got: {attrs_text:?}"
        );
    }

    #[test]
    fn merge_external_uses_keeps_globs() {
        let u1: ItemUse = syn::parse_str("use foo::*;").unwrap();
        let u2: ItemUse = syn::parse_str("use foo::*;").unwrap();
        // Globs are opaque — we don't try to dedup them. Both pass through.
        let merged = merge_external_uses(vec![u1, u2]);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn external_uses_sorted_by_source_order() {
        // The bundle references all three names; their source-order rank is u_a, u_b, u_c.
        // Verify plan output preserves that order.
        let f = parse_file(indoc! {"
            use crate::a::A;
            use crate::b::B;
            use crate::c::C;
            pub struct Holder { x: A, y: B, z: C }
        "})
        .unwrap();
        let uses = collect_uses(&f);
        let (bundles, _) = extract_bundles(&f, None);
        let plans = plan_imports(&bundles, &uses, &bundles);
        let names: Vec<String> = plans[0]
            .external
            .iter()
            .flat_map(|u| use_bound_names(&u.tree))
            .collect();
        assert_eq!(names, vec!["A", "B", "C"]);
    }
}
