#!/usr/bin/env python3
"""Refresh, verify or roll back the pinned worker and aq-git runtime inputs.

Every input is selected by an exact protected identity and fetched in the
trusted build context; nothing is copied from a sibling checkout.

  refresh-runtime-inputs.py worker --revision REV [--protected-check URL ...]
      Fetch `git archive --format=tar.gz REV` of aq-worker (REV must be on its
      protected branch), replace vendor/aq-worker-source.tar.gz, update
      vendor/worker-candidate.json and .sha256, and derive the shared session
      and public contract sources and native source checksums from the archive
      (vendor/worker-native-sources.sha256 and its copy in Dockerfile.worker).
      Contract dependency versions and manifests must already match upstream.
      The result must pass check-worker-candidate.py.

  refresh-runtime-inputs.py aq-git [--revision REV] [--capabilities FILE] [--protected-check URL ...]
      Pin aq-git, Git and Git LFS. By default the revision, archive digest and
      Git/Git LFS releases come from the pinned worker's
      packaging/native-runtime/pins.json, so the central and worker pins
      identify the same protected source. The archive and Git LFS release are
      refetched and verified, vendor/git-candidate.json is rewritten and the
      generated build stages are regenerated. --capabilities takes the JSON of
      `aq-git --json capabilities` from an executable built from that source
      and replaces the pinned capability contract.

  refresh-runtime-inputs.py stages [--check]
      Regenerate (or check) scripts/Dockerfile.aq-git and the stages embedded
      in Dockerfile and Dockerfile.worker from vendor/git-candidate.json, and
      the native source checksums embedded in Dockerfile.worker from
      vendor/worker-native-sources.sha256.

  refresh-runtime-inputs.py verify
      Repeat-build check: refetch the pinned aq-git source, the Git LFS release
      and the worker archive, and require byte-identical inputs.

Archives are reproduced with the Git named by "archiver" (pass --git PATH).
Rollback: rerun `worker` and `aq-git` with the previous revisions (or revert
the refresh commit). Archives are reproducible, so the previous manifests and
digests come back exactly; see docs/operations/git-runtime-pins.md.
"""
import argparse
import importlib.util
import json
import re
import shutil
import sys
import tarfile
import io
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import runtime_inputs  # noqa: E402
import worker_session_vendor  # noqa: E402
import git_image_checks  # noqa: E402


