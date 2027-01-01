#!/usr/bin/env python3
"""Sanitized benchmark & cross-version runner for #1601 (metadata delta retention).

Zero credentials, host paths, or usernames are embedded here.
PostgreSQL URL is read from the env var named by --pg-url-env (default S3_PG_URL).
"""
import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import urllib.parse
from pathlib import Path

MODES = ["off", "always-full", "any-dropped", "8x", "32x"]
SCENARIOS = [
    "inode-reclaim",
    "extent-reclaim",
    "repeat-8x64k",
    "repeat-40x64k",
    "repeat-80x64k",
    "repeat-8x256k",
    "small-edit-kept",
    "extent-local-kept",
]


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
    line = proc.stdout.strip().splitlines()[-1]
    return json.loads(line)


def read_store_record(home_root: Path, store_name: str) -> tuple[str, str]:
    rec = json.loads((home_root / "home" / "store" / store_name / "record.json").read_text())
    return rec["binding"]["hex"], rec["cursor"]["hex"]


def run_v201(v201: Path, home_root: Path, args: list[str], stdin_text: str | None = None) -> str:
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = str(home_root)
    env["LAYERFS_CALLER"] = "bench_1601_xver"
    env["LAYERFS_CONSTRUCTION_WORKERS"] = "1"
    proc = subprocess.run(
        [str(v201), *args],
        input=stdin_text,
        env=env,
        text=True,
        capture_output=True,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"v201 failed rc={proc.returncode} args={args}\nstdout={proc.stdout}\nstderr={proc.stderr}"
        )
    return proc.stdout


def noise(length: int, seed: int) -> bytes:
    state = (0x9E3779B97F4A7C15 ^ ((seed * 0xA0761D6478BD642F) & 0xFFFFFFFFFFFFFFFF)) & 0xFFFFFFFFFFFFFFFF
    if state == 0:
        state = 1
    out = bytearray(length)
    for i in range(length):
        state ^= (state << 13) & 0xFFFFFFFFFFFFFFFF
        state ^= state >> 7
        state ^= (state << 17) & 0xFFFFFFFFFFFFFFFF
        out[i] = state & 0xFF
    return bytes(out)


