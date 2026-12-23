"""Inspect the Git runtime actually installed in a product image.

One offline probe runs inside the image as its own user: it reports the
embedded candidate and build attestation, executable identities, the PATH the
image selects, Git and Git LFS versions, the installed aq-git capabilities, and
a hook-disabled LFS clean/checkout round trip beside a plain Git round trip.
The judgement happens here, on the host, against independently computed
values, so the checks can be exercised with fixture observations and hashes
without Docker (scripts/test-git-image-checks.py).
"""
import base64
import hashlib
import json

GIT_RUNTIME = '/opt/aq-git-runtime'
GIT = GIT_RUNTIME + '/bin/git'
GIT_LFS = GIT_RUNTIME + '/bin/git-lfs'
AQ_GIT = '/usr/local/bin/aq-git'
ATTESTATION = '/usr/share/agent-q/aq-git-build.json'
CANDIDATE = '/usr/share/agent-q/git-candidate.json'
WORKER_PINS = '/usr/share/agent-q/worker-native-pins.json'
PLAIN = b'plain git smoke\n'
# The capability fields that make up the workspace source contract. Anything
# else aq-git reports (limits, labels) is not part of the pinned identity.
CONTRACT_GIT_KEYS = ('checkout_profile', 'checkpoint_author', 'direct_submodules',
                     'gitlink_protection', 'historical_child_retention')
LFS_FILTER = 'git-lfs clean -- %f'

# Runs under `sh -c` with no network. The first section reports the image as
# shipped (its own PATH); the round trip then uses the stripped node Git
# environment, an unreachable LFS endpoint and core.hooksPath=/dev/null, with a
# planted hook that must never run.
PROBE = r'''
emit() { printf '%s=%s\n' "$1" "$2"; }
b64() { if [ -r "$1" ]; then base64 -w0 < "$1"; else printf absent; fi; }
emit image_path "$PATH"
emit path_git "$(command -v git || true)"
emit path_git_lfs "$(command -v git-lfs || true)"
emit path_aq_git "$(command -v aq-git || true)"
emit usr_bin_git "$(readlink -f /usr/bin/git || true)"
emit usr_bin_git_lfs "$(readlink -f /usr/bin/git-lfs || true)"
emit candidate "$(b64 /usr/share/agent-q/git-candidate.json)"
emit attestation "$(b64 /usr/share/agent-q/aq-git-build.json)"
emit worker_pins "$(b64 /usr/share/agent-q/worker-native-pins.json)"
emit worker_candidate "$(b64 /usr/share/agent-q/worker-candidate.json)"
emit worker_native_sources "$(b64 /usr/share/agent-q/worker-native-sources.sha256)"
emit worker_version "$(/usr/local/bin/aq-worker --version 2>/dev/null || true)"
emit sha_aq_git "$(sha256sum /usr/local/bin/aq-git 2>/dev/null | cut -d ' ' -f 1)"
emit sha_git "$(sha256sum /opt/aq-git-runtime/bin/git 2>/dev/null | cut -d ' ' -f 1)"
emit sha_git_lfs "$(sha256sum /opt/aq-git-runtime/bin/git-lfs 2>/dev/null | cut -d ' ' -f 1)"
work=$(mktemp -d)
export PATH=/opt/aq-git-runtime/bin:/usr/bin:/bin LC_ALL=C HOME=/dev/null NETRC=/dev/null \
  GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0 \
  GIT_AUTHOR_NAME='AQ Smoke' GIT_AUTHOR_EMAIL=smoke@invalid GIT_COMMITTER_NAME='AQ Smoke' GIT_COMMITTER_EMAIL=smoke@invalid
G=/opt/aq-git-runtime/bin/git
emit git_version "$($G --version 2>/dev/null || true)"
emit capabilities "$(/usr/local/bin/aq-git --state-dir "$work/aq-git" --json --git-executable "$G" capabilities 2>/dev/null | base64 -w0)"
if [ ! -x /opt/aq-git-runtime/bin/git-lfs ]; then emit lfs_client missing; exit 0; fi
emit lfs_client present
emit lfs_version "$(/opt/aq-git-runtime/bin/git-lfs version 2>/dev/null || true)"
emit lfs_via_git "$($G lfs version 2>/dev/null || true)"
set -eu
g() { "$G" -c core.hooksPath=/dev/null -c credential.helper= -c protocol.allow=never -c commit.gpgSign=false \
  -c lfs.url=http://127.0.0.1:1/never-download -c lfs.locksverify=false "$@"; }
g init --quiet --initial-branch=main "$work/repo"
cd "$work/repo"
g lfs install --local --skip-repo >/dev/null
mkdir -p .git/hooks
printf '#!/bin/sh\ntouch "%s/hook-ran"\nexit 99\n' "$work" > .git/hooks/pre-commit
chmod 755 .git/hooks/pre-commit
printf '*.bin filter=lfs diff=lfs merge=lfs -text\n' > .gitattributes
seq 1 20000 > asset.bin
printf 'plain git smoke\n' > plain.txt
g add --all
g commit --quiet -m 'offline round trip'
emit filter_clean "$(g config --local --get filter.lfs.clean)"
emit pointer "$(g cat-file blob HEAD:asset.bin | base64 -w0)"
emit plain_blob "$(g cat-file blob HEAD:plain.txt | sha256sum | cut -d ' ' -f 1)"
rm asset.bin plain.txt
g checkout --quiet -- .
emit asset_checkout "$(sha256sum asset.bin | cut -d ' ' -f 1):$(wc -c < asset.bin)"
emit plain_checkout "$(sha256sum plain.txt | cut -d ' ' -f 1)"
emit hooks_installed "$(ls .git/hooks | grep -v -e '\.sample$' -e '^pre-commit$' | tr '\n' ' ')"
if [ -e "$work/hook-ran" ]; then emit hook_ran yes; else emit hook_ran no; fi
emit round_trip complete
'''


