#!/usr/bin/env python3
"""Sanitized benchmark & cross-version runner for #310 (chunk delta similarity).

Zero credentials, host paths, or usernames are embedded here.
PostgreSQL URL is read from the env var named by --pg-url-env (default S3_PG_URL).
"""
import argparse
import hashlib
import json
import os
import shutil
import subprocess
import urllib.parse
from pathlib import Path

MODES = ["off", "gear", "gear-half", "product"]
SCENARIOS = ["small_2m", "large_20m"]
RING_MODES = ["off", "gear", "gear-half"]


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def run_probe(probe: Path, args: list[str], extra_env: dict[str, str] | None = None) -> dict:
    env = os.environ.copy()
    env["LAYERFS_CONSTRUCTION_WORKERS"] = "1"
    if extra_env:
        env.update(extra_env)
    proc = subprocess.run([str(probe), *args], env=env, text=True, capture_output=True)
    if proc.returncode != 0:
        raise RuntimeError(
            f"probe failed rc={proc.returncode} args={args}\nstdout={proc.stdout}\nstderr={proc.stderr}"
        )
    return json.loads(proc.stdout.strip().splitlines()[-1])


def read_store_record(home_root: Path, store_name: str) -> tuple[str, str]:
    rec = json.loads((home_root / "home" / "store" / store_name / "record.json").read_text())
    return rec["binding"]["hex"], rec["cursor"]["hex"]


def run_v201(v201: Path, home_root: Path, args: list[str], stdin_text: str | None = None) -> str:
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = str(home_root)
    env["LAYERFS_CALLER"] = "bench_310_xver"
    env["LAYERFS_CONSTRUCTION_WORKERS"] = "1"
    proc = subprocess.run([str(v201), *args], input=stdin_text, env=env, text=True, capture_output=True)
    if proc.returncode != 0:
        raise RuntimeError(
            f"v201 failed rc={proc.returncode} args={args}\nstdout={proc.stdout}\nstderr={proc.stderr}"
        )
    return proc.stdout


def parse_pg_url(url: str) -> tuple[str, str, str]:
    p = urllib.parse.urlparse(url)
    user = urllib.parse.unquote(p.username or "")
    pw = urllib.parse.unquote(p.password or "")
    host = p.hostname or "127.0.0.1"
    port = str(p.port or 5432)
    return f"postgresql://{host}:{port}", user, pw


