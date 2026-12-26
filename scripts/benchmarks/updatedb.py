#!/usr/bin/env python3
"""Compare two fs updatedb binaries using isolated databases."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import sqlite3
import statistics
import subprocess
import tempfile
import time

import common as bench


def versions(binaries):
    return {label: {'sha256': hashlib.sha256(path.read_bytes()).hexdigest(),
                    'version': subprocess.check_output([path, '--version'], text=True).strip()}
            for label, path in binaries.items()}


def inventory(command, expected, patterns=('soil', 'renamed_unique', 'added_unique',
                                           'shared_delete_probe', 'does_not_exist_xyz')):
    data = subprocess.check_output(command + ['search', '-0', '*'])
    bench.check(data, expected, 'full inventory')
    for pattern in patterns:
        data = subprocess.check_output(command + ['search', '-0', pattern])
        needle = pattern.encode().lower()
        matches = {p for p in expected if needle in p.rsplit(b'/', 1)[-1].lower()}
        bench.check(data, matches, pattern)


def init(args, parser, binaries, parent, output):
    report = {'platform': platform.platform(), 'files': args.files, 'per_directory': args.per_directory,
              'runs': args.runs, 'load_start': os.getloadavg(), 'rss_tool': bench.GNU_TIME,
              'note': 'Same generated corpus. New DB for every trial. Alternate before/after order, no caches cleared. CLI timings include the optional GNU time wrapper. Phase timings from native diagnostics. Full search results checked after every build.',
              'binaries': versions(binaries), 'results': {label: [] for label in binaries}}
    root = args.root
    if not args.root and args.exclude_dir is not None:
        parser.error('--exclude-dir requires --root')
    exclusions = args.exclude_dir if args.exclude_dir is not None else (['@eaDir'] if args.root else [])
    if any(not name or '/' in name for name in exclusions):
        parser.error('exclude-dir must be a nonempty basename')
    with tempfile.TemporaryDirectory(prefix='fs-init-bench-', dir=str(parent)) as temporary:
        base = Path(temporary)
        if args.root:
            expected, directories, pruned = bench.snapshot(root, exclusions)
            report.update({'root': str(root), 'exclude_dirs': exclusions,
                           'files': len(expected) - directories, 'per_directory': None,
                           'inventory_entries': len(expected), 'inventory_directories': directories,
                           'inventory_sha256': hashlib.sha256(b'\0'.join(sorted(expected))).hexdigest()})
            report['note'] = report['note'].replace('Same generated corpus.', 'Same read-only real corpus, directory inventory warms metadata. Source paths verified again at end.')
        else:
            root = base / 'files'
            expected = bench.generate(root, args.files, args.per_directory)
        for trial in range(args.runs):
            for label in binaries if trial % 2 == 0 else reversed(list(binaries)):
                storage = base / ('%s_%d' % (label, trial))
                storage.mkdir()
                config, database = bench.configure(storage, root, exclude_dirs=exclusions)
                command = [binaries[label], '-c', str(config)]
                sample, _ = bench.measure(command + ['index', 'update', '--engine', 'rust', '--no-progress'])
                inventory(command, expected, ['0000123', 'soil', 'does_not_exist_xyz'])
                sample.update({'trial': trial, 'index_bytes': database.stat().st_size})
                report['results'][label].append(sample)
                output.write_text(json.dumps(report, indent=2) + '\n')
                print(label, trial, sample, flush=True)
                # Previous trials should not occupy disk or induce page-cache
                # pressure. Never remove the baseline/optimized executables.
                shutil.rmtree(storage)
        if args.root:
            final_paths, _, final_pruned = bench.snapshot(root, exclusions)
            if final_paths != expected or final_pruned != pruned:
                raise RuntimeError('source path inventory changed; benchmark results are invalid')
            report['source_inventory_unchanged'] = True
    report['load_end'] = os.getloadavg()
    report['summary'] = {}
    for label, samples in report['results'].items():
        report['summary'][label] = {'median_seconds': statistics.median(s['seconds'] for s in samples),
                                     'max_peak_rss_kib': max(s['peak_rss_kib'] or 0 for s in samples) or None,
                                     'median_index_bytes': statistics.median(s['index_bytes'] for s in samples),
                                     'median_phase_seconds': {phase: statistics.median(s['native_phase_seconds'][phase] for s in samples)
                                                              for phase in ['scan', 'index', 'finalize']}
                                                              if all('native_phase_seconds' in s for s in samples) else None}
    report['summary']['speedup'] = report['summary']['before']['median_seconds'] / report['summary']['after']['median_seconds']
    output.write_text(json.dumps(report, indent=2) + '\n')
    print(json.dumps(report['summary'], indent=2))
    print('Report:', args.output)


def fingerprint(path):
    digest = hashlib.sha256()
    with path.open('rb') as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b''):
            digest.update(chunk)
    return (path.stat().st_mtime_ns, digest.hexdigest())


def unchanged(args, parser, binaries, parent, output):
    if args.runs < 1 or args.warmup < 1 or any(not 1 <= jobs <= 256 for jobs in args.jobs):
        parser.error('runs/warmup must be positive; jobs must be 1..256')
    import tomllib

    text = Path(args.config).read_text()
    # Check parsed keys too: TOML permits quoted database overrides.
    settings = tomllib.loads(text)
    overrides = {'database', 'update_database', 'search_database'}
    if any(overrides.intersection(idx) for idx in settings['index']):
        parser.error('this benchmark requires outdir-only database paths (no per-index overrides)')
    match = re.search(r'(?m)^outdir\s*=\s*("(?:[^"\\]|\\.)*")\s*$', text.partition('\n[')[0])
    if not match or settings.get('outdir') != json.loads(match.group(1)):
        parser.error('config must have a top-level double-quoted outdir')
    source_dir = Path(settings['outdir']).expanduser().resolve()
    paths = sorted(path for path in source_dir.glob('*.db') if path.name != 'stats.db')
    if not paths:
        parser.error('no databases found in outdir')
    names = [path.stem for path in paths]
    originals = {str(path): fingerprint(path) for path in paths}
    results = {'indexes': names, 'directory_counts': {}, 'jobs': {},
               'note': 'Warm-cache full updates; source databases are never updated.'}
    with tempfile.TemporaryDirectory(prefix='fs-unchanged-', dir=parent) as temporary:
        base = Path(temporary)
        configs = {}
        for kind in binaries:
            outdir = base / kind
            outdir.mkdir()
            for path in paths:
                source = sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)
                try:
                    assert source.execute('PRAGMA application_id').fetchone()[0] == 0x4e465231, path
                    root = Path(source.execute("SELECT value FROM meta WHERE key='root'").fetchone()[0].decode())
                    # The benchmark workspace must not create changes under a scanned root.
                    assert root != parent and root not in parent.parents, (root, parent)
                    results['directory_counts'][path.stem] = source.execute('SELECT COUNT(*) FROM directories').fetchone()[0]
                    destination = sqlite3.connect(str(outdir / path.name))
                    try:
                        source.backup(destination)
                    finally:
                        destination.close()
                finally:
                    source.close()
            config = base / (kind + '.toml')
            isolated = text[:match.start(1)] + json.dumps(str(outdir)) + text[match.end(1):]
            if tomllib.loads(isolated)['outdir'] != str(outdir):
                parser.error('could not isolate outdir')
            config.write_text(isolated)
            configs[kind] = config

        def run(kind, jobs, measured):
            start = time.perf_counter()
            completed = subprocess.run(
                [binaries[kind], '-c', str(configs[kind]), 'updatedb', '--engine', 'rust',
                 '-j' + str(jobs), '--no-progress', *names],
                capture_output=True, timeout=300)
            elapsed = time.perf_counter() - start
            output = completed.stderr.decode(errors='replace')
            assert completed.returncode == 0, output
            if measured:
                assert len(re.findall(r'\b0 dirs scanned,', output)) == len(names), output
                assert 'building stats cache' not in output, output
                for path, before in snapshots[kind].items():
                    assert fingerprint(path) == before, ('no-op wrote a database', path)
            timings = re.findall(r'(?m)^(\S+)(?: timings: |:[^\n]*\n(?:\t| {4}))scan ([\d.]+)s · index ([\d.]+)s · finalize ([\d.]+)s', output)
            return {'seconds': elapsed, 'indexes': {
                name: {'scan': float(scan), 'index': float(index), 'finalize': float(finalize)}
                for name, scan, index, finalize in timings}}

        # The first pass can legitimately catch changes since the source DBs
        # were built. Never time it.
        for kind in binaries:
            run(kind, max(args.jobs), False)
        snapshots = {kind: {path: fingerprint(path) for path in (base / kind).glob('*.db')}
                     for kind in binaries}
        for jobs in args.jobs:
            for _ in range(args.warmup):
                for kind in binaries:
                    run(kind, jobs, True)
            samples = {kind: [] for kind in binaries}
            for iteration in range(args.runs):
                order = ('before', 'after') if iteration % 2 == 0 else ('after', 'before')
                for kind in order:
                    sample = run(kind, jobs, True)
                    samples[kind].append(sample)
                    print('j{} {} {}: {:.3f}s'.format(jobs, iteration, kind, sample['seconds']), flush=True)
            medians = {kind: statistics.median(sample['seconds'] for sample in values)
                       for kind, values in samples.items()}
            speedup = medians['before'] / medians['after']
            results['jobs'][str(jobs)] = {'medians_seconds': medians, 'speedup': speedup, 'samples': samples}
            print('j{} median: {:.3f}s -> {:.3f}s ({:.2f}x)'.format(
                jobs, medians['before'], medians['after'], speedup), flush=True)
    assert originals == {str(path): fingerprint(path) for path in paths}, 'source databases changed during benchmark'
    output.write_text(json.dumps(results, ensure_ascii=False, indent=2) + '\n')
    print('Report:', output)


def run(command):
    start = time.perf_counter()
    result = subprocess.run(command, capture_output=True, check=False)
    elapsed = time.perf_counter() - start
    if result.returncode:
        raise RuntimeError(
            f"{command}: {result.stderr.decode(errors='replace')}"
        )
    return elapsed, result.stdout, result.stderr.decode(errors="replace")


def phase_seconds(diagnostics):
    match = re.search(
        r"scan ([\d.]+)s · index ([\d.]+)s · finalize ([\d.]+)s",
        diagnostics,
    )
    if match is None:
        raise RuntimeError("Missing phase timings: " + diagnostics)
    return dict(zip(("scan", "index", "finalize"), map(float, match.groups())))


def audit(db):
    with sqlite3.connect(db) as c:
        c.execute("CREATE TABLE bench_writes(table_name TEXT, op TEXT, n INTEGER,"
                  "PRIMARY KEY(table_name,op)) WITHOUT ROWID")
        for table in ("blocks", "postings", "directory_grams", "children"):
            for op in ("INSERT", "UPDATE", "DELETE"):
                c.execute("INSERT INTO bench_writes VALUES (?,?,0)", (table, op))
                c.execute(f"CREATE TRIGGER bench_{table}_{op} AFTER {op} ON {table} "
                          f"BEGIN UPDATE bench_writes SET n=n+1 WHERE "
                          f"table_name='{table}' AND op='{op}'; END")


def get_audit(db):
    with sqlite3.connect(db) as c:
        return {f"{table}.{op.lower()}": count for table, op, count in
                c.execute("SELECT table_name,op,n FROM bench_writes")}


def diff(args, parser, binaries, parent, output):
    if args.distributed and args.scope != "full":
        parser.error("--distributed requires --scope full")
    report = {
        "platform": platform.platform(),
        "files": args.files,
        "per_directory": args.per_directory,
        "runs": args.runs,
        "jobs": args.jobs,
        "scope": args.scope,
        "note": "Warm filesystem cache; alternating binaries; fresh baseline DB "
                "copy for each trial. Row-write triggers measured separately.",
        "binaries": versions(binaries),
        "cases": {},
    }
    if report["binaries"]["before"]["sha256"] == report["binaries"]["after"]["sha256"]:
        raise ValueError("baseline and candidate binaries are identical")
    with tempfile.TemporaryDirectory(prefix="fs-diff-bench-", dir=parent) as tmp:
        base = Path(tmp)
        root = base / "files"
        root.mkdir()
        expected = {os.fsencode(root)}
        paths = []
        for i in range(args.files):
            directory = root / f"group_{i // args.per_directory:06d}"
            if i % args.per_directory == 0:
                directory.mkdir()
                expected.add(os.fsencode(directory))
            name = f"soil_station_{i:09d}_2024.nc"
            if args.distributed:
                # Put the same grams in two different blocks of each directory.
                if i % args.per_directory == 0:
                    name = "a_shared_delete_probe_" + name
                elif (i + 1) % args.per_directory == 0:
                    name = "z_shared_delete_probe_" + name
            path = directory / name
            path.touch()
            paths.append(path)
            expected.add(os.fsencode(path))
        original = paths[0]
        renamed = original.with_name("renamed_unique_2024.nc")
        added = original.with_name("added_unique_2024.nc")
        batch_size = max(1, min(args.per_directory, args.files) // 100)
        cases = {
            "rename_one": [(original, renamed)],
            "add_one": [(None, added)],
            "delete_one": [(original, None)],
            "rename_one_percent_of_directory": [
                (p, p.with_name(f"renamed_unique_{i:09d}.nc"))
                for i, p in enumerate(paths[:batch_size])
            ],
        }
        if args.distributed:
            cases = {"delete_one_per_directory": [(p, None) for p in paths[::args.per_directory]]}
        seed = base / "seed"
        seed.mkdir()
        config, db = bench.configure(seed, root)
        command = [str(binaries["before"]), "-c", str(config)]
        run(command + ["updatedb", "--engine", "rust", "--no-progress",
                       "-j", str(args.jobs)])
        inventory(command, expected)
        # The existing DB uses whole-second directory stamps.
        time.sleep(1.1)
        for case, edits in cases.items():
            samples = {k: [] for k in binaries}
            counters = {}
            for trial in range(args.runs + 1):
                instrument = trial == args.runs
                modified = set(expected)
                for old, new in edits:
                    if old is None:
                        new.touch()
                    elif new is None:
                        old.unlink()
                    else:
                        old.rename(new)
                    if old is not None:
                        modified.remove(os.fsencode(old))
                    if new is not None:
                        modified.add(os.fsencode(new))
                try:
                    order = list(binaries)
                    if trial % 2:
                        order.reverse()
                    for label in order:
                        storage = base / f"trial_{label}"
                        storage.mkdir()
                        trial_config, trial_db = bench.configure(storage, root)
                        shutil.copyfile(db, trial_db)
                        command = [str(binaries[label]), "-c", str(trial_config)]
                        if instrument:
                            audit(trial_db)
                        flags = ["updatedb", "--engine", "rust", "--no-progress",
                                 "-j", str(args.jobs)]
                        if args.scope == "folder":
                            flags += ["--folder", str(original.parent)]
                        elapsed, _, diagnostics = run(command + flags)
                        inventory(command, modified)
                        if instrument:
                            counters[label] = get_audit(trial_db)
                        else:
                            samples[label].append({"seconds": elapsed,
                                                   "diagnostics": diagnostics,
                                                   "phases": phase_seconds(diagnostics)})
                        shutil.rmtree(storage)
                finally:
                    for old, new in reversed(edits):
                        if old is None:
                            new.unlink()
                        elif new is None:
                            old.touch()
                        else:
                            new.rename(old)
            if case == "rename_one":
                after_writes = counters["after"]
                assert after_writes["blocks.update"] == 1, after_writes
                assert after_writes["blocks.insert"] == 0, after_writes
                assert after_writes["blocks.delete"] == 0, after_writes
            before = statistics.median(s["seconds"] for s in samples["before"])
            after = statistics.median(s["seconds"] for s in samples["after"])
            result = {
                "changed_names": len(edits),
                "before_seconds": before,
                "after_seconds": after,
                "speedup": before / after,
                "reduction_percent": (1 - after / before) * 100,
                "phase_medians": {
                    label: {phase: statistics.median(s["phases"][phase] for s in values)
                            for phase in ("scan", "index", "finalize")}
                    for label, values in samples.items()
                },
                "samples": samples,
                "row_writes": counters,
            }
            report["cases"][case] = result
            output.write_text(json.dumps(report, indent=2) + "\n")
            print(f"{case}: {before:.6f}s -> {after:.6f}s; "
                  f"{before / after:.2f}x; "
                  f"{(1 - after / before) * 100:.1f}% less time",
                  flush=True)
            print(json.dumps(result["phase_medians"], sort_keys=True), flush=True)
            print(json.dumps(counters, sort_keys=True), flush=True)
    print("Report:", output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(required=True)
    fresh = modes.add_parser('init', help='Fresh builds on generated files or a read-only directory')
    fresh.add_argument('--root', type=Path, help='Use an existing directory instead of generated files')
    fresh.add_argument('--exclude-dir', action='append', help='With --root, default: @eaDir only')
    fresh.set_defaults(run=init, output='native-init-benchmark.json')

    changed = modes.add_parser('diff', help='Add, rename and delete files; verify results and count writes')
    changed.add_argument('--scope', choices=['full', 'folder'], default='full')
    changed.add_argument('--jobs', type=int, default=1)
    changed.add_argument('--distributed', action='store_true',
                         help='Delete one file per directory with shared filename grams')
    changed.set_defaults(run=diff, output='updatedb-diff-benchmark.json')

    reuse = modes.add_parser('unchanged', help='No-op updates on copies of existing databases')
    reuse.add_argument('--config', required=True)
    reuse.add_argument('--warmup', type=int, default=2)
    reuse.add_argument('--jobs', type=int, nargs='+', default=[1, 4])
    reuse.set_defaults(run=unchanged, output='build/update-benchmark/unchanged.json')

    for mode in (fresh, changed, reuse):
        mode.add_argument('--before', required=True, type=Path)
        mode.add_argument('--after', default=Path('target/release/fs'), type=Path)
        mode.add_argument('--parent', default=Path.home() / '.cache', type=Path)
        mode.add_argument('--runs', type=int, default=7 if mode is reuse else 5)
        mode.add_argument('--output', type=Path)
        if mode is not reuse:
            mode.add_argument('--files', type=int, default=100000)
            mode.add_argument('--per-directory', type=int, default=100 if mode is fresh else 100000)

    args = parser.parse_args()
    if args.run is not unchanged and min(args.files, args.per_directory, args.runs) < 1:
        parser.error('files, per-directory and runs must be positive')
    if args.run is diff and args.jobs < 1:
        parser.error('jobs must be positive')
    binaries = {'before': args.before.resolve(strict=True), 'after': args.after.resolve(strict=True)}
    parent, output = args.parent.resolve(), args.output.resolve()
    if args.run is init and args.root:
        args.root = args.root.resolve(strict=True)
        if not args.root.is_dir() or any(p == args.root or args.root in p.parents for p in (parent, output)):
            parser.error('root must be a directory; index storage and output must be outside it')
    parent.mkdir(parents=True, exist_ok=True)
    output.parent.mkdir(parents=True, exist_ok=True)
    args.run(args, parser, binaries, parent, output)


if __name__ == '__main__':
    main()
