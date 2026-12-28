#!/usr/bin/env python3
"""Verify the pinned aq-git, Git and Git LFS inputs; never consult a sibling checkout.

vendor/git-candidate.json names exact protected inputs: the aq-git source
revision and the SHA-256 of `git archive --format=tar.gz REVISION`, the vendored
Git source release, and the official Git LFS release. The aq-git executable is
not pinned in advance: every consumer image builds it from the verified source
with the pinned Bookworm Rust builder and records its own build attestation
(binary SHA-256, source and builder identities). Image checks compare each
installed executable with the attestation of the image that carries it.

The build stages in scripts/Dockerfile.aq-git, Dockerfile and Dockerfile.worker
are generated from the manifest (scripts/refresh-runtime-inputs.py stages).
The pinned worker source must name the same aq-git source and Git/Git LFS
runtime in packaging/native-runtime/pins.json: a stale worker pin fails here
even when the central inputs are current.
"""
import argparse
import hashlib
import io
import gzip
import json
import os
from pathlib import Path
import re
import sys
import tarfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
CANDIDATE_FORMAT = 2
CANONICAL = 'scripts/Dockerfile.aq-git'
CONSUMERS = ('Dockerfile', 'Dockerfile.worker')
BEGIN = '# BEGIN PINNED AQ-GIT BUILD STAGES\n'
END = '# END PINNED AQ-GIT BUILD STAGES\n'
WORKER_PINS = 'packaging/native-runtime/pins.json'
WORKER_AQ_GIT = 'aq-git-source.tar.gz'
ATTESTATION = '/usr/share/agent-q/aq-git-build.json'
GIT_RUNTIME = '/opt/aq-git-runtime'
# Every consumer runtime installs exactly this closure, in this order.
RUNTIME_INSTALL = f'''COPY --from=aq-git-build /out/aq-git /usr/local/bin/aq-git
COPY --from=aq-git-build /out/aq-git-build.json {ATTESTATION}
COPY --from=git-build {GIT_RUNTIME} {GIT_RUNTIME}
RUN ln -s {GIT_RUNTIME}/bin/git /usr/bin/git && ln -s {GIT_RUNTIME}/bin/git-lfs /usr/bin/git-lfs
COPY vendor/git-candidate.json /usr/share/agent-q/git-candidate.json
ENV PATH="{GIT_RUNTIME}/bin:${{PATH}}"
'''
HEX64 = re.compile('[0-9a-f]{64}')
REVISION = re.compile('[0-9a-f]{40}')
IMAGE = re.compile(r'[a-z0-9][a-z0-9./:_-]*@sha256:[0-9a-f]{64}')
VERSION = re.compile(r'[0-9]+\.[0-9]+\.[0-9]+')
SAFE = re.compile(r'[A-Za-z0-9._/:@+=-]+')


def verify_match(actual, expected, message):
    if actual != expected:
        raise ValueError(message)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def https(url):
    return isinstance(url, str) and url.startswith('https://') and SAFE.fullmatch(url) is not None


def validate_manifest(m):
    """Refuse a candidate whose identities are not exact, immutable and safe to render."""
    require(m.get('candidate_format') == CANDIDATE_FORMAT, 'unsupported aq-git candidate format')
    require(m.get('component') == 'aq-git', 'candidate is not aq-git')
    require(REVISION.fullmatch(str(m.get('source_revision'))), 'full revision required')
    require(VERSION.fullmatch(str(m.get('version'))), 'aq-git version must be X.Y.Z')
    require(https(m.get('repository')), 'aq-git repository must be an HTTPS URL')
    require(SAFE.fullmatch(str(m.get('protected_ref'))), 'protected branch required')
    require(HEX64.fullmatch(str(m.get('archive_sha256'))), 'aq-git archive SHA-256 required')
    require(HEX64.fullmatch(str(m.get('cargo_lock_sha256'))), 'aq-git Cargo.lock SHA-256 required')
    require(str(m.get('archiver', '')).startswith('git version '), 'archive producer required')
    for key in ('builder', 'runtime'):
        require(IMAGE.fullmatch(str(m.get(key))), f'{key} must be a digest-pinned image')
    require(re.fullmatch('[0-9]+\\.[0-9]+', str(m.get('max_glibc'))), 'runtime glibc bound required')
    require(m.get('attestation') == ATTESTATION, 'aq-git attestation path differs')
    git, lfs = m.get('git', {}), m.get('git_lfs', {})
    require(VERSION.fullmatch(str(git.get('version'))) and HEX64.fullmatch(str(git.get('sha256'))),
            'Git runtime pin incomplete')
    require(SAFE.fullmatch(str(git.get('archive'))) and '..' not in Path(git['archive']).parts,
            'unsafe retained input path')
    require(VERSION.fullmatch(str(lfs.get('version'))) and HEX64.fullmatch(str(lfs.get('sha256'))),
            'Git LFS pin incomplete')
    require(https(lfs.get('url')) and SAFE.fullmatch(str(lfs.get('archive_member'))), 'Git LFS release identity incomplete')
    validate_contract(m.get('contract'), m)
    return m


