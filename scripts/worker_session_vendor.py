"""Derive the private shared-session packages from the verified worker archive.

Manifests use aq-server's existing dependency pins. The handoff library's
inline test module is omitted because its credential examples are forbidden by
the sandbox source scanner; production source bytes are unchanged. Runtime
changes must come from a new upstream worker revision.
"""
import json
import tomllib
from pathlib import Path

PACKAGES = ("aq-manual-session", "aq-agent-channel", "aq-handoff-note")
AQ_PROTOCOL = tomllib.loads((Path(__file__).resolve().parents[1] / 'Cargo.toml').read_text())[
    'workspace']['dependencies']['aq-protocol']


def manifest(source, workspace):
    value = source.replace('edition.workspace = true', 'edition = "2024"').replace(
        'publish.workspace = true', 'publish = false')
    for key, dependency in workspace['dependencies'].items():
        if isinstance(dependency, str):
            rendered = json.dumps(dependency)
        elif isinstance(dependency, dict):
            dependency = dict(dependency)
            if 'path' in dependency:
                if key not in ('aq-session-host', 'aq-protocol'):
                    continue
                dependency['path'] = '../aq-session-host-0.1.7'
                if key == 'aq-protocol':
                    # aq-server's own pin, which may be newer than the archive's.
                    dependency['path'] = '../' + Path(AQ_PROTOCOL['path']).name
                    dependency['version'] = AQ_PROTOCOL['version']
            rendered = '{ ' + ', '.join(k + ' = ' + json.dumps(v) for k, v in dependency.items()) + ' }'
        else:
            continue
        value = value.replace(key + '.workspace = true', key + ' = ' + rendered)
    value = value.replace('uuid = { workspace = true, features = ["v5"] }',
                          'uuid = { version = "1", features = ["v4", "v5", "serde"] }')
    for package in PACKAGES:
        value = value.replace('../' + package + '"', '../' + package + '-0.1.0"')
    # The channel's worker-only integration-test dependency is not used by this
    # embedded library and would pull in the complete node backend.
    return '\n'.join(line for line in value.splitlines() if not line.startswith('aq-node-git = ')) + '\n'


def source_bytes(data):
    # This upstream inline test module contains credential-shaped source examples.
    # Keep every production byte, and omit only that dependency's test module.
    if b"pub struct Secrets<'a>" in data:
        return data.split(b'\n#[cfg(test)]\nmod tests {', 1)[0].rstrip() + b'\n'
    return data


def expected(tar):
    workspace = tomllib.loads(tar.extractfile('Cargo.toml').read().decode())['workspace']
    out = {}
    for package in PACKAGES:
        prefix = 'crates/' + package + '/'
        root = package + '-0.1.0/'
        for member in tar.getmembers():
            if not member.isfile() or not member.name.startswith(prefix):
                continue
            name = member.name[len(prefix):]
            if not (name.startswith('src/') or name in ('README.md', 'Cargo.toml')):
                continue
            data = tar.extractfile(member).read()
            if name == 'Cargo.toml':
                out[root + 'Cargo.toml.orig'] = data
                data = manifest(data.decode(), workspace).encode()
            elif name.startswith('src/'):
                data = source_bytes(data)
            out[root + name] = data
    return out


def verify(tar, vendor):
    files = expected(tar)
    actual = {str(path.relative_to(vendor)) for package in PACKAGES
              for path in (vendor / (package + '-0.1.0')).rglob('*') if path.is_file()}
    if actual != set(files):
        raise ValueError('shared manual-session inventory disagrees with pinned worker')
    for name, data in files.items():
        path = vendor / name
        if path.is_symlink() or path.read_bytes() != data:
            raise ValueError('shared manual-session source differs from pinned worker: ' + name)


if __name__ == '__main__':
    import tarfile
    root = Path(__file__).resolve().parents[1]
    with tarfile.open(root / 'vendor/aq-worker-source.tar.gz') as tar:
        verify(tar, root / 'vendor')
    print('shared manual-session source matches pinned worker')
