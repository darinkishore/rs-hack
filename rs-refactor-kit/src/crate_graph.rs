//! Workspace crate dependency graph checks.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, anyhow};
use glob::Pattern;
use serde::Deserialize;

/// A direct-dependency policy for one workspace.
#[derive(Debug, Clone)]
pub struct EdgePolicySpec {
    /// Workspace root containing the root `Cargo.toml`.
    pub workspace_root: PathBuf,
    /// Cargo features to enable while reading metadata.
    pub features: Vec<String>,
    /// Forbidden direct edges.
    pub forbidden: Vec<ForbiddenEdgeRule>,
}

/// One forbidden direct-edge rule.
#[derive(Debug, Clone)]
pub struct ForbiddenEdgeRule {
    /// Package name or glob pattern for the source package.
    pub package: String,
    /// Package names or glob patterns that must not be direct dependencies.
    pub depends_on: Vec<String>,
}

/// One direct dependency that violates an edge policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeViolation {
    /// Package that declares the dependency.
    pub package: String,
    /// Forbidden workspace dependency.
    pub dependency: String,
    /// Policy source pattern that matched `package`.
    pub package_pattern: String,
    /// Policy dependency pattern that matched `dependency`.
    pub dependency_pattern: String,
}

#[derive(Debug, Deserialize)]
struct TomlPolicy {
    workspace_root: PathBuf,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    forbidden: Vec<TomlForbiddenRule>,
}

#[derive(Debug, Deserialize)]
struct TomlForbiddenRule {
    package: String,
    depends_on: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<MetadataPackage>,
    workspace_members: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct MetadataPackage {
    id: String,
    name: String,
    #[serde(default)]
    dependencies: Vec<MetadataDependency>,
}

#[derive(Debug, Deserialize)]
struct MetadataDependency {
    name: String,
    #[serde(default)]
    kind: Option<String>,
}

/// Load an edge-policy TOML file.
pub fn load_edge_policy(path: impl AsRef<Path>) -> anyhow::Result<EdgePolicySpec> {
    let path = path.as_ref();
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let raw: TomlPolicy = toml::from_str(&text).context("parsing edge policy TOML")?;
    let base = path
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", path.display()))?
        .parent()
        .ok_or_else(|| anyhow!("edge policy path has no parent"))?
        .to_path_buf();
    let workspace_root = if raw.workspace_root.is_absolute() {
        raw.workspace_root
    } else {
        base.join(raw.workspace_root)
    };

    Ok(EdgePolicySpec {
        workspace_root,
        features: raw.features,
        forbidden: raw
            .forbidden
            .into_iter()
            .map(|rule| ForbiddenEdgeRule {
                package: rule.package,
                depends_on: rule.depends_on,
            })
            .collect(),
    })
}

/// Return all direct workspace-dependency violations for `policy`.
pub fn check_forbidden_edges(policy: &EdgePolicySpec) -> anyhow::Result<Vec<EdgeViolation>> {
    let metadata = cargo_metadata(policy)?;
    let workspace_member_ids = metadata
        .workspace_members
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    let workspace_packages = metadata
        .packages
        .iter()
        .filter(|package| workspace_member_ids.contains(&package.id))
        .collect::<Vec<_>>();
    let workspace_names = workspace_packages
        .iter()
        .map(|package| package.name.as_str())
        .collect::<BTreeSet<_>>();

    let mut violations = Vec::new();
    for package in workspace_packages {
        for rule in &policy.forbidden {
            if !pattern_matches(&rule.package, &package.name)? {
                continue;
            }
            for dep in &package.dependencies {
                if dep.kind.as_deref() == Some("dev") {
                    continue;
                }
                if !workspace_names.contains(dep.name.as_str()) {
                    continue;
                }
                for forbidden in &rule.depends_on {
                    if pattern_matches(forbidden, &dep.name)? {
                        violations.push(EdgeViolation {
                            package: package.name.clone(),
                            dependency: dep.name.clone(),
                            package_pattern: rule.package.clone(),
                            dependency_pattern: forbidden.clone(),
                        });
                    }
                }
            }
        }
    }
    violations.sort_by(|a, b| {
        (
            &a.package,
            &a.dependency,
            &a.package_pattern,
            &a.dependency_pattern,
        )
            .cmp(&(
                &b.package,
                &b.dependency,
                &b.package_pattern,
                &b.dependency_pattern,
            ))
    });
    violations.dedup();
    Ok(violations)
}

fn cargo_metadata(policy: &EdgePolicySpec) -> anyhow::Result<Metadata> {
    let mut cmd = Command::new("cargo");
    cmd.arg("metadata")
        .arg("--format-version=1")
        .arg("--no-deps")
        .current_dir(&policy.workspace_root);
    for feature in &policy.features {
        cmd.arg("--features").arg(feature);
    }

    let output = cmd.output().context("spawning cargo metadata")?;
    if !output.status.success() {
        return Err(anyhow!(
            "cargo metadata failed with status {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    serde_json::from_slice(&output.stdout).context("parsing cargo metadata JSON")
}

fn pattern_matches(pattern: &str, text: &str) -> anyhow::Result<bool> {
    Ok(Pattern::new(pattern)
        .with_context(|| format!("invalid package pattern `{pattern}`"))?
        .matches(text))
}
