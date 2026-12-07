#!/bin/sh
# Upgrade and rollback probe for the aq-playbooks 7e1d8b9 integration
# (docs/implementation/playbook-runner-7e1d8b9.md).
#
# usage: run.sh OLD_ARCHIVE OUT_DIR
#   OLD_ARCHIVE  the c6c3f18 source archive (vendor/aq-playbooks-source-0.2.0.tar
#                of aq-server b541e2a8, or `git archive` of c6c3f18 with the
#                pin's archive list); its sha256 is checked.
#   OUT_DIR      receives one JSON document per phase.
# AQ_PLAYBOOK_TEST_DATABASE_URL must name an empty disposable database on
# 127.0.0.1:55432 (the probe refuses another port). Build output goes to
# $PROBE_WORK (default /tmp/aq-pb-upgrade-probe), never into the checkout.
set -eu
OLD_ARCHIVE=$1; OUT=$2
REPO=$(cd "$(dirname "$0")/../../.." && pwd)
HERE="$REPO/docs/evidence/playbook-runner-7e1d8b9"
WORK=${PROBE_WORK:-/tmp/aq-pb-upgrade-probe}
OLD_SHA=07e8720abd20c38ca85c4df00ca13721bb9650c7ba61e353e09652f4a6832297
echo "$OLD_SHA  $OLD_ARCHIVE" | sha256sum -c -
python3 "$REPO/scripts/check-playbook-source.py"
rm -rf "$WORK"; mkdir -p "$WORK/old-src" "$OUT"
tar -xf "$OLD_ARCHIVE" -C "$WORK/old-src"

# One scaffold per revision: this checkout's aq-playbook-host (unchanged by
# the integration) and the probe, with the playbooks crates of one revision.
scaffold() { # dir playbooks-tree
  D=$1
  mkdir -p "$D/crates" "$D/vendor" "$D/probe/src"
  cp -r "$REPO/crates/aq-playbook-host" "$D/crates/host"; rm -rf "$D/crates/host/tests"
  for c in "$REPO"/vendor/aq-host-catalog-*; do [ -d "$c" ] && ln -s "$c" "$D/vendor/"; done
  sed -i "s#\.\./\.\./vendor/aq-playbooks-[0-9a-f]*#$2#" "$D/crates/host/Cargo.toml"
  cp "$REPO/Cargo.lock" "$D/Cargo.lock"
  cp "$HERE/probe.rs" "$D/probe/src/main.rs"
  cat > "$D/Cargo.toml" <<TOML
[workspace]
members = ["crates/host", "probe"]
resolver = "2"
[workspace.package]
version = "0.1.0"
edition = "2024"
publish = false
[workspace.dependencies]
hex = "0.4"
nix = { version = "0.29", features = ["fs", "user"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
thiserror = "2"
tokio = { version = "1", features = ["full"] }
toml = "0.8"
tracing = "0.1"
uuid = { version = "1", features = ["v4", "serde"] }
tempfile = "3"
TOML
  cat > "$D/probe/Cargo.toml" <<TOML
[package]
name = "upgrade-probe"
version = "0.0.0"
edition = "2024"
publish = false
[dependencies]
aq-playbook-host = { path = "../crates/host" }
postgres = "0.19"
serde_json = "1"
tokio = { version = "1", features = ["full"] }
TOML
  CARGO_TARGET_DIR="$D/target" cargo build -q --offline -p upgrade-probe --manifest-path "$D/Cargo.toml"
}
scaffold "$WORK/old" "$WORK/old-src"
scaffold "$WORK/new" "$REPO/vendor/aq-playbooks-7e1d8b9"
grep -h 'aq-playbooks-runner' "$WORK/old/crates/host/Cargo.toml" "$WORK/new/crates/host/Cargo.toml"

i=1
for step in old:seed new:advance old:rollback new:reupgrade; do
  rev=${step%%:*}; phase=${step#*:}
  "$WORK/$rev/target/debug/upgrade-probe" "$phase" > "$OUT/$i-$phase.json"
  echo "passed: $phase ($rev)"
  i=$((i + 1))
done
