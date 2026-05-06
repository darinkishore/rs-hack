# rs-refactor-kit

Library helpers for writing bespoke AST-aware Rust refactor scripts.

Sibling to [`rs-hack`](../rs-hack/). Where rs-hack offers a CLI for consistent micro-edits
across a codebase, this crate offers primitives for writing one-shot Rust binaries that
perform structural refactors — splitting monolithic files into modules, extracting items
between files, and fixing up cross-module imports and visibility.

## Modules

- [`fs`](src/fs.rs) — parse / write / walk `.rs` files.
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
  another module, distinguishing field accesses from method calls in the token stream.
- Inherent impl method visibility bumped to `pub(crate)` for methods called via `.method()`
  from another module.

## What it doesn't get right

- **Trait extension methods** invoked via `.method()` (e.g.,
  `tokio::io::AsyncReadExt::read`) can't be inferred without type information. The kit
  emits no `use` for them; the spec's `[modules.<name>] extra_uses = [...]` field is the
  intended workaround.
- **Type leaks** like `pub(crate) field: T` where `T` is a private type aren't auto-fixed.
  These produce `private_in_public` warnings, not errors, and are typically rare.
- **Tuple-struct fields** (`.0`, `.1`) tokenize as literals, not identifiers, and aren't
  visited by the field-bumping pass.
- **Module hierarchy beyond depth 1** — the driver assumes flat sibling modules under the
  parent file. Nested module groups (`crate::foo::bar`) need post-processing.

When these come up, `cargo check --message-format=json` (via [`oracle`](src/oracle.rs))
gives a structured way to drive a fix-up loop.

## Status

Bringup complete. End-to-end demonstrated on a real 9k-LOC monolith. See
`fixtures/runtime-split.toml` for the worked example.