def validate_contract(contract, m):
    require(isinstance(contract, dict), 'aq-git capability contract required')
    require(contract.get('version') == m['version'] and contract.get('protocol_version') == m.get('protocol_version'),
            'capability contract disagrees with the candidate version')
    require(isinstance(contract.get('operations'), list) and contract['operations'], 'capability operations required')
    git = contract.get('git')
    require(isinstance(git, dict) and isinstance(git.get('lfs'), dict) and isinstance(git.get('feature_profiles'), list),
            'capability contract lacks the Git source contract')


def load(root=None):
    root = root or ROOT
    return validate_manifest(json.loads((root / 'vendor/git-candidate.json').read_text()))


def retained_path(root, name):
    vendor = root / 'vendor'
    path = vendor / name
    if Path(name).is_absolute() or '..' in Path(name).parts or not path.resolve().is_relative_to(vendor.resolve()):
        raise ValueError('unsafe retained input path')
    return path


def render_builders(m):
    """The generated builder stages every consumer embeds between the markers."""
    git, lfs, rev = m['git'], m['git_lfs'], m['source_revision']
    flags = f"prefix={GIT_RUNTIME} RUNTIME_PREFIX=YesPlease NO_TCLTK=YesPlease NO_GETTEXT=YesPlease"
    build = 'cargo build --locked --release -p aq-git-cli'
    fields = ('{"schema_version":1,"component":"aq-git","version":"%s","source_revision":"%s",'
              '"archive_sha256":"%s","builder":"%s","build_command":"%s","rustc":"%s","target_triple":"%s",'
              '"binary_sha256":"%s","binary_bytes":%s,"glibc_max_required":"%s"}\\n')
    return f'''# Generated from vendor/git-candidate.json by scripts/refresh-runtime-inputs.py; do not edit.
# Git {git['version']} and official Git LFS {lfs['version']}, then aq-git {m['version']} built from the
# verified protected source {rev[:12]} with the pinned Bookworm builder.
FROM {m['builder']} AS git-build
RUN apt-get update && apt-get install -y --no-install-recommends libssl-dev libcurl4-openssl-dev libexpat1-dev gettext zlib1g-dev && rm -rf /var/lib/apt/lists/*
COPY vendor/{git['archive']} /tmp/git.tar.xz
RUN echo '{git['sha256']}  /tmp/git.tar.xz' | sha256sum -c - && mkdir /git && tar -xf /tmp/git.tar.xz -C /git --strip-components=1
WORKDIR /git
RUN make -j4 {flags} all && make {flags} install
RUN curl -fsSL --proto '=https' --tlsv1.2 -o /tmp/git-lfs.tar.gz '{lfs['url']}' \\
    && echo '{lfs['sha256']}  /tmp/git-lfs.tar.gz' | sha256sum -c - \\
    && mkdir /git-lfs && tar --no-same-owner -xzf /tmp/git-lfs.tar.gz -C /git-lfs '{lfs['archive_member']}' \\
    && install -m 0755 '/git-lfs/{lfs['archive_member']}' {GIT_RUNTIME}/bin/git-lfs \\
    && rm -rf /git-lfs /tmp/git-lfs.tar.gz \\
    && test "$({GIT_RUNTIME}/bin/git-lfs version | cut -d ' ' -f 1)" = 'git-lfs/{lfs['version']}'
FROM git-build AS aq-git-build
WORKDIR /src
RUN git={GIT_RUNTIME}/bin/git && $git init --quiet --bare /tmp/aq-git.git \\
    && $git -C /tmp/aq-git.git -c protocol.allow=never -c protocol.https.allow=always -c credential.helper= fetch --quiet --depth=1 --no-tags '{m['repository']}' {rev} \\
    && $git -C /tmp/aq-git.git archive --format=tar.gz {rev} > /tmp/source.tar.gz \\
    && echo '{m['archive_sha256']}  /tmp/source.tar.gz' | sha256sum -c - \\
    && test "$(gzip -dc /tmp/source.tar.gz | $git get-tar-commit-id)" = '{rev}' \\
    && tar -xzf /tmp/source.tar.gz -C /src && rm -rf /tmp/aq-git.git /tmp/source.tar.gz \\
    && echo '{m['cargo_lock_sha256']}  Cargo.lock' | sha256sum -c -
RUN --mount=type=cache,id=aq-git-cargo-registry,target=/usr/local/cargo/registry \\
    {build} \\
    && mkdir /out && install -m 0755 target/release/aq-git /out/aq-git \\
    && host=$(rustc -vV | sed -n 's/^host: //p') && test "$host" = '{m['target_triple']}' \\
    && glibc=$(objdump -T /out/aq-git | grep -o 'GLIBC_[0-9.]*' | sed 's/^GLIBC_//' | sort -uV | tail -n 1) \\
    && test "$(printf '%s\\n' "$glibc" '{m['max_glibc']}' | sort -V | tail -n 1)" = '{m['max_glibc']}' \\
    && printf '{fields}' '{m['version']}' '{rev}' '{m['archive_sha256']}' '{m['builder']}' '{build}' "$(rustc --version)" "$host" "$(sha256sum /out/aq-git | cut -d ' ' -f 1)" "$(stat -c %s /out/aq-git)" "$glibc" > /out/aq-git-build.json
'''


