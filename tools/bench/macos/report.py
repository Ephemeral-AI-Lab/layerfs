"""Fixed-template PR comment generator for native macOS benchmark runs."""

from __future__ import annotations

import json
from pathlib import Path
import re
from typing import Any


def _extract_section(text: str, heading: str) -> str:
    pattern = re.compile(rf"^## {re.escape(heading)}\s*$(.*?)(?=^## |\Z)", re.MULTILINE | re.DOTALL)
    match = pattern.search(text)
    return match.group(1) if match else ""


def _parse_markdown_tables(section_text: str) -> list[dict[str, Any]]:
    tables: list[dict[str, Any]] = []
    cur: dict[str, Any] | None = None
    skip = False
    for line in section_text.splitlines():
        if line.startswith("### ") or line.startswith("#### "):
            if cur is not None:
                tables.append(cur)
                cur = None
            skip = line.startswith(("### By size", "### Pairs", "### Cycles"))
            continue
        if skip:
            continue
        if line.startswith("|"):
            cells = [c.strip() for c in line.strip().strip("|").split("|")]
            if cur is None:
                cur = {"head": cells, "rows": []}
            elif set("".join(cells)) <= set("-: "):
                continue
            else:
                cur["rows"].append(cells)
        elif cur is not None:
            tables.append(cur)
            cur = None
    if cur is not None:
        tables.append(cur)
    return tables


def parse_suite_report(report_path: Path) -> dict[str, Any]:
    """Extract structured tables, failures, wall time, and cleanup from one `report.md`."""
    text = report_path.read_text(encoding="utf-8")
    workspace_rows: list[dict[str, str]] = []
    call_rows: list[dict[str, str]] = []
    storage_rows: list[dict[str, str]] = []

    for tbl in _parse_markdown_tables(_extract_section(text, "Results")):
        head = tbl["head"]
        if head[:2] == ["Case", "Size"] and "Mount" in head:
            for r in tbl["rows"]:
                workspace_rows.append(dict(zip(head, r)))
        elif head[:3] == ["Case", "Call", "Size"]:
            for r in tbl["rows"]:
                call_rows.append(dict(zip(head, r)))

    for tbl in _parse_markdown_tables(_extract_section(text, "Headline")):
        head = tbl["head"]
        if head[:2] == ["Case", "Route"]:
            for r in tbl["rows"]:
                storage_rows.append(dict(zip(head, r)))

    failures: list[dict[str, str]] = []
    for tbl in _parse_markdown_tables(_extract_section(text, "Failed and unrun rows")):
        head = tbl["head"]
        for r in tbl["rows"]:
            if r and r[0] != "none":
                failures.append(dict(zip(head, r)))

    wall_s: float | None = None
    wall_match = re.search(r"\|\s*Wall time\s*\|\s*([\d.]+)\s*s", text)
    if wall_match:
        wall_s = float(wall_match.group(1))

    load_match = re.search(r"\|\s*Host load\s*\|\s*([^\n|]+)\|", text)
    host_load = load_match.group(1).strip() if load_match else ""
    cleanup_text = _extract_section(text, "Cleanup").strip()

    return {
        "report_path": str(report_path),
        "workspace_rows": workspace_rows,
        "call_rows": call_rows,
        "storage_rows": storage_rows,
        "failures": failures,
        "wall_s": wall_s,
        "host_load": host_load,
        "cleanup": cleanup_text,
    }


def collect_suite_reports(
    bench_repo: Path,
    date_str: str,
    layerfs_commit: str,
    campaign: str,
    suites: list[str],
) -> dict[str, dict[str, Any]]:
    """Load `report.md` for each executed suite in order."""
    out: dict[str, dict[str, Any]] = {}
    for suite in suites:
        report_path = bench_repo / "result" / date_str / suite / layerfs_commit / campaign / "report.md"
        if report_path.is_file():
            out[suite] = parse_suite_report(report_path)
    return out


