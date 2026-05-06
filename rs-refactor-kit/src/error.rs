//! Errors used throughout the kit.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: syn::Error,
    },

    #[error("item `{name}` not found in {path}")]
    ItemNotFound { name: String, path: PathBuf },

    #[error("ambiguous item `{name}` in {path}: found {count} candidates")]
    AmbiguousItem {
        name: String,
        path: PathBuf,
        count: usize,
    },

    #[error("cargo check failed to spawn or finish: {0}")]
    CargoCheck(String),

    #[error("cargo check produced unexpected output: {0}")]
    CargoCheckParse(String),

    #[error("invalid path rewrite rule: {0}")]
    InvalidRewrite(String),

    #[error(transparent)]
    Anyhow(#[from] anyhow::Error),

    #[error(transparent)]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

pub type Result<T> = std::result::Result<T, Error>;
