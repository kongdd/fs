#!/usr/bin/env python3
"""Benchmark search and indexing on generated files or a read-only directory."""
import argparse
import collections
import fnmatch
import hashlib
import json
import os
import pathlib
import platform
import shutil
import statistics
import subprocess
import tempfile
import time
from datetime import datetime, timezone

import common as bench


def distribution(samples):
    milliseconds = [sample['seconds'] * 1000 for sample in samples]
    return {'p50_ms': statistics.median(milliseconds),
            'p95_ms': bench.percentile(milliseconds, .95),
            'max_peak_rss_kib': max(sample['peak_rss_kib'] or 0 for sample in samples) or None}


def queries_for(expected, synthetic):
    if synthetic:
        return [
            ('rare', '0000123', lambda p, n: b'0000123' in n, None),
            ('common', 'soil', lambda p, n: b'soil' in n, None),
            ('and', 'soil 2024', lambda p, n: b'soil' in n and b'2024' in n, None),
            ('missing', 'does_not_exist_xyz', lambda p, n: b'does_not_exist_xyz' in n, None),
            ('short', 'nc', lambda p, n: b'nc' in n, None),
            ('glob', '*rain*.tif', lambda p, n: fnmatch.fnmatchcase(n, b'*rain*.tif'), None),
            ('limited', 'soil', lambda p, n: b'soil' in n, 50),
        ]
    names = {path: path.rsplit(b'/', 1)[-1].lower() for path in expected}
    frequencies = collections.Counter(names.values())
    rare = next((name for name in sorted(frequencies) if frequencies[name] == 1 and len(name) >= 12
                 and all(c in b'abcdefghijklmnopqrstuvwxyz0123456789_.-' for c in name)), None)
    queries = [
        ('rare', rare.decode() if rare else '', lambda p, n: rare in n, None),
        ('common', 'readme', lambda p, n: b'readme' in n, None),
        ('soil', 'soil', lambda p, n: b'soil' in n, None),
        ('and', 'readme md', lambda p, n: b'readme' in n and b'md' in n, None),
        ('or', 'soil | rain', lambda p, n: b'soil' in n or b'rain' in n, None),
        ('missing', 'fs_missing_7e39af3b', lambda p, n: b'fs_missing_7e39af3b' in n, None),
        ('short', 'py', lambda p, n: b'py' in n, None),
        ('glob', '*.csv', lambda p, n: fnmatch.fnmatchcase(n, b'*.csv'), None),
        ('extension', 'ext:py', lambda p, n: n.endswith(b'.py'), None),
        ('path', 'path:USGS', lambda p, n: b'usgs' in p.lower(), None),
        ('limited', 'readme', lambda p, n: b'readme' in n, 50),
        ('all', '*', lambda p, n: True, None),
        ('negation', '!py', lambda p, n: b'py' not in n, None),
        ('short_limited', 'py', lambda p, n: b'py' in n, 50),
        ('regex_scan', '.*py.*', lambda p, n: b'py' in n, None),
    ]
    if rare is None:
        queries = [query for query in queries if query[0] != 'rare']
    return queries


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument('--root', help='Existing directory; never modified')
    source.add_argument('--files', type=int, help='Generate this many files and time a rename')
    parser.add_argument('--settle', type=float, default=3, help='Pause before queries, in seconds')
    parser.add_argument('--fs', default='target/release/fs')
    parser.add_argument('--before', help='Compare saved Rust executable against --fs on the same native DB')
    parser.add_argument('--with-plocate', action='store_true', help='Also query plocate in the same --before run (three-way comparison)')
    parser.add_argument('--parent', default=str(pathlib.Path.cwd()), help='Index storage, outside --root; prefer the same filesystem')
    parser.add_argument('--exclude-dir', action='append', default=None, help='Default: @eaDir only; .git/dependencies/builds remain included')
    parser.add_argument('--init-runs', type=int, default=3)
    parser.add_argument('--update-runs', type=int, default=5)
    parser.add_argument('--runs', type=int, default=21, help='Repeated query samples, excluding first and warmups')
    parser.add_argument('--warmup', type=int, default=3)
    parser.add_argument('--native-only', action='store_true')
    parser.add_argument('--query', action='append', help='Run only these query labels (repeatable); default: all')
    parser.add_argument('--output', default='search-benchmark.json')
    args = parser.parse_args()
    if min(args.init_runs, args.update_runs, args.runs) < 1 or args.warmup < 0:
        parser.error('run counts must be positive, warmup must be nonnegative')
    if args.with_plocate and (not args.before or args.native_only):
        parser.error('--with-plocate requires --before and cannot be combined with --native-only')
    if args.settle < 0 or (args.files is not None and args.files < 1):
        parser.error('settle must be nonnegative and files must be positive')
    if args.files is not None and args.exclude_dir:
        parser.error('--exclude-dir requires --root')
    parent = pathlib.Path(args.parent).resolve(strict=True)
    output = pathlib.Path(args.output).resolve()
    if not parent.is_dir():
        parser.error('parent must be a directory')
    if args.root is not None:
        root = pathlib.Path(args.root).resolve(strict=True)
        if not root.is_dir() or any(p == root or root in p.parents for p in (parent, output)):
            parser.error('root must be a directory; storage and report must be outside it')
        benchmark(args, parser, root, parent, output)
    else:
        with tempfile.TemporaryDirectory(prefix='fs-corpus-', dir=parent) as tmp:
            root = pathlib.Path(tmp) / 'files'
            bench.generate(root, args.files)
            benchmark(args, parser, root, parent, output)


