"""Print the predeclared #549 schedule or compare completed observations in that order."""

import argparse
import json
from pathlib import Path
from statistics import median


def schedule(pairs):
    yield "main"
    yield "main"
    arms = ("main", "phase2", "combined")
    for i in range(pairs):
        yield from arms[::-1] if i % 2 else arms


def observations(rows):
    metrics = {"session_ns": rows[-1]["active_ns"], "peak_kib": max(r.get("peak_kib") or 0 for r in rows)}
    for r in rows:
        event = r["event"]
        if event == "begin":
            turn = r["turn"]
            n = 0
        elif event == "exec":
            n += 1
            metrics[f"turn{turn}.scan{n}.exec_ns"] = r["ns"]
        elif event == "verified":
            key = f"turn{turn}.scan{n}"
            metrics[f"{key}.requests"] = r["requests"]
            metrics[f"{key}.directories"] = r["opcodes"]["readdir"] + r["opcodes"]["readdirplus"]
            for k, v in r["store"].items():
                metrics[f"{key}.{k}"] = v
        elif event in ("mount", "commit", "unmount", "edit"):
            metrics[f"turn{turn}.{event}_ns"] = r["ns"]
            if event == "commit":
                metrics["commit_cpu_ns"] = r["after"]["cpu_ns"] - r["before"]["cpu_ns"]
        elif event == "call":
            metrics[f"turn{turn}.active_ns"] = r["active_ns"]
        elif event == "mounted":
            metrics[f"turn{turn}.idle_kib"] = r["memory"]["VmRSS"]
        elif event in ("unmounted", "quiet"):
            metrics[f"{event}_kib"] = r["memory"]["VmRSS"]
    return metrics


def paired(ctrl, baseline, candidate):
    delta = [b - a for a, b in zip(baseline, candidate, strict=True)]
    ratios = [(b - a) / a for a, b in zip(baseline, candidate, strict=True) if a]
    change = median(ratios) if len(ratios) == len(delta) else None
    spread = abs(ctrl[1] - ctrl[0]) / min(ctrl) if min(ctrl) > 0 else None
    return {
        "controls": ctrl,
        "control_spread": spread,
        "baseline": baseline,
        "candidate": candidate,
        "baseline_median": median(baseline),
        "candidate_median": median(candidate),
        "differences": delta,
        "median_difference": median(delta),
        "median_fraction": change,
        "inconclusive": spread is None or change is None or spread > min(0.05, abs(change)),
    }


def report(root, pairs):
    identities = {}
    samples = {arm: [] for arm in ("main", "phase2", "combined")}
    controls = []
    reference = None
    for index, arm in enumerate(schedule(pairs)):
        path = root / f"{index:02}-{arm}" / "events.jsonl"
        rows = list(map(json.loads, path.read_text().splitlines()))
        if rows[-1]["event"] != "complete" or rows[0]["arm"] != arm:
            raise ValueError(f"failed or wrong arm at {path}")
        meta = rows[0].copy()
        identity = [meta.pop(k) for k in ("arm", "source", "fuser", "probe")]
        if identities.setdefault(arm, identity) != identity:
            raise ValueError(f"arm identity changed at {path}")
        meta["memory_limit"] = meta.pop("cgroup")["max"]
        meta["outputs"] = [r["sha256"] for r in rows if r["event"] == "verified"]
        meta["cold"] = [r["data_resident"] for r in rows if r["event"] == "cold"]
        if not meta["outputs"] or meta["cold"] != [0]:
            raise ValueError(f"missing verified outputs or eviction at {path}")
        if reference is None:
            reference = meta
        if meta != reference:
            raise ValueError(f"unmatched configuration or outputs at {path}")
        (controls if index < 2 else samples[arm]).append(observations(rows))
    if len({i[-1] for i in identities.values()}) != 3:
        raise ValueError("expected three distinct probe executables")
    print(json.dumps({"case": reference, "identities": identities, "pairs": pairs}))
    for old, new in (("main", "phase2"), ("phase2", "combined"), ("main", "combined")):
        for metric in controls[0]:

            def values(group, metric=metric):
                return [r[metric] for r in group]

            result = paired(values(controls), values(samples[old]), values(samples[new]))
            print(json.dumps(dict(old=old, new=new, metric=metric, **result)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, nargs="?", help="without a results directory, print the plan")
    parser.add_argument("--pairs", type=int, choices=(3, 5), default=3)
    args = parser.parse_args()
    if args.root is None:
        for i, arm in enumerate(schedule(args.pairs)):
            print(f"{i:02}-{arm}", arm)
    else:
        report(args.root, args.pairs)
