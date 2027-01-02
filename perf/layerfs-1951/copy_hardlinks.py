#!/usr/bin/env python3
"""Mini benchmark for layerfs#1951 Step 2 (`file.cp` keeps hard-link map in memory).

Measures `file.cp` in-process through `StoreService` (mount `none`): release
examples built from exported `main` and `<task>` trees with cargo 1.85.1
`--release --locked --offline` over a shared warm target seed. Three cases
(`ordinary`, `pairs`, `outside`) are run in `ws` and `at: main` modes.

Commands (run sequentially on an ext4 filesystem; never overlap heavy work):
  python3 copy_hardlinks.py build         # release timing and diagnostic examples
  python3 copy_hardlinks.py quick         # 20,000 entries: 3 shapes + one_inode, noise + 3 AB/BA/AB pairs
  python3 copy_hardlinks.py scale_small   # 1 / 1,000 / 10,000 entries: ordinary/pairs/outside, noise + 3 AB/BA/AB pairs
  python3 copy_hardlinks.py diag          # untimed map and overlay operation-record counters
  python3 copy_hardlinks.py rss           # 6 consecutive copies in one process (RSS)
  python3 copy_hardlinks.py rss_control   # predeclared main-vs-main + AB/BA/AB RSS noise control (6 copies per run)
  python3 copy_hardlinks.py disk          # predeclared Store file-size (disk_kb) measurement (20k 3 pairs, 100k 1 sample/arm)
  python3 copy_hardlinks.py large         # 100,000 entries: one cold-cache run per arm, CPUs pinned
  python3 pg_equivalence.py              # PostgreSQL tree-id/round-trip equivalence (per-case timeout --kill-after=5 115)
  python3 copy_hardlinks.py result        # write result.json from the JSON files above and pins.json

LayerFS calls run as caller `u472` under LAYERFS_LOGS_TAG=gh:layerfs:1951.
"""
import hashlib, json, os, pathlib, platform, resource, shutil, statistics, subprocess, sys, time

PROJ = os.environ.get("CP_BENCH_PROJ", "s545/layerfs")
TASK = os.environ.get("CP_BENCH_TASK", "gh-1951-file-cp-hardlinks")
L_CLI = os.environ.get("LAYERFS_CLI", "layerfs")
HOME_RUN = os.environ.get("CP_BENCH_RUN_HOME", str(pathlib.Path.home()))
OUT = pathlib.Path(os.environ.get("CP_BENCH_OUT", str(pathlib.Path.home() / "cp_bench_1951_out")))
EXP = pathlib.Path(os.environ.get("CP_BENCH_EXP", str(OUT / "exported")))
CARGO_HOME = os.environ.get("CP_BENCH_CARGO_HOME", str(pathlib.Path.home() / ".cargo"))
SEED_TARGET = os.environ.get("CP_BENCH_SEED_TARGET", "")
PKG_DIR = pathlib.Path(__file__).resolve().parent

QUICK_SHAPES = ["ordinary", "one_inode", "pairs", "outside"]
QUICK_SIZE = 20000
CPUS = os.environ.get("BENCH_CPUS", "4-11")
PERF_TIMEOUT = 25  # measured command ceiling: 25 s declared exception (most runs <15 s)
SETUP_TIMEOUT = 115  # untimed fixture setup / diag runs: <=120 s per test rule
CMD_TIMEOUT = PERF_TIMEOUT

AGENT_HOME = os.environ.get("CP_BENCH_AGENT_HOME", "/home/agent")
AGENT_ENV = {
    "HOME": AGENT_HOME, "LAYERFS_ROOT": os.environ.get("CP_BENCH_LAYERFS_ROOT", f"{AGENT_HOME}/.layerfs/home"),
    "PATH": str(pathlib.Path(L_CLI).resolve().parent) + ":/usr/local/bin:/usr/bin:/bin",
    "LAYERFS_CALLER": "u472", "LAYERFS_LOGS_TAG": "gh:layerfs:1951",
    "LANG": "C.UTF-8", "TMPDIR": os.environ.get("CP_BENCH_AGENT_TMP", f"{AGENT_HOME}/tmp"),
}


def lfs(args, timeout=600):
    prefix = []
    if os.geteuid() == 0:
        uid = os.environ.get("CP_BENCH_UID", "1000")
        gid = os.environ.get("CP_BENCH_GID", uid)
        prefix = ["setpriv", f"--reuid={uid}", f"--regid={gid}", "--init-groups"]
    p = subprocess.run(
        [*prefix, L_CLI, *args, "--caller", "u472", "--json"],
        env=AGENT_ENV, capture_output=True, text=True, timeout=timeout,
    )
    if p.returncode != 0:
        raise SystemExit(f"layerfs {args[:3]} failed rc={p.returncode}:\n{p.stdout[-500:]}\n{p.stderr[-1000:]}")
    return json.loads(p.stdout) if p.stdout.strip().startswith("{") else {}


def sync_tree_fresh(src: pathlib.Path, dst: pathlib.Path):
    dst.mkdir(parents=True, exist_ok=True)
    now = time.time()
    touched = 0
    for p in src.rglob("*"):
        rel = p.relative_to(src)
        if ".git" in rel.parts:
            continue
        q = dst / rel
        if p.is_dir():
            q.mkdir(parents=True, exist_ok=True)
        elif p.is_file():
            q.parent.mkdir(parents=True, exist_ok=True)
            if not q.exists() or q.read_bytes() != p.read_bytes():
                shutil.copyfile(p, q)
                os.utime(q, (now, now))
                touched += 1
    for q in sorted(dst.rglob("*"), reverse=True):
        rel = q.relative_to(dst)
        if ".git" in rel.parts:
            continue
        if q.is_symlink() or q.is_file():
            if not (src / rel).exists():
                q.unlink()
                touched += 1
        elif q.is_dir() and not (src / rel).exists():
            shutil.rmtree(q)
            touched += 1
    shutil.rmtree(dst / ".git", ignore_errors=True)
    return touched


