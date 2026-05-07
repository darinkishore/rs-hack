#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../.." && pwd)"
containerization_repo="${CONTAINERIZATION_REPO:-/Users/darin/vendor/github.com/apple/containerization}"
tmp_parent="${TMP_PARENT:-/tmp}"
keep_tmp="${KEEP_TMP:-0}"
worktrees=()
made_worktree=""

cleanup() {
    if [[ "$keep_tmp" == "1" ]]; then
        printf 'preserving tmp worktrees:\n' >&2
        if ((${#worktrees[@]})); then
            printf '  %s\n' "${worktrees[@]}" >&2
        fi
        return
    fi
    if ((${#worktrees[@]})); then
        for worktree in "${worktrees[@]}"; do
            git -C "$containerization_repo" worktree remove --force "$worktree" >/dev/null 2>&1 ||
                rm -rf "$worktree"
        done
    fi
}
trap cleanup EXIT

make_worktree() {
    local label="$1"
    local tmp
    tmp="$(mktemp -d "$tmp_parent/firkin-${label}.XXXXXX")"
    rmdir "$tmp"
    git -C "$containerization_repo" worktree add --detach "$tmp" HEAD >/dev/null
    worktrees+=("$tmp")
    made_worktree="$tmp"
}

write_substrate_split_spec() {
    local spec="$1"
    cat >"$spec" <<'EOF'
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
items = [
  "ResourceBudget",
  "CapacityError",
  "CapacityLedger",
  "WarmPoolKey",
  "WarmPoolEntry",
  "WarmPoolLedger",
  "ActiveCapacityAdmissionPlan",
  "ActiveQueuePolicy",
  "ActiveBackpressureDecision",
  "BackpressureRejection",
  "ActiveBackpressurePlan",
  "WarmPoolReplenishmentTarget",
  "WarmPoolReplenishmentSkipReason",
  "WarmPoolReplenishmentSkip",
  "WarmPoolReplenishmentPlan",
]

[[targets]]
package = "firkin-artifacts"
lib_ident = "firkin_artifacts"
path = "crates/artifacts"
items = [
  "SnapshotArtifactKind",
  "RecordedPodMembership",
  "RecordedPodContainer",
  "RecordedPodVolumeMount",
  "SnapshotArtifactManifest",
  "SnapshotArtifactManifestError",
  "SnapshotArtifactIntegrity",
  "SnapshotArtifactIntegrityError",
  "ContinuationSnapshotReason",
  "ContinuationSnapshotPlan",
  "is_snapshot_manifest_sidecar",
]

[[targets]]
package = "firkin-evidence"
lib_ident = "firkin_evidence"
path = "crates/evidence"
items = [
  "BenchmarkMetricKind",
  "BenchmarkUnit",
  "BenchmarkSample",
  "RequiredLifecycleLatencyTarget",
  "default_lifecycle_latency_slo_targets",
  "RequiredFirkinOverheadMetric",
  "default_firkin_overhead_slo_targets",
  "BenchmarkSummaryError",
  "BenchmarkSummary",
  "BenchmarkSloTarget",
  "BenchmarkSloGateError",
  "BenchmarkSloGateReport",
  "BenchmarkEvidenceError",
  "BenchmarkEvidenceReport",
  "BenchmarkOverheadEvidenceReport",
  "BenchmarkEvidenceArtifact",
  "BenchmarkOverheadEvidenceArtifact",
  "SoakStep",
  "SoakScenario",
  "SoakStepEvidence",
  "SoakEvidenceReport",
  "SoakCleanupEvidence",
  "SoakEvidenceError",
  "SoakEvidenceGateReport",
  "SoakEvidenceArtifact",
]

[[targets]]
package = "firkin-hygiene"
lib_ident = "firkin_hygiene"
path = "crates/hygiene"
items = [
  "RestartResourceKind",
  "RestartStateRecord",
  "ReconciliationDecision",
  "ReconciliationPlanEntry",
  "ReconciliationPlan",
  "HostRuntimeScan",
  "StuckVmObservation",
  "StuckVmCleanupDecision",
  "StuckVmCleanupPlanEntry",
  "StuckVmCleanupPlan",
  "ArtifactGcError",
  "ArtifactGcPlan",
  "ArtifactGcReport",
  "LogRotationError",
  "LogRotationPlan",
  "LogRotationReport",
]

[[targets]]
package = "firkin-template"
lib_ident = "firkin_template"
path = "crates/template"
items = [
  "TemplateBuildJob",
  "FreshnessSyncPhase",
  "FreshnessSyncGate",
]
EOF
}

write_single_node_extract_spec() {
    local spec="$1"
    cat >"$spec" <<'EOF'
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
  "async-trait",
  "base64",
  "firkin-core",
  "firkin-e2b",
  "firkin-ext4",
  "firkin-oci",
  "firkin-substrate",
  "firkin-types",
  "firkin-vminitd-bytes",
  "firkin-vmm",
  "serde",
  "serde_json",
  "thiserror",
  "time",
  "tokio",
  "uuid",
]
EOF
}

run_substrate_split() {
    local worktree="$1"
    local spec="$worktree/split-substrate.toml"
    write_substrate_split_spec "$spec"
    cargo run -p rs-refactor-kit --bin split-into-crates -- \
        --spec "$spec" --apply --cargo-check "$worktree" \
        >"$worktree/split-substrate.diff"
}

run_single_node_extract() {
    local worktree="$1"
    local spec="$worktree/extract-single-node.toml"
    write_single_node_extract_spec "$spec"
    cargo run -p rs-refactor-kit --bin extract-module-crate -- \
        --spec "$spec" --apply --cargo-check "$worktree" \
        >"$worktree/extract-single-node.diff"
}

cd "$repo_root"

if [[ ! -f "$containerization_repo/docs/plans/2026-05-06-firkin-workspace-crate-split-spec.md" ]]; then
    printf 'missing Firkin split spec under %s\n' "$containerization_repo" >&2
    exit 1
fi

printf 'checking rs-refactor-kit...\n' >&2
cargo test -p rs-refactor-kit

printf 'validating substrate crate split in /tmp...\n' >&2
make_worktree substrate-split
substrate_worktree="$made_worktree"
run_substrate_split "$substrate_worktree"
if [[ "$keep_tmp" == "1" ]]; then
    printf 'substrate split cargo check clean; diff at %s\n' "$substrate_worktree/split-substrate.diff" >&2
else
    printf 'substrate split cargo check clean\n' >&2
fi

printf 'validating single-node module extraction in /tmp...\n' >&2
make_worktree single-node-extract
single_node_worktree="$made_worktree"
run_single_node_extract "$single_node_worktree"
if [[ "$keep_tmp" == "1" ]]; then
    printf 'single-node extraction cargo check clean; diff at %s\n' "$single_node_worktree/extract-single-node.diff" >&2
else
    printf 'single-node extraction cargo check clean\n' >&2
fi

printf 'firkin workspace refactor validation passed\n' >&2
