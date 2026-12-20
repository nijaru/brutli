#!/usr/bin/env python3
"""Compare the working tree to a Git revision or a local Go Brotli checkout."""

import argparse
import csv
import os
import random
import subprocess
import sys
import tempfile
from pathlib import Path
from statistics import median

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]


def run(*args, cwd=ROOT, data=None):
    return subprocess.check_output(args, cwd=cwd, input=data)


def build_rust(src, binary):
    lib = binary.with_name(f"lib{binary.name}.rlib")
    rustc = ("rustc", "--edition=2024", "-O")
    run(
        *rustc,
        "--crate-type=rlib",
        "--crate-name=brutli",
        src / "src/lib.rs",
        "-o",
        lib,
    )
    run(*rustc, HERE / "main.rs", "--extern", f"brutli={lib}", "-o", binary)


def benchmark(binary, mode, q, count, payload, expected):
    # File-backed stdio lets wait4 collect macOS peak RSS without pipe deadlocks.
    with (
        tempfile.TemporaryFile() as src,
        tempfile.TemporaryFile() as out,
        tempfile.TemporaryFile() as log,
    ):
        src.write(payload)
        src.seek(0)
        cmd = [binary, mode, str(q), str(count), str(len(expected))]
        with subprocess.Popen(cmd, stdin=src, stdout=out, stderr=log) as child:
            _, status, usage = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(status)
        log.seek(0)
        if child.returncode:
            raise RuntimeError(log.read().decode(errors="replace"))
        lines = log.readlines()
        # Linux ru_maxrss can include the Python parent's pre-exec footprint.
        rss = usage.ru_maxrss
        if sys.platform == "linux":
            rss = int(lines.pop().split()[1]) * 1024
        times = list(map(int, lines))
        if len(times) != count or min(times) <= 0:
            raise ValueError(f"invalid timing samples for {cmd}")
        out.seek(0)
        result = out.read()
    decoded = result if mode == "decode" else run("brotli", "-dc", data=result)
    if decoded != expected:
        raise ValueError(f"incorrect output for {cmd}")
    return times[0], median(times[1:]), rss, result


def compare(args, tmp):
    peer = tmp / "peer"
    peer.mkdir()
    repo = args.go or ROOT
    rev = (
        run(
            "git",
            "rev-parse",
            "--verify",
            "--end-of-options",
            args.ref + "^{commit}",
            cwd=repo,
        )
        .decode()
        .strip()
    )
    print("baseline:", repo, rev, file=sys.stderr)
    run("tar", "xf", "-", cwd=peer, data=run("git", "archive", rev, cwd=repo))
    candidate, baseline = tmp / "candidate", tmp / "baseline"
    build_rust(ROOT, candidate)
    if args.go:
        run("go", "build", "-mod=readonly", "-o", baseline, HERE / "main.go", cwd=peer)
    else:
        build_rust(peer, baseline)
    files = args.files
    if not files:
        fixtures = tmp / "generated"
        fixtures.mkdir()
        run(candidate, "fixtures", cwd=fixtures)
        files = sorted(fixtures.iterdir())
    rng = random.Random(42)
    writer = csv.writer(sys.stdout)
    fields = ["first_ns", "repeat_ns", "rss_bytes", "wire_bytes"]
    writer.writerow(
        [
            "file",
            "input_bytes",
            "quality",
            "mode",
            *[f"{k}_{f}" for f in fields for k in ("candidate", "baseline", "ratio")],
        ]
    )
    for file in files:
        data = file.read_bytes()
        for q in args.qualities:
            wire = run("brotli", "-q", str(q), "-c", data=data)
            encoded = {}
            for mode in ("encode", "reset", "decode"):
                payload = wire if mode == "decode" else data
                samples = {candidate: [], baseline: []}
                count = 11 if mode == "decode" or q < 10 else 4
                for _ in range(args.rounds):
                    for binary in rng.sample(list(samples), 2):
                        first, repeat, rss, result = benchmark(
                            binary, mode, q, count, payload, data
                        )
                        if (
                            mode != "decode"
                            and encoded.setdefault(binary, result) != result
                        ):
                            raise ValueError(
                                f"inconsistent encoding: {file} Q{q} {binary}"
                            )
                        samples[binary].append(
                            (
                                first,
                                repeat,
                                rss,
                                len(wire if mode == "decode" else result),
                            )
                        )
                row = [file.name, len(data), q, mode]
                for a, b in zip(zip(*samples[candidate]), zip(*samples[baseline])):
                    x, y = median(a), median(b)
                    row.extend([x, y, round(x / y, 4)])
                writer.writerow(row)
                sys.stdout.flush()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--go", type=Path, help="use a local github.com/nijaru/brotli repo as baseline"
    )
    parser.add_argument(
        "--ref", default="HEAD", help="baseline commit in the selected repository"
    )
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument(
        "-q",
        "--quality",
        dest="qualities",
        type=int,
        action="append",
        choices=range(12),
    )
    parser.add_argument(
        "files", nargs="*", type=Path, help="default: generated fixtures"
    )
    args = parser.parse_args()
    if sys.platform not in ("darwin", "linux") or args.rounds < 1:
        parser.error("requires macOS or Linux and a positive round count")
    args.qualities = args.qualities or range(12)
    with tempfile.TemporaryDirectory() as tmp:
        compare(args, Path(tmp).resolve())


if __name__ == "__main__":
    main()