def sha256_file(p: pathlib.Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def cargo_bin():
    return subprocess.run(["bash", "-lc", "command -v cargo"], capture_output=True, text=True, check=True).stdout.strip()


def seed_target(dst: pathlib.Path):
    if not dst.exists():
        dst.mkdir(parents=True)
        subprocess.run(["cp", "-a", f"{SEED_TARGET}/.", str(dst)], check=True, timeout=120)


def cargo_env(target_dir: pathlib.Path, commit_id: str):
    cb = cargo_bin()
    return {
        "HOME": HOME_RUN,
        "PATH": str(pathlib.Path(cb).parent) + ":/usr/local/bin:/usr/bin:/bin",
        "CARGO_HOME": CARGO_HOME, "CARGO_TARGET_DIR": str(target_dir),
        "CARGO_NET_OFFLINE": "true", "CARGO_BUILD_JOBS": "28",
        "TMPDIR": str(OUT / "tmp"), "LANG": "C.UTF-8",
        "LAYERFS_BUILD_COMMIT": commit_id, "LAYERFS_BUILD_DIRTY": "false",
    }


def build_example(src_dir: pathlib.Path, target_dir: pathlib.Path, commit_id: str, example: str, out_bin: pathlib.Path):
    env = cargo_env(target_dir, commit_id)
    log = OUT / f"build_{example}_{out_bin.name}.log"
    t0 = time.monotonic()
    with log.open("w") as lf:
        p = subprocess.run(
            [cargo_bin(), "build", "--release", "--locked", "--offline",
             "-p", "layerfs-store-service", "--example", example, "--jobs=28"],
            cwd=str(src_dir), env=env, stdout=lf, stderr=subprocess.STDOUT, timeout=1800,
        )
    wall = round(time.monotonic() - t0, 2)
    if p.returncode != 0:
        tail = "\n".join(log.read_text(errors="replace").splitlines()[-80:])
        raise SystemExit(f"cargo build failed ({example} {out_bin.name}):\n{tail}")
    built = target_dir / "release" / "examples" / example
    shutil.copy2(built, out_bin)
    out_bin.chmod(0o755)
    ldd = subprocess.run(["ldd", str(out_bin)], capture_output=True, text=True, check=True).stdout
    assert "not found" not in ldd, ldd
    print(f"built {out_bin.name} in {wall}s sha256={sha256_file(out_bin)[:16]}", flush=True)
    return {"wall_build_s": wall, "sha256": sha256_file(out_bin), "bytes": out_bin.stat().st_size}


def apply_diag_patch(src_dir: pathlib.Path):
    """Patch ONLY layerfs-store-service sources for the untimed diag binary."""
    ss = src_dir / "engine/crates/layerfs-store-service/src"
    cp_diag = """//! Diagnostic counters injected by run_bench.py for untimed diagnostic builds only.
use std::sync::atomic::{AtomicU64, Ordering};
pub static OP_GET: AtomicU64 = AtomicU64::new(0);
pub static OP_GET_MANY: AtomicU64 = AtomicU64::new(0);
pub static OP_APPLY: AtomicU64 = AtomicU64::new(0);
pub static OP_KEYS: AtomicU64 = AtomicU64::new(0);
pub static OP_ENTRIES: AtomicU64 = AtomicU64::new(0);
pub static OP_ACQ: AtomicU64 = AtomicU64::new(0);
pub static OP_REL: AtomicU64 = AtomicU64::new(0);
pub static WRITES: AtomicU64 = AtomicU64::new(0);
pub static WRITE_BYTES: AtomicU64 = AtomicU64::new(0);
pub static MAP_MAX_LEN: AtomicU64 = AtomicU64::new(0);
pub static MAP_MAX_CAP: AtomicU64 = AtomicU64::new(0);
pub fn note_map(len: usize, cap: usize) {
    MAP_MAX_LEN.fetch_max(len as u64, Ordering::Relaxed);
    MAP_MAX_CAP.fetch_max(cap as u64, Ordering::Relaxed);
}
pub fn note_write(bytes: usize) {
    WRITES.fetch_add(1, Ordering::Relaxed);
    WRITE_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
}
pub fn snapshot_json() -> String {
    format!(
        "\\"map_peak_len\\":{},\\"map_peak_cap\\":{},\\"op_acquire\\":{},\\"op_release\\":{},\\"op_record_get\\":{},\\"op_record_get_many\\":{},\\"op_record_apply\\":{},\\"op_record_keys\\":{},\\"op_record_entries\\":{},\\"write_at_calls\\":{},\\"write_at_bytes\\":{}",
        MAP_MAX_LEN.load(Ordering::Relaxed), MAP_MAX_CAP.load(Ordering::Relaxed),
        OP_ACQ.load(Ordering::Relaxed), OP_REL.load(Ordering::Relaxed),
        OP_GET.load(Ordering::Relaxed), OP_GET_MANY.load(Ordering::Relaxed),
        OP_APPLY.load(Ordering::Relaxed), OP_KEYS.load(Ordering::Relaxed),
        OP_ENTRIES.load(Ordering::Relaxed), WRITES.load(Ordering::Relaxed),
        WRITE_BYTES.load(Ordering::Relaxed),
    )
}
"""
    cp_diag = cp_diag.replace("MAP_MAX_LEN.load(Ordering::Relaxed)", "MAP_MAX_LEN.load(Ordering::Relaxed)")
    # replace op_record statics reads in snapshot with layerfs-overlay counters
    for name in ("OP_GET", "OP_GET_MANY", "OP_APPLY", "OP_KEYS", "OP_ENTRIES"):
        cp_diag = cp_diag.replace(f"{name}.load(Ordering::Relaxed)", f"layerfs_overlay::cp_diag_ov::{name}.load(Ordering::Relaxed)")
    # remove now-unused op_record statics declarations in store-service cp_diag
    for line in [
        "pub static OP_GET: AtomicU64 = AtomicU64::new(0);\n",
        "pub static OP_GET_MANY: AtomicU64 = AtomicU64::new(0);\n",
        "pub static OP_APPLY: AtomicU64 = AtomicU64::new(0);\n",
        "pub static OP_KEYS: AtomicU64 = AtomicU64::new(0);\n",
        "pub static OP_ENTRIES: AtomicU64 = AtomicU64::new(0);\n",
    ]:
        cp_diag = cp_diag.replace(line, "")
    (ss / "cp_diag.rs").write_text(cp_diag)

    ov_src = src_dir / "engine/crates/layerfs-overlay/src"
    (ov_src / "cp_diag_ov.rs").write_text(
        "//! Diagnostic commit_record call counters (diag build only).\n"
        "use std::sync::atomic::AtomicU64;\n"
        + "".join(f"pub static {n}: AtomicU64 = AtomicU64::new(0);\n" for n in ("OP_GET", "OP_GET_MANY", "OP_APPLY", "OP_KEYS", "OP_ENTRIES"))
    )
    (ov_src / "lib.rs").write_text((ov_src / "lib.rs").read_text() + "\npub mod cp_diag_ov;\n")

    def bump_after_fn_path(p: pathlib.Path, fn_sig, expr):
        t = p.read_text()
        i = t.index(fn_sig)
        b = t.index("{\n", i) + 2
        t = t[:b] + f"        {expr}\n" + t[b:]
        p.write_text(t)

    def bump_after_fn(rel, fn_sig, expr):
        bump_after_fn_path(ss / rel, fn_sig, expr)

    lib = ss / "lib.rs"
    lib.write_text(lib.read_text() + "\npub mod cp_diag;\n")

    ov_op = ov_src / "custody/operation_record.rs"
    for sig, st in (
        ("pub fn indexed_operation_record_get(", "OP_GET"),
        ("pub fn indexed_operation_record_get_many(", "OP_GET_MANY"),
        ("pub fn indexed_operation_record_apply(", "OP_APPLY"),
        ("pub fn indexed_operation_record_keys_after(", "OP_KEYS"),
        ("pub fn indexed_operation_record_entries_after(", "OP_ENTRIES"),
    ):
        bump_after_fn_path(ov_op, sig, f"crate::cp_diag_ov::{st}.fetch_add(1, std::sync::atomic::Ordering::Relaxed);")

    life = "workspace/owner/operations/lifetime.rs"
    bump_after_fn(life, "pub fn acquire_operation(", "crate::cp_diag::OP_ACQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);")
    bump_after_fn(life, "pub fn release_operation(", "crate::cp_diag::OP_REL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);")
    bump_after_fn(life, "pub fn release_operation_deferred(", "crate::cp_diag::OP_REL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);")

    bump_after_fn("filesystem/change/mutation.rs", "pub fn write_at(", "crate::cp_diag::note_write(bytes.len());")

    # map len/cap at end of recursive copy/at walk (only the change build has a local `links` map)
    rec = ss / "filesystem/change/recursive.rs"
    rt_txt = rec.read_text()
    if "let mut links = HashMap::new();" in rt_txt:
        anchor = "        Ok(())\n    }\n\n    /// Brings what the copy of the file `serial` reads"
        assert anchor in rt_txt, "diag anchor for copy not found"
        rt_txt = rt_txt.replace(anchor, "        crate::cp_diag::note_map(links.len(), links.capacity());\n" + anchor, 1)
        rec.write_text(rt_txt)
        at = ss / "filesystem/change/copy_at.rs"
        at_txt = at.read_text()
        a_anchor = "            one(self, &entry, &path, true)?;\n        }\n        Ok(())\n    }\n"
        assert a_anchor in at_txt, "diag anchor for copy_at not found"
        at_txt = at_txt.replace(
            a_anchor,
            "            one(self, &entry, &path, true)?;\n        }\n        crate::cp_diag::note_map(links.len(), links.capacity());\n        Ok(())\n    }\n",
            1,
        )
        at.write_text(at_txt)


def ensure_clean_src(exp_dir: pathlib.Path, src_dir: pathlib.Path):
    marker = src_dir / ".clean_src_stamp"
    want = sha256_file(exp_dir / "engine/crates/layerfs-store-service/src/filesystem/change/recursive.rs")
    if not marker.exists() or marker.read_text().strip() != want:
        sync_tree_fresh(exp_dir, src_dir)
        marker.parent.mkdir(parents=True, exist_ok=True)
        marker.write_text(want)

def sync_tree_delta(src: pathlib.Path, dst: pathlib.Path) -> int:
    """Sync like sync_tree_fresh, but leave unchanged files' mtimes intact so cargo stays incremental."""
    touched = 0
    skip_dirs = {"target"}
    seen = set()
    for p in src.rglob("*"):
        rel = p.relative_to(src)
        if any(part in skip_dirs for part in rel.parts):
            continue
        dp = dst / rel
        seen.add(str(rel))
        if p.is_dir():
            dp.mkdir(parents=True, exist_ok=True)
        else:
            data = p.read_bytes()
            if not dp.exists() or dp.read_bytes() != data:
                dp.parent.mkdir(parents=True, exist_ok=True)
                dp.write_bytes(data)
                touched += 1
    # Remove stale files explicitly
    for dp in list(dst.rglob("*")):
        rel = str(dp.relative_to(dst))
        if rel.split("/")[0] == "target" or rel.startswith("engine/crates/layerfs-store-service/examples"):
            continue
        if dp.is_file() and rel not in seen:
            dp.unlink()
            touched += 1
    return touched


def build_all():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "tmp").mkdir(exist_ok=True)
    (OUT / "bin").mkdir(exist_ok=True)
    subprocess.run(["gcc", "-shared", "-fPIC", "-O2", "-o", str(OUT / "bin/libfreeze_rt.so"), str(PKG_DIR / "freeze_rt.c")], check=True)
    (OUT / "fixtures").mkdir(exist_ok=True)
    (OUT / "runs").mkdir(exist_ok=True)

    # Export branches via tagged LayerFS calls into agent-owned ext4 area.
    if EXP.exists():
        shutil.rmtree(EXP)
    EXP.mkdir(parents=True, mode=0o755)
    subprocess.run(["chown", "1000:1000", str(EXP)], check=True)
    main_lc = lfs(["branch", "get", PROJ, "main"])["commit"]
    task_lc = lfs(["branch", "get", PROJ, TASK])["commit"]
    for arm, br in (("main", "main"), ("change", TASK)):
        lfs(["project", "export", PROJ, str(EXP / arm), "--branch", br], timeout=600)

    builds_meta = {
        "layerfs_store_main_commit": main_lc,
        "layerfs_store_task_commit": task_lc,
        "layerfs_cli": L_CLI,
        "cargo_version": subprocess.run([cargo_bin(), "--version"], capture_output=True, text=True, check=True).stdout.strip(),
        "rustc_version": subprocess.run(["/usr/bin/rustc", "--version"], capture_output=True, text=True, check=True).stdout.strip(),
        "profile": "release (--release --locked --offline, opt-level=3 default workspace release profile)",
        "cpus_pin": CPUS,
        "command_timeout_s": CMD_TIMEOUT,
    }
    (OUT / "src_ids.json").write_text(json.dumps(builds_meta, indent=2))

    cache_f = OUT / "timing_builds.json"
    timing_bins = json.loads(cache_f.read_text()) if cache_f.exists() else {}
    prod_rel = [
        "engine/crates/layerfs-store-service/src/filesystem/change/recursive.rs",
        "engine/crates/layerfs-store-service/src/filesystem/change/copy_at.rs",
        "engine/crates/layerfs-store-service/src/filesystem/change/mutation.rs",
        "engine/crates/layerfs-store-service/src/filesystem/change/run.rs",
    ]
    for arm in ("main", "change"):
        prod_hash = ":".join(sha256_file(EXP / arm / r) for r in prod_rel)
        want_src_sha = sha256_file(PKG_DIR / "common.rs") + ":" + sha256_file(PKG_DIR / "time_example.rs") + ":" + prod_hash
        src_dir = OUT / f"src_{arm}"
        tdir = OUT / f"target_{arm}"
        seed_target(tdir)
        if arm in timing_bins and timing_bins[arm].get("src_key") == want_src_sha and (OUT / "bin" / f"time_{arm}").exists() and sha256_file(OUT / "bin" / f"time_{arm}") == timing_bins[arm]["sha256"]:
            print(f"reusing timing bin {arm}", flush=True)
            continue
        touched = sync_tree_delta(EXP / arm, src_dir)
        ex_dir = src_dir / "engine/crates/layerfs-store-service/examples"
        ex_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(PKG_DIR / "common.rs", ex_dir / "cp_bench_1951_common.rs")
        shutil.copy2(PKG_DIR / "time_example.rs", ex_dir / "cp_bench_1951_time.rs")
        os.utime(ex_dir / "cp_bench_1951_time.rs", None)
        commit_id = sha256_file(OUT / "src_ids.json")[:40]
        print(f"=== timing example build {arm} (touched {touched}) ===", flush=True)
        timing_bins[arm] = build_example(src_dir, tdir, commit_id, "cp_bench_1951_time", OUT / "bin" / f"time_{arm}")
        timing_bins[arm]["src_key"] = want_src_sha
        cache_f.write_text(json.dumps(timing_bins, indent=2))

    diag_bins = {}
    for arm in ("main", "change"):
        src_dir = OUT / f"src_{arm}"
        tdir = OUT / f"target_{arm}"
        sync_tree_fresh(EXP / arm, src_dir)
        apply_diag_patch(src_dir)
        ex_dir = src_dir / "engine/crates/layerfs-store-service/examples"
        ex_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(PKG_DIR / "diag_example.rs", ex_dir / "cp_bench_1951_diag.rs")
        shutil.copy2(PKG_DIR / "common.rs", ex_dir / "cp_bench_1951_common.rs")
        commit_id = sha256_file(OUT / "src_ids.json")[:40]
        print(f"=== diag example build {arm} ===", flush=True)
        diag_bins[arm] = build_example(src_dir, tdir, commit_id, "cp_bench_1951_diag", OUT / "bin" / f"diag_{arm}")
        # restore clean source tree after diag build
        sync_tree_fresh(EXP / arm, src_dir)

    builds_meta["timing_bins"] = timing_bins
    builds_meta["diag_bins"] = diag_bins
    (OUT / "builds_meta.json").write_text(json.dumps(builds_meta, indent=2))
    print("BUILD_ALL_DONE", flush=True)


def drop_caches():
    subprocess.run(["sync"], check=True, timeout=30)
    with open("/proc/sys/vm/drop_caches", "w") as f:
        f.write("3\n")


def run_bin(bin_path: pathlib.Path, env_extra: dict, timeout=CMD_TIMEOUT):
    env = {
        "HOME": HOME_RUN, "PATH": "/usr/local/bin:/usr/bin:/bin",
        "TMPDIR": str(OUT / "tmp"), "LANG": "C.UTF-8",
        **env_extra,
    }
    r0 = resource.getrusage(resource.RUSAGE_CHILDREN)
    t0 = time.monotonic()
    cmd = ["timeout", "--kill-after=5", str(timeout), "taskset", "-c", CPUS, str(bin_path)]
    try:
        p = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=timeout + 10)
        timed_out = p.returncode == 124 or p.returncode == 137
    except subprocess.TimeoutExpired as e:
        p = e
        timed_out = True
    wall_proc = time.monotonic() - t0
    r1 = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu_proc = (r1.ru_utime - r0.ru_utime) + (r1.ru_stime - r0.ru_stime)
    out = p.stdout or ""
    err = p.stderr or ""
    parsed = None
    for line in out.splitlines():
        if line.startswith("BENCH_JSON "):
            parsed = json.loads(line[len("BENCH_JSON "):])
    res = {
        "returncode": p.returncode,
        "timed_out": timed_out,
        "process_wall_s": round(wall_proc, 4),
        "process_cpu_s": round(cpu_proc, 4),
    }
    if parsed is not None:
        res.update(parsed)
    else:
        res["stdout_tail"] = out[-1500:]
        res["stderr_tail"] = err[-2000:]
    return res


