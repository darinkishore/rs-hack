#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../.." && pwd)"
containerization_repo="${CONTAINERIZATION_REPO:-/Users/darin/vendor/github.com/apple/containerization}"
e2b_dev_repo="${E2B_DEV_REPO:-/Users/darin/vendor/github.com/e2b-dev}"
tmp_parent="${TMP_PARENT:-/tmp}"
keep_tmp="${KEEP_TMP:-0}"
kit_cargo_profile=()
kit_profile_dir="debug"
if [[ "${KIT_RELEASE:-0}" == "1" ]]; then
    kit_cargo_profile=(--release)
    kit_profile_dir="release"
fi
host_cargo_target_dir="${HOST_CARGO_TARGET_DIR:-${CARGO_TARGET_DIR:-$repo_root/target}}"
kit_bin_dir="$host_cargo_target_dir/$kit_profile_dir"

tmp_root=""

cleanup() {
    if [[ -n "$tmp_root" && "$keep_tmp" != "1" ]]; then
        rm -rf "$tmp_root"
    elif [[ -n "$tmp_root" ]]; then
        printf 'preserving tmp proof copy: %s\n' "$tmp_root" >&2
    fi
}
trap cleanup EXIT

run() {
    printf '\n==> %s\n' "$*" >&2
    "$@"
}

kit() {
    "$kit_bin_dir/$1" "${@:2}"
}

make_tmp_copy() {
    tmp_root="$(mktemp -d "$tmp_parent/firkin-full-plan.XXXXXX")"
    mkdir -p "$tmp_root/work"
    run rsync -a --delete \
        --exclude .git \
        --exclude .jj \
        --exclude target \
        --exclude .build \
        "$containerization_repo/" "$tmp_root/work/containerization/"
    if [[ -e "$e2b_dev_repo" ]]; then
        ln -s "$e2b_dev_repo" "$tmp_root/e2b-dev"
    fi
}

