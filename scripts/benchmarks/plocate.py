#!/usr/bin/env python3
"""Benchmark configured workloads or compare Everything syntax with plocate."""
import argparse
import json
import os
import platform
import shutil
import signal
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

import common as bench


def measure(command, timeout, count_paths=False):
    with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors:
        start = time.perf_counter()
        process = subprocess.Popen(command, stdout=output, stderr=errors, start_new_session=True)
        def overdue(_signum, _frame):
            raise subprocess.TimeoutExpired(command, timeout)
        previous = signal.signal(signal.SIGALRM, overdue)
        signal.setitimer(signal.ITIMER_REAL, timeout)
        try:
            process.wait()
        except BaseException:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
            raise
        finally:
            signal.setitimer(signal.ITIMER_REAL, 0)
            signal.signal(signal.SIGALRM, previous)
        elapsed = time.perf_counter() - start
        if process.returncode:
            errors.seek(0)
            raise RuntimeError(errors.read(4096).decode(errors="replace"))
        matches = None
        if count_paths:
            output.seek(0)
            matches = sum(chunk.count(b"\0") for chunk in iter(lambda: output.read(65536), b""))
        return {"seconds": elapsed, "matches": matches}


def workload(args, parser):
    if args.runs < 2 or args.limit < 0 or args.timeout <= 0:
        parser.error("runs must be >= 2, limit >= 0, timeout > 0")
    command = [args.fs, "--config", str(Path(args.config).resolve())]
    report = {
        "label": args.label,
        "platform": platform.platform(),
        "machine": platform.machine(),
        "version": subprocess.check_output([args.fs, "--version"], text=True).strip(),
        "config": str(Path(args.config).resolve()),
        "indexes": args.index,
        "limit": args.limit,
        "cache_note": "No caches cleared; first query is not necessarily cold. Output is written to a temporary file.",
        "updates": [],
        "queries": [],
    }
    try:
        if args.update:
            for number in (1, 2):
                print("Timing normal update {}...".format(number), flush=True)
                sample = measure(command + ["updatedb", "--engine", args.engine, "--no-progress"] + args.index, args.timeout)
                report["updates"].append({"kind": "normal", "run": number, **sample})
                print("  {:.3f} s".format(sample["seconds"]), flush=True)
        for folder in args.folder:
            print("Timing partial update: {}...".format(folder), flush=True)
            sample = measure(command + ["updatedb", "--engine", args.engine, "--folder", folder, "--no-progress"], args.timeout)
            report["updates"].append({"kind": "partial", "folder": folder, **sample})
            print("  {:.3f} s (legacy plocate rebuilds the main DB)".format(sample["seconds"]), flush=True)
        for query in args.query:
            search = command + ["locate", "-0"]
            for index in args.index:
                search += ["-d", index]
            if args.limit:
                search += ["-n", str(args.limit)]
            search += ["--", query]
            samples = [measure(search, args.timeout, True) for _ in range(args.runs)]
            repeated = [sample["seconds"] for sample in samples[1:]]
            row = {"pattern": query, "samples": samples, "first_ms": samples[0]["seconds"] * 1000,
                   "repeated_p50_ms": statistics.median(repeated) * 1000,
                   "repeated_p95_ms": bench.percentile(repeated, 0.95) * 1000}
            report["queries"].append(row)
            print("{!r}: first {:.2f} ms; repeated P50 {:.2f} ms, P95 {:.2f} ms; {} matches".format(
                query, row["first_ms"], row["repeated_p50_ms"], row["repeated_p95_ms"], samples[-1]["matches"]), flush=True)
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        report["error"] = str(error)
        raise
    finally:
        Path(args.output).write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        print("Report: {}".format(Path(args.output).resolve()), flush=True)


