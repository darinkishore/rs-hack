use std::path::{Path, PathBuf};
use std::process::Command;

use indoc::indoc;
use rs_refactor_kit::module_crate_extract::{
    ModuleCrateExtractSpec, TargetModuleCrateSpec, plan_module_crate_extract,
};
use tempfile::tempdir;

#[test]
fn extracts_external_module_tree_into_crate_and_rewrites_consumers() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = [
                "crates/source",
                "crates/consumer",
            ]
            resolver = "2"

            [workspace.package]
            edition = "2024"
            version = "0.1.0"
        "#},
    );
    write(
        root.path().join("crates/source/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "source-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "source_crate"
            path = "src/lib.rs"

            [features]
            default = []
            snapshot = []
        "#},
    );
    write(
        root.path().join("crates/source/src/lib.rs"),
        indoc! {r#"
            pub mod single_node;

            pub fn runtime_name() -> &'static str {
                "runtime"
            }
        "#},
    );
    write(
        root.path().join("crates/source/src/single_node/mod.rs"),
        indoc! {r#"
            mod state;

            pub use state::NodeState;

            pub struct SingleNodeConfig {
                pub state: crate::single_node::NodeState,
            }
        "#},
    );
    write(
        root.path().join("crates/source/src/single_node/state.rs"),
        "pub struct NodeState;\n",
    );
    write(
        root.path().join("crates/consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version.workspace = true
            edition.workspace = true

            [dependencies]
            source-crate = { path = "../source", version = "0.1.0" }
        "#},
    );
    write(
        root.path().join("crates/consumer/src/lib.rs"),
        indoc! {r#"
            use source_crate::single_node::{NodeState, SingleNodeConfig};

            pub mod runtime {
                #[allow(unused_imports)]
                pub use
                    source_crate::*;
            }

            mod internal {
                pub(crate) use source_crate::*;
            }

            pub fn make() -> SingleNodeConfig {
                SingleNodeConfig { state: NodeState }
            }
        "#},
    );

    let spec = ModuleCrateExtractSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        module_path: vec!["single_node".into()],
        target: TargetModuleCrateSpec {
            package: "single-node-crate".into(),
            lib_ident: "single_node_crate".into(),
            path: PathBuf::from("crates/single-node"),
            dependencies: vec![],
            dev_dependencies: vec![],
        },
    };

    let refactor = plan_module_crate_extract(&spec).unwrap();
    refactor.apply().unwrap();

    let source = read(root.path().join("crates/source/src/lib.rs"));
    assert!(!source.contains("single_node"), "{source}");

    let target = read(root.path().join("crates/single-node/src/lib.rs"));
    assert!(target.contains("mod state"), "{target}");
    assert!(target.contains("pub struct SingleNodeConfig"), "{target}");
    assert!(target.contains("crate::NodeState"), "{target}");
    assert!(!target.contains("crate::single_node"), "{target}");
    assert!(root.path().join("crates/single-node/src/state.rs").exists());
    assert!(!root.path().join("crates/source/src/single_node").exists());

    let consumer = read(root.path().join("crates/consumer/src/lib.rs"));
    assert!(
        consumer.contains("use single_node_crate::{NodeState, SingleNodeConfig}"),
        "{consumer}"
    );
    assert!(
        !consumer.contains("source_crate::single_node"),
        "{consumer}"
    );
    assert!(consumer.contains("pub mod single_node"), "{consumer}");
    assert!(
        consumer.contains("pub use single_node_crate::*"),
        "{consumer}"
    );
    assert!(
        consumer.contains("pub(crate) mod single_node"),
        "{consumer}"
    );
    assert!(
        consumer.contains("pub(crate) use single_node_crate::*"),
        "{consumer}"
    );

    let manifest = read(root.path().join("crates/consumer/Cargo.toml"));
    assert!(manifest.contains("source-crate"), "{manifest}");
    assert!(manifest.contains("single-node-crate"), "{manifest}");
    let target_manifest = read(root.path().join("crates/single-node/Cargo.toml"));
    assert!(target_manifest.contains("[features]"), "{target_manifest}");
    assert!(
        target_manifest.contains("snapshot = []"),
        "{target_manifest}"
    );

    let check = Command::new("cargo")
        .arg("check")
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "cargo check failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn rewrites_parent_reexports_and_namespace_consumers() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = [
                "crates/source",
                "crates/consumer",
            ]
            resolver = "2"

            [workspace.package]
            edition = "2024"
            version = "0.1.0"
        "#},
    );
    write(
        root.path().join("crates/source/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "source-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "source_crate"
            path = "src/lib.rs"
        "#},
    );
    write(
        root.path().join("crates/source/src/lib.rs"),
        indoc! {r#"
            pub mod single_node;

            pub use crate::single_node::SingleNodeConfig;
            pub use single_node::NodeState;
        "#},
    );
    write(
        root.path().join("crates/source/src/single_node/mod.rs"),
        indoc! {r#"
            mod state;

            pub use state::NodeState;

            pub struct SingleNodeConfig {
                pub state: crate::single_node::NodeState,
            }
        "#},
    );
    write(
        root.path().join("crates/source/src/single_node/state.rs"),
        "pub struct NodeState;\n",
    );
    write(
        root.path().join("crates/consumer/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "consumer"
            version.workspace = true
            edition.workspace = true

            [dependencies]
            source-crate = { path = "../source", version = "0.1.0" }
        "#},
    );
    write(
        root.path().join("crates/consumer/src/lib.rs"),
        indoc! {r#"
            use source_crate::single_node;

            pub fn make() -> single_node::SingleNodeConfig {
                single_node::SingleNodeConfig { state: single_node::NodeState }
            }
        "#},
    );

    let spec = ModuleCrateExtractSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        module_path: vec!["single_node".into()],
        target: TargetModuleCrateSpec {
            package: "single-node-crate".into(),
            lib_ident: "single_node_crate".into(),
            path: PathBuf::from("crates/single-node"),
            dependencies: vec![],
            dev_dependencies: vec![],
        },
    };

    let refactor = plan_module_crate_extract(&spec).unwrap();
    refactor.apply().unwrap();

    let source = read(root.path().join("crates/source/src/lib.rs"));
    assert!(
        source.contains("pub use single_node_crate::SingleNodeConfig"),
        "{source}"
    );
    assert!(
        source.contains("pub use single_node_crate::NodeState"),
        "{source}"
    );
    assert!(!source.contains("single_node::"), "{source}");

    let source_manifest = read(root.path().join("crates/source/Cargo.toml"));
    assert!(
        source_manifest.contains("single-node-crate"),
        "{source_manifest}"
    );

    let consumer = read(root.path().join("crates/consumer/src/lib.rs"));
    assert!(consumer.contains("use single_node_crate;"), "{consumer}");
    assert!(
        consumer.contains("single_node_crate::SingleNodeConfig"),
        "{consumer}"
    );
    assert!(
        !consumer.contains("source_crate::single_node"),
        "{consumer}"
    );

    let check = Command::new("cargo")
        .arg("check")
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "cargo check failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn generated_target_manifest_rebases_explicit_path_dependencies() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = [
                "crates/source",
                "crates/deps/needed",
            ]
            resolver = "2"

            [workspace.package]
            edition = "2024"
            version = "0.1.0"
        "#},
    );
    write(
        root.path().join("crates/deps/needed/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "needed-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "needed_crate"
            path = "src/lib.rs"
        "#},
    );
    write(
        root.path().join("crates/deps/needed/src/lib.rs"),
        "pub struct Needed;\n",
    );
    write(
        root.path().join("crates/source/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "source-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "source_crate"
            path = "src/lib.rs"

            [dependencies]
            needed-crate = { path = "../deps/needed", version = "0.1.0" }
        "#},
    );
    write(
        root.path().join("crates/source/src/lib.rs"),
        "pub mod single_node;\n",
    );
    write(
        root.path().join("crates/source/src/single_node/mod.rs"),
        indoc! {r#"
            use needed_crate::Needed;

            pub struct SingleNodeConfig {
                pub needed: Needed,
            }
        "#},
    );

    let spec = ModuleCrateExtractSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        module_path: vec!["single_node".into()],
        target: TargetModuleCrateSpec {
            package: "single-node-crate".into(),
            lib_ident: "single_node_crate".into(),
            path: PathBuf::from("crates/generated/single-node"),
            dependencies: vec!["needed-crate".into()],
            dev_dependencies: vec![],
        },
    };

    let refactor = plan_module_crate_extract(&spec).unwrap();
    refactor.apply().unwrap();

    let manifest = read(root.path().join("crates/generated/single-node/Cargo.toml"));
    assert!(
        manifest.contains("path = \"../../deps/needed\""),
        "{manifest}"
    );

    let check = Command::new("cargo")
        .arg("check")
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "cargo check failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn generated_target_manifest_resolves_explicit_workspace_dependencies_to_paths() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = [
                "crates/source",
                "crates/support",
            ]
            resolver = "2"

            [workspace.package]
            edition = "2024"
            version = "0.1.0"
        "#},
    );
    write(
        root.path().join("crates/support/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "support-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "support_crate"
            path = "src/lib.rs"
        "#},
    );
    write(
        root.path().join("crates/support/src/lib.rs"),
        "pub struct Support;\n",
    );
    write(
        root.path().join("crates/source/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "source-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "source_crate"
            path = "src/lib.rs"
        "#},
    );
    write(
        root.path().join("crates/source/src/lib.rs"),
        "pub mod single_node;\n",
    );
    write(
        root.path().join("crates/source/src/single_node/mod.rs"),
        "pub struct SingleNodeConfig;\n",
    );

    let spec = ModuleCrateExtractSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        module_path: vec!["single_node".into()],
        target: TargetModuleCrateSpec {
            package: "single-node-crate".into(),
            lib_ident: "single_node_crate".into(),
            path: PathBuf::from("crates/single-node"),
            dependencies: vec!["support-crate".into()],
            dev_dependencies: vec![],
        },
    };

    let refactor = plan_module_crate_extract(&spec).unwrap();
    refactor.apply().unwrap();

    let manifest = read(root.path().join("crates/single-node/Cargo.toml"));
    assert!(manifest.contains("support-crate"), "{manifest}");
    assert!(manifest.contains("path = \"../support\""), "{manifest}");
    assert!(!manifest.contains("{ workspace = true"), "{manifest}");

    let check = Command::new("cargo")
        .arg("check")
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "cargo check failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
}

#[test]
fn source_crate_test_references_become_dev_dependency_not_normal_cycle() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["crates/source"]
            resolver = "2"

            [workspace.package]
            edition = "2024"
            version = "0.1.0"
        "#},
    );
    write(
        root.path().join("crates/source/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "source-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "source_crate"
            path = "src/lib.rs"
        "#},
    );
    write(
        root.path().join("crates/source/src/lib.rs"),
        indoc! {r#"
            pub mod single_node;

            pub fn runtime_name() -> &'static str {
                "runtime"
            }
        "#},
    );
    write(
        root.path().join("crates/source/src/single_node/mod.rs"),
        indoc! {r#"
            pub struct SingleNodeConfig;

            pub fn runtime_name() -> &'static str {
                source_crate::runtime_name()
            }
        "#},
    );
    write(
        root.path().join("crates/source/tests/single_node.rs"),
        indoc! {r#"
            use source_crate::single_node::SingleNodeConfig;

            #[test]
            fn can_name_single_node_type() {
                let _ = SingleNodeConfig;
            }
        "#},
    );

    let spec = ModuleCrateExtractSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        module_path: vec!["single_node".into()],
        target: TargetModuleCrateSpec {
            package: "single-node-crate".into(),
            lib_ident: "firkin_single_node".into(),
            path: PathBuf::from("crates/single-node"),
            dependencies: vec!["source-crate".into()],
            dev_dependencies: vec![],
        },
    };

    let refactor = plan_module_crate_extract(&spec).unwrap();
    refactor.apply().unwrap();

    let source_manifest = read(root.path().join("crates/source/Cargo.toml"));
    assert!(
        !source_manifest.contains("[dependencies]\nsingle-node-crate"),
        "{source_manifest}"
    );
    assert!(
        source_manifest.contains("[dev-dependencies]"),
        "{source_manifest}"
    );
    assert!(
        source_manifest.contains("single-node-crate"),
        "{source_manifest}"
    );

    let source_test = read(root.path().join("crates/source/tests/single_node.rs"));
    assert!(
        source_test.contains("use firkin_single_node::SingleNodeConfig"),
        "{source_test}"
    );
    assert!(
        !source_test.contains("firkin_firkin_single_node"),
        "{source_test}"
    );
    assert!(
        !source_test.contains("source_crate::single_node"),
        "{source_test}"
    );

    let check = Command::new("cargo")
        .arg("check")
        .arg("--workspace")
        .arg("--all-targets")
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "cargo check failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
}

fn write(path: impl AsRef<Path>, text: &str) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}
