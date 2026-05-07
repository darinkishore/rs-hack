# rs-refactor-kit

Library helpers for writing bespoke AST-aware Rust refactor scripts.

Sibling to [`rs-hack`](../rs-hack/). Where rs-hack offers a CLI for consistent micro-edits
across a codebase, this crate offers primitives for writing one-shot Rust binaries that
perform structural refactors — splitting monolithic files into modules, extracting items
between files, and fixing up cross-module imports and visibility.

## Modules

- [`fs`](src/fs.rs) — parse / write / walk `.rs` files.
- [`crate_ingest`](src/crate_ingest.rs) — follow external `mod` declarations into a
  flattened item table for crate-scale refactors.
- [`items`](src/items.rs) — bundle a top-level item with its inherent + trait `impl` blocks.
- [`imports`](src/imports.rs) — per-bundle `use` inference, including format-string
  interpolation parsing and `#[derive(...)]` attribute scanning.
- [`visibility`](src/visibility.rs) — bump `pub(crate)` on items referenced cross-module,
  bidirectional between bundles and parent-file residue.
- [`members`](src/members.rs) — bump `pub(crate)` on struct fields and inherent impl
  methods accessed cross-module.
- [`module`](src/module.rs) — render a target module file (uses + items + impls), with
  `#[cfg(...)]` propagation onto sibling/residue uses.
- [`oracle`](src/oracle.rs) — run `cargo check --message-format=json` and parse diagnostics
  for fix-up loops.
- [`crate_split`](src/crate_split.rs) — hard-cut named top-level items into sibling workspace
  crates, generating manifests and rewriting consumers.
- [`module_crate_extract`](src/module_crate_extract.rs) — hard-cut an external module subtree
  into a sibling workspace crate, preserving child files and rewriting consumers.
- [`crate_graph`](src/crate_graph.rs) — check forbidden direct workspace dependency edges from
  `cargo metadata`.
- [`driver`](src/driver.rs) — `Refactor` accumulator: stage changes, print unified diff,
  apply on demand.
- [`error`](src/error.rs) — kit-level error type.

## Built-in driver: `split-by-grouping`

A binary at `src/bin/split_by_grouping.rs` consumes a TOML grouping file and applies a
structured module split. Spec format:

```toml
[refactor]
input = "/path/to/lib.rs"
reexport_policy = "glob"     # "glob" (default) or "none"

[modules.disk_pressure]
items = ["DiskPressureProbe", "HostDiskPressureProbe"]

[modules.interpreter]
extra_uses = ["use tokio::io::AsyncReadExt;"]   # for trait methods that don't
                                                # surface as identifier references
items = ["FirkinHttpRequest", "serve_firkin_code_interpreter"]
```

Run:

```bash
# Dry-run — prints unified diff
cargo run -p rs-refactor-kit --bin split-by-grouping -- --spec spec.toml

# Apply + run cargo check after
cargo run -p rs-refactor-kit --release --bin split-by-grouping -- \
    --spec spec.toml --apply --cargo-check ./containerization \
    --package firkin-runtime
```

## Built-in driver: `split-into-crates`

`split-into-crates` is the cross-crate hard-cut driver. It extracts named top-level item
bundles from one source crate into target workspace crates, rewrites consumers from the
old crate path to the new crate paths, updates manifests, and can run a forbidden-edge
policy after the split.

```toml
[split]
workspace_root = ".."
source_crate_path = "crates/substrate"
source_package = "firkin-substrate"
source_lib_ident = "firkin_substrate"
delete_source_crate = true

[[targets]]
package = "firkin-admission"
lib_ident = "firkin_admission"
path = "crates/admission"
items = ["ResourceBudget", "CapacityLedger"]
```

```bash
cargo run -p rs-refactor-kit --bin split-into-crates -- \
    --spec split.toml --apply --edge-policy forbidden-edges.toml
```

## Built-in driver: `extract-module-crate`

`extract-module-crate` is the directory/subtree extraction driver. It moves an external
module such as `src/single_node/mod.rs` into a new crate `src/lib.rs`, preserves the
child file tree, removes the old `mod` declaration and source files, rewrites consumers
from `old_crate::single_node::Name` to `new_crate::Name`, and updates workspace/package
manifests.

```toml
[extract]
workspace_root = ".."
source_crate_path = "crates/runtime"
source_package = "firkin-runtime"
source_lib_ident = "firkin_runtime"
module_path = ["single_node"]

[target]
package = "firkin-single-node"
lib_ident = "firkin_single_node"
path = "crates/single-node"
dependencies = ["firkin-core"]
```

```bash
cargo run -p rs-refactor-kit --bin extract-module-crate -- \
    --spec extract-single-node.toml --apply --cargo-check .. --edge-policy forbidden-edges.toml
```

The edge policy is a small TOML file:

```toml
workspace_root = ".."

[[forbidden]]
package = "firkin-core"
depends_on = ["firkin-runtime", "firkin-template", "firkin-e2b*"]
```

## What it gets right

