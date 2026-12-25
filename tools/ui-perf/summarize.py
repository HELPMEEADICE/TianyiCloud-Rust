"""Compare per-process CSV traces. Values are medians of trial-level metrics."""
import argparse
import csv
from collections import defaultdict
from math import ceil
from pathlib import Path
from statistics import median

MIB = 1024 * 1024


def metrics(file):
    case = file.stem.rsplit("-", 1)[0]
    phases = {}
    timings = defaultdict(list)
    returns = []
    samples = []
    with file.open(newline="") as raw:
        for row in csv.DictReader(raw):
            at = float(row["seconds"])
            event = row["event"].split()
            if not event:
                samples.append((at, int(row["private"]), int(row["working_set"])))
            elif event[0] == "phase":
                phases[event[1]] = at
            elif event[0] == "time":
                timings[event[1]].append(int(event[2]) / 1000)
                if event[1] == "elapsed":
                    phases["end"] = at
                elif event[1].startswith("page-") and event[1].endswith("-0"):
                    # Bookmark time relative to the page switch, not frame completion.
                    returns.append(at - int(event[2]) / 1_000_000)
    if "end" not in phases:
        raise ValueError(f"Incomplete trace: {file}")
    results = {}
    for col, kind in [(1, "private"), (2, "rss")]:
        def window(start, end, column=col):
            return [s[column] / MIB for s in samples if start <= s[0] < end]

        # Avoid startup/shutdown transients. Record a local initial value per trial.
        begin = phases["start"]
        peak = max(window(begin, phases.get("logout", phases["end"])))
        results[f"peak {kind} MiB"] = peak
        before = window(begin - .2, begin)
        if before:
            results[f"increment {kind} MiB"] = peak - median(before)
        for stage, next_stage in [("initial", "navigation"), ("return", "logout"),
                                  ("list-rest", "logout"), ("logout", "end")]:
            if stage in phases:
                end = phases[next_stage]
                last = 10 if stage in ("initial", "return") else 1
                results[f"{stage} {kind} MiB"] = median(window(max(end - last, phases[stage]), end))
        for index, start in enumerate(returns, 1):
            pause = window(start + .20, start + .27)
            if pause:
                results[f"cycle {index} {kind} MiB"] = median(pause)
    if "select" in timings:
        values = sorted(timings["select"])
        results["select P95 ms"] = values[ceil(.95 * len(values)) - 1]
    if "transfer" in timings:
        results["download MiB/s"] = 128 * int(case[8:]) * 1000 / timings["transfer"][0]
    if "ready" in timings:
        results["ready ms"] = timings["ready"][0]
    for first, name in [(True, "first"), (False, "repeat")]:
        pages = [v for k, values in timings.items() if k.startswith("page-")
                 and k.startswith("page-0-") == first for v in values]
        if pages:
            results[f"{name} page ms"] = median(pages)
    return results


def read(directory):
    result = defaultdict(list)
    for file in sorted(directory.glob("*-*.csv")):
        case = file.stem.rsplit("-", 1)[0]
        for key, value in metrics(file).items():
            result[case, key].append(value)
    if not result:
        raise ValueError(f"No traces found in {directory}")
    return result


def compare(before, after):
    print("| Case | Metric | n | Before [min, max] | After [min, max] | Delta | Change |")
    print("|---|---|---:|---:|---:|---:|---:|")

    def show(values):
        return f"{median(values):.2f} [{min(values):.2f}, {max(values):.2f}]"

    for case, key in before:
        a, b = before[case, key], after.get((case, key))
        if not b:
            raise ValueError(f"Missing candidate value for {case} {key}")
        delta = median(b) - median(a)
        percent = f"{100 * delta / median(a):+.1f}%" if median(a) else "—"
        print(f"| {case} | {key} | {len(a)}/{len(b)} | {show(a)} | {show(b)} | {delta:+.2f} | {percent} |")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    args = parser.parse_args()
    compare(read(args.before), read(args.after))
