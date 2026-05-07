//! `rs-refactor-kit` — library helpers for bespoke AST-aware Rust refactor scripts.
//!
//! Sibling to [`rs-hack`](https://crates.io/crates/rs-hack). Where rs-hack offers a CLI for
//! consistent micro-edits across a codebase, this crate offers primitives for writing one-shot
//! Rust binaries that perform structural refactors — splitting monolithic files into modules,
//! extracting items between files, fixing up cross-module imports and visibility.
//!
//! All operations are syntactic (`syn`-based). For correctness on hard cases (method dispatch,
//! generic inference) the kit exposes [`oracle::run_cargo_check`] so a driver can iterate
//! against the compiler.

pub mod crate_graph;
pub mod crate_ingest;
pub mod crate_split;
pub mod driver;
pub mod error;
pub mod fs;
pub mod imports;
pub mod items;
pub mod members;
pub mod module;
pub mod module_crate_extract;
pub mod oracle;
pub mod visibility;

pub use error::{Error, Result};