def benchmark(args, parser, root, parent, output):
    exclusions = args.exclude_dir if args.exclude_dir is not None else ['@eaDir']
    if any('/' in name or not name for name in exclusions):
        parser.error('exclude-dir must be a nonempty basename')
    binary = str(pathlib.Path(args.fs).resolve(strict=True))
    before = str(pathlib.Path(args.before).resolve(strict=True)) if args.before else None
    engines = ['before', 'after'] if before else (['rust'] if args.native_only else ['rust', 'plocate'])
    if args.with_plocate:
        engines.append('plocate')

    def engine_order(trial):
        if len(engines) == 2:
            return engines if trial % 2 == 0 else list(reversed(engines))
        start = trial % len(engines)
        order = engines[start:] + engines[:start]
        return order if (trial // len(engines)) % 2 == 0 else list(reversed(order))

    binaries = {engine: before if engine == 'before' else binary for engine in engines}
    backends = {engine: 'plocate' if engine == 'plocate' else 'rust' for engine in engines}
    tools = {name: shutil.which(name) for name in ['plocate', 'updatedb']}
    if ((not before and not args.native_only) or args.with_plocate) and not all(tools.values()):
        parser.error('plocate and updatedb required for comparison; otherwise use --native-only')
    report = {'started_utc': datetime.now(timezone.utc).isoformat(),
              'root': str(root), 'storage_parent': str(parent), 'exclude_dirs': exclusions,
              'platform': platform.platform(), 'cpu_count': os.cpu_count(),
              'load_start': os.getloadavg(), 'binary': binary,
              'binary_sha256': hashlib.sha256(pathlib.Path(binary).read_bytes()).hexdigest(),
              'version': subprocess.check_output([binary, '--version'], text=True).strip(),
              'tools': tools, 'rss_tool': bench.GNU_TIME,
              'init_runs': args.init_runs, 'update_runs': args.update_runs,
              'query_runs': args.runs, 'warmups': args.warmup,
              'query_order': 'Two engines alternate; three engines rotate through all six permutations.',
              'note': 'Read-only source. No caches cleared; inventory warms directory metadata before builds. Fresh DB each init, alternating engine order. CLI timings include process startup, output to a temporary file, GNU time. Stats queried separately. Queries use default Everything ASCII-insensitive basename semantics (path: explicitly uses full path), except regex_scan which uses --regex with default basename scope. P50/P95 exclude first query and warmups. Source inventory verified again at end. RSS is GNU time peak, not summed process-tree RSS.',
              'engines': {engine: {'init': [], 'unchanged_update': [], 'queries': {}} for engine in engines}}
    if args.files:
        report['files'] = args.files
        report['note'] = report['note'].replace('Read-only source.', 'Generated corpus with one rename.')
    if before:
        report['before_binary_sha256'] = hashlib.sha256(pathlib.Path(before).read_bytes()).hexdigest()
        report['note'] += ' Before/after queries share the final after native DB; both versions verify its full inventory.'
    if pathlib.Path('/proc/cpuinfo').exists():
        report['cpu_model'] = next((line.split(':', 1)[1].strip() for line in pathlib.Path('/proc/cpuinfo').read_text().splitlines() if line.startswith('model name')), None)

    def save():
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(json.dumps(report, indent=2, ensure_ascii=True) + '\n')

    start = time.perf_counter()
    expected, directories, pruned = bench.snapshot(root, exclusions)
    universes = {engine: expected if backends[engine] == 'rust'
                 else (expected - {os.fsencode(root)}) | pruned for engine in engines}
    report['index_semantics'] = 'Rust includes root and omits pruned directory markers; updatedb omits root but retains pruned directory markers. Exact per-engine inventories are validated, not silently normalized.'
    report['inventory'] = {'entries': len(expected), 'directories': directories,
                           'non_directory_entries': len(expected) - directories,
                           'pruned_directory_markers': len(pruned),
                           'engine_entries': {engine: len(universes[engine]) for engine in engines},
                           'seconds': time.perf_counter() - start,
                           'sha256': hashlib.sha256(b'\0'.join(sorted(expected))).hexdigest()}
    print('inventory', report['inventory'], flush=True)
    save()
    with tempfile.TemporaryDirectory(prefix='fs-real-bench-', dir=str(parent)) as temporary:
        base = pathlib.Path(temporary)
        commands = {}
        databases = {}
        for trial in range(args.init_runs):
            for engine in engine_order(trial):
                storage = base / engine
                if storage.exists():
                    shutil.rmtree(storage)
                storage.mkdir()
                config, database = bench.configure(storage, root, exclude_dirs=exclusions)
                command = [binaries[engine], '-c', str(config)]
                commands[engine], databases[engine] = command, database
                sample, _ = bench.measure(command + ['index', 'update', '--engine', backends[engine], '--no-progress'])
                subprocess.run(command + ['stats'], check=True, capture_output=True)
                sample.update({'trial': trial, 'index_bytes': database.stat().st_size,
                               'stats_bytes': database.with_name('stats.db').stat().st_size})
                data = subprocess.check_output(command + ['search', '-0', '*'])
                bench.check(data, universes[engine], (engine, 'init', trial))
                report['engines'][engine]['init'].append(sample)
                print(engine, 'init', sample, flush=True)
                save()
        for trial in range(args.update_runs):
            for engine in engine_order(trial):
                sample, _ = bench.measure(commands[engine] + ['index', 'update', '--engine', backends[engine], '--no-progress'])
                report['engines'][engine]['unchanged_update'].append(sample)
                print(engine, 'unchanged_update', trial, sample, flush=True)
            save()
        if args.files:
            # Only generated corpora are writable. Force a different whole-second stamp.
            original = root / 'group_00000/soil_station_0000000_2024.nc'
            renamed = original.with_name('soil_renamed_0000000_2024.nc')
            stamp = original.parent.stat().st_mtime - 2
            original.rename(renamed)
            os.utime(original.parent, (stamp, stamp))
            expected.remove(os.fsencode(original))
            expected.add(os.fsencode(renamed))
            for engine in engines:
                command = commands[engine]
                sample, _ = bench.measure(command + ['index', 'update', '--engine', backends[engine], '--no-progress'])
                report['engines'][engine]['one_directory_changed'] = sample
                universes[engine] = expected if backends[engine] == 'rust' else expected - {os.fsencode(root)}
                bench.check(subprocess.check_output(command + ['search', '-0', '*']), universes[engine], engine)
                subprocess.run(command + ['stats'], check=True, capture_output=True)
        if before:
            # Query both executables against exactly the same persisted index.
            commands['before'] = [before, '-c', commands['after'][2]]
            for engine in ['before', 'after']:
                bench.check(subprocess.check_output(commands[engine] + ['search', '-0', '*']),
                      universes[engine], (engine, 'shared native DB'))
        queries = queries_for(expected, args.files)
        if args.query:
            missing = set(args.query) - {q[0] for q in queries}
            if missing:
                parser.error(f'queries unavailable for this corpus: {sorted(missing)}')
            queries = [query for query in queries if query[0] in args.query]
        report['query_labels'] = [query[0] for query in queries]
        time.sleep(args.settle)
        for label, expression, predicate, limit in queries:
            oracles = {engine: {path for path in universes[engine]
                                if predicate(path, path.rsplit(b'/', 1)[-1].lower())}
                       for engine in engines}

            def query(engine):
                extra = ['-n', str(limit)] if limit is not None else []
                if label == 'regex_scan':
                    extra.append('--regex')
                sample, data = bench.measure(commands[engine] + ['search', '-0'] + extra + [expression])
                bench.check(data, oracles[engine], (engine, label), limit)
                return sample

            first = {engine: query(engine) for engine in engines}
            warmups = {engine: [] for engine in engines}
            for trial in range(args.warmup):
                for engine in engine_order(trial):
                    warmups[engine].append(query(engine))
            samples = {engine: [] for engine in engines}
            for trial in range(args.runs):
                for engine in engine_order(trial):
                    samples[engine].append(query(engine))
            for engine in engines:
                oracle = oracles[engine]
                row = {'expression': expression, 'regex': label == 'regex_scan', 'limit': limit,
                       'matches': min(limit, len(oracle)) if limit else len(oracle),
                       'first_sample': first[engine], 'samples': samples[engine],
                       'warmup_samples': warmups[engine], **distribution(samples[engine])}
                report['engines'][engine]['queries'][label] = row
                print(engine, label, 'P50=%.2fms P95=%.2fms matches=%d' % (row['p50_ms'], row['p95_ms'], row['matches']), flush=True)
            save()
        for engine in engines:
            bench.check(subprocess.check_output(commands[engine] + ['search', '-0', '*']), universes[engine], (engine, 'final'))
            row = report['engines'][engine]
            row['init_summary'] = distribution(row['init'])
            row['update_summary'] = distribution(row['unchanged_update'])
            row['index_bytes'] = databases[engine].stat().st_size
            row['stats_bytes'] = databases[engine].with_name('stats.db').stat().st_size
    final_paths, _, final_pruned = bench.snapshot(root, exclusions)
    if final_paths != expected or final_pruned != pruned:
        raise RuntimeError('source path inventory changed during benchmark; results are not valid')
    if args.root is not None:
        report['source_inventory_unchanged'] = True
    report['load_end'] = os.getloadavg()
    report['finished_utc'] = datetime.now(timezone.utc).isoformat()
    save()
    print('Report:', output, flush=True)


if __name__ == '__main__':
    main()
