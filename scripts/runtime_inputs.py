"""Fetch exact protected release inputs by identity, in a trusted build context.

Source archives are reproduced with `git archive --format=tar.gz REVISION` from
a disposable shallow fetch of the exact commit; upstream release files are
downloaded by URL. Callers compare the bytes with the pinned SHA-256 before
using them. Nothing here reads a sibling checkout or needs a credential.
"""
import gzip
import hashlib
import io
import shutil
import subprocess
import tarfile
import tempfile
import urllib.parse
import urllib.request
from pathlib import Path

MAX_DOWNLOAD = 256 << 20


def digest(data):
    return hashlib.sha256(data).hexdigest()


def git_version(git='git'):
    return subprocess.check_output([git, '--version'], text=True).strip()


def _protocol_flags(repository):
    # Only HTTPS remotes are fetched for official pins. Local repositories are
    # accepted for fixture tests; any other transport is refused by Git.
    flags = ['-c', 'protocol.allow=never', '-c', 'protocol.https.allow=always',
             '-c', 'credential.helper=', '-c', 'core.hooksPath=/dev/null',
             # Detached maintenance after a fetch races the temporary directory's removal.
             '-c', 'maintenance.auto=false']
    if not repository.startswith('https://'):
        flags += ['-c', 'protocol.file.allow=always']
    return flags


def _git(git, repository, *args, capture=False):
    env = {'PATH': '/usr/bin:/bin', 'LC_ALL': 'C', 'HOME': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1',
           'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_TERMINAL_PROMPT': '0'}
    resolved = shutil.which(git)
    if not resolved:
        raise ValueError(f'Git executable not found: {git}')
    command = [resolved, *_protocol_flags(repository), *args]
    if capture:
        return subprocess.run(command, env=env, check=True, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE).stdout
    subprocess.run(command, env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    return None


def tar_commit_id(archive):
    """Return the commit comment `git archive` embeds in the pax global header."""
    with tarfile.open(fileobj=io.BytesIO(gzip.decompress(archive))) as tar:
        return tar.pax_headers.get('comment')


def fetch_git_archive(repository, revision, *, git='git', protected_ref=None):
    """Return `git archive --format=tar.gz REVISION` of an exact fetched commit.

    With protected_ref, also require REVISION to be reachable from that branch,
    using a commit-only fetch that downloads no trees or blobs.
    """
    with tempfile.TemporaryDirectory(prefix='aq-runtime-input-') as temp:
        bare = str(Path(temp) / 'source.git')
        _git(git, repository, 'init', '--quiet', '--bare', bare)
        _git(git, repository, '-C', bare, 'fetch', '--quiet', '--depth=1', '--no-tags', repository, revision)
        archive = _git(git, repository, '-C', bare, 'archive', '--format=tar.gz', revision, capture=True)
        if protected_ref:
            verify_protected(git, repository, revision, protected_ref, Path(temp) / 'protected.git')
    if tar_commit_id(archive) != revision:
        raise ValueError('fetched archive commit identity differs from the pinned revision')
    return archive


def verify_protected(git, repository, revision, ref, path):
    _git(git, repository, 'init', '--quiet', '--bare', str(path))
    # A named remote: partial-clone filters need a promisor remote name.
    _git(git, repository, '-C', str(path), 'remote', 'add', 'protected', repository)
    _git(git, repository, '-C', str(path), 'fetch', '--quiet', '--no-tags', '--filter=tree:0',
         'protected', f'+refs/heads/{ref}:refs/remotes/protected/{ref}')
    result = subprocess.run([git, '-C', str(path), 'merge-base', '--is-ancestor', revision,
                             f'refs/remotes/protected/{ref}'], stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL)
    if result.returncode:
        raise ValueError(f'revision {revision} is not on the protected branch {ref}')


def download(url):
    scheme = urllib.parse.urlsplit(url).scheme
    if scheme not in ('https', 'file'):
        raise ValueError('release inputs are downloaded over HTTPS only')
    with urllib.request.urlopen(url, timeout=120) as response:
        data = response.read(MAX_DOWNLOAD + 1)
    if len(data) > MAX_DOWNLOAD:
        raise ValueError('release input exceeds the download bound')
    return data


def require_archiver(manifest_archiver, git='git'):
    """Byte-identical archives need the Git that produced the pinned digest."""
    actual = git_version(git)
    if actual != manifest_archiver:
        raise ValueError(f'{actual!r} cannot reproduce archives pinned with {manifest_archiver!r}; '
                         'pass --git with the pinned Git')
    return actual