def ensure_fixture(case: str, size: int):
    key = f"{case}_{size}"
    fx = OUT / "fixtures" / f"{key}.sqlite"
    meta_f = OUT / "fixtures" / f"{key}.json"
    if fx.exists() and meta_f.exists():
        return fx
    fx.parent.mkdir(parents=True, exist_ok=True)
    fx.unlink(missing_ok=True)
    work = OUT / "runs" / f"fixture_{key}"
    shutil.rmtree(work, ignore_errors=True)
    r = run_bin(
        OUT / "bin" / "time_main",
        {
            "BENCH_MODE": "setup", "BENCH_DIR": str(work), "BENCH_CASE": case, "BENCH_SIZE": str(size),
            "BENCH_FIXTURE_OUT": str(fx),
        },
        timeout=SETUP_TIMEOUT,
    )
    shutil.rmtree(work, ignore_errors=True)
    if r["returncode"] != 0:
        raise SystemExit(f"fixture setup failed for {key}: {json.dumps(r)[-2500:]}")
    meta = {
        "case": case, "size": size, "fixture_sqlite_sha256": sha256_file(fx),
        "fixture_bytes": fx.stat().st_size, "setup_timeout_s": SETUP_TIMEOUT,
        "setup_process_wall_s": r["process_wall_s"],
    }
    meta_f.write_text(json.dumps(meta, indent=2))
    print(f"fixture {key} ready: {meta['fixture_bytes'] / 1e6:.1f} MB sha={meta['fixture_sqlite_sha256'][:16]}", flush=True)
    return fx