def parse_pg_url(url: str) -> tuple[str, str, str, str]:
    p = urllib.parse.urlparse(url)
    user = urllib.parse.unquote(p.username or "")
    pw = urllib.parse.unquote(p.password or "")
    host = p.hostname or "127.0.0.1"
    port = str(p.port or 5432)
    db = p.path.lstrip("/") or "postgres"
    clean_url = f"postgresql://{host}:{port}/{db}"
    return clean_url, user, pw, db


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
    ap.add_argument("--pg-xver-dbs", nargs=3, default=None, help="DB names for 32x_to_201, off_to_201, 201_to_32x")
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
        "issue": "Ephemeral-AI-Lab/layerfs#1601",
        "parent": "Ephemeral-AI-Lab/layerfs-project#482",
        "config": {
            "construction_workers": 1,
            "modes": MODES,
            "scenarios": SCENARIOS,
            "backends": args.backends,
            "read_cache_bytes": 64 * 1024 * 1024,
            "tracker_entry_cap": 4096,
        },
        "runs": {},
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
                pargs = [
                    "--scenario", scenario,
                    "--backend", backend,
                    "--mode", mode,
                    "--work-dir", str(sdir),
                ]
                extra_env = None
                schema = None
                if backend == "postgres":
                    schema = f"s1601_{tag}"[:60]
                    pargs += ["--schema", schema]
                    extra_env = {"S3_PG_URL": pg_url}
                print(f"[1601] {backend} {scenario} {mode} ...", flush=True)
                try:
                    res = run_probe(args.probe, pargs, extra_env)
                    results["runs"][backend][scenario][mode] = res
                    if backend == "postgres":
                        ver_keys = [k for k in ("verify1", "verify2") if k in res["data"]]
                        for vk in ver_keys:
                            if res["data"][vk]["amcheck_outcome"] != "Pass":
                                raise RuntimeError(f"amcheck not Pass: {backend} {scenario} {mode} {vk}: {res['data'][vk]}")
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
            for idx, case in enumerate(["32x_to_201", "off_to_201", "201_to_32x"]):
                home = work / f"xver_{backend}_{case}_home"
                pdir = work / f"xver_{backend}_{case}_probe"
                edir = work / f"xver_{backend}_{case}_export"
                home.mkdir(parents=True)
                pdir.mkdir(parents=True)
                store_name = "x1601"
                print(f"[1601 xver] {backend} {case} ...", flush=True)
                try:
                    if backend == "sqlite":
                        run_v201(args.v201, home, ["store", "create", store_name, "--machine", "linux-host"])
                        store_path = home / "home" / "store" / store_name / "store.sqlite"
                        extra_env = None
                        bargs = ["--backend", "sqlite", "--store-path", str(store_path)]
                    else:
                        clean_base, user, pw, _ = parse_pg_url(pg_url)
                        base_parts = urllib.parse.urlparse(clean_base)
                        db_url = f"postgresql://{base_parts.hostname}:{base_parts.port}/{args.pg_xver_dbs[idx]}"
                        full_db_url = f"postgresql://{urllib.parse.quote(user)}:{urllib.parse.quote(pw)}@{base_parts.hostname}:{base_parts.port}/{args.pg_xver_dbs[idx]}"
                        run_v201(
                            args.v201,
                            home,
                            ["store", "connect", store_name, db_url, "--user", user, "--password-stdin", "--synchronous-commit", "local"],
                            stdin_text=pw + "\n",
                        )
                        extra_env = {"S3_PG_URL": full_db_url}
                        bargs = ["--backend", "postgres", "--schema", "layerfs"]

                    bind_hex, cur_hex = read_store_record(home, store_name)
                    if case in ("32x_to_201", "off_to_201"):
                        mode = "32x" if case == "32x_to_201" else "off"
                        seed_dir = work / f"xver_{backend}_{case}_seed"
                        seed_dir.mkdir(parents=True)
                        for i in range(64):
                            d = seed_dir / f"d{i // 32}"
                            d.mkdir(parents=True, exist_ok=True)
                            f = d / f"f{i:04d}.bin"
                            f.write_bytes(noise(1024, 10_000 + i))
                            os.utime(f, (1700000000, 1700000000))
                        ext_f = seed_dir / "extent.bin"
                        ext_f.write_bytes(noise(2_621_440, 500))
                        os.utime(ext_f, (1700000000, 1700000000))
                        big_f = seed_dir / "big.txt"
                        big_f.write_bytes(b"placeholder\n")
                        os.utime(big_f, (1700000000, 1700000000))
                        run_v201(args.v201, home, ["project", "init", f"{store_name}/p1601", str(seed_dir)])
                        shutil.rmtree(seed_dir, ignore_errors=True)
                        res = run_probe(
                            args.probe,
                            ["--scenario", "xver-write", "--mode", mode, "--work-dir", str(pdir), "--binding-hex", bind_hex, "--cursor-hex", cur_hex, "--existing-store", "--existing-project", *bargs],
                            extra_env,
                        )
                        v_out = run_v201(args.v201, home, ["store", "verify", store_name])
                        run_v201(args.v201, home, ["project", "export", f"{store_name}/p1601", str(edir), "--branch", "kept"])
                        ext_sha = sha256_file(edir / "extent.bin")
                        big_sha = sha256_file(edir / "big.txt")
                        assert ext_sha == res["data"]["sha256_extent_v1"], f"extent sha mismatch {case}"
                        assert big_sha == res["data"]["sha256_big_v1"], f"big sha mismatch {case}"
                        results["cross_version_201"][backend][case] = {
                            "probe": res,
                            "v201_verify_tail": v_out.strip().splitlines()[-1] if v_out.strip() else "",
                            "export_extent_sha256_match": True,
                            "export_big_sha256_match": True,
                        }
                    else:
                        # 201_to_32x: unmodified 2.0.1 initializes and writes an overwrite on `work`.
                        src201 = work / f"xver_{backend}_src201"
                        src201.mkdir(parents=True)
                        v0_bytes = noise(8 * 1024 * 1024, 500)
                        (src201 / "extent.bin").write_bytes(v0_bytes)
                        v0_sha = hashlib.sha256(v0_bytes).hexdigest()
                        run_v201(args.v201, home, ["project", "init", f"{store_name}/p1601", str(src201)])
                        run_v201(args.v201, home, ["branch", "fork", f"{store_name}/p1601", "work", "main"])
                        v1_file = src201 / "extent_v1.bin"
                        v1_bytes = bytearray(v0_bytes)
                        v1_bytes[1024 * 1024 : 2 * 1024 * 1024] = noise(1024 * 1024, 650)
                        v1_file.write_bytes(bytes(v1_bytes))
                        v1_sha = hashlib.sha256(v1_bytes).hexdigest()
                        run_v201(
                            args.v201, home,
                            ["file", "write", f"{store_name}/p1601", "work", "/extent.bin", "--from", str(v1_file), "-m", "v201 overwrite"],
                        )
                        res = run_probe(
                            args.probe,
                            ["--scenario", "xver-from-201", "--mode", "32x", "--work-dir", str(pdir), "--binding-hex", bind_hex, "--cursor-hex", cur_hex, "--expected-sha", v1_sha, "--existing-store", *bargs],
                            extra_env,
                        )
                        if backend == "postgres" and res["data"]["verify1"]["amcheck_outcome"] != "Pass":
                            raise RuntimeError(f"amcheck not Pass on 201_to_32x: {res['data']['verify1']}")
                        results["cross_version_201"][backend][case] = {
                            "v201_initial_v0_sha": v0_sha,
                            "v201_overwrite_v1_sha": v1_sha,
                            "probe": res,
                        }
                finally:
                    shutil.rmtree(home, ignore_errors=True)
                    shutil.rmtree(pdir, ignore_errors=True)
                    shutil.rmtree(edir, ignore_errors=True)

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(results, indent=2) + "\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
