use std::path::{Path, PathBuf};
use std::process::Command;

use indoc::indoc;
use rs_refactor_kit::crate_split::{CrateSplitSpec, TargetCrateSpec, plan_crate_split};
use tempfile::tempdir;

#[test]
fn hard_cuts_source_crate_into_new_workspace_crates_and_rewrites_consumers() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = [
                "crates/alpha",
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
        root.path().join("crates/alpha/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "alpha-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "alpha_crate"
            path = "src/lib.rs"

            [dependencies]
            source-crate = { path = "../source", version = "0.1.0" }
        "#},
    );
    write(
        root.path().join("crates/alpha/src/lib.rs"),
        indoc! {r#"
            use source_crate::Alpha;
            use source_crate::Alpha as ExistingAlpha;

            pub fn existing_alpha_len(alpha: &Alpha) -> usize {
                alpha.path().as_os_str().len()
            }

            pub fn existing_alpha_alias(path: std::path::PathBuf) -> ExistingAlpha {
                ExistingAlpha::new(path)
            }
        "#},
    );
    write(
        root.path().join("crates/alpha/tests/integration.rs"),
        indoc! {r#"
            use std::path::PathBuf;

            use source_crate::Alpha;

            #[test]
            fn target_integration_test_uses_moved_item() {
                let alpha = Alpha::new(PathBuf::from("alpha"));
                assert_eq!(alpha.path(), &PathBuf::from("alpha"));
            }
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
            use std::path::PathBuf;

            pub struct Alpha {
                path: PathBuf,
            }

            impl Alpha {
                pub fn new(path: PathBuf) -> Self {
                    Self { path }
                }

                pub fn path(&self) -> &PathBuf {
                    &self.path
                }
            }

            fn alpha_helper(alpha: &Alpha) -> usize {
                alpha.path().as_os_str().len()
            }

            #[cfg(unix)]
            fn platform_helper() -> &'static str {
                "unix"
            }

            #[cfg(windows)]
            fn platform_helper() -> &'static str {
                "windows"
            }

            pub struct Beta {
                alpha: Alpha,
            }

            impl Beta {
                pub fn new(alpha: Alpha) -> Self {
                    Self { alpha }
                }

                pub fn alpha_len(&self) -> usize {
                    alpha_helper(&self.alpha)
                }
            }
        "#},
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
            use std::path::PathBuf;

            use source_crate::{Alpha, Beta};
            use source_crate::Alpha as RenamedAlpha;

            pub fn build() -> usize {
                let alpha = Alpha::new(PathBuf::from("alpha"));
                Beta::new(alpha).alpha_len()
            }

            pub fn direct_path() -> source_crate::Alpha {
                source_crate::Alpha::new(PathBuf::from("direct"))
            }

            pub fn renamed_path() -> RenamedAlpha {
                RenamedAlpha::new(PathBuf::from("renamed"))
            }

            pub mod facade {
                pub use source_crate::*;
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![
            TargetCrateSpec {
                package: "alpha-crate".into(),
                lib_ident: "alpha_crate".into(),
                path: PathBuf::from("crates/alpha"),
                items: vec![
                    "Alpha".into(),
                    "alpha_helper".into(),
                    "platform_helper".into(),
                ],
                dependencies: vec![],
                dev_dependencies: vec![],
                extra_uses: vec![],
            },
            TargetCrateSpec {
                package: "beta-crate".into(),
                lib_ident: "beta_crate".into(),
                path: PathBuf::from("crates/beta"),
                items: vec!["Beta".into()],
                dependencies: vec![],
                dev_dependencies: vec![],
                extra_uses: vec![],
            },
        ],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let root_manifest = read(root.path().join("Cargo.toml"));
    assert!(
        root_manifest.contains("\"crates/alpha\""),
        "{root_manifest}"
    );
    assert!(root_manifest.contains("\"crates/beta\""), "{root_manifest}");
    assert!(
        !root_manifest.contains("\"crates/source\""),
        "{root_manifest}"
    );
    assert!(!root.path().join("crates/source/Cargo.toml").exists());

    let alpha = read(root.path().join("crates/alpha/src/lib.rs"));
    assert!(alpha.contains("pub struct Alpha"), "{alpha}");
    assert!(alpha.contains("pub fn alpha_helper"), "{alpha}");
    assert!(alpha.contains("#[cfg(unix)]"), "{alpha}");
    assert!(alpha.contains("#[cfg(windows)]"), "{alpha}");
    assert!(alpha.contains("pub fn existing_alpha_len"), "{alpha}");
    assert!(
        alpha.contains("use crate::Alpha as ExistingAlpha"),
        "{alpha}"
    );
    assert!(!alpha.contains("alpha_crate::Alpha"), "{alpha}");
    assert!(!alpha.contains("source_crate"), "{alpha}");
    let alpha_manifest = read(root.path().join("crates/alpha/Cargo.toml"));
    assert!(!alpha_manifest.contains("source-crate"), "{alpha_manifest}");
    assert!(
        !alpha_manifest.contains("alpha-crate ="),
        "{alpha_manifest}"
    );
    let alpha_test = read(root.path().join("crates/alpha/tests/integration.rs"));
    assert!(
        alpha_test.contains("use alpha_crate::Alpha"),
        "{alpha_test}"
    );
    assert!(!alpha_test.contains("source_crate"), "{alpha_test}");

    let beta = read(root.path().join("crates/beta/src/lib.rs"));
    assert!(
        beta.contains("use alpha_crate::{Alpha, alpha_helper}")
            || beta.contains("use alpha_crate::{alpha_helper, Alpha}"),
        "{beta}"
    );

    let consumer_manifest = read(root.path().join("crates/consumer/Cargo.toml"));
    assert!(
        !consumer_manifest.contains("source-crate"),
        "{consumer_manifest}"
    );
    assert!(
        consumer_manifest.contains("alpha-crate"),
        "{consumer_manifest}"
    );
    assert!(
        consumer_manifest.contains("beta-crate"),
        "{consumer_manifest}"
    );

    let consumer = read(root.path().join("crates/consumer/src/lib.rs"));
    assert!(
        consumer.contains("use {alpha_crate::{Alpha}, beta_crate::{Beta}};"),
        "{consumer}"
    );
    assert!(
        consumer.contains("use alpha_crate::Alpha as RenamedAlpha"),
        "{consumer}"
    );
    assert!(consumer.contains("alpha_crate::Alpha"), "{consumer}");
    assert!(!consumer.contains("source_crate"), "{consumer}");
    assert!(
        consumer.contains("#[allow(unused_imports, ambiguous_glob_reexports)]"),
        "{consumer}"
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

#[test]
fn ingests_child_module_files_when_splitting_crates() {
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
            pub mod server;
            pub mod wire;

            pub use server::ServerThing;
            pub use wire::WireThing;
        "#},
    );
    write(
        root.path().join("crates/source/src/wire.rs"),
        indoc! {r#"
            #[derive(Clone, Debug, Eq, PartialEq)]
            pub struct WireThing {
                pub name: String,
            }
        "#},
    );
    write(
        root.path().join("crates/source/src/server.rs"),
        indoc! {r#"
            pub struct ServerThing {
                wire: crate::wire::WireThing,
            }

            impl ServerThing {
                pub fn new(wire: crate::wire::WireThing) -> Self {
                    Self { wire }
                }

                pub fn wire(&self) -> &crate::wire::WireThing {
                    &self.wire
                }
            }
        "#},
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
            use source_crate::{ServerThing, wire::*};

            pub fn make() -> ServerThing {
                ServerThing::new(WireThing { name: "wire".to_owned() })
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![
            TargetCrateSpec {
                package: "wire-crate".into(),
                lib_ident: "wire_crate".into(),
                path: PathBuf::from("crates/wire"),
                items: vec!["WireThing".into()],
                dependencies: vec![],
                dev_dependencies: vec![],
                extra_uses: vec![],
            },
            TargetCrateSpec {
                package: "server-crate".into(),
                lib_ident: "server_crate".into(),
                path: PathBuf::from("crates/server"),
                items: vec!["ServerThing".into()],
                dependencies: vec![],
                dev_dependencies: vec![],
                extra_uses: vec![],
            },
        ],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let wire = read(root.path().join("crates/wire/src/lib.rs"));
    assert!(wire.contains("pub struct WireThing"), "{wire}");

    let server = read(root.path().join("crates/server/src/lib.rs"));
    assert!(server.contains("wire_crate::WireThing"), "{server}");
    assert!(server.contains("pub struct ServerThing"), "{server}");
    assert!(!server.contains("crate::wire"), "{server}");

    let consumer = read(root.path().join("crates/consumer/src/lib.rs"));
    assert!(
        consumer.contains("use {server_crate::{ServerThing}, wire_crate::*};"),
        "{consumer}"
    );
    assert!(!consumer.contains("source_crate"), "{consumer}");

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
fn existing_target_manifest_without_lib_gets_created_lib() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = [
                "crates/source",
                "crates/api",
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
        "pub struct PublicApi;\n",
    );
    write(
        root.path().join("crates/api/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "api-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "api_crate"
            path = "src/lib.rs"
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![TargetCrateSpec {
            package: "api-crate".into(),
            lib_ident: "api_crate".into(),
            path: PathBuf::from("crates/api"),
            items: vec!["PublicApi".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let api = read(root.path().join("crates/api/src/lib.rs"));
    assert!(api.contains("pub struct PublicApi"), "{api}");
}

#[test]
fn existing_target_duplicate_item_is_rejected() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = [
                "crates/source",
                "crates/api",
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
        "pub struct PublicApi;\n",
    );
    write(
        root.path().join("crates/api/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "api-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "api_crate"
            path = "src/lib.rs"
        "#},
    );
    write(
        root.path().join("crates/api/src/lib.rs"),
        "pub struct PublicApi;\n",
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![TargetCrateSpec {
            package: "api-crate".into(),
            lib_ident: "api_crate".into(),
            path: PathBuf::from("crates/api"),
            items: vec!["PublicApi".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let err = plan_crate_split(&spec).unwrap_err().to_string();
    assert!(err.contains("already defines item"), "{err}");
}

#[test]
fn pulls_referenced_top_level_helpers_into_same_target() {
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
            pub struct PublicApi;

            impl PublicApi {
                pub fn value(&self) -> u32 {
                    private_helper()
                }
            }

            fn private_helper() -> u32 {
                7
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![TargetCrateSpec {
            package: "api-crate".into(),
            lib_ident: "api_crate".into(),
            path: PathBuf::from("crates/api"),
            items: vec!["PublicApi".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let api = read(root.path().join("crates/api/src/lib.rs"));
    assert!(api.contains("pub struct PublicApi"), "{api}");
    assert!(api.contains("fn private_helper"), "{api}");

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
fn closure_does_not_pull_field_or_local_names_that_match_items() {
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
            pub struct PublicApi {
                helper: usize,
            }

            impl PublicApi {
                pub fn value(&self) -> usize {
                    let helper = self.helper;
                    helper
                }
            }

            fn helper() -> usize {
                7
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: false,
        targets: vec![TargetCrateSpec {
            package: "api-crate".into(),
            lib_ident: "api_crate".into(),
            path: PathBuf::from("crates/api"),
            items: vec!["PublicApi".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let api = read(root.path().join("crates/api/src/lib.rs"));
    assert!(api.contains("pub struct PublicApi"), "{api}");
    assert!(!api.contains("fn helper"), "{api}");

    let source = read(root.path().join("crates/source/src/lib.rs"));
    assert!(source.contains("fn helper"), "{source}");
    assert!(!source.contains("pub struct PublicApi"), "{source}");
}

#[test]
fn generated_target_replaces_nonportable_include_str_crate_docs() {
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
            #![doc = include_str!("../README.md")]
            #![forbid(unsafe_code)]

            pub struct Moved;
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: false,
        targets: vec![TargetCrateSpec {
            package: "target-crate".into(),
            lib_ident: "target_crate".into(),
            path: PathBuf::from("crates/target"),
            items: vec!["Moved".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let target = read(root.path().join("crates/target/src/lib.rs"));
    assert!(
        target.contains("Generated `target-crate` crate"),
        "{target}"
    );
    assert!(!target.contains("include_str"), "{target}");
    assert!(target.contains("#![forbid(unsafe_code)]"), "{target}");
}

#[test]
fn closure_keeps_helper_call_even_when_parameter_has_same_name() {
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
            pub struct Integrity {
                digest: String,
            }

            impl Integrity {
                pub fn new(digest: impl Into<String>) -> Self {
                    Self {
                        digest: digest.into(),
                    }
                }

                pub fn from_bytes(bytes: &[u8]) -> Self {
                    Self {
                        digest: digest(bytes),
                    }
                }
            }

            fn digest(bytes: &[u8]) -> String {
                bytes.len().to_string()
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![TargetCrateSpec {
            package: "api-crate".into(),
            lib_ident: "api_crate".into(),
            path: PathBuf::from("crates/api"),
            items: vec!["Integrity".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let api = read(root.path().join("crates/api/src/lib.rs"));
    assert!(api.contains("fn digest"), "{api}");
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
fn path_rewrite_does_not_rewrite_longer_item_names() {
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
            pub struct Alpha;
            pub struct AlphaBeta;
        "#},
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
            pub fn beta() -> source_crate::AlphaBeta {
                source_crate::AlphaBeta
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: false,
        targets: vec![TargetCrateSpec {
            package: "alpha-crate".into(),
            lib_ident: "alpha_crate".into(),
            path: PathBuf::from("crates/alpha"),
            items: vec!["Alpha".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let consumer = read(root.path().join("crates/consumer/src/lib.rs"));
    assert!(consumer.contains("source_crate::AlphaBeta"), "{consumer}");
    assert!(!consumer.contains("alpha_crate::AlphaBeta"), "{consumer}");

    let consumer_manifest = read(root.path().join("crates/consumer/Cargo.toml"));
    assert!(
        consumer_manifest.contains("source-crate"),
        "{consumer_manifest}"
    );

    let source = read(root.path().join("crates/source/src/lib.rs"));
    assert!(!source.contains("pub struct Alpha;"), "{source}");
    assert!(source.contains("pub struct AlphaBeta;"), "{source}");
}

#[test]
fn promotes_public_type_leaks_to_pub_for_crate_extraction() {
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
            pub struct PublicApi {
                pub part: PrivatePart,
            }

            struct PrivatePart {
                pub id: u32,
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![TargetCrateSpec {
            package: "api-crate".into(),
            lib_ident: "api_crate".into(),
            path: PathBuf::from("crates/api"),
            items: vec!["PublicApi".into(), "PrivatePart".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let api = read(root.path().join("crates/api/src/lib.rs"));
    assert!(api.contains("pub struct PublicApi"), "{api}");
    assert!(api.contains("pub struct PrivatePart"), "{api}");
    assert!(!api.contains("pub(crate) struct PrivatePart"), "{api}");
}

#[test]
fn generated_target_manifest_keeps_only_referenced_source_dependencies() {
    let root = tempdir().unwrap();
    write(
        root.path().join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = [
                "crates/source",
                "crates/needed",
                "crates/unused",
            ]
            resolver = "2"

            [workspace.package]
            edition = "2024"
            version = "0.1.0"
        "#},
    );
    write(
        root.path().join("crates/needed/Cargo.toml"),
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
        root.path().join("crates/needed/src/lib.rs"),
        "pub struct Needed;\n",
    );
    write(
        root.path().join("crates/unused/Cargo.toml"),
        indoc! {r#"
            [package]
            name = "unused-crate"
            version.workspace = true
            edition.workspace = true

            [lib]
            name = "unused_crate"
            path = "src/lib.rs"
        "#},
    );
    write(
        root.path().join("crates/unused/src/lib.rs"),
        "pub struct Unused;\n",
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
            needed-crate = { path = "../needed", version = "0.1.0" }
            unused-crate = { path = "../unused", version = "0.1.0" }
        "#},
    );
    write(
        root.path().join("crates/source/src/lib.rs"),
        indoc! {r#"
            use needed_crate::Needed;

            pub struct UsesNeeded {
                pub needed: Needed,
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![TargetCrateSpec {
            package: "api-crate".into(),
            lib_ident: "api_crate".into(),
            path: PathBuf::from("crates/api"),
            items: vec!["UsesNeeded".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let manifest = read(root.path().join("crates/api/Cargo.toml"));
    assert!(manifest.contains("needed-crate"), "{manifest}");
    assert!(!manifest.contains("unused-crate"), "{manifest}");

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
fn generated_target_manifest_rebases_source_path_dependencies() {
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
        indoc! {r#"
            use needed_crate::Needed;

            pub struct UsesNeeded {
                pub needed: Needed,
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![TargetCrateSpec {
            package: "api-crate".into(),
            lib_ident: "api_crate".into(),
            path: PathBuf::from("crates/generated/api"),
            items: vec!["UsesNeeded".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let manifest = read(root.path().join("crates/generated/api/Cargo.toml"));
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
fn generated_target_manifest_resolves_explicit_workspace_and_sibling_dependencies_to_paths() {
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
        indoc! {r#"
            pub struct Alpha;

            pub struct Beta;
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![
            TargetCrateSpec {
                package: "alpha-crate".into(),
                lib_ident: "alpha_crate".into(),
                path: PathBuf::from("crates/alpha"),
                items: vec!["Alpha".into()],
                dependencies: vec![],
                dev_dependencies: vec![],
                extra_uses: vec![],
            },
            TargetCrateSpec {
                package: "beta-crate".into(),
                lib_ident: "beta_crate".into(),
                path: PathBuf::from("crates/beta"),
                items: vec!["Beta".into()],
                dependencies: vec!["alpha-crate".into(), "support-crate".into()],
                dev_dependencies: vec![],
                extra_uses: vec![],
            },
        ],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let manifest = read(root.path().join("crates/beta/Cargo.toml"));
    assert!(manifest.contains("alpha-crate"), "{manifest}");
    assert!(manifest.contains("path = \"../alpha\""), "{manifest}");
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
fn referenced_closure_follows_path_prefixes_and_attribute_string_idents() {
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
            pub struct Server;

            impl Server {
                pub fn event(&self) -> Proto {
                    Proto {
                        event: Some(proto_mod::Event::Start(StartProto)),
                        kind: 0,
                    }
                }
            }

            struct Proto {
                event: Option<proto_mod::Event>,
                #[doc = "FileTypeProto"]
                kind: i32,
            }

            mod proto_mod {
                pub enum Event {
                    Start(super::StartProto),
                }
            }

            struct StartProto;

            enum FileTypeProto {
                File,
            }
        "#},
    );

    let spec = CrateSplitSpec {
        workspace_root: root.path().to_path_buf(),
        source_crate_path: PathBuf::from("crates/source"),
        source_package: "source-crate".into(),
        source_lib_ident: "source_crate".into(),
        delete_source_crate: true,
        targets: vec![TargetCrateSpec {
            package: "server-crate".into(),
            lib_ident: "server_crate".into(),
            path: PathBuf::from("crates/server"),
            items: vec!["Server".into()],
            dependencies: vec![],
            dev_dependencies: vec![],
            extra_uses: vec![],
        }],
    };

    let refactor = plan_crate_split(&spec).unwrap();
    refactor.apply().unwrap();

    let server = read(root.path().join("crates/server/src/lib.rs"));
    assert!(server.contains("pub struct Server"), "{server}");
    assert!(server.contains("struct Proto"), "{server}");
    assert!(server.contains("mod proto_mod"), "{server}");
    assert!(server.contains("struct StartProto"), "{server}");
    assert!(server.contains("enum FileTypeProto"), "{server}");
}

fn write(path: impl AsRef<Path>, text: &str) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}
