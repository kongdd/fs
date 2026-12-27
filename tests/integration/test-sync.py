#!/usr/bin/env python3
"""Exercise machine caches with two temporary homes, fake SSH and real rsync."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

if os.name != 'posix':
    sys.exit(0)

binary = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/release/fs').resolve(strict=True)
with tempfile.TemporaryDirectory(prefix='fs-sync-') as tmp:
    home = Path(tmp).resolve()
    nas = home / 'nas'
    tools = home / 'bin'
    tools.mkdir()
    for tool in map(Path, ['/bin/sh', '/bin/mkdir', '/usr/bin/rsync']):
        (tools / tool.name).symlink_to(tool)
    ssh = tools / 'ssh'
    ssh.write_text('''#!/bin/sh
while [ "$1" = -o ]; do shift 2; done
if [ "$1" = -- ]; then shift; fi
[ "$1" = nas ] || exit 255
shift
export HOME="$HOME/nas"
cd "$HOME" || exit 1
if [ "$#" -gt 1 ]; then exec "$@"; fi
exec /bin/sh -c "$1"
''')
    ssh.chmod(0o700)

    def run(*args, user=home, offline=False, ok=True):
        env = {'HOME': str(user), 'PATH': str(home / 'offline' if offline else tools)}
        p = subprocess.run([binary, *args], cwd=user, env=env, text=True,
                           capture_output=True, timeout=30)
        assert (p.returncode == 0) == ok, (args, p.stdout, p.stderr)
        return p.stdout if ok else p.stderr

    for user, name in [(home, 'local'), (nas, 'nas')]:
        base = user / '.config/fs'
        base.mkdir(parents=True)
        cargo = user / '.cargo/bin'
        cargo.mkdir(parents=True)
        (cargo / 'fs').symlink_to(binary)
        root = user / 'files'
        root.mkdir()
        (root / f'{name}-sample.txt').touch()
        (base / 'config.toml').write_text(f'engine="rust"\n[[index]]\nname="docs"\nroot="{root}"\n')
        run('updatedb', '--no-progress', user=user)
        assert (base / 'local/docs.db').is_file()

    base = home / '.config/fs'
    source = nas / '.config/fs/local'
    cache = base / 'machines/nas'
    (source / 'stats.db').touch()
    (source / 'notes.txt').touch()
    (source / 'folder.db').mkdir()
    (source / 'folder.db/nested.db').touch()
    assert 'invalid SSH host' in run('machine', 'add', '../bad', ok=False)
    run('machine', 'add', 'missing', ok=False)
    run('machine', 'add', 'nas')
    assert list(cache.iterdir()) == [cache / 'docs.db']
    assert not (base / 'sync.toml').exists() and not (base / 'search.toml').exists()
    run('machine', 'add', 'nas', ok=False)
    run('machine', 'rm', 'local', ok=False)
    run('sync', 'select', 'missing', ok=False)
    inode = (cache / 'docs.db').stat().st_ino
    run('sync')
    assert (cache / 'docs.db').stat().st_ino == inode

    local = str(home / 'files/local-sample.txt')
    remote = str(nas / 'files/nas-sample.txt')
    assert set(run('sample', offline=True).splitlines()) == {local, remote}
    for host, path in [('local', local), ('nas', remote)]:
        assert run('-m', host, '-d', 'docs', 'sample', offline=True).strip() == path
        assert run('-d', f'{host}:docs', 'sample', offline=True).strip() == path
    run('sync', 'select', 'local')
    assert json.loads(run('machine', 'list', '--json', offline=True)) == [
        {'host': 'local', 'indexes': ['local:docs'], 'selected': True},
        {'host': 'nas', 'indexes': ['nas:docs'], 'selected': False},
    ]
    assert run('sample', offline=True).strip() == local
    assert run('-m', 'nas', 'sample', offline=True).strip() == remote
    run('sync', 'select', 'local', 'nas')

    # Bare index names win over machine names; -- nas still targets the remote.
    extra = home / 'extra'
    extra.mkdir()
    (extra / 'custom.txt').touch()
    custom = home / 'other.db'
    with (base / 'config.toml').open('a') as cfg:
        cfg.write(f'[[index]]\nname="local"\nroot="{tools}"\n')
        cfg.write(f'[[index]]\nname="nas"\nroot="{extra}"\ndatabase="{custom}"\n')
    run('updatedb', 'local', offline=True)
    assert (base / 'local/local.db').is_file() and not custom.exists()
    run('updatedb', 'nas', offline=True)
    assert custom.is_file() and run('custom', offline=True).strip() == str(extra / 'custom.txt')
    assert run('-m', 'local', 'custom', offline=True).strip() == str(extra / 'custom.txt')
    assert json.loads(run('machine', 'list', '--json'))[0]['indexes'] == ['local:docs', 'local', 'nas']
    fresh = nas / 'files/fresh.txt'
    fresh.touch()
    os.utime(fresh.parent, (1, 1))
    run('updatedb', '--no-progress', '--', 'nas')
    run('sync', '--', 'nas')
    assert json.loads(run('--json', 'fresh', offline=True)) == [{'path': str(fresh)}]

    directory = base / 'local'
    directory.rename(home / 'saved')
    directory.symlink_to(extra, target_is_directory=True)
    run('sync', 'select', 'nas', ok=False)
    assert not (extra / '.disabled').exists()
    directory.unlink()
    (home / 'saved').rename(directory)
    for foreign in [cache / 'other.db', cache / 'config.toml']:
        foreign.write_text('unrelated')
        before = {p: p.read_bytes() for p in cache.iterdir()}
        run('machine', 'rm', 'nas', offline=True, ok=False)
        assert {p: p.read_bytes() for p in cache.iterdir()} == before
        foreign.unlink()
    run('machine', 'rm', 'nas', offline=True)
    assert not cache.exists() and (source / 'docs.db').is_file()
    assert run('sample', offline=True).strip() == local
    print('sync integration passed')
