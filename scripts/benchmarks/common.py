"""Shared helpers for isolated benchmarks."""
import json
import os
import re
import shutil
import subprocess
import tempfile
import time


def gnu_time():
    tool = shutil.which('time')
    if tool and b'GNU Time' in subprocess.run([tool, '--version'], capture_output=True).stdout:
        return tool


GNU_TIME = gnu_time()


def measure(command):
    with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors, tempfile.NamedTemporaryFile() as rss:
        wrapped = [GNU_TIME, '-f', '%M', '-o', rss.name, '--'] + command if GNU_TIME else command
        start = time.perf_counter()
        # GNU time's small launcher avoids the Python generator heap polluting
        # wait4's pre-exec peak RSS (even posix_spawn does that on some kernels).
        process = subprocess.Popen(wrapped, stdout=output, stderr=errors, close_fds=False)
        _, status, _ = os.wait4(process.pid, 0)
        process.returncode = -os.WTERMSIG(status) if os.WIFSIGNALED(status) else os.WEXITSTATUS(status)
        elapsed = time.perf_counter() - start
        if process.returncode:
            errors.seek(0)
            raise RuntimeError(errors.read().decode(errors='replace'))
        output.seek(0)
        data = output.read()
        rss.seek(0)
        peak = int(rss.read().strip()) if GNU_TIME else None
        sample = {'seconds': elapsed, 'peak_rss_kib': peak}
        errors.seek(0)
        diagnostics = errors.read().decode(errors='replace')
        phases = re.search(r'(?:timings: )?scan ([0-9.]+)s .*? index ([0-9.]+)s .*? finalize ([0-9.]+)s', diagnostics)
        if phases:
            sample['native_phase_seconds'] = dict(zip(
                ['scan', 'index', 'finalize'], map(float, phases.groups())))
        stats = re.findall(r'stats cached: .*? in ([0-9.]+)s', diagnostics)
        if stats:
            sample['stats_build_seconds'] = sum(map(float, stats))
        return sample, data


def percentile(values, p):
    values = sorted(values)
    index = (len(values) - 1) * p
    lo = int(index)
    hi = min(lo + 1, len(values) - 1)
    return values[lo] + (values[hi] - values[lo]) * (index - lo)


def generate(root, count, per_directory=100):
    root.mkdir()
    expected = {os.fsencode(root)}
    families = [('soil', 'nc'), ('rain', 'tif'), ('ERA5', 'csv'), ('report', 'txt')]
    for i in range(count):
        directory = root / f'group_{i // per_directory:05d}'
        if i % per_directory == 0:
            directory.mkdir()
            expected.add(os.fsencode(directory))
        family, extension = families[i % len(families)]
        path = directory / f'{family}_station_{i:07d}_2024.{extension}'
        path.touch()
        expected.add(os.fsencode(path))
    return expected


def configure(storage, root, *, name='bench', **filters):
    """Only the temporary database is writable, even if the source has overrides."""
    config = storage / 'config.toml'
    database = storage / 'index.db'
    settings = {'name': name, 'root': str(root), 'database': str(database), **filters}
    config.write_text('[[index]]\n' + ''.join(f'{key}={json.dumps(value)}\n'
                                              for key, value in settings.items()))
    return config, database


def snapshot(root, exclusions, paths=()):
    """Byte-safe inventory, without following directory symlinks."""
    root = os.fsencode(root)
    names = {os.fsencode(name) for name in exclusions}
    blocked_paths = [os.fsencode(path) for path in paths]
    included, pruned = {root}, set()
    directories = 0

    def blocked(path):
        return any(path == item or path.startswith(item.rstrip(b'/') + b'/') for item in blocked_paths)

    def fail(error):
        raise error

    for parent, dirs, files in os.walk(root, followlinks=False, onerror=fail):
        directories += 1
        retained = []
        for name in dirs:
            path = os.path.join(parent, name)
            if (name in names or blocked(path)) and not os.path.islink(path):
                pruned.add(path)
            elif not blocked(path):
                retained.append(name)
                included.add(path)
        dirs[:] = retained
        included.update(os.path.join(parent, name) for name in files if not blocked(os.path.join(parent, name)))
    return included, directories, pruned


def check(data, expected, label, limit=None):
    if data and not data.endswith(b'\0'):
        raise AssertionError((label, 'incomplete NUL output'))
    found = data.split(b'\0')[:-1]
    unique = set(found)
    if len(found) != len(unique):
        raise AssertionError((label, 'duplicate results'))
    correct = unique == expected if limit is None else len(found) == min(limit, len(expected)) and unique <= expected
    if not correct:
        raise AssertionError((label, len(found), len(expected),
                              'missing', sorted(expected - unique)[:5],
                              'unexpected', sorted(unique - expected)[:5]))
