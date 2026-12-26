#!/usr/bin/env bash
# Qualification against the aq-git input selected by the protected worker.
set -euo pipefail

scratch=$(mktemp -d /tmp/aq-child-custody.XXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
revision=1b13a48ca41847a02314bad6d500d61cda753e0d
git_executable=$(command -v git)
git init --quiet --bare "$scratch/git"
git --git-dir="$scratch/git" fetch --quiet --depth=1 https://github.com/aq-platform/aq-git "$revision"
git --git-dir="$scratch/git" archive --format=tar.gz --output="$scratch/source.tar.gz" "$revision"
printf '%s  %s\n' 13ea6cd9707e80462bf831211da9fb2eb3ec4de94ed263905996fe70c5122857 "$scratch/source.tar.gz" | sha256sum --check
mkdir "$scratch/source" "$scratch/runtime"
tar --no-same-owner -xzf "$scratch/source.tar.gz" -C "$scratch/source"
cargo build --locked --release -p aq-git-cli --manifest-path "$scratch/source/Cargo.toml" \
    --target-dir "$scratch/git-target"

curl --fail --silent --show-error --location \
    https://github.com/git-lfs/git-lfs/releases/download/v3.8.1/git-lfs-linux-amd64-v3.8.1.tar.gz \
    --output "$scratch/lfs.tar.gz"
printf '%s  %s\n' e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75 "$scratch/lfs.tar.gz" | sha256sum --check
tar --no-same-owner -xzf "$scratch/lfs.tar.gz" -C "$scratch" git-lfs-3.8.1/git-lfs
ln -s "$git_executable" "$scratch/runtime/git"
ln -s "$scratch/git-lfs-3.8.1/git-lfs" "$scratch/runtime/git-lfs"
export AQ_TEST_GIT_EXECUTABLE="$scratch/runtime/git"
export AQ_TEST_GIT_CANDIDATE="$scratch/git-target/release/aq-git"
export AQ_TEST_GIT_CANDIDATE_SHA256
AQ_TEST_GIT_CANDIDATE_SHA256=$(sha256sum "$AQ_TEST_GIT_CANDIDATE" | cut -d' ' -f1)

# Explicitly selected real-peer cases; a run that selects none fails.
python3 scripts/ci-feature-run.py cargo nextest run --locked --profile ci -p aq-server \
    --features project_environments --test it_native --test it_profiled --run-ignored only \
    --no-tests=fail --success-output immediate \
    -E 'test(/::mapped_child_bundle_survives_offline_parent_and_rechecks_read_share$/)
     | test(/::parent_restore_requires_exact_child_receipt_and_asset_after_restart$/)
     | test(/::sibling_bundle_http_hydrates_hidden_commit_and_refuses_revoked_source$/)
     | test(/::authorized_pin_update_is_published_only_through_the_real_aq_git_candidate$/)'

# M10 joined server-owner delivery: child squash, Graph completion, one pin,
# parent settlement, and replay after restart. Zero selected tests is an error.
python3 scripts/ci-feature-run.py cargo nextest run --locked --profile ci -p aq-server \
    --features project_environments --test it_native --run-ignored only --no-tests=fail \
    --success-output immediate \
    -E 'test(/^native_initial_grant::published::actual_git::pin_candidate::child_delivery_and_graph_completion_unblock_one_parent_and_settle_once$/)'

# M10: C has different LFS bytes from A. Both child dependency receipts must
# survive upstream loss and central restart, including share/object repair.
# Keep this selection separate so a missing registration cannot pass silently.
python3 scripts/ci-feature-run.py cargo nextest run --locked --profile ci -p aq-server \
    --features project_environments --test it_native --run-ignored only --no-tests=fail \
    --success-output immediate \
    -E 'test(/^native_initial_grant::published::actual_git::pin_candidate::delivered_mixed_child_restores_a_and_c_offline_under_independent_custody$/)
     | test(/^native_initial_grant::published::actual_git::pin_candidate::six_children_keep_other_pins_while_delivered_mixed_child_restores_a_and_c_offline$/)'

# Git LFS L9a: the tracked asset read and backup retention through the real
# service. Its own invocation fails when the filter selects no test.
python3 scripts/ci-feature-run.py cargo nextest run --locked --profile ci -p aq-server \
    --features project_environments --test it_native --run-ignored only --no-tests=fail \
    -E 'test(/^native_initial_grant::published::actual_git::lfs_assets::lfs_asset_reaches_node_exactly_offline_and_refuses_wrong_scope$/)
     | test(/^native_initial_grant::published::actual_git::lfs_assets::lfs_backups_keep_exact_bytes_until_the_final_reference_across_restart$/)'

# Git LFS L9b: a checkpoint range with a reverted intermediate revision is
# staged, verified by aq-git's candidate exchange, pushed under its scope and
# restored offline. Its own invocation fails when the filter selects no test.
python3 scripts/ci-feature-run.py cargo nextest run --locked --profile ci -p aq-server \
    --features project_environments --test it_native --run-ignored only --no-tests=fail \
    -E 'test(/^native_initial_grant::published::actual_git::lfs_assets::checkpoint::lfs_checkpoint_range_is_staged_verified_pushed_and_restored_offline$/)'

# Git LFS L9d: a cold central store fetches the tracked bytes from a loopback
# HTTPS Git LFS remote before the first export, then serves them offline.
# The remote is aq-git's own qualification fixture from the pinned source.
export AQ_TEST_GIT_HTTPS_FIXTURE="$scratch/source/crates/aq-git-core/tests/support/https_server.py"
python3 scripts/ci-feature-run.py cargo nextest run --locked --profile ci -p aq-server \
    --features project_environments --test it_native --run-ignored only --no-tests=fail \
    -E 'test(/^native_initial_grant::published::actual_git::lfs_cold_start::lfs_cold_start_fetches_before_first_export_and_serves_offline$/)'

# Git LFS L10: first branch publication, denied upstream upload, reverted
# intermediate bytes, lost successful reply and restart, then a fresh PR-head
# checkout through the official Git LFS filter. Never count a fake peer here.
python3 scripts/ci-feature-run.py cargo nextest run --locked --profile ci -p aq-server \
    --features project_environments --test it_native --run-ignored only --no-tests=fail \
    -E 'test(/^native_initial_grant::published::actual_git::lfs_cold_start::lfs_first_branch_publication_uploads_reverted_history_before_ref_and_recovers_lost_reply$/)'

# Git workspaces X5r: a classified return prepared with the operations the
# pinned service registers, for an ordinary, an asset-only, a direct-child and
# a combined main, and a conflict. Its own invocation fails when the filter selects no test.
python3 scripts/ci-feature-run.py cargo nextest run --locked --profile ci -p aq-server \
    --features project_environments --test it_native --run-ignored only --no-tests=fail \
    -E 'test(/^native_initial_grant::published::actual_git::returned_checkouts::returned_ordinary_branch_merges_latest_main_on_its_granted_task_ref$/)
     | test(/^native_initial_grant::published::actual_git::returned_checkouts::returned_branch_takes_mains_new_lfs_rule_and_asset_pointer$/)
     | test(/^native_initial_grant::published::actual_git::returned_checkouts::returned_branch_takes_mains_new_direct_child_pin$/)
     | test(/^native_initial_grant::published::actual_git::returned_checkouts::returned_branch_takes_mains_new_asset_and_direct_child_together$/)
     | test(/^native_initial_grant::published::actual_git::returned_checkouts::conflicting_return_moves_nothing_and_an_old_peer_command_is_refused$/)'

# M10's fixtures come only from it_native. When the changed domains skip that
# binary there is nothing to replay; otherwise --require-all stays strict.
if ! python3 scripts/ci-feature-run.py --selects it_native; then
    echo "Skipped child bundle replay: it_native fixture runs are outside changed integration domains."
    exit 0
fi

# M10: export authenticated one/six-child bundles after upstream loss and a
# service restart. The mixed child is read under its independent LFS grant.
# Keep portable inputs when CI supplies a directory; otherwise teardown owns them.
export AQ_TEST_CHILD_REPLAY_ROOT="${AQ_TEST_CHILD_REPLAY_ROOT:-$scratch/child-replay}"
python3 scripts/ci-feature-run.py cargo nextest run --locked --profile ci -p aq-server \
    --features project_environments --test it_native --run-ignored only --no-tests=fail \
    --success-output immediate \
    -E 'test(/^native_initial_grant::published::actual_git::child_replay::one_private_child_exports_exact_offline_replay$/)
     | test(/^native_initial_grant::published::actual_git::child_replay::six_private_children_export_exact_offline_replay$/)'

# A real Docker mount/export replay, not a run-native or settlement claim.
# The same command and retained fixtures work against Docker Desktop.
docker pull ubuntu@sha256:008173c23f95b170204355c12626cb5a965d779a7e1283b09e9cffbb1bf33ca3
python3 scripts/child_pin_replay.py --fixture-root "$AQ_TEST_CHILD_REPLAY_ROOT" \
    --evidence-dir "${AQ_TEST_CHILD_REPLAY_EVIDENCE:-$scratch/child-replay-evidence}" \
    --case pins-1 --case pins-6 --require-all