write_edge_policy() {
    cat >"$worktree/firkin-edge-policy.toml" <<'EOF'
workspace_root = "."

[[forbidden]]
package = "firkin-types"
depends_on = ["firkin-*"]

[[forbidden]]
package = "firkin-trace"
depends_on = ["firkin-*"]

[[forbidden]]
package = "firkin-vsock"
depends_on = ["firkin-trace", "firkin-vmm", "firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-ext4"
depends_on = ["firkin-trace", "firkin-vmm", "firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-vmm"
depends_on = ["firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-vminitd-client"
depends_on = ["firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-oci"
depends_on = ["firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-core"
depends_on = ["firkin-runtime", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-template"
depends_on = ["firkin-core", "firkin-runtime", "firkin-single-node", "firkin-vmm", "firkin-vminitd-client", "firkin-oci", "firkin-admission", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-runtime"
depends_on = ["firkin-single-node", "firkin-evidence", "firkin-benchmark"]

[[forbidden]]
package = "firkin-single-node"
depends_on = ["firkin-evidence", "firkin-benchmark"]

[[forbidden]]
package = "firkin-admission"
depends_on = ["firkin-trace", "firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-artifacts"
depends_on = ["firkin-trace", "firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-hygiene"
depends_on = ["firkin-trace", "firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-evidence", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-evidence"
depends_on = ["firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-benchmark", "firkin-e2b-*"]

[[forbidden]]
package = "firkin-benchmark"
depends_on = ["firkin-core", "firkin-vmm", "firkin-vminitd-client", "firkin-oci", "firkin-ext4", "firkin-vsock", "firkin-admission", "firkin-artifacts", "firkin-hygiene"]

[[forbidden]]
package = "firkin-e2b-wire"
depends_on = ["firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-vmm", "firkin-vminitd-client", "firkin-oci", "firkin-ext4", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-trace"]

[[forbidden]]
package = "firkin-e2b-contract"
depends_on = ["firkin-core", "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-vmm", "firkin-vminitd-client", "firkin-oci", "firkin-ext4", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-trace"]

[[forbidden]]
package = "firkin-e2b-server"
depends_on = ["firkin-core", "firkin-vmm", "firkin-single-node", "firkin-template", "firkin-admission", "firkin-artifacts", "firkin-hygiene", "firkin-evidence", "firkin-benchmark", "firkin-trace"]
EOF
}

write_substrate_split_spec() {
    cat >"$worktree/split-substrate.toml" <<'EOF'
[split]
workspace_root = "."
source_crate_path = "crates/substrate"
source_package = "firkin-substrate"
source_lib_ident = "firkin_substrate"
delete_source_crate = true

[[targets]]
package = "firkin-admission"
lib_ident = "firkin_admission"
path = "crates/admission"
items = ["ResourceBudget", "CapacityError", "CapacityLedger", "WarmPoolKey", "WarmPoolEntry", "WarmPoolLedger", "ActiveCapacityAdmissionPlan", "ActiveQueuePolicy", "ActiveBackpressureDecision", "BackpressureRejection", "ActiveBackpressurePlan", "WarmPoolReplenishmentTarget", "WarmPoolReplenishmentSkipReason", "WarmPoolReplenishmentSkip", "WarmPoolReplenishmentPlan"]

[[targets]]
package = "firkin-artifacts"
lib_ident = "firkin_artifacts"
path = "crates/artifacts"
extra_uses = ["use sha2::Digest as ShaDigest;"]
items = ["SnapshotArtifactKind", "RecordedPodMembership", "RecordedPodContainer", "RecordedPodVolumeMount", "SnapshotArtifactManifest", "SnapshotArtifactManifestError", "SnapshotArtifactIntegrity", "SnapshotArtifactIntegrityError", "ContinuationSnapshotReason", "ContinuationSnapshotPlan", "is_snapshot_manifest_sidecar"]

[[targets]]
package = "firkin-evidence"
lib_ident = "firkin_evidence"
path = "crates/evidence"
dependencies = ["firkin-trace"]
items = ["RequiredLifecycleLatencyTarget", "default_lifecycle_latency_slo_targets", "RequiredFirkinOverheadMetric", "default_firkin_overhead_slo_targets", "BenchmarkSummaryError", "BenchmarkSummary", "BenchmarkSloTarget", "BenchmarkSloGateError", "BenchmarkSloGateReport", "BenchmarkEvidenceError", "BenchmarkEvidenceReport", "BenchmarkOverheadEvidenceReport", "BenchmarkOverheadEvidenceArtifact", "BenchmarkEvidenceArtifact", "SoakStep", "SoakScenario", "SoakStepEvidence", "SoakEvidenceReport", "SoakCleanupEvidence", "SoakEvidenceError", "SoakEvidenceGateReport", "SoakEvidenceArtifact"]

[[targets]]
package = "firkin-hygiene"
lib_ident = "firkin_hygiene"
path = "crates/hygiene"
items = ["RestartResourceKind", "RestartStateRecord", "ReconciliationDecision", "ReconciliationPlanEntry", "ReconciliationPlan", "HostRuntimeScan", "StuckVmObservation", "StuckVmCleanupDecision", "StuckVmCleanupPlanEntry", "StuckVmCleanupPlan", "ArtifactGcError", "ArtifactGcPlan", "ArtifactGcReport", "LogRotationError", "LogRotationPlan", "LogRotationReport"]

[[targets]]
package = "firkin-template"
lib_ident = "firkin_template"
path = "crates/template"
items = ["TemplateBuildJob", "FreshnessSyncPhase", "FreshnessSyncGate"]
EOF
}

write_e2b_split_spec() {
    cat >"$worktree/split-e2b.toml" <<'EOF'
[split]
workspace_root = "."
source_crate_path = "crates/e2b"
source_package = "firkin-e2b"
source_lib_ident = "firkin_e2b"
delete_source_crate = true

[[targets]]
package = "firkin-e2b-wire"
lib_ident = "firkin_e2b_wire"
path = "crates/e2b-wire"
items = [
  "SandboxState", "LogLevel", "LogsDirection", "AutoResume", "VolumeMount", "VolumeCreateRequest", "VolumeInfo", "VolumeAndToken", "VolumeFileType", "VolumeEntryStat", "VolumeMetadataRequest", "VolumeWriteOptions",
  "SandboxCreateRequest", "FollowupSandboxCreateRequest", "ConnectRequest", "TimeoutRequest", "RefreshRequest", "CreateSnapshotRequest", "ConnectedSandbox", "SandboxInfo", "SandboxMetric", "SandboxesWithMetrics", "SandboxLogEntry", "SandboxLogs", "SnapshotInfo",
  "TemplateBuildStatus", "TemplateBuildRequest", "TemplateBuildStart", "TemplateStep", "TemplateInstructionKind", "TemplateBuildRequestInfo", "TemplateInfo", "TemplateBuild", "TemplateWithBuilds", "TemplateBuildInfo", "BuildLogEntry", "BuildStatusReason", "TemplateBuildLogs", "TemplateUpdateRequest", "TemplateUpdateInfo", "TemplateFileUpload", "AssignTemplateTags", "RemoveTemplateTags", "AssignedTemplateTags", "TemplateTag", "TemplateAliasInfo", "Page",
  "PodState", "PodContainerState", "PodVolumeMountRequest", "PodEmptyDir", "PodStoreImageFormat", "PodTrimPolicy", "PodStoreOptions", "default_pod_store_size_bytes", "default_shared_rootfs", "PodContainerCreateRequest", "PodCreateRequest", "PodContainerInfo", "PodInfo", "validate_pod_container_request",
  "ControlPlaneMethod", "MethodNotAllowed", "ControlPlaneRequest", "ControlPlaneResponse", "is_false"
]

[[targets]]
package = "firkin-e2b-contract"
lib_ident = "firkin_e2b_contract"
path = "crates/e2b-contract"
dependencies = ["firkin-e2b-wire"]
items = [
  "DEFAULT_ENVD_PORT", "DEFAULT_CODE_INTERPRETER_PORT", "DEFAULT_MCP_PORT",
  "EnvdProcessStartRequest", "EnvdProcessInfo", "EnvdProcessSelector", "EnvdProcessInput", "EnvdProcessSignal", "EnvdFilesystemFileType", "EnvdFilesystemEntry", "EnvdFilesystemWriteInfo", "EnvdFilesystemEventType", "EnvdFilesystemEvent", "EnvdFilesystemEventStream", "EnvdPtySize", "EnvdProcessOutput", "EnvdProcessStreamEvent", "EnvdProcessEventStream",
  "BackendError", "EnvdProcessAdapter", "EnvdFilesystemAdapter", "RuntimeCapabilitySet", "PreparedTemplate", "PreparedTemplateArtifactIntegrity", "StartSandboxRequest", "FollowupSnapshot", "RuntimeTemplateBuild", "SandboxRuntimeConfig", "RuntimeSandbox", "PausedSandbox", "SandboxExpirationAction", "SandboxExpiration", "SnapshotRef", "PortTarget", "PortProxyIo", "PortProxyStream", "RuntimeAdapter", "StartPodRequest", "PodRuntimeConfig", "RuntimePod"
]

[[targets]]
package = "firkin-e2b-server"
lib_ident = "firkin_e2b_server"
path = "crates/e2b-server"
dependencies = ["firkin-e2b-wire", "firkin-e2b-contract"]
extra_uses = ["use http_body_util::BodyExt;", "use std::fmt::Write as _;", "use std::str::FromStr;"]
items = [
  "ControlPlaneError", "ControlPlaneHttpServer", "DomainProxyHttpServer", "DomainProxyTlsIdentity", "DomainProxyTlsError", "EnvdProcessHttpServer", "HostEnvdAdapter", "LifecycleClock", "SystemLifecycleClock", "LifecycleScheduler", "HostRuntimeAdapter", "LocalRuntimeBackend", "LocalRuntimeState", "LocalRuntimeStateStoreError", "SandboxRecord", "SnapshotRecord", "LocalSandboxRegistry", "VolumeRecord", "VolumeContentEntry", "LocalVolumeRegistry", "TemplateRecord", "LocalTemplateRegistry", "SandboxRoutes", "encode_path_segment", "PodRecord", "LocalPodRegistry", "PodRoutes", "fs_capacity_hint", "now_nanos"
]
EOF
}

write_single_node_extract_spec() {
    cat >"$worktree/extract-single-node.toml" <<'EOF'
[extract]
workspace_root = "."
source_crate_path = "crates/runtime"
source_package = "firkin-runtime"
source_lib_ident = "firkin_runtime"
module_path = ["single_node"]

[target]
package = "firkin-single-node"
lib_ident = "firkin_single_node"
path = "crates/single-node"
dependencies = [
  "async-trait", "base64", "firkin-admission", "firkin-artifacts", "firkin-core",
  "firkin-e2b-contract", "firkin-e2b-server", "firkin-e2b-wire",
  "firkin-ext4", "firkin-hygiene", "firkin-oci", "firkin-runtime", "firkin-template",
  "firkin-trace", "firkin-types", "firkin-vminitd-bytes", "firkin-vmm", "serde",
  "serde_json", "thiserror", "time", "tokio", "uuid",
]
dev_dependencies = ["tempfile"]
EOF
}

write_benchmark_extract_spec() {
    cat >"$worktree/extract-benchmark.toml" <<'EOF'
[split]
workspace_root = "."
source_crate_path = "crates/runtime"
source_package = "firkin-runtime"
source_lib_ident = "firkin_runtime"
delete_source_crate = false

[[targets]]
package = "firkin-benchmark"
lib_ident = "firkin_benchmark"
path = "crates/benchmark"
dependencies = [
  "firkin-e2b-contract", "firkin-e2b-server", "firkin-e2b-wire", "firkin-evidence",
  "firkin-runtime", "firkin-single-node", "firkin-template", "firkin-trace", "firkin-types",
  "serde", "serde_json", "thiserror", "time", "tokio", "uuid",
]
dev_dependencies = ["tempfile"]
items = [
  "RuntimeBenchmarkEvidenceError",
  "RuntimeBenchmarkEvidenceWriter",
  "RuntimeOverheadEvidenceWriter",
  "RuntimeProductSoakConfig",
  "RuntimeProductSoakStepCounts",
  "RuntimeProductSoakRunner",
  "soak_step_index",
]
EOF
}

write_benchmark_split_spec() {
    cat >"$worktree/split-benchmark.toml" <<'EOF'
[refactor]
input = "crates/benchmark/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true

[modules.artifact]
items = ["RuntimeBenchmarkEvidenceError", "RuntimeBenchmarkEvidenceWriter", "RuntimeOverheadEvidenceWriter"]
[modules.soak]
items = ["RuntimeProductSoakConfig", "RuntimeProductSoakStepCounts", "RuntimeProductSoakRunner", "soak_step_index"]
EOF
}

write_runtime_split_spec() {
    cat >"$worktree/split-runtime.toml" <<'EOF'
[refactor]
input = "crates/runtime/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true

[modules.preflight]
items = ["RuntimePreflight", "RuntimePreflightReport", "RuntimePreflightError"]
[modules.disk]
items = ["DiskPressureProbe", "HostDiskPressureProbeError", "HostDiskPressureProbe", "DiskPressureError", "DiskPressureReport", "RuntimeDiskPressureGuard"]
[modules.hygiene]
items = ["ReconciliationExecutor", "StuckVmCleaner", "HostProcessTerminationRequest", "HostProcessTerminator", "RuntimeHostScanError", "RuntimeHostScanner", "read_marker_entries", "system_time_epoch_seconds", "RuntimeRestartRecovery", "RuntimeRestartRecoveryReport", "RuntimeRestartRecoveryError", "restart_resource_kind_label", "RuntimeFilesystemReconciler", "ActiveVmRuntimeMetadata", "RuntimeHostProcessStuckVmCleaner", "RuntimeHostProcessStuckVmCleanerError", "CommandHostProcessTerminator", "CommandHostProcessTerminateError", "RuntimeFilesystemReconcilerError", "host_process_command", "process_command_matches_executable", "validate_marker_id", "remove_marker_path", "write_active_vm_heartbeat", "unique_process_match", "ambiguous_process_error", "finite_process_error", "filesystem_exit_error", "parse_single_filesystem_entry", "parse_filesystem_entries", "parse_filesystem_entry_line", "parse_filesystem_mode", "RuntimeSnapshotArtifactGc", "RuntimeLogRotation", "RuntimeHygieneMaintenanceReport", "RuntimeHygieneMaintenanceError", "RuntimeHygieneMaintenance", "RuntimeHygieneMaintenanceHandle", "snapshot_artifact_integrity", "delete_firkin_snapshot_file", "runtime_timestamps", "RestartReconciliation", "RuntimeStuckVmCleanup", "ReconciliationRuntimeError", "StuckVmRuntimeError", "ReconciliationRuntimeReport", "StuckVmRuntimeReport"]
[modules.warm_pool]
items = ["WarmPoolRestoreRequest", "WarmPoolSessionLauncher", "WarmPoolCheckoutRequest", "WarmPoolSessionCheckout", "WarmPoolMaintenanceError", "WarmPoolCheckoutError", "WarmPoolMaintenanceReport", "WarmPoolCheckoutReport", "WarmPoolCheckoutResult", "RuntimeWarmPoolMaintain", "RuntimeWarmPoolCheckout", "SnapshotWarmPoolCheckoutError", "RuntimeSnapshotWarmPool", "RuntimeWarmPoolReplenishmentFailure", "RuntimeWarmPoolReplenishmentReport", "RuntimeWarmPoolSupervisor", "RuntimeWarmPoolService", "RuntimeWarmPoolServiceHandle"]
[modules.session]
items = ["SessionTerminationRequest", "SessionTerminator", "RuntimePortRouter", "RuntimeSessionStop", "RuntimeReadinessProbe", "RuntimeCommandStartReport", "RuntimeCommandRunner", "RuntimeSessionTerminate", "SessionTerminationError", "SessionTerminationReport"]
[modules.interactive]
extra_uses = ["use tokio::io::AsyncReadExt;", "use tokio::io::AsyncWriteExt;"]
items = ["RuntimeInteractiveProcessStartReport", "RuntimeInteractiveProcess", "RuntimeInteractiveProcessRunner", "CoreInteractiveProcess", "CoreInteractivePtyProcess", "interactive_exec_builder", "envd_pty_to_core", "core_process_pid", "interactive_report", "spawn_output_capture", "runtime_command_process_id", "start_core_interactive_streams", "start_core_interactive_pty"]
[modules.restore]
items = ["SnapshotRestoreRequest", "SnapshotSessionLauncher", "CoreSnapshotSessionLaunchError", "CoreSnapshotSessionLauncher", "ActiveSessionReservation", "SnapshotRestoreReport", "SnapshotRestoreError", "RuntimeSnapshotRestore", "snapshot_restore_error_to_backend", "snapshot_output_disk_root", "write_snapshot_artifact_sidecars", "RuntimeCubeSandboxCreateConfig", "RuntimeCubeSandboxCreateReport", "RuntimeCubeSandboxCreateError", "RuntimeCubeSandboxCreate", "runtime_create_error_to_backend", "disk_pressure_to_capacity_error"]
[modules.continuation]
extra_uses = ['#[cfg(feature = "snapshot")] use base64::Engine as _;']
items = ["RuntimeContinuationSnapshotSource", "PersistedContainerSnapshotState", "CoreContainerSnapshotSink", "ContinuationSnapshotReport", "ContinuationSnapshotError", "ContinuationSnapshotRestoreReport", "RuntimeContinuationSnapshotCapture", "RuntimeContinuationSnapshotRestore", "RuntimeCubeSandboxFollowupReport", "RuntimeCubeSandboxFollowup", "RuntimeCubeSandboxFollowupConfig", "runtime_continuation_snapshot_path"]
[modules.template_build]
items = ["TemplateCommandRunner", "FirkinWarmTemplateMaintainReport", "FirkinWarmTemplateMaintainer", "FirkinWarmTemplateMaintainerHandle", "TemplateBuildRuntimeRequest", "RuntimeTemplateBuildError", "CoreTemplateCommandError", "CoreTemplateCommandRunner", "RuntimeTemplateBuildReport", "RuntimeTemplateBuildSnapshot", "prepared_template_integrity", "prepared_template_artifact_integrity", "verify_prepared_template_integrity", "freshness_sync_gate_for_request", "freshness_sync_checkout_for_request"]
[modules.adapter]
extra_uses = ["use base64::Engine as _;"]
items = ["FirkinRuntimeSession", "FirkinRuntimeProcessRecord", "FirkinRuntimeProcessKey", "FirkinRuntimeAdapterState", "ActiveRestoreAdmission", "ActiveQueueWaiter", "FirkinRuntimeAdapter", "FirkinRuntimeSandboxEnvdAdapter"]
EOF
}

write_template_split_spec() {
    cat >"$worktree/split-template.toml" <<'EOF'
[refactor]
input = "crates/template/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.model]
items = ["TemplateBuildJob"]
[modules.snapshot]
items = ["SnapshotSinkError", "TemplateSnapshotSink"]
[modules.build]
items = ["TemplateBuildError", "TemplateBuildExecutor", "PreparedTemplateCheckout", "TemplateBuildReport"]
[modules.freshness]
items = ["FreshnessSyncPhase", "FreshnessSyncGate", "FreshnessSyncExecutor", "FreshnessSyncReport"]
[modules.command]
items = ["run", "run_shell"]
EOF
}

write_core_split_specs() {
    cat >"$worktree/split-core-lib.toml" <<'EOF'
[refactor]
input = "crates/core/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.error]
items = ["Error", "Result"]
[modules.ids]
items = ["IntoContainerId", "IntoProcessId", "GuestPath"]
[modules.io]
extra_uses = ["use tokio::io::AsyncReadExt;", "use tokio::io::AsyncWriteExt;"]
items = ["STDIN_PORT", "STDOUT_PORT", "STDERR_PORT", "EXEC_STDIO_PORT_START", "STDIO_CAPTURE_TIMEOUT", "Streams", "PtyConfig", "DnsConfig", "HostsConfig", "HostsEntry", "UnixSocketConfig", "SocketDirection", "FileMount", "Pty", "PtyInput", "PtyOutput", "PtyControl", "Stdio", "ChildStdin", "ChildStdout", "ChildStderr", "PreparedFileMount", "prepare_file_mounts", "file_mount_tag"]
[modules.process]
items = ["DEFAULT_PATH_ENV", "SIGTERM", "SIGKILL", "Signal", "KilledReason", "ExitStatus", "Output", "User", "LinuxCapabilities", "Capability", "InvalidCapability", "LinuxRlimit", "RlimitKind", "InvalidRlimit", "ExecConfig", "ExecConfigBuilder", "Process", "ProcessKillHandle", "capabilities_to_oci"]
[modules.rootfs]
items = ["Rootfs", "VmRootfs", "StagedRootfs", "RootfsChoice", "CopyInPayload"]
[modules.builder]
items = ["TRANSIENT_VMNET_BOOT_ATTEMPTS", "TRANSIENT_VMNET_BOOT_RETRY_DELAY", "VmContext", "BuilderState", "ContainerStdio", "ImplicitVm", "OnVm", "OnVmArc", "Init", "Ready", "ReadyPty", "MissingCommand", "CommandSet", "CommandSetPty", "ContainerBuilder", "PreparedImplicitVm", "ImplicitStartContext", "StagedInitBlock", "NestedVirtualization", "UseInit", "SeccompConfig", "runtime_spec_for_builder", "runtime_spec_root_path", "runtime_spec_for_on_vm_builder", "runtime_spec_seccomp", "ensure_writable_layer_is_block", "runtime_spec_mounts", "clean_and_sort_mounts", "normalize_mount_destination", "mount_depth"]
[modules.runtime]
extra_uses = ["use tokio::io::AsyncReadExt;", "use tokio::io::AsyncWriteExt;"]
items = ["VMINITD_CONNECT_TIMEOUT", "VMINITD_CONNECT_RETRY", "VminitdClient", "FixedStreamTask", "OptionalStreamTask", "RuntimeStaging", "ContainerRuntime", "ProcessRuntime", "ProcessStdioPlan", "Container", "start_implicit_container", "start_implicit_container_with_staging", "start_implicit_container_pty", "prepare_implicit_start", "prepare_implicit_start_with_staging", "connect_vminitd", "standard_guest_setup", "ensure_loopback_up"]
[modules.vm_attach]
items = ["CoreContainerFactory"]
[modules.snapshot]
items = ["ContainerSnapshotState", "ContainerRestoreTimings", "RestoredRootfsStageMethod", "RestoredRootfsStage", "TimedContainerRestore"]
EOF

    cat >"$worktree/split-core-pod.toml" <<'EOF'
[refactor]
input = "crates/core/src/pod.rs"
parent_output = "crates/core/src/pod/mod.rs"
output_dir = "crates/core/src/pod"
reexport_policy = "glob"
follow_referenced_items = true
[modules.id]
items = ["PodId", "IntoPodId"]
[modules.spec]
items = ["GuestFilesystem", "PodValidationError", "EmptyDirMedium", "EmptyDirVolume", "PodRootfsSource", "PodVolumeMount", "PodContainerSpec", "validate_pod_spec", "validate_container_empty_dir_mounts"]
[modules.store]
items = ["PodStoreSpec", "MountedPodStore", "mount_pod_store"]
[modules.layout]
items = ["PodTemplateKey", "PodTemplate", "PodContainerLayout", "pod_base_path", "pod_rootfs_base_path", "pod_rootfs_layers_base_path", "pod_templates_base_path", "pod_containers_base_path", "pod_empty_dir_base_path", "pod_rootfs_path", "pod_rootfs_layer_base_path", "pod_rootfs_layer_path", "pod_template_base_path", "pod_template_rootfs_path", "pod_template_layers_base_path", "pod_template_layer_path", "pod_container_base_path", "pod_container_upper_path", "pod_container_work_path", "pod_container_merged_path", "pod_empty_dir_path", "pod_path", "path_safe_digest_key"]
[modules.rootfs]
items = ["PreparedPodRootfs", "MaterializedRootfs", "apply_oci_layer_request", "container_overlay_mount_request", "container_overlay_umount_request", "container_layout_remove_request"]
[modules.materialize]
items = ["materialize_rootfs_in_pod_store"]
[modules.exec]
items = ["PodBuilder", "Pod"]
[modules.tar_import]
items = ["rewrite_materialization_layer_archive", "MaterializationEntryMetadata", "append_materialization_file", "append_materialization_directory", "append_materialization_symlink", "normalize_materialization_layer_path", "validate_materialization_layer_path", "relative_symlink_target", "normal_path_components", "layer_archive_reader"]
EOF
}

write_leaf_split_specs() {
    cat >"$worktree/split-oci.toml" <<'EOF'
[refactor]
input = "crates/oci/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.error]
items = ["Error", "Result"]
[modules.auth]
items = ["Auth"]
[modules.client]
items = ["Client", "ClientBuilder"]
[modules.cache]
items = ["default_cache_dir", "cache_error", "json_error"]
[modules.reference]
items = ["Reference", "split_once_optional", "split_tag", "invalid"]
[modules.descriptor]
items = ["Digest", "MediaType", "ManifestPlatform", "Descriptor", "select_manifest", "descriptor_from_index_entry", "platform_from_registry", "digest_string"]
[modules.bundle]
items = ["Layer", "ImageBundle", "BundleMetadata", "LayerMetadata", "registry_reference", "registry_auth", "registry_error", "layer_from_descriptor", "split_digest_path", "file_digest"]
EOF

    cat >"$worktree/split-vminitd-client.toml" <<'EOF'
[refactor]
input = "crates/vminitd-client/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.error]
items = ["VminitdError", "RpcFamily", "Result"]
[modules.connect]
items = ["VMINITD_PORT", "connect_with_dialer"]
[modules.proxy]
items = ["SocketProxyDirection", "SocketProxy", "stop_socket_proxy_request"]
[modules.copy]
items = ["CopyDirection", "CopyMetadata", "CopyResponseEvent", "CopyTransfer"]
[modules.stats]
items = ["ContainerStatisticsQuery", "ContainerStatistics", "ProcessStatistics", "MemoryStatistics", "CpuStatistics", "BlockIoStatistics", "BlockIoDevice", "NetworkStatistics", "MemoryEventStatistics"]
[modules.rosetta]
items = ["RosettaSetup", "EmulatorConfig", "RosettaRequests"]
[modules.bundle]
items = ["ContainerBundle"]
[modules.network]
items = ["LinuxNamespace", "NetworkConfig", "NetworkRequests"]
[modules.process]
items = ["ProcessStdio", "ProcessCreate"]
EOF

    cat >"$worktree/split-vmm.toml" <<'EOF'
[refactor]
input = "crates/vmm/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.error]
items = ["Error", "Result", "invalid_config"]
[modules.preflight]
items = ["HostArch", "Preflight", "preflight", "signing", "host_arch"]
[modules.network]
items = ["Network", "NetworkInterface", "default_network_macs", "validate_mac_address", "validate_vmnet_subnet"]
[modules.storage]
items = ["VirtiofsShare", "BlockDevice"]
[modules.kernel]
items = ["KernelImage", "BootLog"]
[modules.config]
items = ["VmConfig", "VmConfigBuilder", "default_machine_identifier"]
[modules.vm]
items = ["VmPhase", "VmStatistics", "NotBooted", "Running", "VirtualMachine", "reject_reserved_port"]
EOF
}

write_substrate_internal_specs() {
    cat >"$worktree/split-admission.toml" <<'EOF'
[refactor]
input = "crates/admission/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.budget]
items = ["ResourceBudget", "CapacityError"]
[modules.capacity]
items = ["CapacityLedger"]
[modules.warm_pool]
items = ["WarmPoolKey", "WarmPoolEntry", "WarmPoolLedger"]
[modules.active]
items = ["ActiveCapacityAdmissionPlan", "ActiveQueuePolicy", "ActiveBackpressureDecision", "BackpressureRejection", "ActiveBackpressurePlan"]
[modules.replenish]
items = ["WarmPoolReplenishmentTarget", "WarmPoolReplenishmentSkipReason", "WarmPoolReplenishmentSkip", "WarmPoolReplenishmentPlan"]
EOF

    cat >"$worktree/split-artifacts.toml" <<'EOF'
[refactor]
input = "crates/artifacts/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.manifest]
items = ["SnapshotArtifactKind", "SnapshotArtifactManifest", "SnapshotArtifactManifestError", "is_snapshot_manifest_sidecar"]
[modules.integrity]
extra_uses = ["use sha2::Digest as ShaDigest;"]
items = ["SnapshotArtifactIntegrity", "SnapshotArtifactIntegrityError", "sha256_hex"]
[modules.pod_membership]
items = ["RecordedPodMembership", "RecordedPodContainer", "RecordedPodVolumeMount"]
[modules.continuation]
items = ["ContinuationSnapshotReason", "ContinuationSnapshotPlan"]
EOF

    cat >"$worktree/split-evidence.toml" <<'EOF'
[refactor]
input = "crates/evidence/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.benchmark]
items = ["BenchmarkSummaryError", "BenchmarkSummary"]
[modules.slo]
items = ["BenchmarkSloTarget", "BenchmarkSloGateError", "BenchmarkSloGateReport"]
[modules.lifecycle]
items = ["RequiredLifecycleLatencyTarget", "default_lifecycle_latency_slo_targets", "BenchmarkEvidenceError", "BenchmarkEvidenceReport", "BenchmarkEvidenceArtifact"]
[modules.overhead]
items = ["RequiredFirkinOverheadMetric", "default_firkin_overhead_slo_targets", "BenchmarkOverheadEvidenceReport", "BenchmarkOverheadEvidenceArtifact"]
[modules.soak]
items = ["SoakStep", "SoakScenario", "SoakStepEvidence", "SoakEvidenceReport", "SoakCleanupEvidence", "SoakEvidenceError", "SoakEvidenceGateReport", "SoakEvidenceArtifact"]
EOF

    cat >"$worktree/split-hygiene.toml" <<'EOF'
[refactor]
input = "crates/hygiene/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.restart]
items = ["RestartResourceKind", "RestartStateRecord"]
[modules.reconciliation]
items = ["ReconciliationDecision", "ReconciliationPlanEntry", "ReconciliationPlan"]
[modules.host_scan]
items = ["HostRuntimeScan"]
[modules.stuck_vm]
items = ["StuckVmObservation", "StuckVmCleanupDecision", "StuckVmCleanupPlanEntry", "StuckVmCleanupPlan"]
[modules.artifact_gc]
items = ["ArtifactGcError", "ArtifactGcPlan", "ArtifactGcReport"]
[modules.log_rotation]
items = ["LogRotationError", "LogRotationPlan", "LogRotationReport"]
EOF
}

write_e2b_internal_specs() {
    cat >"$worktree/split-e2b-wire.toml" <<'EOF'
[refactor]
input = "crates/e2b-wire/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.sandbox]
items = ["SandboxState", "AutoResume", "SandboxCreateRequest", "FollowupSandboxCreateRequest", "ConnectRequest", "TimeoutRequest", "RefreshRequest", "ConnectedSandbox", "SandboxInfo"]
[modules.snapshot]
items = ["CreateSnapshotRequest", "SnapshotInfo"]
[modules.template]
items = ["TemplateBuildStatus", "TemplateBuildRequest", "TemplateBuildStart", "TemplateStep", "TemplateInstructionKind", "TemplateBuildRequestInfo", "TemplateInfo", "TemplateBuild", "TemplateWithBuilds", "TemplateBuildInfo", "BuildLogEntry", "BuildStatusReason", "TemplateBuildLogs", "TemplateUpdateRequest", "TemplateUpdateInfo", "TemplateFileUpload", "AssignTemplateTags", "RemoveTemplateTags", "AssignedTemplateTags", "TemplateTag", "TemplateAliasInfo", "Page", "is_false"]
[modules.volume]
items = ["VolumeMount", "VolumeCreateRequest", "VolumeInfo", "VolumeAndToken", "VolumeFileType", "VolumeEntryStat", "VolumeMetadataRequest", "VolumeWriteOptions"]
[modules.metrics]
items = ["SandboxMetric", "SandboxesWithMetrics"]
[modules.logs]
items = ["LogLevel", "LogsDirection", "SandboxLogEntry", "SandboxLogs"]
[modules.pods]
items = ["PodState", "PodContainerState", "PodVolumeMountRequest", "PodEmptyDir", "PodStoreImageFormat", "PodTrimPolicy", "PodStoreOptions", "default_pod_store_size_bytes", "default_shared_rootfs", "PodContainerCreateRequest", "PodCreateRequest", "PodContainerInfo", "PodInfo", "validate_pod_container_request"]
[modules.control_plane]
items = ["ControlPlaneMethod", "MethodNotAllowed", "ControlPlaneRequest", "ControlPlaneResponse"]
EOF

    cat >"$worktree/split-e2b-contract.toml" <<'EOF'
[refactor]
input = "crates/e2b-contract/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.capability]
items = ["RuntimeCapabilitySet"]
[modules.runtime]
items = ["BackendError", "StartSandboxRequest", "FollowupSnapshot", "SandboxRuntimeConfig", "RuntimeSandbox", "PausedSandbox", "SandboxExpirationAction", "SandboxExpiration", "SnapshotRef", "RuntimeAdapter", "StartPodRequest", "PodRuntimeConfig", "RuntimePod"]
[modules.envd_process]
items = ["EnvdProcessStartRequest", "EnvdProcessInfo", "EnvdProcessSelector", "EnvdProcessInput", "EnvdProcessSignal", "EnvdPtySize", "EnvdProcessOutput", "EnvdProcessStreamEvent", "EnvdProcessEventStream", "EnvdProcessAdapter"]
[modules.envd_filesystem]
items = ["EnvdFilesystemFileType", "EnvdFilesystemEntry", "EnvdFilesystemWriteInfo", "EnvdFilesystemEventType", "EnvdFilesystemEvent", "EnvdFilesystemEventStream", "EnvdFilesystemAdapter"]
[modules.port]
items = ["DEFAULT_ENVD_PORT", "DEFAULT_CODE_INTERPRETER_PORT", "DEFAULT_MCP_PORT", "PortTarget", "PortProxyIo", "PortProxyStream"]
[modules.template]
items = ["PreparedTemplate", "PreparedTemplateArtifactIntegrity", "RuntimeTemplateBuild"]
EOF

    cat >"$worktree/split-e2b-server.toml" <<'EOF'
[refactor]
input = "crates/e2b-server/src/lib.rs"
reexport_policy = "glob"
follow_referenced_items = true
[modules.control_plane]
items = ["ControlPlaneError", "ControlPlaneHttpServer"]
[modules.domain_proxy]
items = ["DomainProxyHttpServer", "DomainProxyTlsIdentity", "DomainProxyTlsError"]
[modules.envd_http]
items = ["EnvdProcessHttpServer", "HostEnvdAdapter"]
[modules.lifecycle]
items = ["LifecycleClock", "SystemLifecycleClock", "LifecycleScheduler"]
[modules.backend]
items = ["HostRuntimeAdapter", "LocalRuntimeBackend"]
[modules.state]
items = ["LocalRuntimeState", "LocalRuntimeStateStoreError"]
[modules.registry]
items = ["SandboxRecord", "SnapshotRecord", "LocalSandboxRegistry", "VolumeRecord", "VolumeContentEntry", "LocalVolumeRegistry", "TemplateRecord", "LocalTemplateRegistry", "PodRecord", "LocalPodRegistry"]
[modules.routes]
items = ["SandboxRoutes", "PodRoutes", "encode_path_segment"]
EOF

    cat >"$worktree/split-e2b-registry.toml" <<'EOF'
[refactor]
input = "crates/e2b-server/src/registry.rs"
parent_output = "crates/e2b-server/src/registry/mod.rs"
output_dir = "crates/e2b-server/src/registry"
reexport_policy = "glob"
follow_referenced_items = true
[modules.pod]
items = ["PodRecord", "LocalPodRegistry"]
[modules.sandbox]
items = ["SandboxRecord", "SnapshotRecord", "LocalSandboxRegistry"]
[modules.volume]
items = ["VolumeRecord", "VolumeContentEntry", "LocalVolumeRegistry", "root_volume_entry", "volume_entry_stat", "volume_path_name"]
[modules.template]
items = ["TemplateRecord", "LocalTemplateRegistry", "validate_template_build_inputs"]
EOF

    cat >"$worktree/split-e2b-routes.toml" <<'EOF'
[refactor]
input = "crates/e2b-server/src/routes.rs"
parent_output = "crates/e2b-server/src/routes/mod.rs"
output_dir = "crates/e2b-server/src/routes"
reexport_policy = "glob"
follow_referenced_items = true
[modules.pod]
items = ["PodRoutes"]
[modules.sandbox]
items = ["SandboxRoutes", "encode_path_segment"]
EOF
}

write_specs() {
    write_edge_policy
    write_substrate_split_spec
    write_e2b_split_spec
    write_single_node_extract_spec
    write_benchmark_extract_spec
    write_benchmark_split_spec
    write_runtime_split_spec
    write_template_split_spec
    write_core_split_specs
    write_leaf_split_specs
    write_substrate_internal_specs
    write_e2b_internal_specs
}

apply_e2b_prep() {
    local file="$worktree/crates/e2b/src/lib.rs"
    if grep -q 'impl TryFrom<&Method> for ControlPlaneMethod' "$file"; then
        printf 'e2b source still has Method-coupled ControlPlaneMethod; apply the semantic prep first\n' >&2
        exit 2
    fi
    if grep -q 'Result<Self, ControlPlaneError>' "$file"; then
        printf 'e2b source still has ControlPlaneResponse::json tied to ControlPlaneError; apply the semantic prep first\n' >&2
        exit 2
    fi
    perl -0pi -e 's/impl ControlPlaneMethod \{\n    fn mutates_state\(self\) -> bool \{/impl ControlPlaneMethod {\n    pub const fn mutates_state(self) -> bool {/g' "$file"
    perl -0pi -e 's/^pub use pods::\*;\n//mg' "$file"
}

remove_manifest_dependency() {
    local manifest="$1"
    local package="$2"
    python3 - "$manifest" "$package" <<'PY'
import sys
from pathlib import Path

manifest = Path(sys.argv[1])
package = sys.argv[2]
text = manifest.read_text()
lines = [
    line
    for line in text.splitlines(keepends=True)
    if not line.startswith(f"{package} = ")
]
manifest.write_text("".join(lines))
PY
}

remove_dependency_if_ident_absent() {
    local manifest="$1"
    local package="$2"
    local ident="$3"
    local search_dir="$4"
    if ! grep -R -q --include='*.rs' "$ident" "$search_dir"; then
        remove_manifest_dependency "$manifest" "$package"
    fi
}

remove_runtime_substrate_facade() {
    local file="$worktree/crates/runtime/src/lib.rs"
    python3 - "$file" <<'PY'
import sys
from pathlib import Path

path = Path(sys.argv[1])
text = path.read_text()
start = text.find("/// Production substrate policy and accounting consumed by the runtime composition layer.")
if start == -1:
    raise SystemExit(0)
end = text.find("/// Template build and freshness-sync execution consumed by the runtime composition layer.", start)
if end == -1:
    raise SystemExit("could not find end of runtime substrate facade")
path.write_text(text[:start] + text[end:])
PY
}

move_benchmark_tests() {
    local source="$worktree/crates/runtime/tests/benchmarks.rs"
    local target_dir="$worktree/crates/benchmark/tests"
    local target="$target_dir/benchmarks.rs"
    if [[ ! -f "$source" ]]; then
        return
    fi
    mkdir -p "$target_dir"
    mv "$source" "$target"
    perl -0pi -e 's/use firkin_runtime::\{\n    RuntimeBenchmarkEvidenceError, RuntimeBenchmarkEvidenceWriter, RuntimeOverheadEvidenceWriter,\n\};/use firkin_benchmark::{\n    RuntimeBenchmarkEvidenceError, RuntimeBenchmarkEvidenceWriter, RuntimeOverheadEvidenceWriter,\n};/g' "$target"
    perl -0pi -e 's/Runtime benchmark evidence writer tests/Benchmark evidence writer tests/g' "$target"
}

run_diagnostics() {
    local out="$1"
    kit check-cargo-diagnostics \
        --workspace-root "$worktree" \
        --workspace \
        --all-targets >"$out"
}

note_diagnostics_status() {
    python3 - "$1" <<'PY'
import json
import sys

summary = json.load(open(sys.argv[1]))
if not summary.get("success"):
    print("cargo diagnostics baseline/final is not clean; comparing against captured baseline:", json.dumps({
        "success": summary.get("success"),
        "errors": summary.get("errors"),
        "warnings": summary.get("warnings"),
        "by_level_code": summary.get("by_level_code"),
    }, sort_keys=True), file=sys.stderr)
PY
}

compare_diagnostics() {
    python3 - "$worktree/baseline-diagnostics.json" "$worktree/final-diagnostics.json" <<'PY'
import json
import sys

base = json.load(open(sys.argv[1]))
final = json.load(open(sys.argv[2]))
keys = ["success", "errors", "warnings", "by_level_code", "diagnostic_identities"]
bad = {k: (base.get(k), final.get(k)) for k in keys if base.get(k) != final.get(k)}
if bad:
    print("diagnostic mismatch:", json.dumps(bad, indent=2), file=sys.stderr)
    sys.exit(2)
print("diagnostics match baseline:", json.dumps({
    "success": final.get("success"),
    "errors": final.get("errors"),
    "warnings": final.get("warnings"),
    "by_level_code": final.get("by_level_code"),
    "diagnostic_identities": final.get("diagnostic_identities"),
    "diagnostics": final.get("diagnostics"),
}, sort_keys=True))
PY
}

assert_structural_shape() {
    test ! -e "$worktree/crates/substrate"
    test ! -e "$worktree/crates/e2b"
    test ! -d "$worktree/crates/runtime/src/single_node"
    test ! -e "$worktree/crates/runtime/src/evidence.rs"
    test ! -e "$worktree/crates/runtime/src/product_soak.rs"
    test ! -e "$worktree/crates/single-node/src/orchestration.rs"
    test ! -e "$worktree/crates/single-node/src/template.rs"
    for path in \
        crates/admission/src/budget.rs \
        crates/artifacts/src/integrity.rs \
        crates/benchmark/src/artifact.rs \
        crates/benchmark/src/soak.rs \
        crates/evidence/src/soak.rs \
        crates/trace/src/lib.rs \
        crates/hygiene/src/stuck_vm.rs \
        crates/e2b-wire/src/control_plane.rs \
        crates/e2b-contract/src/runtime.rs \
        crates/e2b-server/src/control_plane.rs \
        crates/e2b-server/src/registry/sandbox.rs \
        crates/e2b-server/src/registry/template.rs \
        crates/e2b-server/src/registry/volume.rs \
        crates/e2b-server/src/registry/pod.rs \
        crates/e2b-server/src/routes/sandbox.rs \
        crates/e2b-server/src/routes/pod.rs \
        crates/core/src/pod/mod.rs; do
        test -f "$worktree/$path"
    done
}

cd "$repo_root"

if [[ ! -f "$containerization_repo/docs/plans/2026-05-06-firkin-workspace-crate-split-spec.md" ]]; then
    printf 'missing Firkin split spec under %s\n' "$containerization_repo" >&2
    exit 1
fi

export FIRKIN_VMINITD_PATH="${FIRKIN_VMINITD_PATH:-/Users/darin/vendor/github.com/apple/containerization/vminitd/bin/vminitd}"
export FIRKIN_VMEXEC_PATH="${FIRKIN_VMEXEC_PATH:-/Users/darin/vendor/github.com/apple/containerization/vminitd/bin/vmexec}"

run cargo test -p rs-refactor-kit
if [[ "${KIT_RELEASE:-0}" == "1" ]]; then
    run env CARGO_TARGET_DIR="$host_cargo_target_dir" cargo build --release -p rs-refactor-kit --bins
else
    run env CARGO_TARGET_DIR="$host_cargo_target_dir" cargo build -p rs-refactor-kit --bins
fi

make_tmp_copy
worktree="$tmp_root/work/containerization"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$tmp_root/cargo-target}"

write_specs

printf '\n==> baseline diagnostics\n' >&2
run_diagnostics "$worktree/baseline-diagnostics.json"
cat "$worktree/baseline-diagnostics.json"
note_diagnostics_status "$worktree/baseline-diagnostics.json"

kit split-into-crates --spec "$worktree/split-substrate.toml" --apply --cargo-check "$worktree" >"$worktree/split-substrate.diff"
apply_e2b_prep
kit split-into-crates --spec "$worktree/split-e2b.toml" --apply --cargo-check "$worktree" --package firkin-e2b-server >"$worktree/split-e2b.diff"
kit extract-module-crate --spec "$worktree/extract-single-node.toml" --apply --cargo-check "$worktree" --package firkin-single-node >"$worktree/extract-single-node.diff"
kit prune_empty_modules --root-file "$worktree/crates/single-node/src/lib.rs" --apply >"$worktree/prune-single-node.diff"
kit split-into-crates --spec "$worktree/extract-benchmark.toml" --apply --cargo-check "$worktree" --package firkin-benchmark >"$worktree/extract-benchmark.diff"
kit split-by-grouping --spec "$worktree/split-benchmark.toml" --apply --cargo-check "$worktree" --package firkin-benchmark >"$worktree/split-benchmark.diff"
move_benchmark_tests
kit split-by-grouping --spec "$worktree/split-runtime.toml" --apply --cargo-check "$worktree" --package firkin-runtime >"$worktree/split-runtime.diff"
remove_runtime_substrate_facade
remove_dependency_if_ident_absent "$worktree/crates/runtime/Cargo.toml" firkin-evidence firkin_evidence "$worktree/crates/runtime/src"
kit split-by-grouping --spec "$worktree/split-template.toml" --apply --cargo-check "$worktree" --package firkin-template >"$worktree/split-template.diff"
kit split-by-grouping --spec "$worktree/split-core-lib.toml" --apply --cargo-check "$worktree" --package firkin-core >"$worktree/split-core-lib.diff"
kit split-by-grouping --spec "$worktree/split-core-pod.toml" --apply --cargo-check "$worktree" --package firkin-core >"$worktree/split-core-pod.diff"
kit split-by-grouping --spec "$worktree/split-oci.toml" --apply --cargo-check "$worktree" --package firkin-oci >"$worktree/split-oci.diff"
kit split-by-grouping --spec "$worktree/split-vminitd-client.toml" --apply --cargo-check "$worktree" --package firkin-vminitd-client >"$worktree/split-vminitd-client.diff"
kit split-by-grouping --spec "$worktree/split-vmm.toml" --apply --cargo-check "$worktree" --package firkin-vmm >"$worktree/split-vmm.diff"
kit split-by-grouping --spec "$worktree/split-admission.toml" --apply --cargo-check "$worktree" --package firkin-admission >"$worktree/split-admission.diff"
kit split-by-grouping --spec "$worktree/split-artifacts.toml" --apply --cargo-check "$worktree" --package firkin-artifacts >"$worktree/split-artifacts.diff"
kit split-by-grouping --spec "$worktree/split-evidence.toml" --apply --cargo-check "$worktree" --package firkin-evidence >"$worktree/split-evidence.diff"
kit split-by-grouping --spec "$worktree/split-hygiene.toml" --apply --cargo-check "$worktree" --package firkin-hygiene >"$worktree/split-hygiene.diff"
kit split-by-grouping --spec "$worktree/split-e2b-wire.toml" --apply --cargo-check "$worktree" --package firkin-e2b-wire >"$worktree/split-e2b-wire.diff"
kit split-by-grouping --spec "$worktree/split-e2b-contract.toml" --apply --cargo-check "$worktree" --package firkin-e2b-contract >"$worktree/split-e2b-contract.diff"
kit split-by-grouping --spec "$worktree/split-e2b-server.toml" --apply --cargo-check "$worktree" --package firkin-e2b-server >"$worktree/split-e2b-server.diff"
kit split-by-grouping --spec "$worktree/split-e2b-registry.toml" --apply --cargo-check "$worktree" --package firkin-e2b-server >"$worktree/split-e2b-registry.diff"
kit split-by-grouping --spec "$worktree/split-e2b-routes.toml" --apply --cargo-check "$worktree" --package firkin-e2b-server >"$worktree/split-e2b-routes.diff"

run cargo fmt --manifest-path "$worktree/Cargo.toml" --all
run kit check-crate-edges --policy "$worktree/firkin-edge-policy.toml"
assert_structural_shape

printf '\n==> final diagnostics\n' >&2
run_diagnostics "$worktree/final-diagnostics.json"
cat "$worktree/final-diagnostics.json"
note_diagnostics_status "$worktree/final-diagnostics.json"
compare_diagnostics

printf '\nfull Firkin plan validation passed in %s\n' "$worktree" >&2
