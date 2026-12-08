#!/usr/bin/env python3
"""Compare updatedb binaries on the same isolated corpus and changes.

Timings include CLI startup, scan, index commit and stats refresh.
Row-write counters run separately so triggers do not distort timings.
"""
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


def inventory(command, expected):
    _, data, _ = run(command + ["search", "-0", "*"])
    actual = data.split(b"\0")[:-1]
    assert len(actual) == len(expected) and set(actual) == expected
    for pattern in ("soil", "renamed_unique", "added_unique", "does_not_exist_xyz"):
        _, data, _ = run(command + ["search", "-0", pattern])
        actual = data.split(b"\0")[:-1]
        reference = {p for p in expected if pattern.encode() in p}
        assert len(actual) == len(reference) and set(actual) == reference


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


def write_config(path, root, db):
    path.write_text(
        "engine=\"rust\"\noutdir=" + json.dumps(str(db.parent)) +
        "\n[[index]]\nname=\"bench\"\nroot=" + json.dumps(str(root)) +
        "\ndatabase=" + json.dumps(str(db)) + "\n",
        encoding="utf-8",
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", required=True)
    parser.add_argument("--after", default="target/release/fs")
    parser.add_argument("--files", type=int, default=100000)
    parser.add_argument("--per-directory", type=int, default=100000)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--jobs", type=int, default=1)
    parser.add_argument("--parent", default=str(Path.home() / ".cache"))
    parser.add_argument("--output", default="updatedb-diff-benchmark.json")
    parser.add_argument("--scope", choices=["full", "folder"], default="full")
    parser.add_argument("--warm-block-cache", action="store_true")
    args = parser.parse_args()
    if min(args.files, args.per_directory, args.runs, args.jobs) < 1:
        parser.error("files, per-directory, runs and jobs must be positive")
    parent = Path(args.parent).resolve()
    parent.mkdir(parents=True, exist_ok=True)
    output = Path(args.output).resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    binaries = {k: Path(v).resolve(strict=True) for k, v in
                (("before", args.before), ("after", args.after))}
    report = {
        "platform": platform.platform(),
        "files": args.files,
        "per_directory": args.per_directory,
        "runs": args.runs,
        "jobs": args.jobs,
        "scope": args.scope,
        "warm_block_cache": args.warm_block_cache,
        "note": "Warm filesystem cache; alternating binaries; fresh baseline DB "
                "copy for each trial. Row-write triggers measured separately.",
        "binaries": {k: {"sha256": hashlib.sha256(p.read_bytes()).hexdigest(),
                         "version": run([str(p), "--version"])[1].decode().strip()}
                     for k, p in binaries.items()},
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
            path = directory / f"soil_station_{i:09d}_2024.nc"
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
        seed = base / "seed"
        seed.mkdir()
        db = seed / "bench.db"
        config = seed / "config.toml"
        write_config(config, root, db)
        command = [str(binaries["before"]), "-c", str(config)]
        run(command + ["updatedb", "--engine", "rust", "--no-progress",
                       "-j", str(args.jobs)])
        inventory(command, expected)
        seeds = {"before": db, "after": db}
        if args.warm_block_cache:
            candidate = base / "candidate_seed"
            candidate.mkdir()
            candidate_db = candidate / "bench.db"
            shutil.copyfile(db, candidate_db)
            candidate_config = candidate / "config.toml"
            write_config(candidate_config, root, candidate_db)
            candidate_command = [str(binaries["after"]), "-c", str(candidate_config)]
            elapsed, _, diagnostics = run(candidate_command + [
                "updatedb", "--engine", "rust", "--no-progress",
                "--folder", str(original.parent), "-j", str(args.jobs)])
            inventory(candidate_command, expected)
            seeds["after"] = candidate_db
            with sqlite3.connect(candidate_db) as conn:
                has_cache = conn.execute(
                    "SELECT count(*) FROM sqlite_schema WHERE name='update_block_cache'"
                ).fetchone()[0]
                cache_groups, cache_bytes = conn.execute(
                    "SELECT count(*), coalesce(sum(length(data)),0) FROM update_block_cache"
                ).fetchone() if has_cache else (0, 0)
            report["cache_seed"] = {"seconds": elapsed, "diagnostics": diagnostics,
                                    "groups": cache_groups, "payload_bytes": cache_bytes}
            if min(args.files, args.per_directory) >= 4096:
                assert cache_groups > 0, "large-directory cache did not populate"
        report["seed_database_bytes"] = {label: path.stat().st_size
                                         for label, path in seeds.items()}
        print("seed:", json.dumps({key: report[key] for key in
                                  ("seed_database_bytes", "cache_seed") if key in report}),
              flush=True)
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
                        trial_db = storage / "bench.db"
                        shutil.copyfile(seeds[label], trial_db)
                        trial_config = storage / "config.toml"
                        write_config(trial_config, root, trial_db)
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


if __name__ == "__main__":
    main()
