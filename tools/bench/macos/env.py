"""Collect macOS host, LayerFS binary, and APFSX/NFSv3 route metadata."""

from __future__ import annotations

from dataclasses import asdict, dataclass
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import time
from typing import Any


@dataclass(frozen=True)
class MacHostInfo:
    """Observed macOS hardware and OS details."""

    hw_model: str
    marketing_model: str
    cpu_model: str
    host_cpus: int
    host_memory_gb: float
    os_product_version: str
    os_build_version: str
    os_version: str
    host_arch: str

    def display_model(self) -> str:
        if self.marketing_model and self.hw_model and self.marketing_model != self.hw_model:
            return f"{self.marketing_model} ({self.hw_model})"
        return self.marketing_model or self.hw_model or "unknown"


@dataclass(frozen=True)
class BinaryInfo:
    """Pinned CLI/daemon binary paths, digests, and embedded commit."""

    cli_path: str
    daemon_path: str
    cli_sha256: str
    daemon_sha256: str
    layerfs_commit: str
    version: str
    dirty: bool


@dataclass(frozen=True)
class RouteProbeResult:
    """Resolved macOS mount route, fallback reason, and live mount fstype."""

    configured_mode: str
    effective_route: str
    fallback_reason: str | None
    fallback_detail: str
    doctor_message: str
    nfs_direct: bool | None
    observed_mount_fstype: str | None


def _run_text(argv: list[str], *, timeout_s: float = 10.0) -> str:
    try:
        proc = subprocess.run(argv, capture_output=True, text=True, timeout=timeout_s)
        if proc.returncode == 0:
            return proc.stdout.strip()
    except (OSError, subprocess.SubprocessError):
        pass
    return ""


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            h.update(chunk)
    return h.hexdigest()


def _parse_marketing_model(hw_output: str) -> str:
    for line in hw_output.splitlines():
        if ":" in line:
            key, val = line.split(":", 1)
            if key.strip() == "Model Name":
                return val.strip()
    return ""


def probe_mac_host() -> MacHostInfo:
    """Read machine model, Apple Silicon/CPU, memory, macOS version, and build."""
    hw_model = _run_text(["sysctl", "-n", "hw.model"]) or "unknown"
    marketing_model = _parse_marketing_model(_run_text(["system_profiler", "SPHardwareDataType"], timeout_s=15.0))
    cpu_model = _run_text(["sysctl", "-n", "machdep.cpu.brand_string"]) or platform.processor() or "unknown"
    cpus_raw = _run_text(["sysctl", "-n", "hw.ncpu"])
    host_cpus = int(cpus_raw) if cpus_raw.isdigit() else (os.cpu_count() or 1)
    mem_raw = _run_text(["sysctl", "-n", "hw.memsize"])
    mem_bytes = int(mem_raw) if mem_raw.isdigit() else 0
    host_memory_gb = round(mem_bytes / (1024**3), 1) if mem_bytes > 0 else 0.0
    prod_ver = _run_text(["sw_vers", "-productVersion"]) or platform.mac_ver()[0] or "unknown"
    build_ver = _run_text(["sw_vers", "-buildVersion"]) or "unknown"
    os_version = f"macOS {prod_ver} ({build_ver})" if build_ver != "unknown" else f"macOS {prod_ver}"
    host_arch = platform.machine() or "arm64"
    return MacHostInfo(
        hw_model=hw_model,
        marketing_model=marketing_model,
        cpu_model=cpu_model,
        host_cpus=host_cpus,
        host_memory_gb=host_memory_gb,
        os_product_version=prod_ver,
        os_build_version=build_ver,
        os_version=os_version,
        host_arch=host_arch,
    )


def _git_head_commit(repo_path: Path, *, short: bool = False) -> str:
    args = ["git", "-C", str(repo_path), "rev-parse"]
    if short:
        args.append("--short")
    args.append("HEAD")
    return _run_text(args)


def probe_layerfs_binary(
    cli_path: Path,
    daemon_path: Path | None = None,
    repo_root: Path | None = None,
) -> BinaryInfo:
    """Resolve binary paths, sha256 digests, and commit SHA."""
    cli_resolved = cli_path.expanduser().resolve()
    if not cli_resolved.is_file():
        raise FileNotFoundError(f"layerfs binary not found: {cli_resolved}")
    daemon_resolved = (
        daemon_path.expanduser().resolve() if daemon_path else (cli_resolved.parent / "layerfs-daemon").resolve()
    )
    if not daemon_resolved.is_file():
        raise FileNotFoundError(f"layerfs-daemon binary not found: {daemon_resolved}")

    cli_sha = _sha256_file(cli_resolved)
    daemon_sha = _sha256_file(daemon_resolved)

    version = ""
    commit = ""
    dirty = False
    proc = subprocess.run([str(cli_resolved), "--version", "--json"], capture_output=True, text=True, timeout=10)
    if proc.returncode == 0 and proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
            version = str(data.get("version", ""))
            commit = str(data.get("commit", ""))
            dirty = bool(data.get("dirty", False))
        except json.JSONDecodeError:
            pass
    if not commit and repo_root is not None:
        commit = _git_head_commit(repo_root)
    if not commit:
        commit = cli_sha[:12]

    return BinaryInfo(
        cli_path=str(cli_resolved),
        daemon_path=str(daemon_resolved),
        cli_sha256=cli_sha,
        daemon_sha256=daemon_sha,
        layerfs_commit=commit,
        version=version,
        dirty=dirty,
    )