def pg_drop_schema(pg_url: str, schema: str) -> None:
    subprocess.run(
        ["psql", pg_url, "-v", "ON_ERROR_STOP=1", "-c", f"DROP SCHEMA IF EXISTS {schema} CASCADE;"],
        text=True,
        capture_output=True,
        check=False,
    )


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--probe", type=Path, required=True)
    ap.add_argument("--v201", type=Path, default=None)
    ap.add_argument("--work-dir", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--pg-url-env", default="S3_PG_URL")
    ap.add_argument("--backends", nargs="+", default=["sqlite", "postgres"])
    ap.add_argument("--pg-xver-dbs", nargs=2, default=None, help="DB names for gear, gear-half")
    ap.add_argument("--skip-ring", action="store_true")
    ap.add_argument("--skip-xver", action="store_true")
    args = ap.parse_args()

    pg_url = os.environ.get(args.pg_url_env, "")
    if "postgres" in args.backends and not pg_url:
        raise SystemExit(f"missing env var {args.pg_url_env}")

    work = args.work_dir
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)

    results: dict = {
        "issue": "Ephemeral-AI-Lab/layerfs-project#310",
        "parent": "Ephemeral-AI-Lab/layerfs-project#482",
        "config": {
            "construction_workers": 1,
            "modes": MODES,
            "scenarios": SCENARIOS,
            "backends": args.backends,
            "chunk_index_bytes": 5_775_360,
            "chunk_slots": 65_536,
            "read_cache_bytes": 64 * 1024 * 1024,
        },
        "runs": {},
        "ring_sat_70k": {},
        "cross_version_201": {},
    }

    for backend in args.backends:
        results["runs"][backend] = {}
        for scenario in SCENARIOS:
            results["runs"][backend][scenario] = {}
            for mode in MODES:
                tag = f"{backend}_{scenario}_{mode}".replace("-", "_")
                sdir = work / tag
                sdir.mkdir(parents=True)
                pargs = ["--scenario", scenario, "--backend", backend, "--mode", mode, "--work-dir", str(sdir)]
                extra_env = None
                schema = None
                if backend == "postgres":
                    schema = f"s310_{tag}"[:60]
                    pargs += ["--schema", schema]
                    extra_env = {"S3_PG_URL": pg_url}
                print(f"[310] {backend} {scenario} {mode} ...", flush=True)
                try:
                    res = run_probe(args.probe, pargs, extra_env)
                    results["runs"][backend][scenario][mode] = res
                    if backend == "postgres" and res["data"]["verify"]["amcheck_outcome"] != "Pass":
                        raise RuntimeError(f"amcheck not Pass: {res['data']['verify']}")
                finally:
                    shutil.rmtree(sdir, ignore_errors=True)
                    if schema and pg_url:
                        pg_drop_schema(pg_url, schema)

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(results, indent=2) + "\n")
    if args.v201 and not args.skip_xver:
        for backend in args.backends:
            if backend == "postgres" and not args.pg_xver_dbs:
                continue
            results["cross_version_201"][backend] = {}
            for idx, mode in enumerate(["gear", "gear-half"]):
                home = work / f"xver_{backend}_{mode}_home"
                pdir = work / f"xver_{backend}_{mode}_probe"
                edir = work / f"xver_{backend}_{mode}_export"
                home.mkdir(parents=True)
                pdir.mkdir(parents=True)
                store_name = "x310"
                print(f"[310 xver] {backend} {mode} ...", flush=True)
                try:
                    if backend == "sqlite":
                        run_v201(args.v201, home, ["store", "create", store_name, "--machine", "linux-host"])
                        store_path = home / "home" / "store" / store_name / "store.sqlite"
                        extra_env = None
                        bargs = ["--backend", "sqlite", "--store-path", str(store_path)]
                    else:
                        base_host, user, pw = parse_pg_url(pg_url)
                        db_url = f"{base_host}/{args.pg_xver_dbs[idx]}"
                        full_url = f"postgresql://{urllib.parse.quote(user)}:{urllib.parse.quote(pw)}@{base_host.split('://', 1)[1]}/{args.pg_xver_dbs[idx]}"
                        run_v201(
                            args.v201, home,
                            ["store", "connect", store_name, db_url, "--user", user, "--password-stdin", "--synchronous-commit", "local"],
                            stdin_text=pw + "\n",
                        )
                        extra_env = {"S3_PG_URL": full_url}
                        bargs = ["--backend", "postgres", "--schema", "layerfs"]
                    bind_hex, cur_hex = read_store_record(home, store_name)
                    seed_dir = work / f"xver_{backend}_{mode}_seed"
                    (seed_dir / "target").mkdir(parents=True)
                    note_f = seed_dir / "note.txt"
                    note_f.write_bytes(b"initial note")
                    os.utime(note_f, (1760000000, 1760000000))
                    run_v201(args.v201, home, ["project", "init", f"{store_name}/p310", str(seed_dir)])
                    run_v201(args.v201, home, ["branch", "fork", f"{store_name}/p310", "work", "main"])
                    shutil.rmtree(seed_dir, ignore_errors=True)
                    res = run_probe(
                        args.probe,
                        ["--scenario", "small_2m", "--mode", mode, "--work-dir", str(pdir), "--binding-hex", bind_hex, "--cursor-hex", cur_hex, "--existing-store", "--existing-project", "--branch", "work", *bargs],
                        extra_env,
                    )
                    v_out = run_v201(args.v201, home, ["store", "verify", store_name])
                    run_v201(args.v201, home, ["project", "export", f"{store_name}/p310", str(edir), "--branch", "work"])
                    exported_files = sorted(p for p in (edir / "target").glob("*.rlib"))
                    assert len(exported_files) == 10, f"expected 10 rlibs, got {len(exported_files)}"
                    results["cross_version_201"][backend][mode] = {
                        "probe": res,
                        "v201_verify_tail": v_out.strip().splitlines()[-1] if v_out.strip() else "",
                        "exported_rlibs": len(exported_files),
                        "sample_sha256": sha256_file(exported_files[0]),
                    }
                finally:
                    shutil.rmtree(home, ignore_errors=True)
                    shutil.rmtree(pdir, ignore_errors=True)
                    shutil.rmtree(edir, ignore_errors=True)

    if not args.skip_ring:
        for mode in RING_MODES:
            sdir = work / f"ring_{mode}".replace("-", "_")
            sdir.mkdir(parents=True)
            print(f"[310 ring_sat_70k] sqlite {mode} ...", flush=True)
            try:
                res = run_probe(
                    args.probe,
                    ["--scenario", "ring_sat_70k", "--backend", "sqlite", "--mode", mode, "--work-dir", str(sdir)],
                )
                results["ring_sat_70k"][mode] = res
            finally:
                shutil.rmtree(sdir, ignore_errors=True)

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(results, indent=2) + "\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
