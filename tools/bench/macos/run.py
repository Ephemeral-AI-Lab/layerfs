#!/usr/bin/env python3
"""One-click macOS benchmark runner wrapping upstream Ephemeral-AI-Lab/layerfs-benchmark."""

from __future__ import annotations

import argparse
from datetime import date
import os
from pathlib import Path
import shutil
import subprocess
import sys

REPO_ROOT = Path(__file__).resolve().parents[3]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tools.bench.macos.env import (
    build_mac_env_dict,
    probe_layerfs_binary,
    probe_mac_host,
    probe_macos_route,
    write_mac_env,
)
from tools.bench.macos.report import collect_suite_reports, write_pr_summary

UPSTREAM_BENCH_REPO = "https://github.com/Ephemeral-AI-Lab/layerfs-benchmark.git"
UPSTREAM_BENCH_COMMIT = "adfa4f4027644c7d336fa33dd5e5486ccd0560dd"
PATCH_PATH = Path(__file__).resolve().parent / "layerfs_benchmark_macos.patch"

CLICK_REPO = "https://github.com/pallets/click.git"
CLICK_COMMIT = "934813e4d421071a1b3db3973c02fe2721359a6e"

BATCH_SUITES: dict[str, tuple[str, ...]] = {
    "fs-workspace-one-shot": (
        "directory-ops",
        "git-status",
        "large-file-edit",
        "tiny-files-read",
        "tiny-files-write",
    ),
    "fs-workspace-lifecycle": (
        "branch-count",
        "concurrent-commits",
        "history-depth",
        "repeat-cycles",
    ),
    "fs-store-calls": (
        "branch-calls",
        "file-reads",
        "file-writes",
        "history-reads",
    ),
    "fs-storage": (
        "compact",
        "compression",
        "dedupe",
        "deltas",
        "history-growth",
    ),
    "fs-basic": (
        "fio",
        "mdtest",
        "smallfile",
    ),
}

PROFILE_BATCHES: dict[str, tuple[str, ...]] = {
    "smoke": ("fs-workspace-one-shot",),
    "author": ("fs-workspace-one-shot", "fs-store-calls"),
    "full": tuple(BATCH_SUITES.keys()),
}


def resolve_suite_plan(
    profile: str,
    batches: list[str] | None = None,
    suites: list[str] | None = None,
) -> list[tuple[str, str, list[str]]]:
    """Return ordered `(batch, suite, extra_args)` entries for the selected profile."""
    if profile == "smoke" and not batches and not suites:
        return [("fs-workspace-one-shot", "tiny-files-read", ["--case", "T1", "--size", "1k"])]

    selected_batches = batches or list(PROFILE_BATCHES[profile])
    wanted = set(suites or [])
    plan: list[tuple[str, str, list[str]]] = []
    for batch in selected_batches:
        for suite in BATCH_SUITES[batch]:
            if wanted and suite not in wanted:
                continue
            plan.append((batch, suite, []))
    if wanted:
        found = {s for _, s, _ in plan}
        unknown = sorted(wanted - found)
        if unknown:
            raise ValueError(f"unknown suite(s): {', '.join(unknown)}")
    return plan


def _default_work_dir() -> Path:
    return Path.home() / ".cache" / "layerfs-mac-bench"


def _default_target_dir() -> Path:
    env_td = os.environ.get("CARGO_TARGET_DIR")
    if env_td:
        return Path(env_td).expanduser().resolve()
    return REPO_ROOT / "target"


def _build_binaries(target_dir: Path) -> None:
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target_dir)
    cargo_bin = Path.home() / ".cargo" / "bin"
    if cargo_bin.is_dir() and str(cargo_bin) not in env.get("PATH", ""):
        env["PATH"] = f"{cargo_bin}:{env.get('PATH', '')}"
    cmd = ["cargo", "build", "--release", "--locked", "-p", "layerfs-cli", "-p", "layerfs-daemon"]
    mbuild = Path.home() / "LayerFS" / "bin" / "mbuild.sh"
    if mbuild.is_file():
        cmd = [str(mbuild), *cmd]
    subprocess.run(cmd, cwd=str(REPO_ROOT), env=env, check=True)