def _route_env(layerfs_root: Path, route_mode: str) -> dict[str, str]:
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = str(layerfs_root)
    env.setdefault("LAYERFS_CALLER", "layerfs-bench")
    if route_mode == "auto":
        env.pop("LAYERFS_MACOS_ROUTE", None)
    elif route_mode in ("apfs", "nfs"):
        env["LAYERFS_MACOS_ROUTE"] = route_mode
    else:
        raise ValueError(f"unsupported route mode {route_mode!r}; expected auto, apfs, or nfs")
    return env


def _run_cli_json(cli_path: Path, args: list[str], env: dict[str, str], *, timeout_s: float = 30.0) -> dict[str, Any]:
    proc = subprocess.run(
        [str(cli_path), *args, "--json"],
        capture_output=True,
        text=True,
        env=env,
        timeout=timeout_s,
    )
    if proc.returncode != 0:
        err = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
        raise RuntimeError(f"layerfs {' '.join(args)} failed: {err}")
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"layerfs {' '.join(args)} returned invalid JSON: {proc.stdout[:200]}") from exc


def _find_macos_route_node(doctor_data: dict[str, Any]) -> dict[str, Any] | None:
    if doctor_data.get("check") == "machine.macos_route":
        return doctor_data
    for machine in doctor_data.get("machines", []):
        if isinstance(machine, dict) and machine.get("check") == "machine.macos_route":
            return machine
    return None


def _detect_mount_fstype(mount_path: Path) -> str:
    resolved = str(mount_path.resolve())
    marker = f" on {resolved} ("
    for line in _run_text(["mount"]).splitlines():
        idx = line.find(marker)
        if idx != -1:
            opts = line[idx + len(marker) :].split(")", 1)[0]
            fstype = opts.split(",", 1)[0].strip()
            if fstype:
                return fstype
    return "unknown"


def _probe_live_mount_fstype(cli_path: Path, env: dict[str, str]) -> str:
    tag = f"probe{os.getpid()}{int(time.time()) % 100000}"
    store = f"s{tag}"
    sandbox = f"sb{tag}"
    ws_handle: str | None = None
    sb_created = False
    store_created = False
    seed_dir = Path(tempfile.mkdtemp(prefix="lfs-route-probe-"))
    try:
        (seed_dir / "probe.txt").write_text("ok\n", encoding="utf-8")
        _run_cli_json(cli_path, ["store", "create", store], env)
        store_created = True
        _run_cli_json(cli_path, ["project", "init", f"{store}/p", str(seed_dir)], env)
        _run_cli_json(cli_path, ["branch", "fork", f"{store}/p", "probe"], env)
        _run_cli_json(cli_path, ["sandbox", "create", sandbox, "--machine", "macos-host"], env)
        sb_created = True
        mounted = _run_cli_json(
            cli_path,
            ["workspace", "mount", f"{store}/p", "probe", "--sandbox", sandbox],
            env,
        )
        ws_handle = mounted.get("workspace")
        mount_path = mounted.get("path")
        if not ws_handle or not mount_path:
            raise RuntimeError(f"workspace mount missing handle/path: {mounted}")
        return _detect_mount_fstype(Path(str(mount_path)))
    finally:
        if ws_handle:
            subprocess.run(
                [str(cli_path), "workspace", "unmount", ws_handle, "--json"],
                capture_output=True,
                text=True,
                env=env,
                timeout=30,
            )
        if sb_created:
            subprocess.run(
                [str(cli_path), "sandbox", "remove", sandbox, "--json"],
                capture_output=True,
                text=True,
                env=env,
                timeout=30,
            )
        if store_created:
            subprocess.run(
                [str(cli_path), "store", "remove", store, "--json"],
                capture_output=True,
                text=True,
                env=env,
                timeout=30,
            )
        shutil.rmtree(seed_dir, ignore_errors=True)