def render_canonical(m):
    return f'''# Verified aq-git executable and pinned Git/Git LFS runtime for all consumer images.
{render_builders(m)}FROM {m['runtime']}
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libcurl4 libexpat1 libssl3 zlib1g && rm -rf /var/lib/apt/lists/*
{RUNTIME_INSTALL}ENTRYPOINT ["/usr/local/bin/aq-git"]
'''


def embedded_block(content, name):
    if content.count(BEGIN) != 1 or content.count(END) != 1:
        raise ValueError(f'{name}: exactly one pinned aq-git block required')
    return content.split(BEGIN, 1)[1].split(END, 1)[0]


def verify_build_stages(m, root=None):
    """Require the canonical recipe and every consumer to embed the generated stages."""
    root = root or ROOT
    verify_match((root / CANONICAL).read_text(), render_canonical(m),
                 f'{CANONICAL} drifted from vendor/git-candidate.json; run scripts/refresh-runtime-inputs.py stages')
    expected = render_builders(m)
    for name in CONSUMERS:
        content = (root / name).read_text()
        verify_match(embedded_block(content, name), expected,
                     f'{name}: pinned aq-git builders drifted from {CANONICAL}')
        require(content.count(RUNTIME_INSTALL) == 1,
                f'{name}: runtime must install the attested aq-git and the pinned Git/Git LFS closure once')


def verify_git_release(m, root=None):
    root = root or ROOT
    path = retained_path(root, m['git']['archive'])
    verify_match(digest(path.read_bytes()), m['git']['sha256'], 'Git runtime source digest mismatch')


def verify_source_archive(m, archive):
    """Check fetched aq-git source bytes: digest, embedded commit, version and lockfile."""
    verify_match(digest(archive), m['archive_sha256'], 'aq-git source digest mismatch')
    with tarfile.open(fileobj=io.BytesIO(gzip.decompress(archive))) as tar:
        verify_match(tar.pax_headers.get('comment'), m['source_revision'], 'source archive commit identity mismatch')
        for member in tar.getmembers():
            path = Path(member.name)
            if path.is_absolute() or '..' in path.parts or not (member.isfile() or member.isdir() or member.issym()):
                raise ValueError('unsafe source archive member')
        workspace = tomllib.loads(tar.extractfile('Cargo.toml').read().decode())
        verify_match(workspace['workspace']['package']['version'], m['version'], 'source version mismatch')
        verify_match(digest(tar.extractfile('Cargo.lock').read()), m['cargo_lock_sha256'], 'source lockfile mismatch')


