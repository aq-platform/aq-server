#!/usr/bin/env python3
"""Run aq-server's merge-checkpoint regressions against its verified worker pin.

Only test source is added to a temporary extraction; worker production source
and its lockfile stay byte-identical to the selected archive. Build output and
Cargo downloads live under /tmp. Pass --checks for worker fmt and strict Clippy.
"""
import argparse
import importlib.util
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('worker_candidate', ROOT / 'scripts/check-worker-candidate.py')
CHECK = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECK)
REGRESSIONS = (
    'clean_merge_checkpoint_includes_migrations_and_both_parents',
    'effect_unknown_merge_rereads_task_ref_and_retries_without_duplicate_commit',
    'effect_unknown_merge_rereads_task_ref_before_retry_when_commit_did_not_land',
)
DIAGNOSTICS = 'tests::checkpoint::a_commit_request_is_refused_without_a_node_or_with_a_bad_message'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--checks', action='store_true')
    args = parser.parse_args()
    candidate = CHECK.candidate(official=True)
    print(f'worker checkpoint tests: {candidate["source_revision"]}', flush=True)
    env = os.environ.copy()
    env.setdefault('CARGO_HOME', '/tmp/aq-cargo')
    # The extraction is outside the checkout, where rustup cannot find its pin.
    toolchain = tomllib.loads((ROOT / 'rust-toolchain.toml').read_text())['toolchain']['channel']
    env.setdefault('RUSTUP_TOOLCHAIN', toolchain)
    with tempfile.TemporaryDirectory(prefix='aq-server-worker-checkpoint-') as directory:
        source = Path(directory)
        env.setdefault('CARGO_TARGET_DIR', str(source / 'target'))
        with tarfile.open(ROOT / 'vendor' / candidate['archive']) as archive:
            # candidate() checks every member, including paths and links.
            safe = {'filter': 'data'} if hasattr(tarfile, 'data_filter') else {}
            archive.extractall(source, **safe)
        tests = source / 'crates/aq-agent-channel/src/tests/checkpoint.rs'
        fixture = (ROOT / 'scripts/fixtures/worker-merge-checkpoint.rs').read_text()
        with tests.open('a') as output:
            output.write('\nmod aq_server {\nuse super::*;\n' + fixture + '\n}\n')
        subprocess.run(['rustfmt', '--edition', '2024', str(tests)], env=env, check=True)

        def cargo(*arguments, capture=False):
            command = ['cargo', *arguments]
            print('+ ' + ' '.join(command), flush=True)
            return subprocess.run(command, cwd=source, env=env, check=True,
                                  text=True, stdout=subprocess.PIPE if capture else None)

        # Cargo exits successfully for an empty filter. Require discovery first.
        listing = cargo('test', '--locked', '-p', 'aq-agent-channel', '--lib',
                        '--features', 'environment-try', '--', '--list', capture=True).stdout
        names = {line.removesuffix(': test') for line in listing.splitlines() if line.endswith(': test')}
        required = {f'tests::checkpoint::aq_server::{name}' for name in REGRESSIONS} | {DIAGNOSTICS}
        if missing := required - names:
            raise RuntimeError(f'worker checkpoint tests were not discovered: {sorted(missing)}')
        cargo('test', '--locked', '-p', 'aq-agent-channel', '--lib', '--features', 'environment-try')
        cargo('test', '--locked', '-p', 'aq-agent-channel', '--lib')
        cargo('test', '--locked', '-p', 'aq-node-git', '--lib', '--features', 'environment-try')
        if args.checks:
            cargo('fmt', '--all', '--check')
            cargo('clippy', '--locked', '-p', 'aq-agent-channel', '-p', 'aq-node-git',
                  '--all-targets', '--features', 'environment-try', '--', '-D', 'warnings')
            cargo('clippy', '--locked', '-p', 'aq-agent-channel', '-p', 'aq-node-git',
                  '--all-targets', '--', '-D', 'warnings')
            cargo('clippy', '--locked', '-p', 'aq-worker', '--lib',
                  '--features', 'project_environments', '--', '-D', 'warnings')


if __name__ == '__main__':
    main()
