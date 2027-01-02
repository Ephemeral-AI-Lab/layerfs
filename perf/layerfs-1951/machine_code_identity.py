#!/usr/bin/env python3
"""Verify instruction-level machine-code identity between two pairs of ELF binaries.

Used to justify reusing a completed one-sample-per-case benchmark measurement
when only link-time layout or a codegen-equivalent source spelling changed.

For every function symbol listed by `nm -S -n -C` (type `t`/`T`):
  - its byte size multiset across same-name symbols must match, and
  - its instruction text multiset from `objdump -d --no-show-raw-insn` must match.

Each instruction string is compared after removing ONLY link/layout-dependent
disassembly metadata, never instruction operands:
  - objdump's trailing `# ...` and `<symbol>` comments (the latter carry random
    `.llvm.<hash>` internal-linkage suffixes),
  - the bare hex branch/call target address before `<symbol>`,
  - PC-relative displacements `0x...(%rip)`, and
  - absolute address immediates `$0x...` (>= 6 hex digits).
All immediate constants (other than absolute addresses), struct-field offsets,
register names, scales and instruction counts are compared verbatim.
"""
import argparse
import bisect
import collections
import hashlib
import json
import pathlib
import re
import subprocess
import sys

RIP_DISP = re.compile(r"[-+]?0x[0-9a-f]+\(%rip\)")
ABS_ADDR = re.compile(r"\$0x[0-9a-f]{6,}\b")
SYM_ANNOT = re.compile(r"\s*<[^>]*>\s*$")
LINE_RE = re.compile(r"^\s*([0-9a-f]+):\s+(\S.*)$")


def clean_ins(ins):
    s = SYM_ANNOT.sub("", ins.strip())
    s = re.sub(r"^(\S+)\s+[0-9a-f]{4,}\s*$", r"\1 TARGET", s)
    s = RIP_DISP.sub("RIP(%rip)", s)
    s = ABS_ADDR.sub("$ADDR", s)
    return s


def extract(path):
    nm_out = subprocess.run(
        ["nm", "-S", "-n", "-C", path], capture_output=True, text=True, check=True
    ).stdout
    syms = []
    for line in nm_out.splitlines():
        p = line.split(None, 3)
        if len(p) == 4 and p[2] in ("t", "T"):
            syms.append((int(p[0], 16), int(p[1], 16), p[3]))
    starts = [a for a, _, _ in syms]
    dis = subprocess.run(
        ["objdump", "-d", "--no-show-raw-insn", path], capture_output=True, text=True, check=True
    ).stdout
    segs = collections.defaultdict(list)
    for line in dis.splitlines():
        m = LINE_RE.match(line)
        if not m:
            continue
        addr = int(m.group(1), 16)
        idx = bisect.bisect_right(starts, addr) - 1
        if idx < 0:
            continue
        segs[starts[idx]].append(re.sub(r"\s+#.*$", "", m.group(2).strip()))
    by_name = collections.defaultdict(list)
    for addr, size, name in syms:
        by_name[name].append((size, tuple(clean_ins(x) for x in segs.get(addr, []))))
    return by_name


def compare(pa, pb):
    a, b = extract(pa), extract(pb)
    only_a = sorted(set(a) - set(b))
    only_b = sorted(set(b) - set(a))
    size_mm, seq_mm = [], []
    for name in sorted(set(a) & set(b)):
        la, lb = a[name], b[name]
        if sorted(x[0] for x in la) != sorted(x[0] for x in lb):
            size_mm.append(name)
            continue
        if collections.Counter(la) != collections.Counter(lb):
            seq_mm.append(name)
    return {
        "symbols_a": len(a),
        "symbols_b": len(b),
        "symbols_only_in_a": len(only_a),
        "symbols_only_in_b": len(only_b),
        "byte_size_multiset_mismatches": len(size_mm),
        "instruction_sequence_multiset_mismatches": len(seq_mm),
        "sample_mismatches": (size_mm + seq_mm)[:5],
        "binary_a_sha256": hashlib.sha256(pathlib.Path(pa).read_bytes()).hexdigest(),
        "binary_b_sha256": hashlib.sha256(pathlib.Path(pb).read_bytes()).hexdigest(),
        "identical": not (only_a or only_b or size_mm or seq_mm),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--change-prev", required=True)
    ap.add_argument("--change-final", required=True)
    ap.add_argument("--main-prev", required=True)
    ap.add_argument("--main-final", required=True)
    ap.add_argument("--scale-task", required=True)
    ap.add_argument("--final-task", required=True)
    ap.add_argument("--scale-main", required=True)
    ap.add_argument("--final-main", required=True)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()
    tc = compare(args.change_prev, args.change_final)
    tm = compare(args.main_prev, args.main_final)
    report = {
        "rule": "nm -S -n -C (t/T) + objdump -d --no-show-raw-insn; multiset per demangled symbol name of (byte_size, cleaned instruction sequence); clean removes only objdump comments, bare hex branch target, (%rip) displacement and $0x absolute addresses",
        "script_sha256": hashlib.sha256(pathlib.Path(__file__).read_bytes()).hexdigest(),
        "provenance": {
            "scale_small_task_commit": args.scale_task,
            "scale_small_main_commit": args.scale_main,
            "final_task_commit": args.final_task,
            "final_main_commit": args.final_main,
        },
        "time_change": tc,
        "time_main": tm,
        "all_identical": tc["identical"] and tm["identical"],
    }
    pathlib.Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({k: v for k, v in report.items() if k != "rule"}, indent=2))
    sys.exit(0 if report["all_identical"] else 1)


if __name__ == "__main__":
    main()