def _is_patched_bench_repo(repo_dir: Path) -> bool:
    cli_py = repo_dir / "shared" / "src" / "cli.py"
    store_py = repo_dir / "shared" / "src" / "store.py"
    tiny_py = repo_dir / "fs-workspace-one-shot" / "tiny-files-read" / "src" / "run.py"
    if not (cli_py.is_file() and store_py.is_file() and tiny_py.is_file()):
        return False
    return (
        "LAYERFS_CALLER" in cli_py.read_text(encoding="utf-8")
        and '"auto"' in store_py.read_text(encoding="utf-8")
        and '"--case"' in tiny_py.read_text(encoding="utf-8")
    )


def ensure_bench_repo(work_dir: Path, bench_repo_arg: Path | None) -> Path:
    """Ensure a pinned, macOS-ready `layerfs-benchmark` checkout is present."""
    if bench_repo_arg is not None:
        resolved = bench_repo_arg.expanduser().resolve()
        if _is_patched_bench_repo(resolved):
            return resolved
        target = work_dir / "layerfs-benchmark"
        if not target.exists():
            target.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(["git", "clone", "--quiet", "--no-checkout", str(resolved), str(target)], check=True)
            subprocess.run(["git", "-C", str(target), "checkout", "--quiet", UPSTREAM_BENCH_COMMIT], check=True)
        if not _is_patched_bench_repo(target):
            subprocess.run(["git", "-C", str(target), "apply", str(PATCH_PATH)], check=True)
        return target

    target = work_dir / "layerfs-benchmark"
    if not (target / ".git").exists():
        target.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "-q", str(target)], check=True)
        subprocess.run(
            ["git", "-C", str(target), "fetch", "-q", "--depth", "1", UPSTREAM_BENCH_REPO, UPSTREAM_BENCH_COMMIT],
            check=True,
        )
        subprocess.run(["git", "-C", str(target), "checkout", "-q", "FETCH_HEAD"], check=True)
    if not _is_patched_bench_repo(target):
        subprocess.run(["git", "-C", str(target), "apply", str(PATCH_PATH)], check=True)
    return target