def load_script(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


GIT = load_script('git_candidate', ROOT / 'scripts/check-git-candidate.py')
WORKER = load_script('worker_candidate', ROOT / 'scripts/check-worker-candidate.py')
WORKER_REPOSITORY = 'https://github.com/aq-platform/aq-worker.git'


def dump(path, value):
    path.write_text(json.dumps(value, indent=2) + '\n')


def set_roots(root):
    GIT.ROOT = WORKER.ROOT = root


def worker_fields(archive):
    """Derive the candidate fields the product reads from the worker source itself."""
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:gz') as tar:
        workspace = tomllib.loads(tar.extractfile('Cargo.toml').read().decode())['workspace']
        version = WORKER.package_version(tar, 'crates/aq-worker/', workspace)
        lock = runtime_inputs.digest(tar.extractfile('Cargo.lock').read())
        journal = tar.extractfile('crates/aq-worker/src/journal.rs').read().decode()
        protocol = tar.extractfile('crates/aq-worker-protocol/src/lib.rs').read().decode()
        files = worker_session_vendor.expected(tar)
    state = re.search(r'pub const STATE_FORMAT: u32 = (\d+);', journal)
    execution = re.search(r'pub const EXECUTION_PROTOCOL_VERSION: u32 = (\d+);', protocol)
    if not state or not execution:
        raise ValueError('worker source lacks its journal format or execution protocol constant')
    return {'version': version, 'lockfile_sha256': lock, 'worker_journal_format': int(state.group(1)),
            'execution_protocol': int(execution.group(1))}, files


def write_session_sources(root, files):
    vendor = root / 'vendor'
    for package in worker_session_vendor.PACKAGES:
        shutil.rmtree(vendor / (package + '-0.1.0'), ignore_errors=True)
    for name, data in sorted(files.items()):
        path = vendor / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


def refresh_contract_sources(root, archive, revision):
    """Keep server dependency manifests, derive public source bytes from upstream."""
    path = root / 'vendor/worker-contracts.json'
    contracts = json.loads(path.read_text())
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:gz') as tar:
        workspace = tomllib.loads(tar.extractfile('Cargo.toml').read().decode())['workspace']
        WORKER.check_members(tar)
        for package in contracts['packages']:
            prefix = f"crates/{package['name']}/"
            if WORKER.package_version(tar, prefix, workspace) != package['version']:
                raise ValueError('public contract version changed; update server dependency pins first')
            WORKER.check_source_set(tar, package, prefix)
            base = root / 'vendor' / f"{package['name']}-{package['version']}"
            # A changed manifest may need new server dependencies; do not silently rewrite it.
            if tar.extractfile(prefix + 'Cargo.toml').read() != (base / 'Cargo.toml.orig').read_bytes():
                raise ValueError('public contract manifest changed; update server dependency pins first')
            for item in package['files']:
                name = item['path']
                WORKER.verify_match(runtime_inputs.digest((base / name).read_bytes()), item['sha256'],
                                    f'public contract changed locally: {name}')
                if name not in ('.cargo_vcs_info.json', 'Cargo.lock', 'Cargo.toml', 'Cargo.toml.orig'):
                    (base / name).write_bytes(tar.extractfile(prefix + name).read())
                item['sha256'] = runtime_inputs.digest((base / name).read_bytes())
    contracts['source_revision'] = revision
    dump(path, contracts)


def refresh_worker(args, root):
    archive = runtime_inputs.fetch_git_archive(args.repository, args.revision, git=args.git,
                                               protected_ref=args.protected_ref)
    fields, files = worker_fields(archive)
    path = root / 'vendor/worker-candidate.json'
    manifest = json.loads(path.read_text())
    manifest.update(source_revision=args.revision, archive_sha256=runtime_inputs.digest(archive), **fields,
                    repository=args.repository, protected_ref=args.protected_ref,
                    archiver=runtime_inputs.git_version(args.git),
                    archive_command='git archive --format=tar.gz <source_revision>')
    if args.protected_check:
        manifest['protected_checks'] = args.protected_check
    (root / 'vendor' / manifest['archive']).write_bytes(archive)
    dump(path, manifest)
    (root / 'vendor/worker-candidate.sha256').write_text(f"{manifest['archive_sha256']}  {manifest['archive']}\n")
    write_session_sources(root, files)
    refresh_contract_sources(root, archive, args.revision)
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:gz') as tar:
        native = ''.join(f'{runtime_inputs.digest(tar.extractfile(name).read())}  {name}\n'
                         for name in WORKER.NATIVE_SOURCES)
    (root / 'vendor/worker-native-sources.sha256').write_text(native)
    dockerfile = root / WORKER.NATIVE_DOCKERFILE
    dockerfile.write_text(WORKER.with_native_sources(dockerfile.read_text(), native))
    set_roots(root)
    WORKER.candidate(official=True)
    return manifest


def aq_git_selection(args, root):
    current = json.loads((root / 'vendor/git-candidate.json').read_text())
    _, pins = GIT.worker_pins(root)
    inputs = pins['inputs']
    source = inputs[GIT.WORKER_AQ_GIT]
    git = next(v for k, v in inputs.items() if k.startswith('git-') and not k.startswith('git-lfs'))
    lfs_name, lfs = next((k, v) for k, v in inputs.items() if k.startswith('git-lfs'))
    if args.revision and args.revision != source['source_revision']:
        raise ValueError('requested aq-git revision differs from the pinned worker source; refresh the worker first')
    if git['version'] != current['git']['version'] or git['sha256'] != current['git']['sha256']:
        raise ValueError('the worker pins another Git release; vendor that release before refreshing aq-git')
    current.update(candidate_format=GIT.CANDIDATE_FORMAT, version=source['version'],
                   repository=source['repository'].removesuffix('.git') + '.git',
                   source_revision=source['source_revision'], archive_sha256=source['sha256'],
                   builder=pins['builder'], runtime=pins['runtime'],
                   source_url=source['repository'].removesuffix('.git') + '/commit/' + source['source_revision'])
    current['git_lfs'] = {'version': lfs['version'], 'archive': lfs_name, 'archive_member': lfs['archive_member'],
                          'url': lfs['url'], 'sha256': lfs['sha256']}
    return current


def refresh_aq_git(args, root):
    manifest = aq_git_selection(args, root)
    manifest['archiver'] = runtime_inputs.git_version(args.git)
    archive = runtime_inputs.fetch_git_archive(manifest['repository'], manifest['source_revision'],
                                               git=args.git, protected_ref=manifest['protected_ref'])
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:gz') as tar:
        manifest['cargo_lock_sha256'] = runtime_inputs.digest(tar.extractfile('Cargo.lock').read())
    GIT.verify_source_archive(manifest, archive)
    GIT.verify_git_lfs_archive(manifest, runtime_inputs.download(manifest['git_lfs']['url']))
    if args.capabilities:
        reply = json.loads(Path(args.capabilities).read_text())
        manifest['contract'] = git_image_checks.contract_from_capabilities(reply.get('result', reply))
    manifest['contract']['version'] = manifest['version']
    if args.protected_check:
        manifest['protected_checks'] = args.protected_check
    GIT.validate_manifest(manifest)
    dump(root / 'vendor/git-candidate.json', manifest)
    write_stages(root, manifest)
    set_roots(root)
    return GIT.candidate(official=True, root=root)


def write_stages(root, manifest, check=False):
    outputs = {GIT.CANONICAL: GIT.render_canonical(manifest)}
    builders = GIT.render_builders(manifest)
    for name in GIT.CONSUMERS:
        content = (root / name).read_text()
        GIT.embedded_block(content, name)
        head, rest = content.split(GIT.BEGIN, 1)
        outputs[name] = head + GIT.BEGIN + builders + GIT.END + rest.split(GIT.END, 1)[1]
    native = WORKER.NATIVE_DOCKERFILE
    outputs[native] = WORKER.with_native_sources(outputs.get(native) or (root / native).read_text(),
                                                 (root / 'vendor/worker-native-sources.sha256').read_text())
    stale = [name for name, text in outputs.items() if (root / name).read_text() != text]
    if check:
        if stale:
            raise ValueError('generated aq-git stages are stale: ' + ', '.join(stale))
        return []
    for name in stale:
        (root / name).write_text(outputs[name])
    return stale


def verify_inputs(args, root):
    set_roots(root)
    manifest = GIT.candidate(official=True, root=root)
    GIT.verify_fetched(manifest, args.git)
    worker = json.loads((root / 'vendor/worker-candidate.json').read_text())
    runtime_inputs.require_archiver(worker.get('archiver', manifest['archiver']), args.git)
    archive = runtime_inputs.fetch_git_archive(worker.get('repository', WORKER_REPOSITORY), worker['source_revision'],
                                               git=args.git, protected_ref=worker.get('protected_ref', 'main'))
    if runtime_inputs.digest(archive) != worker['archive_sha256'] or archive != (root / 'vendor' / worker['archive']).read_bytes():
        raise ValueError('refetched worker archive differs from the pinned worker source')
    return {'aq_git': {k: manifest[k] for k in ('source_revision', 'archive_sha256')},
            'git_lfs': manifest['git_lfs']['sha256'],
            'worker': {k: worker[k] for k in ('source_revision', 'archive_sha256')}}


def main(argv=None, root=None):
    root = root or ROOT
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--git', default='git', help='Git that reproduces the pinned archives')
    commands = parser.add_subparsers(dest='command', required=True)
    worker = commands.add_parser('worker')
    worker.add_argument('--revision', required=True)
    worker.add_argument('--repository', default=WORKER_REPOSITORY)
    worker.add_argument('--protected-ref', default='main')
    worker.add_argument('--protected-check', action='append', default=[])
    aq_git = commands.add_parser('aq-git')
    aq_git.add_argument('--revision')
    aq_git.add_argument('--capabilities')
    aq_git.add_argument('--protected-check', action='append', default=[])
    stages = commands.add_parser('stages')
    stages.add_argument('--check', action='store_true')
    commands.add_parser('verify')
    args = parser.parse_args(argv)
    try:
        if args.command == 'worker':
            if not re.fullmatch('[0-9a-f]{40}', args.revision):
                raise ValueError('worker revision must be a full commit')
            result = refresh_worker(args, root)
        elif args.command == 'aq-git':
            result = refresh_aq_git(args, root)
        elif args.command == 'stages':
            result = {'regenerated': write_stages(root, GIT.load(root), args.check)}
        else:
            result = verify_inputs(args, root)
    except (ValueError, KeyError, OSError, StopIteration, tarfile.TarError) as error:
        parser.exit(1, f'refresh-runtime-inputs: {error}\n')
    except runtime_inputs.subprocess.CalledProcessError as error:
        parser.exit(1, f'refresh-runtime-inputs: {error}: {(error.stderr or b"").decode(errors="replace")[-500:]}\n')
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
