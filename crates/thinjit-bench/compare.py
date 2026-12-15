#!/usr/bin/env python3
"""Alternate two release builds of thinjit-bench on one Linux CPU with perf."""

import argparse
import os
from pathlib import Path
import statistics
import subprocess


def measure(binary, name, mode, count):
    cmd = ["perf", "stat", "-x,", "-e", "cycles:u,instructions:u",
           binary, mode, str(count), name]
    r = subprocess.run(cmd, capture_output=True, text=True, env=dict(os.environ, LC_ALL="C"))
    if r.returncode:
        raise SystemExit(r.stderr)
    # Hybrid CPUs can print both cpu_core and cpu_atom. The unused PMU
    # prints <not counted>. Require a nonzero count for each event.
    counts = {"cycles": 0, "instructions": 0}
    for line in r.stderr.splitlines():
        fields = line.split(",")
        if len(fields) >= 3 and fields[0].strip().isdigit():
            for event in counts:
                if event in fields[2]:
                    counts[event] += int(fields[0])
    if not all(counts.values()):
        raise SystemExit(f"missing hardware counts for {name}\n{r.stderr}")
    return counts["cycles"], counts["instructions"]


def repetitions(name, phase):
    # Fixed work on both builds. Amortize startup even for the short cases.
    if phase == "compile":
        return {"large": 200, "region": 2000, "mixed": 4000, "pressure": 4000}.get(name, 20000)
    return {"region": 30000, "pressure": 600, "collatz": 600}.get(name, 2000)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cpu", type=int, required=True)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--phase", choices=["run", "compile", "both"], default="run")
    parser.add_argument("old", type=Path)
    parser.add_argument("new", type=Path)
    parser.add_argument("cases", nargs="*")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    if args.cpu not in os.sched_getaffinity(0):
        parser.error("choose a CPU in the current affinity mask")
    os.sched_setaffinity(0, {args.cpu})
    binaries = [args.old.resolve(), args.new.resolve()]
    lists = [subprocess.check_output([b, "--list", *args.cases], text=True) for b in binaries]
    if lists[0] != lists[1]:
        parser.error("different workload lists, use the same benchmark source for both builds")
    phases = ["run", "compile"] if args.phase == "both" else [args.phase]
    for phase in phases:
        print(f"{phase:16}   cycles/op (old → new)   instructions/op (old → new)  cycles   instr")
        ratios = []
        mode = "--repeat" if phase == "run" else "--compile-repeat"
        for line in lists[0].splitlines():
            name = line.split()[0]
            count = repetitions(name, phase)
            samples = [[], []]
            for i in range(args.runs):
                for k in (i % 2, 1 - i % 2):
                    samples[k].append(measure(binaries[k], name, mode, count))
            (a, b), (c, d) = [
                [statistics.median(v) / count for v in zip(*runs)] for runs in samples
            ]
            ratios.append((c / a, d / b))
            print(f"{name:16} {a:10.0f} → {c:10.0f} {b:13.0f} → {d:12.0f} "
                  f"{c / a:7.3f}x {d / b:6.3f}x", flush=True)
        cycles, instructions = map(statistics.geometric_mean, zip(*ratios))
        print(f"Geometric mean over {len(ratios)} cases: cycles {cycles:.3f}x, "
              f"instructions {instructions:.3f}x")


if __name__ == "__main__":
    main()