def verify_git_lfs_archive(m, archive):
    lfs = m['git_lfs']
    verify_match(digest(archive), lfs['sha256'], 'Git LFS release digest mismatch')
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:gz') as tar:
        try:
            member = tar.getmember(lfs['archive_member'])
        except KeyError:
            raise ValueError('Git LFS release lacks the pinned client') from None
        require(member.isfile() and member.mode & 0o111, 'Git LFS release client is not an executable file')


def worker_pins(root=None):
    """Read the aq-git pin the verified worker source declares for its own runtime."""
    root = root or ROOT
    worker = json.loads((root / 'vendor/worker-candidate.json').read_text())
    archive = (root / 'vendor/aq-worker-source.tar.gz').read_bytes()
    verify_match(digest(archive), worker['archive_sha256'], 'worker source archive digest mismatch')
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:gz') as tar:
        try:
            pins = json.loads(tar.extractfile(WORKER_PINS).read())
        except KeyError:
            raise ValueError(f'stale worker source pin: worker {worker["source_revision"]} has no {WORKER_PINS}') from None
    return worker, pins


def worker_pin_disagreements(m, pins):
    inputs = pins.get('inputs', {}) if isinstance(pins, dict) else {}
    aq_git = inputs.get(WORKER_AQ_GIT, {})
    git = next((v for k, v in inputs.items() if k.startswith('git-') and not k.startswith('git-lfs')), {})
    lfs = next((v for k, v in inputs.items() if k.startswith('git-lfs')), {})
    expected = {
        'aq-git source_revision': (aq_git.get('source_revision'), m['source_revision']),
        'aq-git archive sha256': (aq_git.get('sha256'), m['archive_sha256']),
        'aq-git version': (aq_git.get('version'), m['version']),
        'Git version': (git.get('version'), m['git']['version']),
        'Git sha256': (git.get('sha256'), m['git']['sha256']),
        'Git LFS version': (lfs.get('version'), m['git_lfs']['version']),
        'Git LFS sha256': (lfs.get('sha256'), m['git_lfs']['sha256']),
        'Git LFS client': (lfs.get('archive_member'), m['git_lfs']['archive_member']),
        'builder': (pins.get('builder') if isinstance(pins, dict) else None, m['builder']),
    }
    return {key: {'worker': actual, 'central': central}
            for key, (actual, central) in expected.items() if actual != central}


def verify_worker_pin(m, pins, worker_revision='packaged worker'):
    differences = worker_pin_disagreements(m, pins)
    if differences:
        raise ValueError(f'stale worker source pin: {worker_revision} disagrees with the central aq-git candidate: '
                         + json.dumps(differences, sort_keys=True))


def candidate(official=False, root=None):
    if official and any(os.environ.get(k) for k in ('AQ_GIT_BIN', 'AQ_GIT_SOURCE_DIR')):
        raise ValueError('official builds reject local aq-git overrides')
    root = root or ROOT
    m = load(root)
    verify_git_release(m, root)
    worker, pins = worker_pins(root)
    verify_worker_pin(m, pins, worker['source_revision'])
    if official:
        verify_build_stages(m, root)
    return m


def verify_fetched(m, git='git'):
    """Repeat the trusted-context fetch and require byte-identical pinned inputs."""
    import runtime_inputs
    runtime_inputs.require_archiver(m['archiver'], git)
    verify_source_archive(m, runtime_inputs.fetch_git_archive(
        m['repository'], m['source_revision'], git=git, protected_ref=m['protected_ref']))
    verify_git_lfs_archive(m, runtime_inputs.download(m['git_lfs']['url']))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--official', action='store_true')
    parser.add_argument('--fetch', action='store_true',
                        help='also refetch the aq-git source and Git LFS release and compare their bytes')
    parser.add_argument('--git', default='git', help='Git that reproduces the pinned archive (see "archiver")')
    args = parser.parse_args()
    try:
        value = candidate(args.official)
        if args.fetch:
            sys.path.insert(0, str(Path(__file__).resolve().parent))
            verify_fetched(value, args.git)
    except (ValueError, KeyError, OSError, tarfile.TarError) as error:
        parser.exit(1, f'git candidate: {error}\n')
    print(json.dumps(value, sort_keys=True))