def probe_macos_route(
    cli_path: Path,
    layerfs_root: Path,
    *,
    route_mode: str = "auto",
    probe_mount: bool = True,
) -> RouteProbeResult:
    """Query `layerfs doctor --detail --json` and optionally verify kernel mount fstype."""
    cli_resolved = cli_path.expanduser().resolve()
    root_resolved = layerfs_root.expanduser().resolve()
    root_resolved.mkdir(parents=True, exist_ok=True)
    env = _route_env(root_resolved, route_mode)

    if not (root_resolved / "home").exists():
        _run_cli_json(cli_resolved, ["home", "init"], env)

    doctor = _run_cli_json(cli_resolved, ["machine", "doctor", "macos-host", "--detail"], env)
    node = _find_macos_route_node(doctor)
    if node is None:
        effective = "apfs"
        fallback_reason = None
        fallback_detail = ""
        doctor_message = ""
        nfs_direct = None
    else:
        status = node.get("status", "")
        doctor_message = str(node.get("message", ""))
        evidence = node.get("evidence") or {}
        if status == "error":
            fix = node.get("fix") or node.get("no_fix_reason") or ""
            raise RuntimeError(f"macOS route check failed: {doctor_message} ({fix})")
        effective = str(evidence.get("route") or "nfs")
        fallback_reason = str(evidence["reason"]) if evidence.get("reason") else None
        fallback_detail = str(evidence.get("detail") or "")
        nfs_direct = evidence.get("nfs_direct")

    observed = _probe_live_mount_fstype(cli_resolved, env) if probe_mount else None
    return RouteProbeResult(
        configured_mode=route_mode,
        effective_route=effective,
        fallback_reason=fallback_reason,
        fallback_detail=fallback_detail,
        doctor_message=doctor_message,
        nfs_direct=nfs_direct,
        observed_mount_fstype=observed,
    )


def build_mac_env_dict(
    *,
    binary: BinaryInfo,
    host: MacHostInfo,
    route_probe: RouteProbeResult,
    work_dir: Path,
    bench_commit: str = "",
    campaign: str | None = None,
) -> dict[str, Any]:
    """Construct `env.json` compatible with `layerfs-benchmark` and PR summary reporting."""
    work_resolved = work_dir.expanduser().resolve()
    route_desc = (
        "APFSX image route"
        if route_probe.effective_route == "apfs"
        else f"NFSv3 fallback ({route_probe.fallback_reason or 'nfs'})"
    )
    mem_str = f"{host.host_memory_gb:g} GiB" if host.host_memory_gb > 0 else "unknown RAM"
    machine_spec = (
        f"native `macos-host` ({host.display_model()}, {host.cpu_model}, "
        f"{host.host_cpus} CPUs / {mem_str}, {host.os_version}, {host.host_arch}; {route_desc})"
    )
    store_spec = f"SQLite, `normal` profile, on `macos-host` ({route_desc})"
    resolved_campaign = campaign or f"macos-{route_probe.effective_route}"

    payload: dict[str, Any] = {
        "cli_path": binary.cli_path,
        "daemon_path": binary.daemon_path,
        "layerfs_root": str(work_resolved / "root"),
        "input_cache_dir": str(work_resolved / "inputs"),
        "bench_data_dir": str(work_resolved / "bench-data"),
        "layerfs_commit": binary.layerfs_commit,
        "layerfs_version": binary.version,
        "layerfs_dirty": binary.dirty,
        "cli_sha256": binary.cli_sha256,
        "daemon_sha256": binary.daemon_sha256,
        "bundle_sha256": "",
        "build_profile": "release",
        "image_tag": "",
        "image_id": "",
        "benchmark_commit": bench_commit,
        "runner_commit": bench_commit,
        "machine": "macos-host",
        "macos_route": route_probe.configured_mode,
        "configured_route": route_probe.configured_mode,
        "effective_route": route_probe.effective_route,
        "fallback_reason": route_probe.fallback_reason,
        "fallback_detail": route_probe.fallback_detail,
        "doctor_message": route_probe.doctor_message,
        "nfs_direct": route_probe.nfs_direct,
        "observed_mount_fstype": route_probe.observed_mount_fstype,
        "hw_model": host.hw_model,
        "marketing_model": host.marketing_model,
        "os_product_version": host.os_product_version,
        "os_build_version": host.os_build_version,
        "os_version": host.os_version,
        "cpu_model": host.cpu_model,
        "host_cpus": host.host_cpus,
        "host_memory_gb": host.host_memory_gb,
        "host_arch": host.host_arch,
        "machine_spec": machine_spec,
        "store_spec": store_spec,
        "campaign": resolved_campaign,
        "cli_json": True,
        "host_info": asdict(host),
    }
    tools_map = {
        "fio_path": shutil.which("fio"),
        "mdtest_path": shutil.which("mdtest"),
        "mpirun_path": shutil.which("mpirun"),
        "smallfile_path": shutil.which("smallfile_cli.py"),
        "python_path": shutil.which("python3"),
    }
    for key, val in tools_map.items():
        if val:
            payload[key] = str(Path(val).resolve())
    return payload


def write_mac_env(out_path: Path, payload: dict[str, Any]) -> Path:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return out_path