def everything(args, parser):
    if min(args.files, args.runs) < 1:
        parser.error('files and runs must be positive')
    binary = str(Path(args.fs).resolve())
    plocate = shutil.which('plocate')
    if not plocate:
        parser.error('plocate is required on PATH')
    report = {'platform': platform.platform(), 'files': args.files, 'runs': args.runs,
              'load_start': os.getloadavg(), 'queries': {},
              'note': 'One shared plocate DB. Direct plocate vs fs Everything CLI, both NUL output captured. One warmup per command, alternating order of timed runs, no OS caches cleared. Complete results checked against byte-level oracle; limited results checked for count, uniqueness and membership. NOT comparison omitted because plocate has no NOT predicate; OR and extension-list comparisons use equivalent POSIX regexes since plocate has no OR flag. CLI timings include optional GNU time wrapper. No user config or indexes accessed.'}
    parent = (Path.home() / '.cache').resolve()
    parent.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='fs-everything-bench-', dir=str(parent)) as temporary:
        base = Path(temporary)
        root = base / 'files'
        expected = bench.generate(root, args.files)
        config, database = bench.configure(base, root)
        command = [binary, '-c', str(config)]
        report['build'], _ = bench.measure(command + ['index', 'update', '--engine', 'plocate', '--no-progress'])
        direct = [plocate, '-d', str(database), '-i', '-b', '-0']
        basename = lambda path: path.rsplit(b'/', 1)[-1].lower()
        cases = [
            ('rare', ['0000123'], ['0000123'], lambda path: b'0000123' in basename(path), None),
            ('and', ['soil station'], ['soil', 'station'], lambda path: b'soil' in basename(path) and b'station' in basename(path), None),
            ('or', ['soil | rain'], ['--regex', 'soil|rain'], lambda path: b'soil' in basename(path) or b'rain' in basename(path), None),
            ('not', ['station !soil'], None, lambda path: b'station' in basename(path) and b'soil' not in basename(path), None),
            ('extension', ['ext:nc;tif'], ['--regex', '[.](nc|tif)$'], lambda path: basename(path).endswith((b'.nc', b'.tif')), None),
            ('limit50', ['-n', '50', 'soil'], ['-l', '50', 'soil'], lambda path: b'soil' in basename(path), 50),
        ]
        for name, everything, raw, predicate, limit in cases:
            oracle = {path for path in expected if predicate(path)}
            commands = {'everything': command + ['search', '-0'] + everything}
            if raw is not None:
                commands['plocate'] = direct + raw
            samples = {label: [] for label in commands}

            def query(label):
                sample, output = bench.measure(commands[label])
                bench.check(output, oracle, (name, label), limit)
                return sample

            warmup = {label: query(label) for label in commands}
            for trial in range(args.runs):
                for label in commands if trial % 2 == 0 else reversed(list(commands)):
                    samples[label].append(query(label))
            row = {'matches': min(limit, len(oracle)) if limit else len(oracle), 'commands': {}}
            for label in commands:
                row['commands'][label] = {'p50_ms': statistics.median(s['seconds'] for s in samples[label]) * 1000,
                                          'max_ms': max(s['seconds'] for s in samples[label]) * 1000,
                                          'samples': samples[label], 'warmup': warmup[label]}
            report['queries'][name] = row
            print(name, {label: round(stats['p50_ms'], 2) for label, stats in row['commands'].items()}, flush=True)
    report['load_end'] = os.getloadavg()
    Path(args.output).write_text(json.dumps(report, indent=2) + '\n')
    print('Report:', args.output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(required=True)
    live = modes.add_parser('workload', help='Configured DBs; --update and --folder write to them')
    live.add_argument("--fs", default="fs")
    live.add_argument("--engine", choices=["plocate", "rust"], default="plocate")
    live.add_argument("--config", required=True)
    live.add_argument("--index", action="append", default=[], help="Select a named DB; repeat as needed")
    live.add_argument("--query", action="append", required=True, help="A single search pattern; repeat for different workloads")
    live.add_argument("--runs", type=int, default=10)
    live.add_argument("--limit", type=int, default=50, help="Result limit; 0 measures all matches")
    live.add_argument("--update", action="store_true", help="Time two normal updates (writes configured DBs)")
    live.add_argument("--folder", action="append", default=[], help="Also time a partial update of this folder (writes its DB)")
    live.add_argument("--timeout", type=float, default=3600)
    live.add_argument("--label", default="NAS", help="Describe device, DB storage and execution location")
    live.add_argument("--output", default="fs-benchmark.json")
    live.set_defaults(run=workload)

    isolated = modes.add_parser('everything', help='Compare Everything and plocate on a temporary index')
    isolated.add_argument('--fs', default='target/release/fs')
    isolated.add_argument('--files', type=int, default=100000)
    isolated.add_argument('--runs', type=int, default=7)
    isolated.add_argument('--output', default='everything-benchmark.json')
    isolated.set_defaults(run=everything)
    args = parser.parse_args()
    args.run(args, parser)


if __name__ == '__main__':
    main()