def prepare_bench_data(bench_repo: Path, bench_data_dir: Path) -> None:
    """Populate `click/` and `s1/node_modules/` matching `layerfs-benchmark/image/Dockerfile`."""
    bench_data_dir.mkdir(parents=True, exist_ok=True)
    click_dir = bench_data_dir / "click"
    if not (click_dir / ".git").exists() and not (click_dir / "src").exists():
        click_dir.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "-q", str(click_dir)], check=True)
        subprocess.run(["git", "-C", str(click_dir), "fetch", "-q", "--depth", "1", CLICK_REPO, CLICK_COMMIT], check=True)
        subprocess.run(["git", "-C", str(click_dir), "checkout", "-q", "FETCH_HEAD"], check=True)

    s1_dir = bench_data_dir / "s1"
    if not (s1_dir / "node_modules").is_dir():
        s1_dir.mkdir(parents=True, exist_ok=True)
        src_s1 = bench_repo / "image" / "s1"
        shutil.copy2(src_s1 / "package.json", s1_dir / "package.json")
        shutil.copy2(src_s1 / "package-lock.json", s1_dir / "package-lock.json")
        subprocess.run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd=str(s1_dir), check=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run upstream LayerFS 2.0 benchmarks natively on macOS")
    parser.add_argument(
        "--profile",
        choices=("smoke", "author", "full"),
        default="author",
        help="smoke: T1 1k check; author: 9 suites matching main report (default); full: all 21 suites",
    )
    parser.add_argument("--route", choices=("auto", "apfs", "nfs"), default="auto", help="macOS mount route")
    parser.add_argument("--build", action="store_true", help="Build release layerfs and layerfs-daemon first")
    parser.add_argument("--target-dir", default=None, help="Cargo target directory (default: CARGO_TARGET_DIR or target/)")
    parser.add_argument("--cli-path", default=None, help="Path to built `layerfs` binary")
    parser.add_argument("--daemon-path", default=None, help="Path to built `layerfs-daemon` binary")
    parser.add_argument("--work-dir", default=None, help="Scratch directory for home, inputs, and cloned runner")
    parser.add_argument("--bench-repo", default=None, help="Optional existing layerfs-benchmark checkout path")
    parser.add_argument("--batch", action="append", choices=tuple(BATCH_SUITES.keys()), default=None, help="Batch override")
    parser.add_argument("--suite", action="append", default=None, help="Suite override (repeatable)")
    parser.add_argument("--date", default=date.today().isoformat(), help="Report date YYYY-MM-DD")
    parser.add_argument("--out", default=None, help="Output Markdown path (default: <work-dir>/PR-COMMENT.md)")
    parser.add_argument("--prepare-bench-data", action="store_true", help="Fetch click + s1/node_modules for fs-storage")
    parser.add_argument("--skip-mount-probe", action="store_true", help="Skip live mount fstype probe")
    parser.add_argument("--stop-on-error", action="store_true", help="Stop immediately if a suite exits nonzero")
    parser.add_argument("--dry-run", action="store_true", help="Print resolved plan without executing")
    args = parser.parse_args(argv)

    work_dir = Path(args.work_dir).expanduser().resolve() if args.work_dir else _default_work_dir().resolve()
    work_dir.mkdir(parents=True, exist_ok=True)
    target_dir = Path(args.target_dir).expanduser().resolve() if args.target_dir else _default_target_dir()

    if args.build and not args.dry_run:
        _build_binaries(target_dir)

    cli_path = (
        Path(args.cli_path).expanduser().resolve()
        if args.cli_path
        else (target_dir / "release" / "layerfs").resolve()
    )
    daemon_path = Path(args.daemon_path).expanduser().resolve() if args.daemon_path else None
    plan = resolve_suite_plan(args.profile, args.batch, args.suite)

    if args.dry_run:
        bench_preview = args.bench_repo or str(work_dir / "layerfs-benchmark")
        for batch, suite, extra in plan:
            script = Path(bench_preview) / batch / suite / "src" / "run.py"
            cmd = [sys.executable, str(script), "--env", str(work_dir / "env.json"), "--date", args.date, "--store", "sqlite", *extra]
            print(f"[dry-run] {batch}/{suite}: {' '.join(cmd)}", flush=True)
        return 0

    bench_repo = ensure_bench_repo(work_dir, Path(args.bench_repo) if args.bench_repo else None)
    host = probe_mac_host()
    binary = probe_layerfs_binary(cli_path, daemon_path, repo_root=REPO_ROOT)
    route_probe = probe_macos_route(
        Path(binary.cli_path),
        work_dir / "root",
        route_mode=args.route,
        probe_mount=not args.skip_mount_probe,
    )
    env_payload = build_mac_env_dict(
        binary=binary,
        host=host,
        route_probe=route_probe,
        work_dir=work_dir,
        bench_commit=UPSTREAM_BENCH_COMMIT[:7],
    )
    env_path = write_mac_env(work_dir / "env.json", env_payload)

    if args.prepare_bench_data:
        prepare_bench_data(bench_repo, Path(env_payload["bench_data_dir"]))

    exit_codes: dict[str, int] = {}
    suites_ran: list[str] = []
    for batch, suite, extra in plan:
        script = bench_repo / batch / suite / "src" / "run.py"
        if not script.is_file():
            raise FileNotFoundError(f"missing runner script: {script}")
        cmd = [
            sys.executable,
            str(script),
            "--env",
            str(env_path),
            "--date",
            args.date,
            "--store",
            "sqlite",
            *extra,
        ]
        print(f"[mac-bench] === {batch}/{suite} ===", flush=True)
        proc = subprocess.run(cmd, cwd=str(bench_repo))
        exit_codes[suite] = proc.returncode
        suites_ran.append(suite)
        if proc.returncode != 0 and args.stop_on_error:
            break

    reports = collect_suite_reports(
        bench_repo,
        args.date,
        binary.layerfs_commit,
        str(env_payload["campaign"]),
        suites_ran,
    )
    out_md = Path(args.out).expanduser().resolve() if args.out else (work_dir / "PR-COMMENT.md")
    out_json = out_md.with_suffix(".json")
    write_pr_summary(
        out_md=out_md,
        out_json=out_json,
        env_payload=env_payload,
        profile=args.profile,
        date_str=args.date,
        suite_reports=reports,
        suite_exit_codes=exit_codes,
    )
    print(f"[mac-bench] PR comment written to: {out_md}", flush=True)
    print(f"[mac-bench] JSON receipt written to: {out_json}", flush=True)
    return 1 if any(rc != 0 for rc in exit_codes.values()) else 0


if __name__ == "__main__":
    raise SystemExit(main())
