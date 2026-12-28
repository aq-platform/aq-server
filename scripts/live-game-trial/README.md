# Single-ticket Windows game trial

This ignored test uses a real Claude Code login and invokes Windows applications.
Run only in an authorized disposable environment. The test uses the native offer
suite's Graph task peer, local development owner authentication and a file-backed
PR adapter. The server's scheduler, policy, slot, HTTP, terminal, result, media
and delivery code, PostgreSQL, aq-git, worker, tmux, sandbox and Godot are real.
The task comes from the Graph fixture. The scheduler allocates the attempt.
The fixture creates no live AQ tasks and needs no GitHub account.

## Prerequisites

* Set `S` and `W` to absolute paths of the server and worker worktrees. Use a
  separate target directory in each. Select a disposable PostgreSQL database
  with a loopback **127.0.0.1** URL in `DATABASE_URL` and a role allowed to
  create test databases. Never point the test at a shared instance.
* Pin and verify the test Git and aq-git executables using the server native
  suite's `AQ_TEST_GIT_EXECUTABLE` and `AQ_TEST_GIT_CANDIDATE` variables and
  SHA-256 companions. Qualification used aq-git 0.2.0 at
  `1b13a48ca41847a02314bad6d500d61cda753e0d`.
* The worker's private `target/qual` contains the built session host as
  `host`, the result client as `agent`, the installed catalog bundle at
  `bundles/claude-2.1.357`, and the path of a disposable rootless Podman
  prefix in `podroot`. Its service must own `run/aq-sandbox/podman.sock`
  under that prefix and have the exact local template pinned by `gen.py`.
* Run from WSL with working Windows interop. Use the private desktop
  Windows helper and a dedicated stage. The private `target/qual/config.json`
  contains absolute WSL paths `helper`, `godot`, `stage`, plus
  `godot_version`, `godot_sha256` and `helper_sha256`. Verify these and
  complete the independent desktop, Job Object and image checks first.
  Launching this test attests to those prerequisites. The fixture binds them
  to the actual registered boot for this one project and expires the policy.
  It does not enroll a production machine or change a live binding.

## Run

Build the worker first. Optimizing hashing keeps verification of large
binaries inside the original offer window on this workstation.

```sh
export S W
cd "$W"
cargo build --locked -p aq-worker --all-features --bin aq-worker \
  --config 'profile.dev.package.sha2.opt-level=3' \
  --config 'profile.dev.package.digest.opt-level=3'
cd "$S"
umask 077
export AQ4_ROOT=$(mktemp -d /tmp/aq4.XXXXXX)
```

Use an approved private login material provider to place a current, single-line
Claude subscription access token in `$AQ4_ROOT/material` with mode 0600. Do
not pass the token on the command line. Arrange to unlink that file on exit.
Keep this entire directory private. It contains ephemeral node state.

```sh
cargo test --locked -p aq-server --features project_environments,provider_records \
  --test it_native -- enrolled_live_game --ignored --nocapture >"$AQ4_ROOT/out" 2>&1
python3 -B scripts/live-game-trial/collect.py "$AQ4_ROOT"
cd "$W"
export PLAY_GATE_REPLAY="$AQ4_ROOT/fresh"
export PLAY_GATE_SNAPSHOT=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["snapshot"])' "$AQ4_ROOT/proof/proof.json")
PLAY_WINDOWS_CONFIG="$W/target/qual/config.json" \
  python3 -B crates/aq-worker/play/smoke.py target/debug/aq-worker
```

The harness uses `aq-worker run-native --local-play-trial` with the
development loopback server. This test-only entry point runs one service slot
through the regular worker admission loop. It reports the verified installed
bundle over machine control. It does not exercise daemon startup or upgrades.

## Verify

Inspect the three images in `proof` in order. Compare the two six-digit
markers with the assistant readings. The game generates the numbers when it
runs. The collector checks actual PNG bytes in the model tool responses
against hashes from the Windows stage, clip frames, failed and passing states,
delta counts, grant identity, final snapshot and media. Check that the fresh
replay prints the same snapshot. A replay of the three-file fixture is not a
performance benchmark for a large game.

The result must be held for missing delivery evidence under the PR policy.
The trial uses the supported, separate server delivery commands on an
explicitly seeded task ref, checks repeated requests and opens a local PR.
It verifies the PR head equals the retained commit and only gate.gd changed.
Main must remain at the original base. The PR adapter records the request in
the disposable repository. It does not complete settlement, run CI or merge.
The result media binding carries the admitted base. The validation snapshot
and fresh replay link the edited bytes to the candidate.

Keep reviewed, compact receipts separately. Do not publish the trial directory,
native state, terminal output, auth material, private transcripts or Git bundles.
Stop only the disposable services after collecting evidence. On failure,
preserve any unresolved workspace and establish writer quiescence before cleanup.