For a 9078-line `runtime/lib.rs` with 187 top-level items, on a real-world codebase
(Apple's containerization runtime / firkin):

- 170 items partitioned across 19 hand-authored module groups; 17 items left as residue
  (constants + pre-existing inline `pub mod` re-export blocks).
- Per-module imports inferred from the source file's `use` statements, matching by every
  bound name *and* every identifier surfaced via format-string interpolation
  (`format!("...{IDENT}...")`) and derive macro attributes (`#[derive(ThisError)]`).
- Cross-module sibling references emitted as `use crate::other_module::Name;` with
  `#[cfg(feature = "...")]` propagated when the target item is feature-gated.
- Cross-module residue references (a moved item using a constant kept in `lib.rs`) emitted
  as `use crate::CONST_NAME;` with cfg propagation.
- Item-level visibility bumped to `pub(crate)` for both directions:
  - Bundle items referenced from residue or other modules.
  - Residue items referenced from any moved bundle.
- Field visibility bumped to `pub(crate)` for struct fields accessed via `.field` from
  another module, distinguishing field accesses (including turbofish-form method calls
  like `.cast::<T>()`) from method calls in the token stream.
- Inherent impl method visibility bumped to `pub(crate)` for methods called via `.method()`
  from another module.
- **Group-`use` pruning**: each generated module's `use foo::{...}` block is pruned to
  only the names that module's bundles actually reference, so a source
  `use crate::types::{A, B, C, D, E};` doesn't leak its full name list into a module that
  only needs `B`.
- **Type-leak follow-pass** (`visibility::fix_type_leaks`): after item/field/method
  visibility settles, any private type that ends up reachable through a `pub(crate)` field
  or fn signature is itself bumped to `pub(crate)`. Iterates to fixpoint, so chained
  leaks (`A → B → C`) all settle in one pass.
- **Residue-side `use` pruning**: after items move out of the parent file, the parent's
  original `use` statements are pruned to only what the residue body still references,
  with cfg attribution.
- **`#[cfg(...)]` propagation**: a `Visit`-based AST walker tracks the active cfg-attr
  stack while scanning each bundle (and the residue). When a name is referenced
  exclusively inside a single cfg context, the corresponding `use` statement is split
  out into its own emission with that cfg attached, so feature-gated names don't surface
  as `unused_imports` in default builds. Source group-`use`s are partitioned by cfg
  per name (`use foo::{Always, OnlyOnSnapshot};` becomes `use foo::Always;` plus
  `#[cfg(feature = "snapshot")] use foo::OnlyOnSnapshot;`).
- **Top-level vs path-segment ident filter**: `std::io::Error` no longer pulls in
  `use std::io;` — `io` only appears as a path segment, not a top-level reference.
- **Module-vs-binding disambiguation**: residue module references require path-prefix
  syntax (`template::Foo`) — a parameter named `template` doesn't trigger a spurious
  `use crate::template;`.
- **Per-module `pub use` vs `pub(crate) use`**: when every item in a destination module
  is at most `pub(crate)`, the parent's reexport is `pub(crate) use mod::*;` instead of
  `pub use mod::*;` (avoids the *"glob doesn't reexport anything with visibility `pub`
  because no imported item is public enough"* warning).

## What it doesn't get right

- **Trait extension methods** invoked via `.method()` (e.g.,
  `tokio::io::AsyncReadExt::read`) can't be inferred without type information. The kit
  emits no `use` for them in moved bundles; the spec's `[modules.<name>] extra_uses =
  [...]` field is the intended workaround. For the residue, names ending in `Ext` and
  anonymous-trait imports (`use foo::Trait as _;`) are kept by heuristic.
- **Tuple-struct fields** (`.0`, `.1`) tokenize as literals, not identifiers, and aren't
  visited by the field-bumping pass.
- **Module hierarchy beyond depth 1** — the driver assumes flat sibling modules under the
  parent file. Nested module groups (`crate::foo::bar`) need post-processing.
- **Conservative trait-extension keep**: the residue's `*Ext` and `... as _` heuristic
  keeps trait imports that *might* be needed, but won't always shrink to exactly what's
  used (e.g., it can't tell `AsyncWriteExt` from `AsyncReadExt` when only
  `.read_to_end()` is called). Result: a small number of `unused_imports` warnings on
  trait extensions in some builds. `cargo fix --lib` removes them.
- **`pub(crate) use mod::*;` with no `crate::*` consumers** — when every item in a
  module is `pub(crate)` AND no one references those items via `crate::Item` (only
  `crate::module::Item`), the reexport is dead. The kit doesn't currently scan all
  callers to detect this; the warning is benign.

When these come up, `cargo check --message-format=json` (via [`oracle`](src/oracle.rs))
gives a structured way to drive a fix-up loop.

## Firkin validation harness

The real-containerization proof stays disposable by default:

```bash
rs-refactor-kit/scripts/validate_firkin_workspace_refactors.sh
```

The harness runs the kit test suite, creates two `/tmp` worktrees from
`/Users/darin/vendor/github.com/apple/containerization`, applies the substrate Op B split and
single-node Op C extraction from the Firkin plan shape, runs workspace `cargo check` after each,
and removes both tmp worktrees on success. Set `CONTAINERIZATION_REPO=/path/to/containerization`
to use another checkout, `TMP_PARENT=/some/tmp` to choose the disposable parent directory, or
`KEEP_TMP=1` to keep the generated worktrees and diffs.

## Status

Bringup complete. End-to-end demonstrated on a real 9k-LOC monolith. See
`fixtures/runtime-split.toml` for the worked example.