def render_pr_comment(
    *,
    env_payload: dict[str, Any],
    profile: str,
    date_str: str,
    suite_reports: dict[str, dict[str, Any]],
    suite_exit_codes: dict[str, int] | None = None,
) -> str:
    """Render a fixed-template Markdown comment ready to paste into the PR."""
    host = env_payload.get("host_info") or {}
    model_name = host.get("marketing_model") or ""
    hw_model = env_payload.get("hw_model") or host.get("hw_model") or "unknown"
    model_str = f"{model_name} (`{hw_model}`)" if model_name and model_name != hw_model else f"`{hw_model}`"

    effective_route = env_payload.get("effective_route") or env_payload.get("macos_route") or "unknown"
    configured_route = env_payload.get("configured_route") or env_payload.get("macos_route") or "auto"
    fallback_reason = env_payload.get("fallback_reason")
    fallback_detail = env_payload.get("fallback_detail") or ""
    observed_fstype = env_payload.get("observed_mount_fstype") or "not probed"
    route_label = "APFSX" if effective_route == "apfs" else "NFSv3"
    if fallback_reason:
        reason_str = f"`{fallback_reason}`" + (f" ({fallback_detail})" if fallback_detail else "")
    else:
        reason_str = "none"

    commit_sha = env_payload.get("layerfs_commit", "unknown")
    mem_val = env_payload.get("host_memory_gb")
    mem_str = f"{mem_val:g} GiB" if isinstance(mem_val, (int, float)) and mem_val > 0 else "? GiB"
    cli_sha = str(env_payload.get("cli_sha256", ""))[:12]
    daemon_sha = str(env_payload.get("daemon_sha256", ""))[:12]
    dirty_suffix = " (dirty)" if env_payload.get("layerfs_dirty") else ""

    total_ws = sum(len(d["workspace_rows"]) for d in suite_reports.values())
    total_calls = sum(len(d["call_rows"]) for d in suite_reports.values())
    total_storage = sum(len(d["storage_rows"]) for d in suite_reports.values())
    total_rows = total_ws + total_calls + total_storage
    all_failures: list[tuple[str, dict[str, str]]] = [
        (s, f) for s, d in suite_reports.items() for f in d["failures"]
    ]
    total_wall = sum(d["wall_s"] for d in suite_reports.values() if d["wall_s"] is not None)

    lines: list[str] = [
        f"### macOS Native Benchmark Result (`{commit_sha[:10]}` · `{route_label}` · `{profile}`)",
        "",
        f"Ran **{len(suite_reports)}** suite(s), **{total_rows}** row(s), **{len(all_failures)}** failed/unrun ({date_str}).",
        "",
        "#### Environment & Route",
        "",
        "| Field | Value |",
        "| --- | --- |",
        f"| Branch / Commit | `{commit_sha}`{dirty_suffix} |",
        f"| Binaries | `layerfs` `{cli_sha}` / `layerfs-daemon` `{daemon_sha}` (`{env_payload.get('build_profile', 'release')}`) |",
        f"| Machine | {model_str} |",
        f"| Chip / Cores | {env_payload.get('cpu_model', 'unknown')} / {env_payload.get('host_cpus', '?')} CPUs |",
        f"| Memory | {mem_str} |",
        f"| macOS | `{env_payload.get('os_version', 'unknown')}` (`{env_payload.get('host_arch', 'arm64')}`) |",
        f"| Route | **{route_label}** (`configured={configured_route}`, `doctor={effective_route}`, `mount_fstype={observed_fstype}`) |",
        f"| Fallback reason | {reason_str} |",
        f"| Benchmark suite | `Ephemeral-AI-Lab/layerfs-benchmark` @ `{env_payload.get('benchmark_commit', 'unknown')}` (`profile={profile}`) |",
        f"| Total suite wall | {total_wall:.1f} s |",
    ]

    if suite_exit_codes:
        bad_exits = {s: rc for s, rc in suite_exit_codes.items() if rc != 0}
        if bad_exits:
            lines.append(f"| Nonzero suite exits | {', '.join(f'`{s}` ({rc})' for s, rc in bad_exits.items())} |")

    ws_entries = [(s, r) for s, d in suite_reports.items() for r in d["workspace_rows"]]
    if ws_entries:
        lines.extend(
            [
                "",
                "#### Workspace Speed (ms)",
                "",
                "| Suite | Case | Size | Mount | Exec | Commit | Unmount |",
                "| --- | --- | --- | ---: | ---: | ---: | ---: |",
            ]
        )
        for suite, r in ws_entries:
            lines.append(
                f"| {suite} | {r.get('Case', '')} | {r.get('Size', '')} | "
                f"{r.get('Mount', '—')} | {r.get('Exec', '—')} | {r.get('Commit', '—')} | {r.get('Unmount', '—')} |"
            )

    call_entries = [(s, r) for s, d in suite_reports.items() for r in d["call_rows"]]
    if call_entries:
        lines.extend(
            [
                "",
                "#### Store Calls (ms)",
                "",
                "| Suite | Case | Call | Size | Call ms | Pages |",
                "| --- | --- | --- | --- | ---: | ---: |",
            ]
        )
        for suite, r in call_entries:
            lines.append(
                f"| {suite} | {r.get('Case', '')} | {r.get('Call', '')} | "
                f"{r.get('Size', '')} | {r.get('Call ms', '—')} | {r.get('Pages', '—')} |"
            )

    storage_entries = [(s, r) for s, d in suite_reports.items() for r in d["storage_rows"]]
    if storage_entries:
        lines.extend(
            [
                "",
                "#### Storage",
                "",
                "| Suite | Case | Route | Commits | Raw MB | Stored MB | Raw ÷ stored |",
                "| --- | --- | --- | ---: | ---: | ---: | ---: |",
            ]
        )
        for suite, r in storage_entries:
            lines.append(
                f"| {suite} | {r.get('Case', '')} | {r.get('Route', '')} | {r.get('Commits', '')} | "
                f"{r.get('Raw MB', '—')} | {r.get('Stored MB', '—')} | {r.get('Raw ÷ stored', '—')} |"
            )

    lines.extend(
        [
            "",
            "#### Failed / Unrun Rows",
            "",
            "| Suite | Case | Size | Outcome | Reason |",
            "| --- | --- | --- | --- | --- |",
        ]
    )
    if not all_failures:
        lines.append("| none | — | — | — | — |")
    else:
        for suite, f in all_failures:
            lines.append(
                f"| {suite} | {f.get('Case', '')} | {f.get('Size', '')} | {f.get('Outcome', '')} | {f.get('Reason', '')} |"
            )

    incomplete_cleanups = [s for s, d in suite_reports.items() if "INCOMPLETE" in d.get("cleanup", "")]
    cleanup_status = (
        f"INCOMPLETE in {', '.join(incomplete_cleanups)}" if incomplete_cleanups else "COMPLETE (all suites clean)"
    )
    lines.extend(["", f"**Cleanup:** {cleanup_status}", ""])
    return "\n".join(lines)


def write_pr_summary(
    *,
    out_md: Path,
    out_json: Path,
    env_payload: dict[str, Any],
    profile: str,
    date_str: str,
    suite_reports: dict[str, dict[str, Any]],
    suite_exit_codes: dict[str, int] | None = None,
) -> tuple[Path, Path]:
    md = render_pr_comment(
        env_payload=env_payload,
        profile=profile,
        date_str=date_str,
        suite_reports=suite_reports,
        suite_exit_codes=suite_exit_codes,
    )
    out_md.parent.mkdir(parents=True, exist_ok=True)
    out_md.write_text(md, encoding="utf-8")
    out_json.parent.mkdir(parents=True, exist_ok=True)
    out_json.write_text(
        json.dumps(
            {
                "date": date_str,
                "profile": profile,
                "env": env_payload,
                "suites": suite_reports,
                "exit_codes": suite_exit_codes or {},
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    return out_md, out_json