def expected_map(case: str, size: int) -> int:
    return {"ordinary": 0, "one_inode": 1, "pairs": size // 2, "outside": size, "multi_window": 1}[case]


def run_measure(kind: str, arm: str, case: str, size: int, at: bool, repeats=1, timeout=CMD_TIMEOUT, extra_env=None):
    fx = OUT / "fixtures" / f"{case}_{size}.sqlite"
    tag = f"{kind}_{arm}_{case}_{size}_{'at' if at else 'ws'}_{os.getpid()}_{time.time_ns()}"
    rdir = OUT / "runs" / tag
    r = run_bin(
        OUT / "bin" / f"{kind}_{arm}",
        {
            "BENCH_MODE": "measure", "BENCH_CASE": case, "BENCH_SIZE": str(size),
            "BENCH_AT": "main" if at else "", "BENCH_STORE": str(fx), "BENCH_RUN_DIR": str(rdir),
            "BENCH_REPEATS": str(repeats), "BENCH_IDLE_MS": "1000",
            **(extra_env or {}),
        },
        timeout=timeout,
    )
    shutil.rmtree(rdir, ignore_errors=True)
    return r


def check_ok(res: dict):
    if res["returncode"] != 0 or res.get("timed_out"):
        raise SystemExit(f"run failed/timed out: {json.dumps(res)[-2500:]}")


def median(vals):
    return statistics.median(vals)


def pair_delta_pct(b_vals, a_vals):
    return (median(b_vals) - median(a_vals)) / median(a_vals) * 100.0


def run_pairs_for_case(case: str, size: int, at: bool, do_noise=True):
    fx = ensure_fixture(case, size)
    label = f"{'at' if at else 'ws'}_{case}_{size}"
    print(f"=== QUICK CASE {label} ===", flush=True)
    out = {"label": label, "case": case, "size": size, "mode": "at" if at else "ws", "fixture": str(fx)}
    if do_noise:
        noise_main = []
        for i in range(6):
            drop_caches()
            r = run_measure("time", "main", case, size, at)
            check_ok(r)
            r["seq"] = f"noise_{i}"
            noise_main.append(r)
        pairs_nm = [(noise_main[2 * i], noise_main[2 * i + 1]) for i in range(3)]
        noise_wall_pair_pct = [abs(b["wall_s"] - a["wall_s"]) / a["wall_s"] * 100 for a, b in pairs_nm]
        noise_cpu_pair_pct = [abs(b["cpu_s"] - a["cpu_s"]) / a["cpu_s"] * 100 for a, b in pairs_nm]
        all_main_walls = [r["wall_s"] for r in noise_main]
        noise_band_pct = (max(all_main_walls) - min(all_main_walls)) / median(all_main_walls) * 100
        out["main_vs_main"] = {
            "runs": noise_main,
            "wall_pair_deltas_pct": noise_wall_pair_pct,
            "cpu_pair_deltas_pct": noise_cpu_pair_pct,
            "wall_max_pair_delta_pct": max(noise_wall_pair_pct),
            "cpu_max_pair_delta_pct": max(noise_cpu_pair_pct),
            "wall_main_range_pct_of_median": noise_band_pct,
            "wall_median_s": median(all_main_walls),
        }
    a_runs, b_runs = [], []
    # Three predeclared alternating pairs: AB, BA, AB
    order = ["AB", "BA", "AB"]
    for pi, pair in enumerate(order):
        arms_seq = [("main", a_runs), ("change", b_runs)] if pair == "AB" else [("change", b_runs), ("main", a_runs)]
        for arm_name, bucket in arms_seq:
            drop_caches()
            r = run_measure("time", arm_name, case, size, at)
            check_ok(r)
            r["pair"] = f"{pair}#{pi + 1}"
            r["arm"] = arm_name
            bucket.append(r)
    aw = [r["wall_s"] for r in a_runs]
    bw = [r["wall_s"] for r in b_runs]
    ac = [r["cpu_s"] for r in a_runs]
    bc = [r["cpu_s"] for r in b_runs]
    ap = [r["process_cpu_s"] for r in a_runs]
    bp = [r["process_cpu_s"] for r in b_runs]
    phashes = set(c["partition_hash"] for r in (a_runs + b_runs) for c in r["checks"])
    counts_ok = all(c["count"] == (3 if case == "multi_window" else size) for r in (a_runs + b_runs) for c in r["checks"])
    if len(phashes) != 1 or not counts_ok:
        out["main_runs"] = a_runs
        out["change_runs"] = b_runs
        (OUT / "quick_partial_on_mismatch.json").write_text(json.dumps(out, indent=2))
        raise SystemExit(f"STOP: differing hard-link partition / count on {label}: phash={len(phashes)} counts_ok={counts_ok}")
    # Exact committed tree-id check under one pinned CLOCK_REALTIME instant
    # (untimed verification runs; timing runs above never preload freeze_rt).
    fenv = {"LD_PRELOAD": str(OUT / "bin/libfreeze_rt.so")}
    fm = run_measure("time", "main", case, size, at, timeout=SETUP_TIMEOUT, extra_env=fenv)
    fc = run_measure("time", "change", case, size, at, timeout=SETUP_TIMEOUT, extra_env=fenv)
    fm2 = run_measure("time", "main", case, size, at, timeout=SETUP_TIMEOUT, extra_env=fenv)
    check_ok(fm); check_ok(fc); check_ok(fm2)
    frozen_roots_equal = (fm["roots"] == fc["roots"] == fm2["roots"])
    if not frozen_roots_equal:
        raise SystemExit(f"STOP: frozen-clock tree ids differ on {label}: main={fm['roots']} change={fc['roots']} main2={fm2['roots']}")
    out["frozen_clock_roots"] = {"main": fm["roots"][0], "change": fc["roots"][0], "equal": True, "note": "untimed verification with LD_PRELOAD freeze_rt CLOCK_REALTIME pinned; timing runs unpinned"}
    out["main_runs"] = a_runs
    out["change_runs"] = b_runs
    out["root_tree_id_frozen"] = fm["roots"][0]
    out["partition_hash"] = next(iter(phashes))
    out["main_wall_median_s"] = median(aw)
    out["change_wall_median_s"] = median(bw)
    out["wall_speedup_pct"] = (median(aw) - median(bw)) / median(aw) * 100.0
    out["wall_delta_pct"] = pair_delta_pct(bw, aw)
    out["main_cpu_median_s"] = median(ac)
    out["change_cpu_median_s"] = median(bc)
    out["cpu_delta_pct"] = pair_delta_pct(bc, ac)
    out["proc_cpu_delta_pct"] = pair_delta_pct(bp, ap)
    out["store_sql_equal"] = all(r["store_sql_roles"] == a_runs[0]["store_sql_roles"] for r in b_runs + a_runs)
    print(
        f"[{label}] wall {out['main_wall_median_s']*1e3:.1f} -> {out['change_wall_median_s']*1e3:.1f} ms "
        f"(speedup {out['wall_speedup_pct']:+.2f}%, delta {out['wall_delta_pct']:+.2f}%) "
        f"cpu delta {out['cpu_delta_pct']:+.2f}% noise_wall_max_pair={out.get('main_vs_main', {}).get('wall_max_pair_delta_pct', float('nan')):.2f}%",
        flush=True,
    )
    return out


def cmd_probe():
    res = run_pairs_for_case("pairs", 20000, at=False, do_noise=True)
    (OUT / "probe_pairs.json").write_text(json.dumps(res, indent=2))
    print("PROBE_DONE", flush=True)


def cmd_quick():
    results = []
    p = OUT / "quick_results.json"
    if p.exists():
        results = json.loads(p.read_text())
    done_labels = {r["label"] for r in results}
    for mode_at in (False, True):
        for case in QUICK_SHAPES:
            label = f"{'at' if mode_at else 'ws'}_{case}_{QUICK_SIZE}"
            if label in done_labels:
                continue
            results.append(run_pairs_for_case(case, QUICK_SIZE, at=mode_at, do_noise=True))
            p.write_text(json.dumps(results, indent=2))
    print("QUICK_DONE", flush=True)


def cmd_diag():
    rows = []
    cases = [(c, QUICK_SIZE) for c in QUICK_SHAPES] + [("multi_window", QUICK_SIZE)]
    for case, size in cases:
        ensure_fixture(case, size)
        for at in (False, True):
            row = {"case": case, "size": size, "mode": "at" if at else "ws", "arms": {}}
            fenv = {"LD_PRELOAD": str(OUT / "bin/libfreeze_rt.so")}
            for arm in ("main", "change"):
                drop_caches()
                r = run_measure("diag", arm, case, size, at, timeout=SETUP_TIMEOUT, extra_env=fenv)
                check_ok(r)
                row["arms"][arm] = r
                if arm == "change":
                    exp = expected_map(case, size)
                    assert r["map_peak_len"] == exp, (case, at, r["map_peak_len"], exp)
                    if exp == 0:
                        assert r["map_peak_cap"] == 0, (case, at, r["map_peak_cap"])
            row["roots_equal"] = row["arms"]["main"]["roots"] == row["arms"]["change"]["roots"]
            row["partition_equal"] = row["arms"]["main"]["checks"] == row["arms"]["change"]["checks"]
            assert row["roots_equal"] and row["partition_equal"], f"diag mismatch {case} {at}"
            m = row["arms"]["main"]
            c = row["arms"]["change"]
            row["map_delta_main_minus_change"] = {
                "op_acquire": m["op_acquire"] - c["op_acquire"],
                "op_release": m["op_release"] - c["op_release"],
                "op_record_get": m["op_record_get"] - c["op_record_get"],
                "op_record_get_many": m["op_record_get_many"] - c["op_record_get_many"],
                "op_record_apply": m["op_record_apply"] - c["op_record_apply"],
                "op_record_keys": m["op_record_keys"] - c["op_record_keys"],
                "op_record_entries": m["op_record_entries"] - c["op_record_entries"],
                "store_statements": sum(w[2] for w in m["store_sql_roles"]) - sum(w[2] for w in c["store_sql_roles"]),
                "store_round_trips": sum(w[1] for w in m["store_sql_roles"]) - sum(w[1] for w in c["store_sql_roles"]),
                "write_at_calls": m["write_at_calls"] - c["write_at_calls"],
                "write_at_bytes": m["write_at_bytes"] - c["write_at_bytes"],
            }
            if case == "multi_window":
                assert c["write_at_calls"] == 5 and c["write_at_bytes"] == 512000, (c["write_at_calls"], c["write_at_bytes"])
            rows.append(row)
            print(f"[diag {case} {row['mode']}] map change peak len/cap={c['map_peak_len']}/{c['map_peak_cap']} "
                  f"op_rec_get {m['op_record_get']}->{c['op_record_get']} op_rec_apply {m['op_record_apply']}->{c['op_record_apply']} "
                  f"acq {m['op_acquire']}->{c['op_acquire']} writes {c['write_at_calls']} ({c['write_at_bytes']} B) "
                  f"delta sql stmts={row['map_delta_main_minus_change']['store_statements']} rt={row['map_delta_main_minus_change']['store_round_trips']}", flush=True)
    (OUT / "diag_results.json").write_text(json.dumps(rows, indent=2))
    print("DIAG_DONE", flush=True)


def cmd_rss():
    rows = []
    for case in ("outside", "ordinary"):
        ensure_fixture(case, QUICK_SIZE)
        for arm in ("main", "change"):
            drop_caches()
            r = run_measure("time", arm, case, QUICK_SIZE, False, repeats=6, extra_env={"LD_PRELOAD": str(OUT / "bin/libfreeze_rt.so")})
            check_ok(r)
            rows.append({"case": case, "arm": arm, "repeats": 6, "result": r})
            per = r["per_copy"]
            print(f"[rss {case} {arm}] rss_before={r['rss_before_kib']} after_each={[x['rss_after_kib'] for x in per]} "
                  f"peak_hwm={r['rss_peak_kib']} after_idle={r['rss_idle_kib']} walls={[x['wall_s'] for x in per]}", flush=True)
    (OUT / "rss_results.json").write_text(json.dumps(rows, indent=2))
    print("RSS_DONE", flush=True)


def cmd_large():
    p = OUT / "large_results.json"
    rows = [e for e in (json.loads(p.read_text()) if p.exists() else []) if e.get("status") == "PASS"]
    # 100k names for ordinary, pairs (50k pairs = 100k names), outside (100k distinct + 100k outside)
    plan = [
        ("ordinary", 100000, False), ("ordinary", 100000, True),
        ("pairs", 100000, False), ("pairs", 100000, True),
        ("outside", 100000, False), ("outside", 100000, True),
    ]
    done_labels = {e["label"] for e in rows}
    for case, size, at in plan:
        label = f"{'at' if at else 'ws'}_{case}_{size}"
        if label in done_labels:
            continue
        print(f"=== LARGE {label} ===", flush=True)
        entry = {"label": label, "case": case, "size": size, "mode": "at" if at else "ws", "command_timeout_s": CMD_TIMEOUT}
        try:
            ensure_fixture(case, size)
        except SystemExit as e:
            entry["status"] = "FIXTURE_LIMIT"
            entry["detail"] = str(e)[-1500:]
            rows.append(entry)
            print(f"[large {label}] fixture limit: {entry['detail'][:300]}", flush=True)
            continue
        entry["fixture"] = str(OUT / "fixtures" / f"{case}_{size}.sqlite")
        order = ["main", "change"] if len(rows) % 2 == 0 else ["change", "main"]
        entry["arms"] = {}
        timed_out = False
        for arm in order:
            drop_caches()
            r = run_measure("time", arm, case, size, at)
            entry["arms"][arm] = r
            if r["returncode"] != 0 or r.get("timed_out"):
                timed_out = True
                break
        if timed_out:
            entry["status"] = "RUN_LIMIT"
            print(f"[large {label}] run limit/timeout: rc info recorded", flush=True)
            rows.append(entry)
            (OUT / "large_results.json").write_text(json.dumps(rows, indent=2))
            continue
        m, c = entry["arms"]["main"], entry["arms"]["change"]
        entry["partition_equal"] = m["checks"] == c["checks"]
        fenv = {"LD_PRELOAD": str(OUT / "bin/libfreeze_rt.so")}
        fm = run_measure("time", "main", case, size, at, timeout=SETUP_TIMEOUT, extra_env=fenv)
        fc = run_measure("time", "change", case, size, at, timeout=SETUP_TIMEOUT, extra_env=fenv)
        check_ok(fm); check_ok(fc)
        entry["root_equal"] = fm["roots"] == fc["roots"]
        entry["root_tree_id_frozen"] = fm["roots"][0] if entry["root_equal"] else None
        assert entry["root_equal"] and entry["partition_equal"], f"LARGE TREE/PARTITION MISMATCH {label}"
        entry["wall_speedup_pct"] = (m["wall_s"] - c["wall_s"]) / m["wall_s"] * 100.0
        entry["cpu_delta_pct"] = (c["cpu_s"] - m["cpu_s"]) / m["cpu_s"] * 100.0
        entry["status"] = "PASS"
        rows.append(entry)
        (OUT / "large_results.json").write_text(json.dumps(rows, indent=2))
        # separate untimed diag for peak map len/cap at this size
        entry["diag"] = {}
        for arm in ("main", "change"):
            dr = run_measure("diag", arm, case, size, at, timeout=SETUP_TIMEOUT, extra_env=fenv)
            if dr["returncode"] == 0 and not dr.get("timed_out"):
                entry["diag"][arm] = dr
            else:
                entry["diag"][arm] = {"status": "DIAG_LIMIT", "returncode": dr["returncode"], "timed_out": dr.get("timed_out"), "process_wall_s": dr["process_wall_s"]}
        (OUT / "large_results.json").write_text(json.dumps(rows, indent=2))
        print(f"[large {label}] wall {m['wall_s']*1e3:.1f}->{c['wall_s']*1e3:.1f} ms ({entry['wall_speedup_pct']:+.2f}%) "
              f"cpu {entry['cpu_delta_pct']:+.2f}% map_len={entry['diag']['change'].get('map_peak_len', 'n/a')} "
              f"map_cap={entry['diag']['change'].get('map_peak_cap', 'n/a')} roots_equal=True", flush=True)
    print("LARGE_DONE", flush=True)




SCRUB_STRINGS = [
    "/root/s2r_bench", "/layerfs/home/s2r_bench_exp", "/root/s2r_pkg",
    "/home/agent/.layerfs/home", "/home/agent", "/root/bench1921",
    "/root/layerfs-target-main-472/release/layerfs",
]


def scrub(obj):
    if isinstance(obj, str):
        for s in SCRUB_STRINGS + [str(OUT), str(EXP)]:
            obj = obj.replace(s, "<scratch>")
        return obj
    if isinstance(obj, list):
        return [scrub(x) for x in obj]
    if isinstance(obj, dict):
        return {k: scrub(v) for k, v in obj.items()}
    return obj


def pair_matrix(a_runs, b_runs, field, scale=1.0):
    return [[round(a[field] * scale, 4), round(b[field] * scale, 4)] for a, b in zip(a_runs, b_runs)]


def sql_totals(r):
    roles = r["store_sql_roles"]
    stmts = sum(w[2] for w in roles)
    txns = sum(w[3] for w in roles)
    rt = sum(w[1] for w in roles)
    return stmts, txns, rt


def cmd_collect():
    meta = json.loads((OUT / "src_ids.json").read_text())
    builds = json.loads((OUT / "builds_meta.json").read_text())
    build_src_hashes = {
        name: hashlib.sha256((PKG_DIR / name).read_bytes()).hexdigest()
        for name in ("run_bench.py", "common.rs", "time_example.rs", "diag_example.rs", "freeze_rt.c")
        if (PKG_DIR / name).exists()
    }
    load = lambda name: json.loads((OUT / name).read_text()) if (OUT / name).exists() else None
    probe = load("probe_pairs.json")
    quick = load("quick_results.json") or []
    diag = load("diag_results.json") or []
    rss = load("rss_results.json") or []
    large = load("large_results.json") or []

    diag_idx = {(d["case"], d["size"], d["mode"]): d for d in diag}
    cases_out = {}
    for q in quick:
        key = f"{q['label']}"
        drow = diag_idx.get((q["case"], q["size"], q["mode"]))
        counts = {}
        if drow:
            ms, mt, mrt = sql_totals(drow["arms"]["main"])
            cs, ct, crt = sql_totals(drow["arms"]["change"])
            m, c = drow["arms"]["main"], drow["arms"]["change"]
            counts = {
                "store_sqlite_statements": [ms, cs],
                "store_sqlite_write_commits": [mt, ct],
                "store_sql_round_trips": [mrt, crt],
                "overlay_operation_record_get": [m["op_record_get"], c["op_record_get"]],
                "overlay_operation_record_apply": [m["op_record_apply"], c["op_record_apply"]],
                "overlay_acquire_operation": [m["op_acquire"], c["op_acquire"]],
                "overlay_release_operation": [m["op_release"], c["op_release"]],
            }
        cases_out[key] = {
            "none": {
                "goal": "cpu_ms",
                "env": {
                    "os": f"Linux {platform.machine()}",
                    "cpu": f"x86_64, pinned to CPUs {CPUS}",
                    "store": "sqlite (Normal / WAL / synchronous=NORMAL)",
                    "mount": "none (in-process StoreService file.cp SDK call, no FUSE mount)",
                    "warnings": [
                        "Cold OS page cache (sync + drop_caches=3) and a fresh process before every timed sample.",
                        "file.cp destination mtimes use wall clock; exact root tree-id equality is checked on separate untimed runs with CLOCK_REALTIME pinned.",
                    ],
                },
                "large": {
                    "files": q["size"],
                    "mode": q["mode"],
                    "time_ms": [round(q["main_wall_median_s"] * 1000, 4), round(q["change_wall_median_s"] * 1000, 4)],
                    "cpu_ms": [round(q["main_cpu_median_s"] * 1000, 4), round(q["change_cpu_median_s"] * 1000, 4)],
                    "peak_memory_mb": [round(median([r["rss_peak_kib"] for r in q["main_runs"]]) / 1024, 3), round(median([r["rss_peak_kib"] for r in q["change_runs"]]) / 1024, 3)],
                    "idle_memory_mb": [round(median([r["rss_idle_kib"] for r in q["main_runs"]]) / 1024, 3), round(median([r["rss_idle_kib"] for r in q["change_runs"]]) / 1024, 3)],
                    "pairs": {
                        "time_ms": pair_matrix(q["main_runs"], q["change_runs"], "wall_s", 1000.0),
                        "cpu_ms": pair_matrix(q["main_runs"], q["change_runs"], "cpu_s", 1000.0),
                    },
                    "counts": counts,
                },
            }
        }

    result = {
        "main": meta["layerfs_store_main_commit"],
        "change": meta["layerfs_store_task_commit"],
        "cases": cases_out,
        "measurement_notes": {
            "mount": "none — measured in-process via layerfs_store_service StoreService file.cp SDK call (Store calls run in-process per AGENTS.md); no FUSE mount in timed span.",
            "cpu_source": "CLOCK_PROCESS_CPUTIME_ID around the single file.cp call; process rusage CPU also recorded per run.",
            "cache_state": "Cold OS page cache for every sample (sync + /proc/sys/vm/drop_caches=3) and a fresh process per sample.",
            "sample_plan": "Predeclared: 6 main-vs-main noise runs paired (1,2),(3,4),(5,6), then 3 predeclared pairs in order AB, BA, AB. Median reported. Each case run once, never cherry-picked.",
            "timeouts": {"measured_command_ceiling_s": PERF_TIMEOUT, "measured_ceiling_note": "25 s declared exception ceiling; routine 20k cases complete in <2 s each", "untimed_setup_and_diag_ceiling_s": SETUP_TIMEOUT},
            "tree_id_equality": "Unfrozen runs check identical hard-link partition hash and file count; exact 64-hex committed root tree id equality is checked on untimed runs with CLOCK_REALTIME frozen (LD_PRELOAD libfreeze_rt.so, CLOCK_MONOTONIC left real).",
            "store_profile": "Normal / WAL / synchronous=NORMAL (explicit); Durable NOT_RUN — disabled by owner until explicit reauthorization.",
            "large_max_size": "100,000 copied names (largest completed). Supplementary 1,000,000-name outside-alias fixture (2,000,000 hard-linked source names) did not complete fixture setup (LayerFS init of 2M names) within 180 s of untimed setup on this shared VM, so no 1M timing is claimed per mini-bench item 3.",
            "builds": builds,
            "source_file_sha256": build_src_hashes,
        },
        "probe": probe,
        "quick": quick,
        "diag": diag,
        "rss": rss,
        "large": large,
    }
    clean = scrub(result)
    (OUT / "result.json").write_text(json.dumps(clean, indent=2) + "\n")

    lines = []
    lines.append("### Quick speed (20,000 source entries, 3 predeclared pairs AB/BA/AB, cold OS cache per sample)\n")
    lines.append("| Case | Mode | main wall ms | change wall ms | wall Δ% | main CPU ms | change CPU ms | CPU Δ% | main-vs-main max pair wall Δ% | Frozen root id equal | Store SQL equal |")
    lines.append("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |")
    for q in quick:
        nv = q.get("main_vs_main", {}).get("wall_max_pair_delta_pct")
        nv_s = f"{nv:.2f}" if nv is not None else "n/a"
        lines.append(
            f"| {q['case']} | {q['mode']} | {q['main_wall_median_s']*1e3:.1f} | {q['change_wall_median_s']*1e3:.1f} | {q['wall_delta_pct']:+.2f} | "
            f"{q['main_cpu_median_s']*1e3:.1f} | {q['change_cpu_median_s']*1e3:.1f} | {q['cpu_delta_pct']:+.2f} | {nv_s} | "
            f"{q['frozen_clock_roots']['equal']} | {q['store_sql_equal']} |"
        )
    lines.append("\nNoise control (main vs main, 3 pairs):\n")
    lines.append("| Case | Mode | main median wall ms | pair wall deltas % | max pair wall Δ% | max pair CPU Δ% |")
    lines.append("| --- | --- | ---: | --- | ---: | ---: |")
    for q in quick:
        nv = q.get("main_vs_main")
        if nv:
            deltas = ", ".join(f"{x:.2f}" for x in nv["wall_pair_deltas_pct"])
            lines.append(f"| {q['case']} | {q['mode']} | {nv['wall_median_s']*1e3:.1f} | {deltas} | {nv['wall_max_pair_delta_pct']:.2f} | {nv['cpu_max_pair_delta_pct']:.2f} |")

    lines.append("\n### Diagnostic counters (untimed instrumented build, frozen CLOCK_REALTIME, 20,000 source entries)\n")
    lines.append("| Case | Mode | map peak len (change) | map peak cap (change) | op_record_get main→change | op_record_apply main→change | acquire/release main→change | write_at calls main→change |")
    lines.append("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for d in diag:
        m, c = d["arms"]["main"], d["arms"]["change"]
        lines.append(
            f"| {d['case']} | {d['mode']} | {c['map_peak_len']} | {c['map_peak_cap']} | {m['op_record_get']}→{c['op_record_get']} | "
            f"{m['op_record_apply']}→{c['op_record_apply']} | {m['op_acquire']}→{c['op_acquire']} / {m['op_release']}→{c['op_release']} | "
            f"{m['write_at_calls']}→{c['write_at_calls']} |"
        )

    if rss:
        lines.append("\n### RSS over 6 consecutive copies in one process (20,000 source entries, ws mode)\n")
        lines.append("| Case | Arm | RSS before KiB | RSS after each copy KiB | Peak VmHWM KiB | RSS after 1 s idle KiB |")
        lines.append("| --- | --- | ---: | --- | ---: | ---: |")
        for row in rss:
            r = row["result"]
            afters = ", ".join(str(x["rss_after_kib"]) for x in r["per_copy"])
            lines.append(f"| {row['case']} | {row['arm']} | {r['rss_before_kib']} | {afters} | {r['rss_peak_kib']} | {r['rss_idle_kib']} |")

    if large:
        lines.append("\n### Large stress (one measured copy per arm, cold OS cache, pinned CPUs)\n")
        lines.append("| Case | Size | Mode | main wall s | change wall s | wall speedup % | main CPU s | change CPU s | CPU Δ% | map peak len (change) | Frozen root id equal | Partition equal | Status |")
        lines.append("| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- | --- |")
        for e in large:
            if e["status"] == "PASS":
                m, c = e["arms"]["main"], e["arms"]["change"]
                cd = e.get("diag", {}).get("change", {}).get("map_peak_len", "n/a")
                lines.append(
                    f"| {e['case']} | {e['size']} | {e['mode']} | {m['wall_s']:.3f} | {c['wall_s']:.3f} | {e['wall_speedup_pct']:+.2f} | "
                    f"{m['cpu_s']:.3f} | {c['cpu_s']:.3f} | {e['cpu_delta_pct']:+.2f} | {cd} | {e['root_equal']} | {e['partition_equal']} | {e['status']} |"
                )
            else:
                lines.append(f"| {e['case']} | {e['size']} | {e['mode']} | — | — | — | — | — | — | — | — | — | {e['status']} |")

    (OUT / "summary_tables.md").write_text("\n".join(lines) + "\n")
    print("\n".join(lines), flush=True)
    print("COLLECT_DONE", flush=True)


def cmd_scale_small():
    """Maintainer item 3 sizes 1 / 1,000 / 10,000: predeclared noise + 3 AB/BA/AB pairs."""
    p = OUT / "scale_small_results.json"
    rows = json.loads(p.read_text()) if p.exists() else []
    done = {(r["case"], r["size"], r["mode"]) for r in rows}
    plan = [
        ("ordinary", 1), ("outside", 1),
        ("ordinary", 1000), ("pairs", 1000), ("outside", 1000),
        ("ordinary", 10000), ("pairs", 10000), ("outside", 10000),
    ]
    for case, size in plan:
        for at in (False, True):
            if (case, size, "at" if at else "ws") in done:
                continue
            rows.append(run_pairs_for_case(case, size, at=at, do_noise=True))
            p.write_text(json.dumps(rows, indent=2))
    print("SCALE_SMALL_DONE", flush=True)


def _ms(x):
    return round(x * 1000.0, 3)


def _mb_from_kib(k):
    return round(k / 1024.0, 3)


def _sql_totals(roles):
    # roles: [writer, control, readers] each [connects, round_trips, statements, transactions]
    return {
        "store_sqlite_statements": sum(r[2] for r in roles),
        "store_sqlite_round_trips": sum(r[1] for r in roles),
        "store_sqlite_write_commits": sum(r[3] for r in roles),
    }


DISK_RSS_TIMEOUT = 110  # `timeout --kill-after=5 110` SIGKILLs by 115 s; subprocess backstop at 120 s


def run_measure_keep_dir(kind, arm, case, size, at, repeats=1, timeout=DISK_RSS_TIMEOUT, extra_env=None):
    """Same invocation as run_measure; reads final file sizes via held open fds.

    common.rs unlinks BENCH_RUN_DIR itself after opened.stop() and before exiting, so
    rdir does not exist after subprocess exit. A watcher thread opens each target file
    O_RDONLY (taking no fcntl/flock lock and leaving st_nlink unchanged at 1 — overlay's
    allocation-file identity check requires nlink == 1) as soon as its inode exists
    during fixture copy / Store+overlay open, before the first timed copy, then sleeps
    without polling while copies run. After child exit, unlinking run_root leaves each
    inode and its pages alive via our open descriptor, so os.fstat(fd).st_size is the
    exact final size of each file after close. Fds are closed before returning. No
    benchmark binary, source or command is modified.
    """
    import threading

    fx = OUT / "fixtures" / f"{case}_{size}.sqlite"
    tag = f"{kind}_{arm}_{case}_{size}_{'at' if at else 'ws'}_{os.getpid()}_{time.time_ns()}"
    rdir = OUT / "runs" / tag
    before_store_bytes = fx.stat().st_size
    targets = {
        "store": rdir / "store.sqlite",
        "wal": rdir / "store.sqlite-wal",
        "overlay": rdir / "overlay" / "overlay.sqlite",
    }
    fds = {}
    nlinks = {}
    done = threading.Event()

    def watch():
        t_start = time.monotonic()
        while not done.is_set():
            for key, src in targets.items():
                if key in fds:
                    continue
                try:
                    fd = os.open(src, os.O_RDONLY)
                except OSError:
                    continue
                fds[key] = fd
                nlinks[key] = os.fstat(fd).st_nlink
            if ("store" in fds and "overlay" in fds and "wal" in fds) or time.monotonic() - t_start > 15.0:
                return
            time.sleep(0.003)

    wt = threading.Thread(target=watch, name="disk-fd-holder", daemon=True)
    wt.start()
    try:
        r = run_bin(
            OUT / "bin" / f"{kind}_{arm}",
            {
                "BENCH_MODE": "measure", "BENCH_CASE": case, "BENCH_SIZE": str(size),
                "BENCH_AT": "main" if at else "", "BENCH_STORE": str(fx), "BENCH_RUN_DIR": str(rdir),
                "BENCH_REPEATS": str(repeats), "BENCH_IDLE_MS": "1000",
                **(extra_env or {}),
            },
            timeout=timeout,
        )
    finally:
        done.set()
        wt.join(timeout=2.0)
    try:
        check_ok(r)
        assert "store" in fds, "store.sqlite fd was not opened"
        after_store_bytes = os.fstat(fds["store"]).st_size
        after_wal_bytes = os.fstat(fds["wal"]).st_size if "wal" in fds else 0
        overlay_after_bytes = os.fstat(fds["overlay"]).st_size if "overlay" in fds else 0
        store_nlink_at_open = nlinks["store"]
        ovl_nlink_at_open = nlinks.get("overlay")
        wal_captured = "wal" in fds
    finally:
        for fd in fds.values():
            os.close(fd)
    stats = {
        "store_before_bytes": before_store_bytes,
        "store_after_bytes": after_store_bytes,
        "wal_after_bytes": after_wal_bytes,
        "overlay_after_bytes": overlay_after_bytes,
        "store_nlink_at_open": store_nlink_at_open,
        "overlay_nlink_at_open": ovl_nlink_at_open,
        "wal_fd_captured": wal_captured,
        "store_delta_kb": round((after_store_bytes - before_store_bytes) / 1024.0, 3),
        "store_plus_wal_delta_kb": round((after_store_bytes + after_wal_bytes - before_store_bytes) / 1024.0, 3),
        "store_after_kb": round(after_store_bytes / 1024.0, 3),
        "store_before_kb": round(before_store_bytes / 1024.0, 3),
        "overlay_after_kb": round(overlay_after_bytes / 1024.0, 3),
    }
    shutil.rmtree(rdir, ignore_errors=True)
    return r, stats


def _rss_compact(r):
    return {
        "rss_before_mb": _mb_from_kib(r["rss_before_kib"]),
        "rss_after_each_copy_mb": [_mb_from_kib(x["rss_after_kib"]) for x in r["per_copy"]],
        "peak_hwm_mb": _mb_from_kib(r["rss_peak_kib"]),
        "rss_after_1s_idle_mb": _mb_from_kib(r["rss_idle_kib"]),
        "root_first": r["roots"][0],
    }


def cmd_rss_control():
    """Predeclared RSS noise control for 6 consecutive copies in one process.

    Per shape: 6 main-vs-main runs (3 noise pairs) first, then 3 AB/BA/AB pairs.
    Runs with frozen CLOCK_REALTIME exactly like cmd_rss, timeout 110 s per process.
    Reports all raw RSS curves, medians, main-vs-main idle spread and per-copy slopes.
    Predeclared, never re-run to pick a preferred sample; completed shapes are not re-run.
    """
    p = OUT / "rss_noise_results.json"
    rows = json.loads(p.read_text()) if p.exists() else []
    done = {r["case"] for r in rows}
    fenv = {"LD_PRELOAD": str(OUT / "bin/libfreeze_rt.so")}
    for case in ("ordinary", "outside"):
        if case in done:
            continue
        ensure_fixture(case, QUICK_SIZE)
        print(f"=== RSS_NOISE {case} ws ===", flush=True)
        noise_raw = []
        for i in range(6):
            drop_caches()
            r = run_measure("time", "main", case, QUICK_SIZE, False, repeats=6, timeout=DISK_RSS_TIMEOUT, extra_env=fenv)
            check_ok(r)
            noise_raw.append(r)
        a_raw, b_raw = [], []
        for pi, pair in enumerate(["AB", "BA", "AB"]):
            seq = [("main", a_raw), ("change", b_raw)] if pair == "AB" else [("change", b_raw), ("main", a_raw)]
            for arm, bucket in seq:
                drop_caches()
                r = run_measure("time", arm, case, QUICK_SIZE, False, repeats=6, timeout=DISK_RSS_TIMEOUT, extra_env=fenv)
                check_ok(r)
                bucket.append(r)
        all_runs = noise_raw + a_raw + b_raw
        root_lists = [tuple(r["roots"]) for r in all_runs]
        phashes = {c["partition_hash"] for r in all_runs for c in r["checks"]}
        counts_ok = all(c["count"] == QUICK_SIZE for r in all_runs for c in r["checks"])
        assert len(set(root_lists)) == 1 and len(phashes) == 1 and counts_ok, f"STOP rss_control tree/partition mismatch {case}"

        noise_idle = [x["rss_idle_kib"] for x in noise_raw]
        noise_pair_idle_deltas_mb = [
            round(abs(noise_idle[2 * i + 1] - noise_idle[2 * i]) / 1024.0, 3) for i in range(3)
        ]
        main_idle_med = _mb_from_kib(median([x["rss_idle_kib"] for x in a_raw]))
        change_idle_med = _mb_from_kib(median([x["rss_idle_kib"] for x in b_raw]))
        noise_min_mb, noise_max_mb = _mb_from_kib(min(noise_idle)), _mb_from_kib(max(noise_idle))
        main_curve = [_mb_from_kib(median([r["per_copy"][j]["rss_after_kib"] for r in a_raw])) for j in range(6)]
        change_curve = [_mb_from_kib(median([r["per_copy"][j]["rss_after_kib"] for r in b_raw])) for j in range(6)]
        summary = {
            "repeats_per_run": 6,
            "command_timeout_s": DISK_RSS_TIMEOUT,
            "frozen_clock": True,
            "roots_all_12_runs_equal": True,
            "root_first": root_lists[0][0],
            "partition_equal_all_runs": True,
            "main_vs_main_idle_runs_mb": [_mb_from_kib(x) for x in noise_idle],
            "main_vs_main_pair_idle_abs_deltas_mb": noise_pair_idle_deltas_mb,
            "main_vs_main_max_pair_idle_abs_delta_mb": round(max(noise_pair_idle_deltas_mb), 3),
            "main_vs_main_idle_min_mb": noise_min_mb,
            "main_vs_main_idle_max_mb": noise_max_mb,
            "main_vs_main_idle_spread_mb": round(noise_max_mb - noise_min_mb, 3),
            "main_ab_idle_median_mb": main_idle_med,
            "change_ab_idle_median_mb": change_idle_med,
            "idle_delta_change_minus_main_mb": round(change_idle_med - main_idle_med, 3),
            "idle_delta_pct_of_main": round((change_idle_med - main_idle_med) / main_idle_med * 100.0, 2),
            "ab_pair_idle_mb": [[_mb_from_kib(m["rss_idle_kib"]), _mb_from_kib(c["rss_idle_kib"])] for m, c in zip(a_raw, b_raw)],
            "main_peak_hwm_median_mb": _mb_from_kib(median([x["rss_peak_kib"] for x in a_raw])),
            "change_peak_hwm_median_mb": _mb_from_kib(median([x["rss_peak_kib"] for x in b_raw])),
            "main_per_copy_median_mb": main_curve,
            "change_per_copy_median_mb": change_curve,
            "main_copy1_to_copy6_slope_mb_per_copy": round((main_curve[5] - main_curve[0]) / 5.0, 4),
            "change_copy1_to_copy6_slope_mb_per_copy": round((change_curve[5] - change_curve[0]) / 5.0, 4),
            "abs_idle_median_delta_le_main_noise_max_pair_delta": abs(round(change_idle_med - main_idle_med, 3)) <= round(max(noise_pair_idle_deltas_mb), 3),
            "change_idle_median_within_main_noise_min_max_band": noise_min_mb <= change_idle_med <= noise_max_mb,
        }
        rows.append({
            "case": case, "mode": "ws", "summary": summary,
            "noise_main": [_rss_compact(r) for r in noise_raw],
            "main_runs": [_rss_compact(r) for r in a_raw],
            "change_runs": [_rss_compact(r) for r in b_raw],
        })
        p.write_text(json.dumps(rows, indent=2))
        print(f"RSS_NOISE_DONE {case} delta_idle={summary['idle_delta_change_minus_main_mb']:+.3f} MB "
              f"noise_max_pair={summary['main_vs_main_max_pair_idle_abs_delta_mb']:.3f} MB "
              f"noise_spread={summary['main_vs_main_idle_spread_mb']:.3f} MB", flush=True)
    print("RSS_CONTROL_ALL_DONE", flush=True)


def _disk_sample_pub(r, st, arm, pair_tag):
    return {
        "arm": arm, "pair": pair_tag,
        **st,
        "root_tree_id": r["roots"][0],
        "process_wall_s": r["process_wall_s"],
    }


def cmd_disk():
    """Predeclared Store file disk_kb measurement (unmeasured in original run; measured once here).

    disk_kb = (Store store.sqlite size after committed file.cp) - (fixture store.sqlite size before),
    in KiB. Also records WAL bytes after, overlay.sqlite size after, and raw pairs.
    20,000 names (ordinary, one_inode, pairs, outside x ws/at): 6 main-vs-main + 3 AB/BA/AB pairs.
    100,000 names (ordinary, pairs, outside x ws/at): 1 cold sample per arm (matching cmd_large).
    Frozen CLOCK_REALTIME on every sample so committed root ids must match across all runs of a cell
    and between arms (hard STOP on any difference). Never re-runs completed cells.
    """
    p = OUT / "disk_results.json"
    rows = json.loads(p.read_text()) if p.exists() else []
    done = {(r["case"], r["size"], r["mode"]) for r in rows}
    fenv = {"LD_PRELOAD": str(OUT / "bin/libfreeze_rt.so")}

    plan_pairs = [(c, QUICK_SIZE, at) for c in ("ordinary", "one_inode", "pairs", "outside") for at in (False, True)]
    for case, size, at in plan_pairs:
        mode = "at" if at else "ws"
        if (case, size, mode) in done:
            continue
        ensure_fixture(case, size)
        print(f"=== DISK 20k {mode}_{case}_{size} ===", flush=True)
        noise_t, a_t, b_t = [], [], []
        for i in range(6):
            drop_caches()
            r, st = run_measure_keep_dir("time", "main", case, size, at, repeats=1, extra_env=fenv)
            noise_t.append((r, st))
        for pi, pair in enumerate(["AB", "BA", "AB"]):
            seq = [("main", a_t), ("change", b_t)] if pair == "AB" else [("change", b_t), ("main", a_t)]
            for arm, bucket in seq:
                drop_caches()
                r, st = run_measure_keep_dir("time", arm, case, size, at, repeats=1, extra_env=fenv)
                bucket.append((r, st))
        all_t = noise_t + a_t + b_t
        roots = {r["roots"][0] for r, _ in all_t}
        phashes = {c["partition_hash"] for r, _ in all_t for c in r["checks"]}
        counts_ok = all(c["count"] == size for r, _ in all_t for c in r["checks"])
        assert len(roots) == 1 and len(phashes) == 1 and counts_ok, (
            f"STOP disk root/partition mismatch {case}/{mode}: roots={len(roots)} ph={len(phashes)} counts={counts_ok}"
        )
        noise_samples = [_disk_sample_pub(r, st, "main", f"noise#{i + 1}") for i, (r, st) in enumerate(noise_t)]
        ptags = ["AB#1", "BA#2", "AB#3"]
        a_s = [_disk_sample_pub(r, st, "main", ptags[i]) for i, (r, st) in enumerate(a_t)]
        b_s = [_disk_sample_pub(r, st, "change", ptags[i]) for i, (r, st) in enumerate(b_t)]
        a_kb = [s["store_delta_kb"] for s in a_s]
        b_kb = [s["store_delta_kb"] for s in b_s]
        noise_kb = [s["store_delta_kb"] for s in noise_samples]
        noise_pair_diffs = [round(abs(noise_kb[2 * i + 1] - noise_kb[2 * i]), 3) for i in range(3)]
        entry = {
            "case": case, "size": size, "mode": mode, "kind": "pairs",
            "disk_kb": [round(median(a_kb), 3), round(median(b_kb), 3)],
            "disk_pairs_kb": [[m["store_delta_kb"], c["store_delta_kb"]] for m, c in zip(a_s, b_s)],
            "disk_detail": {
                "definition": "store.sqlite size after committed file.cp minus fixture store.sqlite size before, KiB",
                "store_before_kb": a_s[0]["store_before_kb"],
                "store_plus_wal_delta_kb_medians": [round(median([s["store_plus_wal_delta_kb"] for s in a_s]), 3), round(median([s["store_plus_wal_delta_kb"] for s in b_s]), 3)],
                "overlay_after_kb_medians": [round(median([s["overlay_after_kb"] for s in a_s]), 3), round(median([s["overlay_after_kb"] for s in b_s]), 3)],
                "main_vs_main_disk_deltas_kb": noise_kb,
                "main_vs_main_pair_abs_disk_delta_kb": noise_pair_diffs,
                "main_vs_main_max_pair_abs_disk_delta_kb": max(noise_pair_diffs),
                "roots_identical_all_runs": True,
                "root_tree_id": next(iter(roots)),
                "process_wall_s_max": round(max(s["process_wall_s"] for s in noise_samples + a_s + b_s), 3),
            },
            "noise_samples": noise_samples,
            "main_samples": a_s,
            "change_samples": b_s,
        }
        rows.append(entry)
        p.write_text(json.dumps(rows, indent=2))
        print(f"DISK_20K_DONE {mode}_{case}: disk_kb {entry['disk_kb']}, noise max pair Δ {max(noise_pair_diffs)} KiB", flush=True)

    plan_single = [(c, 100000, at) for c in ("ordinary", "pairs", "outside") for at in (False, True)]
    for case, size, at in plan_single:
        mode = "at" if at else "ws"
        if (case, size, mode) in done:
            continue
        fx = OUT / "fixtures" / f"{case}_{size}.sqlite"
        if not fx.exists():
            raise SystemExit(f"missing prebuilt 100k fixture for disk single sample: {fx.name} (not building new fixtures in disk step)")
        print(f"=== DISK 100k {mode}_{case}_{size} ===", flush=True)
        samples = {}
        for arm in ("main", "change"):
            drop_caches()
            r, st = run_measure_keep_dir("time", arm, case, size, at, repeats=1, extra_env=fenv)
            samples[arm] = (r, _disk_sample_pub(r, st, arm, "single"))
        rm, cm = samples["main"][0], samples["change"][0]
        assert rm["roots"] == cm["roots"], f"STOP disk 100k frozen root mismatch {case}/{mode}"
        ph_m = {c["partition_hash"] for c in rm["checks"]}
        ph_c = {c["partition_hash"] for c in cm["checks"]}
        assert len(ph_m) == 1 and ph_m == ph_c, f"STOP disk 100k partition mismatch {case}/{mode}"
        sm, sc = samples["main"][1], samples["change"][1]
        entry = {
            "case": case, "size": size, "mode": mode, "kind": "single",
            "disk_kb": [sm["store_delta_kb"], sc["store_delta_kb"]],
            "disk_pairs_kb": [],
            "disk_detail": {
                "definition": "store.sqlite size after committed file.cp minus fixture store.sqlite size before, KiB (one cold sample per arm)",
                "store_before_kb": sm["store_before_kb"],
                "store_plus_wal_delta_kb": [sm["store_plus_wal_delta_kb"], sc["store_plus_wal_delta_kb"]],
                "overlay_after_kb": [sm["overlay_after_kb"], sc["overlay_after_kb"]],
                "roots_equal_frozen": True,
                "root_tree_id": sm["root_tree_id"],
            },
            "main_samples": [sm],
            "change_samples": [sc],
        }
        rows.append(entry)
        p.write_text(json.dumps(rows, indent=2))
        print(f"DISK_100K_DONE {mode}_{case}: disk_kb {entry['disk_kb']}", flush=True)
    print("DISK_ALL_DONE", flush=True)


def cmd_result():
    """Assemble the public result.json from measured JSONs and pins.json (no re-measurement)."""
    pins_p = OUT / "pins.json"
    pins = json.loads(pins_p.read_text()) if pins_p.exists() else {}
    ids = json.loads((OUT / "src_ids.json").read_text())
    main_c = pins.get("main_commit", ids["layerfs_store_main_commit"])
    change_c = pins.get("task_final_commit", ids["layerfs_store_task_commit"])
    quick = {(r["case"], r["size"], r["mode"]): r for r in json.loads((OUT / "quick_results.json").read_text())}
    small_p = OUT / "scale_small_results.json"
    small = {(r["case"], r["size"], r["mode"]): r for r in (json.loads(small_p.read_text()) if small_p.exists() else [])}
    large = {(r["case"], r["size"], r["mode"]): r for r in json.loads((OUT / "large_results.json").read_text()) if r.get("status") == "PASS" and "arms" in r}
    diag = json.loads((OUT / "diag_results.json").read_text())
    rss = json.loads((OUT / "rss_results.json").read_text())
    pg_frozen_p = OUT / "pg_equivalence_frozen.json"
    pg_frozen = json.loads(pg_frozen_p.read_text()) if pg_frozen_p.exists() else {}
    pg_unfrozen_p = OUT / "pg_equivalence.json"
    pg_unfrozen = json.loads(pg_unfrozen_p.read_text()) if pg_unfrozen_p.exists() else {}

    def entry_from_pairs(r, disk_entry=None):
        a, b = r["main_runs"], r["change_runs"]
        nv = r.get("main_vs_main", {})
        nv_runs = nv.get("runs", [])
        pairs_t = [[_ms(m["wall_s"]), _ms(c["wall_s"])] for m, c in zip(a, b)]
        pairs_c = [[_ms(m["cpu_s"]), _ms(c["cpu_s"])] for m, c in zip(a, b)]
        pairs_peak = [[_mb_from_kib(m["rss_peak_kib"]), _mb_from_kib(c["rss_peak_kib"])] for m, c in zip(a, b)]
        pairs_idle = [[_mb_from_kib(m["rss_idle_kib"]), _mb_from_kib(c["rss_idle_kib"])] for m, c in zip(a, b)]
        paired_cpu = [round((c["cpu_s"] - m["cpu_s"]) / m["cpu_s"] * 100.0, 2) for m, c in zip(a, b)]
        # mini-bench.md: pairs of numbers are medians of the three; counts is first run.
        m0 = a[0]
        mc = b[0]
        ct_m, ct_c = _sql_totals(m0["store_sql_roles"]), _sql_totals(mc["store_sql_roles"])
        e = {
            "files": r["size"],
            "time_ms": [_ms(r["main_wall_median_s"]), _ms(r["change_wall_median_s"])],
            "cpu_ms": [_ms(r["main_cpu_median_s"]), _ms(r["change_cpu_median_s"])],
            "peak_memory_mb": [_mb_from_kib(median([x["rss_peak_kib"] for x in a])), _mb_from_kib(median([x["rss_peak_kib"] for x in b]))],
            "idle_memory_mb": [_mb_from_kib(median([x["rss_idle_kib"] for x in a])), _mb_from_kib(median([x["rss_idle_kib"] for x in b]))],
            "pairs": {"time_ms": pairs_t, "cpu_ms": pairs_c, "peak_memory_mb": pairs_peak, "idle_memory_mb": pairs_idle},
            "rss_peak_kib_raw": {"main": [x["rss_peak_kib"] for x in a], "change": [x["rss_peak_kib"] for x in b]},
            "rss_idle_kib_raw": {"main": [x["rss_idle_kib"] for x in a], "change": [x["rss_idle_kib"] for x in b]},
            "paired_cpu_delta_pct_each_pair": paired_cpu,
            "cpu_delta_pct_of_medians": round(r["cpu_delta_pct"], 2),
            "wall_delta_pct_of_medians": round(r["wall_delta_pct"], 2),
            "raw_runs_ms": {
                "main_wall": [_ms(x["wall_s"]) for x in a],
                "change_wall": [_ms(x["wall_s"]) for x in b],
                "main_cpu": [_ms(x["cpu_s"]) for x in a],
                "change_cpu": [_ms(x["cpu_s"]) for x in b],
                "main_proc_cpu": [_ms(x["process_cpu_s"]) for x in a],
                "change_proc_cpu": [_ms(x["process_cpu_s"]) for x in b],
            },
            "noise_main_vs_main": {
                "max_pair_wall_delta_pct": round(nv.get("wall_max_pair_delta_pct", 0.0), 2),
                "max_pair_cpu_delta_pct": round(nv.get("cpu_max_pair_delta_pct", 0.0), 2),
                "wall_ms": [_ms(x["wall_s"]) for x in nv_runs] if nv_runs and isinstance(nv_runs[0], dict) else [],
                "cpu_ms": [_ms(x["cpu_s"]) for x in nv_runs] if nv_runs and isinstance(nv_runs[0], dict) else [],
            },
            "frozen_clock_root_id_equal": r["frozen_clock_roots"]["equal"],
            "root_tree_id": r["root_tree_id_frozen"],
            "partition_hash_equal": True,
            "counts": {"main": ct_m, "change": ct_c, "equal": ct_m == ct_c},
        }
        if disk_entry is not None:
            e["disk_kb"] = disk_entry["disk_kb"]
            e["disk_pairs_kb"] = disk_entry["disk_pairs_kb"]
            e["disk_detail"] = disk_entry["disk_detail"]
        else:
            e["disk_kb"] = None
            e["disk_note"] = "disk_kb measured at 20,000 (3 pairs) and 100,000 (1 cold sample/arm) only; null here, never interpolated"
        return e

    def entry_from_large(e, disk_entry=None):
        a, b = e["arms"]["main"], e["arms"]["change"]
        ct_m, ct_c = _sql_totals(a["store_sql_roles"]), _sql_totals(b["store_sql_roles"])
        dchg = e.get("diag", {}).get("change", {})
        entry = {
            "files": e["size"],
            "time_ms": [_ms(a["wall_s"]), _ms(b["wall_s"])],
            "cpu_ms": [_ms(a["cpu_s"]), _ms(b["cpu_s"])],
            "peak_memory_mb": [_mb_from_kib(a["rss_peak_kib"]), _mb_from_kib(b["rss_peak_kib"])],
            "idle_memory_mb": [_mb_from_kib(a["rss_idle_kib"]), _mb_from_kib(b["rss_idle_kib"])],
            "sample_note": "one measured cold-cache sample per arm on pinned CPUs; median-of-pairs not applicable",
            "cpu_delta_pct": round(e["cpu_delta_pct"], 2),
            "wall_speedup_pct": round(e["wall_speedup_pct"], 2),
            "frozen_clock_root_id_equal": e["root_equal"],
            "partition_equal": e["partition_equal"],
            "map_peak_len_change": dchg.get("map_peak_len"),
            "map_peak_cap_change": dchg.get("map_peak_cap"),
            "counts": {"main": ct_m, "change": ct_c, "equal": ct_m == ct_c},
        }
        if disk_entry is not None:
            entry["disk_kb"] = disk_entry["disk_kb"]
            entry["disk_pairs_kb"] = disk_entry["disk_pairs_kb"]
            entry["disk_detail"] = disk_entry["disk_detail"]
            entry["sample_note"] = entry["sample_note"] + "; disk_kb is that same single cold sample per arm"
        else:
            entry["disk_kb"] = None
            entry["disk_note"] = "disk_kb measured at 20,000 and 100,000 only; null here"
        return entry

    disk_p = OUT / "disk_results.json"
    disk_rows = json.loads(disk_p.read_text()) if disk_p.exists() else []
    disk_map = {(d["case"], d["size"], d["mode"]): d for d in disk_rows}
    rss_nc_p = OUT / "rss_noise_results.json"
    rss_nc_rows = json.loads(rss_nc_p.read_text()) if rss_nc_p.exists() else []

    case_names = {
        "ordinary": "ordinary_copy",
        "one_inode": "one_inode_copy",
        "pairs": "pair_copy",
        "outside": "outside_alias_copy",
    }
    cases = {}
    for ckey, cname in case_names.items():
        grid = {}
        for (cc, size, mode), r in sorted({**small, **quick}.items(), key=lambda kv: (kv[0][1], kv[0][0])):
            if cc != ckey:
                continue
            grid.setdefault(str(size), {})[mode] = entry_from_pairs(r, disk_map.get((cc, size, mode)))
        for (cc, size, mode), e in sorted(large.items()):
            if cc != ckey:
                continue
            grid.setdefault(str(size), {})[mode] = entry_from_large(e, disk_map.get((cc, size, mode)))
        large_ws = grid.get("100000", {}).get("ws")
        small_ws = grid.get("1000", {}).get("ws")
        opp_ws = grid.get("1", {}).get("ws")
        extra_note = {}
        if large_ws is None or small_ws is None or opp_ws is None:
            extra_note["grid_note"] = (
                "only sizes present in by_size_ws_and_at were predeclared and measured for this shape "
                "(one_inode was predeclared at 20,000 quick names; pairs has no 1-name case); "
                "unmeasured summary slots are null rather than filled from another size"
            )
        block = {
            "goal": "cpu_ms",
            "env": {
                "os": "Linux x86_64",
                "cpu": "30-vCPU host VM, benchmark processes pinned to CPUs 4-11 via taskset",
                "store": "sqlite",
                "profile": "Normal (WAL, synchronous=NORMAL)",
                "warnings": [
                    "Shared host VM also runs an unrelated long-lived KVM guest process; per-case main-vs-main noise pairs are recorded verbatim"
                ],
            },
            "large": large_ws,
            "small": small_ws,
            "opposite": opp_ws,
            "by_size_ws_and_at": grid,
            **extra_note,
        }
        cases[cname] = {"none": block}

    diag_pub = []
    for d in diag:
        m, c = d["arms"]["main"], d["arms"]["change"]
        diag_pub.append({
            "case": d["case"], "mode": d["mode"],
            "map_peak_len_change": c["map_peak_len"], "map_peak_cap_change": c["map_peak_cap"],
            "op_record_get": [m["op_record_get"], c["op_record_get"]],
            "op_record_apply": [m["op_record_apply"], c["op_record_apply"]],
            "overlay_operation_acquire": [m["op_acquire"], c["op_acquire"]],
            "overlay_operation_release": [m["op_release"], c["op_release"]],
            "write_at_calls": [m["write_at_calls"], c["write_at_calls"]],
            "write_at_bytes": [m["write_at_bytes"], c["write_at_bytes"]],
            "store_sql_delta_statements": d["map_delta_main_minus_change"]["store_statements"],
            "store_sql_delta_round_trips": d["map_delta_main_minus_change"]["store_round_trips"],
            "roots_equal": d["roots_equal"],
            "partition_equal": d["partition_equal"],
        })

    rss_pub = []
    for row in rss:
        rr = row["result"]
        rss_pub.append({
            "case": row["case"],
            "arm": row["arm"],
            "repeats": row["repeats"],
            "rss_before_mb": _mb_from_kib(rr["rss_before_kib"]),
            "rss_after_each_copy_mb": [_mb_from_kib(x["rss_after_kib"]) for x in rr["per_copy"]],
            "peak_hwm_mb": _mb_from_kib(rr["rss_peak_kib"]),
            "rss_after_1s_idle_mb": _mb_from_kib(rr["rss_idle_kib"]),
        })

    sha_main_bin = sha256_file(OUT / "bin" / "time_main")
    sha_change_bin = sha256_file(OUT / "bin" / "time_change")
    assert sha_main_bin.startswith("68b996d25f65bc40"), sha_main_bin
    assert sha_change_bin.startswith("761a59e41ce0ac50"), sha_change_bin
    mi_prov = json.loads((PKG_DIR / "machine_code_identity.json").read_text())["provenance"]
    proof = (
        "Timed quick (20,000) and large (100,000) wall/CPU values, per-cell RSS values (peak_memory_mb and "
        "idle_memory_mb are medians of the 3 AB/BA/AB runs for quick/scale_small and the single sample for 100,000), "
        "untimed diagnostics, rss_6_copies_20k, disk_storage (disk_kb) and rss_idle_noise_control runs were measured "
        f"with binaries time_main (sha256 {sha_main_bin}) built from pins.main_commit (Store main {pins['main_commit']}; "
        f"git {pins['main_git_commit']}) and time_change (sha256 {sha_change_bin}) built from pins.task_measured_commit "
        f"(<task> {pins['task_measured_commit']}). The 4 product source files in each arm hash to pins.product_sha256_main "
        "and pins.product_sha256_change (copy_at.rs, mutation.rs, recursive.rs, run.rs), identical to the delivered PR head. "
        "EXCEPTION — scale_small: the 16 rows at sizes 1, 1,000 and 10,000 in cases.*.none.by_size_ws_and_at were measured "
        f"earlier on time_change built from Store <task> commit {mi_prov['scale_small_task_commit']} and time_main built "
        f"from Store main {mi_prov['scale_small_main_commit']} (main git ceff54e62e3f6f1a2cbea6174e2b4e9559f53604). "
        "machine_code_identity.json and README.md prove each earlier scale binary is instruction-identical to its OWN "
        "arm's final pinned binary (time_change to time_change, time_main to time_main — not main to change); per "
        "AGENTS.md one-sample rule those 16 measurements were not re-rolled. pg_equivalence rows re-run on this revision "
        "on main and change with pg_equivalence.py executing each of the 10 cases in its own `timeout --kill-after=5 115` "
        "process. New disk_kb and rss_idle_noise_control runs were predeclared for the missing storage and RSS-control "
        "metrics and are published in full with all raw samples; no existing timing sample was re-run to improve a number."
    )
    pins_out = dict(pins)
    pins_out["source_identity_proof"] = proof
    disk_summary_pub = []
    for d in disk_rows:
        ms, cs = d["main_samples"], d["change_samples"]
        before_b = ms[0]["store_before_bytes"]
        before_kb = d["disk_detail"]["store_before_kb"]
        m_after_b = int(median([s["store_after_bytes"] for s in ms]))
        c_after_b = int(median([s["store_after_bytes"] for s in cs]))
        m_wal_b = int(median([s["wal_after_bytes"] for s in ms]))
        c_wal_b = int(median([s["wal_after_bytes"] for s in cs]))
        m_ov_b = int(median([s["overlay_after_bytes"] for s in ms]))
        c_ov_b = int(median([s["overlay_after_bytes"] for s in cs]))
        disk_summary_pub.append({
            "case": d["case"], "size": d["size"], "mode": d["mode"], "kind": d["kind"],
            "disk_kb": d["disk_kb"], "disk_pairs_kb": d["disk_pairs_kb"], "disk_detail": d["disk_detail"],
            "store_before_bytes": before_b,
            "store_after_bytes_median": [m_after_b, c_after_b],
            "store_after_bytes_raw": {
                "main": [s["store_after_bytes"] for s in ms],
                "change": [s["store_after_bytes"] for s in cs],
            },
            "wal_after_bytes_median": [m_wal_b, c_wal_b],
            "overlay_after_bytes_median": [m_ov_b, c_ov_b],
            "disk_kb_relative_pct": [
                round(d["disk_kb"][0] / before_kb * 100.0, 4),
                round(d["disk_kb"][1] / before_kb * 100.0, 4),
            ],
            "raw_samples": {
                "noise_main": d.get("noise_samples", []),
                "main": ms,
                "change": cs,
            },
        })

    out_doc = {
        "main": main_c,
        "change": change_c,
        "cases": cases,
        "pins": pins_out,
        "source_identity_proof": proof,
        "diagnostics_20k_untimed": diag_pub,
        "rss_6_copies_20k": rss_pub,
        "disk_storage": {
            "definition": "disk_kb is [main, change] growth in KiB of the SQLite Store file store.sqlite from fixture size before file.cp to size after opened.stop() / process exit (mini-bench.md: disk is the Store file). Each cell also carries store_before_bytes, store_after_bytes_median and raw store_after_bytes_raw, wal_after_bytes_median, overlay_after_bytes_median, disk_kb_relative_pct (growth relative to store_before_bytes) and raw_samples with every per-run byte count (plus main_vs_main_disk_deltas_kb inside disk_detail); store.sqlite-wal and overlay.sqlite sizes are separate from Store disk_kb.",
            "protocol": "20,000 names: 6 main-vs-main runs (3 noise pairs) then 3 predeclared AB/BA/AB pairs, cold fixture copy per sample, median of 3 pairs reported and all raw pairs kept; 100,000 names: one cold sample per arm matching cmd_large. Each child runs under `timeout --kill-after=5 110` (SIGKILL by 115 s). Frozen CLOCK_REALTIME on all disk samples so tree ids are compared exactly. Sizes are read after child exit via O_RDONLY file descriptors opened on each inode at creation/open (no locks taken, st_nlink left at 1, no polling during copies) because common.rs unlinks BENCH_RUN_DIR after opened.stop() before exiting. Two initial harness-only attempts aborted before writing any row to disk_results.json: (1) FileNotFoundError from that unlink after the first child exited 0; (2) hard-linking overlay.sqlite raised its nlink to 2 so overlay's nlink==1 allocation-file identity check refused it during open_sdk_at in 0.057 s before any timed span. Only the Python size-reading helper run_measure_keep_dir changed (switching to unlocked O_RDONLY fds; benchmark binaries and time_main/time_change sha256 unchanged), after which cmd_disk ran to completion once, keeping every produced sample without re-running. Sizes 1/1,000/10,000 carry disk_kb: null (not measured at those sizes, never interpolated).",
            "cells": disk_summary_pub,
        },
        "rss_idle_noise_control": {
            "protocol": "Resolves the retained-RSS question on 6 consecutive copies in one process: 6 main-vs-main runs (3 noise pairs) then 3 predeclared AB/BA/AB pairs per shape (ordinary and outside at 20,000 names, ws), frozen CLOCK_REALTIME like cmd_rss, each child under `timeout --kill-after=5 110`. All raw RSS curves and both predeclared noise comparisons are published without resampling.",
            "shapes": rss_nc_rows,
        },
        "pg_equivalence": {
            "description": "PostgreSQL Store (synchronous_commit=local default; Normal profile applies to SQLite only), 5 fixtures x {ws, at:main} = 10 cases per arm; LAYERFS_TEST_POSTGRES_URL pointed at a fresh isolated PostgreSQL 17 instance",
            "unfrozen_clock": {
                "cases": pg_unfrozen.get("cases_compared", 0),
                "mismatch_fields": sorted({m["field"] for m in pg_unfrozen.get("mismatches", [])}),
                "store_work_equal_all": all(r["main"]["store_work"] == r["change"]["store_work"] for r in pg_unfrozen.get("rows", [])) if pg_unfrozen.get("rows") else None,
                "partition_equal_all": all(r["main"]["part_hash"] == r["change"]["part_hash"] for r in pg_unfrozen.get("rows", [])) if pg_unfrozen.get("rows") else None,
                "inode_hashes_equal_all": all(r["main"]["dst_inode_hash"] == r["change"]["dst_inode_hash"] for r in pg_unfrozen.get("rows", [])) if pg_unfrozen.get("rows") else None,
            },
            "frozen_clock_untimed_verification": {
                "cases": pg_frozen.get("cases", 0),
                "mismatch_count": pg_frozen.get("mismatch_count"),
                "root_id_equal_all": all(r["main"]["root"] == r["change"]["root"] for r in pg_frozen.get("rows", [])) if pg_frozen.get("rows") else None,
                "store_work_equal_all": all(r["main"]["store_work"] == r["change"]["store_work"] for r in pg_frozen.get("rows", [])) if pg_frozen.get("rows") else None,
            },
        },
        "measurement_notes": [
            "Timed span is exactly one file.cp call through StoreService until its committed reply (plus commit of overlay/Store state); Store open, fixture Init and checks are outside it.",
            "Quick (20,000) and scale_small (1, 1,000, 10,000) run 3 predeclared AB/BA/AB pairs with 3 main-vs-main noise pairs; OS page cache dropped (sync + drop_caches) before every sample; fresh copy of byte-identical fixture Store SQLite per run.",
            "cpu_ms is CLOCK_PROCESS_CPUTIME_ID of the benchmark process (all threads); process_cpu_s (getrusage of child) is also in raw_runs_ms.",
            "Exact 64-hex committed root ids are compared under frozen CLOCK_REALTIME (LD_PRELOAD freeze_rt, CLOCK_MONOTONIC real) on untimed verification runs only; timed runs never preload freeze_rt.",
            "One sample per case/arm on 100,000; small cases use the 3 predeclared pairs and are reported once without re-running for a better number.",
            "peak_memory_mb and idle_memory_mb are medians of the 3 pairs (raw pairs and raw KiB included in each cell); counts follows mini-bench.md and is from the first pair run.",
            "disk_kb and rss_idle_noise_control were added after review found them missing; they were predeclared and run once each (never re-run for a better number), on the exact final-pinned time_main/time_change binaries (sha256 verified in source_identity_proof).",
            "PostgreSQL unfrozen runs differ only in `root` because wall-clock inode/commit timestamps are hashed into it; all SQL work counters, inode maps and hard-link partitions match; under frozen CLOCK_REALTIME (untimed) exact root ids match 10/10.",
            "Durable: NOT_RUN - disabled by owner until explicit reauthorization.",
        ],
    }
    out_doc = scrub(out_doc)
    text = json.dumps(out_doc, indent=2, sort_keys=False) + "\n"
    for forbidden in ("/root", "/layerfs", "/home/agent", "vm14", "55452"):
        assert forbidden not in text, f"private path/address leaked into result.json: {forbidden}"
    (PKG_DIR / "result.json").write_text(text)
    print(f"wrote {PKG_DIR / 'result.json'}", flush=True)


if __name__ == "__main__":
    cmd = sys.argv[1] if len(sys.argv) > 1 else "build"
    print("loadavg_at_start:", pathlib.Path("/proc/loadavg").read_text().strip(), flush=True)
    {
        "build": build_all,
        "fixtures": lambda: [ensure_fixture(c, QUICK_SIZE) for c in QUICK_SHAPES + ["multi_window"]],
        "probe": cmd_probe,
        "quick": cmd_quick,
        "scale_small": cmd_scale_small,
        "diag": cmd_diag,
        "rss": cmd_rss,
        "rss_control": cmd_rss_control,
        "disk": cmd_disk,
        "large": cmd_large,
        "collect": cmd_collect,
        "result": cmd_result,
    }[cmd]()