def probe_command(image):
    return ['docker', 'run', '--rm', '--network', 'none', '--cap-drop', 'ALL',
            '--security-opt', 'no-new-privileges', '--entrypoint', 'sh', image, '-c', PROBE]


def parse(output):
    observed = {}
    for line in output.splitlines():
        key, sep, value = line.partition('=')
        if sep and key.isidentifier():
            observed[key] = value
    return observed


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def payload():
    """The bytes `seq 1 20000` writes, computed independently of the image."""
    return ''.join(f'{i}\n' for i in range(1, 20001)).encode()


def lfs_pointer(data):
    return f'version https://git-lfs.github.com/spec/v1\noid sha256:{sha256(data)}\nsize {len(data)}\n'.encode()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def decoded_json(observed, key, what):
    value = observed.get(key, 'absent')
    require(value not in ('', 'absent'), f'{what} absent')
    try:
        return json.loads(base64.b64decode(value, validate=True))
    except ValueError:
        raise ValueError(f'{what} is not valid JSON') from None


def contract_from_capabilities(result):
    """Project `aq-git --json capabilities` onto the pinned source contract."""
    require(isinstance(result, dict), 'aq-git capabilities: not an object')
    git = result.get('git') if isinstance(result.get('git'), dict) else {}
    return {
        'version': result.get('version'),
        'protocol_version': result.get('protocol_version'),
        'artifact_format_version': result.get('artifact_format_version'),
        'state_format_version': result.get('state_format_version'),
        'operations': sorted(result.get('operations') or []),
        'git': {**{key: git.get(key) for key in CONTRACT_GIT_KEYS},
                'feature_profiles': sorted(git.get('feature_profiles') or []),
                'lfs': git.get('lfs')},
    }


def contract_differences(expected, actual):
    differences = {}
    for key in sorted(set(expected) | set(actual)):
        if key == 'operations':
            missing = sorted(set(expected[key]) - set(actual[key]))
            unexpected = sorted(set(actual[key]) - set(expected[key]))
            if missing or unexpected:
                differences[key] = {'missing': missing, 'unexpected': unexpected}
        elif key == 'git':
            for name in sorted(set(expected[key]) | set(actual[key])):
                if expected[key].get(name) != actual[key].get(name):
                    differences['git.' + name] = {'expected': expected[key].get(name), 'actual': actual[key].get(name)}
        elif expected.get(key) != actual.get(key):
            differences[key] = {'expected': expected.get(key), 'actual': actual.get(key)}
    return differences


def verify_capabilities(contract, reply):
    require(isinstance(reply, dict) and reply.get('ok') is True, 'aq-git capabilities refused')
    actual = contract_from_capabilities(reply.get('result'))
    differences = contract_differences(contract, actual)
    if differences:
        raise ValueError('unexpected aq-git capability: ' + json.dumps(differences, sort_keys=True))
    return actual


