use std::path::Path;

use indoc::indoc;
use rs_refactor_kit::crate_graph::{EdgePolicySpec, ForbiddenEdgeRule, check_forbidden_edges};
use tempfile::tempdir;

#[test]
fn reports_forbidden_workspace_dependency_edges() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["crates/a", "crates/b"]
            resolver = "2"
        "#},
    );
    write(
        root.path().join("crates/a/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "crate-a"
            version = "0.1.0"
            edition = "2024"

            [dependencies]
            crate-b = { path = "../b" }
        "#},
    );
    write(
        root.path().join("crates/a/src/lib.rs"),
        "pub fn a() -> usize { crate_b::b() }\n",
    );
    write(
        root.path().join("crates/b/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "crate-b"
            version = "0.1.0"
            edition = "2024"
        "#},
    );
    write(
        root.path().join("crates/b/src/lib.rs"),
        "pub fn b() -> usize { 1 }\n",
    );

    let violations = check_forbidden_edges(&EdgePolicySpec {
        workspace_root: root.path().to_path_buf(),
        features: Vec::new(),
        forbidden: vec![ForbiddenEdgeRule {
            package: "crate-*".into(),
            depends_on: vec!["crate-b".into()],
        }],
    })
    .unwrap();

    assert_eq!(violations.len(), 1, "{violations:?}");
    assert_eq!(violations[0].package, "crate-a");
    assert_eq!(violations[0].dependency, "crate-b");
}

#[test]
fn ignores_forbidden_dev_dependency_edges() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["crates/a", "crates/b"]
            resolver = "2"
        "#},
    );
    write(
        root.path().join("crates/a/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "crate-a"
            version = "0.1.0"
            edition = "2024"

            [dev-dependencies]
            crate-b = { path = "../b" }
        "#},
    );
    write(root.path().join("crates/a/src/lib.rs"), "pub fn a() {}\n");
    write(
        root.path().join("crates/b/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "crate-b"
            version = "0.1.0"
            edition = "2024"
        "#},
    );
    write(root.path().join("crates/b/src/lib.rs"), "pub fn b() {}\n");

    let violations = check_forbidden_edges(&EdgePolicySpec {
        workspace_root: root.path().to_path_buf(),
        features: Vec::new(),
        forbidden: vec![ForbiddenEdgeRule {
            package: "crate-*".into(),
            depends_on: vec!["crate-b".into()],
        }],
    })
    .unwrap();

    assert!(violations.is_empty(), "{violations:?}");
}

fn write(path: impl AsRef<Path>, text: &str) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}