def verify_attestation(observed, candidate):
    attestation = decoded_json(observed, 'attestation', 'aq-git build attestation')
    for key in ('version', 'source_revision', 'archive_sha256', 'builder', 'target_triple'):
        require(attestation.get(key) == candidate[key], f'aq-git build attestation {key} differs from the candidate')
    require(attestation.get('build_command') == 'cargo build --locked --release -p aq-git-cli',
            'aq-git build attestation names another build')
    require(observed.get('sha_aq_git') == attestation.get('binary_sha256'),
            'wrong aq-git binary: installed executable differs from its build attestation')
    glibc = [int(part) for part in str(attestation.get('glibc_max_required', '99')).split('.')]
    require(glibc <= [int(part) for part in candidate['max_glibc'].split('.')],
            'aq-git executable requires a newer glibc than the runtime provides')
    return attestation


def verify_path(observed):
    expected = {'path_git': GIT, 'path_git_lfs': GIT_LFS, 'path_aq_git': AQ_GIT,
                'usr_bin_git': GIT, 'usr_bin_git_lfs': GIT_LFS}
    for key, path in expected.items():
        require(observed.get(key) == path, f'uncontrolled PATH: {key} resolves to {observed.get(key)!r}, not {path}')
    require(observed.get('image_path', '').split(':')[0] == GIT_RUNTIME + '/bin',
            'uncontrolled PATH: the pinned Git runtime is not selected first')


def verify_clients(observed, candidate):
    require(observed.get('git_version') == 'git version ' + candidate['git']['version'],
            'default Git executable differs from pinned runtime')
    require(observed.get('lfs_client') == 'present' and observed.get('sha_git_lfs'), 'missing Git LFS client')
    expected = 'git-lfs/' + candidate['git_lfs']['version']
    for key in ('lfs_version', 'lfs_via_git'):
        require(observed.get(key, '').split(' ')[0] == expected, f'Git LFS client {key} differs from {expected}')


def verify_round_trip(observed):
    data = payload()
    require(observed.get('round_trip') == 'complete', 'offline Git round trip did not complete')
    require(observed.get('hook_ran') == 'no', 'repository hook executed despite disabled hooks')
    require(observed.get('hooks_installed', '').strip() == '', 'Git LFS installed repository hooks')
    require(observed.get('filter_clean') == LFS_FILTER, 'Git LFS clean filter not installed')
    require(base64.b64decode(observed.get('pointer', '')) == lfs_pointer(data), 'LFS clean produced an unexpected pointer')
    require(observed.get('asset_checkout') == f'{sha256(data)}:{len(data)}', 'LFS checkout did not restore the asset')
    require(observed.get('plain_blob') == sha256(PLAIN) == observed.get('plain_checkout'), 'plain Git round trip failed')
    return {'asset_bytes': len(data), 'asset_sha256': sha256(data), 'plain_sha256': sha256(PLAIN),
            'hooks': 'disabled; planted pre-commit hook did not run', 'network': 'none'}


def verify_image_runtime(observed, candidate, *, worker_pin_check=None, worker_candidate=None,
                         worker_native_sources=None):
    """Return evidence for one image, or raise ValueError naming the first defect."""
    require(decoded_json(observed, 'candidate', 'embedded aq-git candidate') == candidate,
            'aq-git provenance differs from immutable candidate')
    attestation = verify_attestation(observed, candidate)
    verify_clients(observed, candidate)
    verify_path(observed)
    contract = verify_capabilities(candidate['contract'],
                                   decoded_json(observed, 'capabilities', 'aq-git capabilities'))
    evidence = {'attestation': attestation, 'contract': contract,
                'binary_sha256': {AQ_GIT: observed['sha_aq_git'], GIT: observed.get('sha_git'),
                                  GIT_LFS: observed['sha_git_lfs']},
                'versions': {key: observed[key] for key in ('git_version', 'lfs_version', 'lfs_via_git')},
                'path': observed['image_path'], 'round_trip': verify_round_trip(observed)}
    if worker_pin_check:
        pins = decoded_json(observed, 'worker_pins', 'packaged worker aq-git source pin')
        worker_pin_check(pins)
        evidence['worker_pin'] = 'packaged worker names the central aq-git source and Git/Git LFS runtime'
    if worker_candidate is not None:
        require(decoded_json(observed, 'worker_candidate', 'embedded worker candidate') == worker_candidate,
                'packaged worker candidate differs from selected revision')
        expected = f"aq-worker {worker_candidate['version']}+{worker_candidate['source_revision']}"
        require(observed.get('worker_version') == expected, 'worker executable version differs from selected revision')
        require(observed.get('worker_native_sources') == base64.b64encode(worker_native_sources).decode(),
                'packaged native source evidence differs from selected revision')
        evidence['worker'] = {'version': expected, 'candidate': worker_candidate,
                              'native_sources_sha256': sha256(worker_native_sources)}
    return evidence
