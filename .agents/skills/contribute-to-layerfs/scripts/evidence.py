#!/usr/bin/env python3
"""Write and check the LayerFS evidence block of an issue or pull request.

The evidence comes from the home's call log, read with `layerfs home log
--tag <tag>`. Set LAYERFS_LOGS_TAG to `gh:<repo>:<number>` for the issue.
Append `:check` only for `workspace exec` calls to report as final checks.

    evidence.py make --tag gh:layerfs:1234 --kind issue --out <dir>
    evidence.py make --tag gh:layerfs:1234 --project lab/layerfs \
        --branch gh-1234-fix --tree <host mount> --out <dir>
    evidence.py check --pr 1240 [--repo Ephemeral-AI-Lab/layerfs]
    evidence.py check --issue 1234 [--repo Ephemeral-AI-Lab/layerfs]
    evidence.py check --body-file body.md --git-dir <checkout> --base <rev> --head <rev>

`make` writes evidence.json, evidence.md (the block to paste into the body)
and trailers.txt (the lines that end the git commit message). `check`
confirms that the block is unedited, that the commit trailers name it, that
the changed files are the ones the evidence hashed, that the body's
`## Agent review report` names the head commit and its findings, and that the
body explains the change: `## What goes wrong`, and `## Before and after` with
a diagram and a table (pull requests opened from EXPLAINED_FROM on). A pull
request that changes only documentation (Markdown and pictures) passes
without a block, a report or an explanation. An
issue passes on one of three routes: an issue block tagged with its own
number, a `Cannot run LayerFS` report, or a feature or change request (which
waits for an Implementation approval). An issue and a pull request that is not
documentation only also need a `Proposed labels:` line naming existing labels:
exactly one priority and one type. It exits 0 when every check passes, 1 when
one fails and 2 on a usage error.

The script's own `layerfs` calls run with LAYERFS_LOGS=0, so they add
nothing to the log they read. Python 3 standard library only.
"""

import argparse
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

FORMAT = 1
TAG = re.compile(r"^gh:[A-Za-z0-9._-]+:[0-9]+$")
BEGIN = re.compile(r"<!-- layerfs-evidence v(\d+) sha256=([0-9a-f]{64}) -->")
END = "<!-- layerfs-evidence end -->"
JSON_FENCE = re.compile(r"```json\n(.*?)\n```", re.DOTALL)
FILE_WRITES = {"write", "edit", "rm", "mkdir", "mv", "cp", "apply"}
MAX_ROWS = 50
# A pull request that changes only these needs no evidence: documentation and
# repository instructions (Markdown) and the pictures they show.
DOC_SUFFIXES = (".md", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp")
STAMP = "%Y-%m-%dT%H:%M:%SZ"
# The label rules of docs/policy/code-review.md#labels.
PRIORITIES = ("P0", "P1", "P2", "P3")
TYPES = ("fix", "feat", "change", "perf", "docs", "refactor", "setting")
# Nothing is built for these before an approval, so their issues need no evidence.
APPROVED_FIRST = ("feat", "change")
# The type names used before; a body that proposes one is read as its new name.
OLD_TYPES = {"correctness": "fix", "bug": "fix", "new feature": "feat", "optimization": "perf"}
RETIRED = ("enhancement", "document", "documentation")
# Set only by the triage workflow, never proposed.
TRIAGE = ("needs-evidence", "cannot-run", "awaiting-approval")
PROPOSED = re.compile(r"^\s*(?:#+\s*)?\**proposed labels\**:?\**\s*(.*)$", re.IGNORECASE)
CANNOT_RUN = "cannot run layerfs"
# The Agent review report of a pull request (the maintain-layerfs skill):
# its section runs from its `##` (or `###`) heading to the next heading of
# level 1 or 2, headings inside fenced code blocks left out. Its `Head` line
# names the head it reviewed (without one, its first full commit does); a
# `Maintainer fix <commit>` line names a head a maintainer's fix moved to.
REVIEW = re.compile(r"^(#{2,3})[ \t]+\**agent review report\b", re.IGNORECASE)
HEAD_LINE = re.compile(r"^[ \t]*(?:[-*][ \t]*)?\**head\b", re.IGNORECASE)
SECTION_END = re.compile(r"^#{1,2}[ \t]")
# A backtick fence's info string holds no backtick (CommonMark).
FENCE = re.compile(r"^[ \t]{0,3}(`{3,}(?=[^`]*$)|~{3,})")
FULL_SHA = re.compile(r"\b[0-9a-f]{40}\b")
MAINTAINER_FIX = re.compile(r"^[ \t]*(?:[-*][ \t]*)?\**maintainer fix\b", re.IGNORECASE)
FINDINGS = re.compile(r"^[ \t]*(?:[-*]|#{3,6})?[ \t]*\**(?:no[ \t]+)?findings\b", re.IGNORECASE | re.MULTILINE)
CODE_SPAN = re.compile(r"`[^`\n]*`")
# What render and check read from evidence.json, by kind.
FIELDS = {
    "issue": {"tag": str, "environment": dict, "summary": dict, "failures": list},
    "pr": {
        "tag": str,
        "environment": dict,
        "summary": dict,
        "work": dict,
        "last_change_at": str,
        "final_checks": list,
        "files": dict,
    },
}
# The report placeholders of templates/pr-body.md, by their opening words, in
# lower case: the report is lowered before it is searched.
PLACEHOLDERS = (
    "<the full 40-character head commit>",
    "<harness and model>",
    "<the diff from",
    "<the rows of the review's tests",
    "<for a fix: each place",
    "<s1–s4,",
    "<the tier found from the paths",
    "<each row that applies",
    "<what was tried>",
    "<finding>",
    "<fixed in",
    "<what it could not check",
)
# The two sections that open a pull request (templates/pr-body.md). An older one
# is not held: triage checks every open pull request again when it is edited.
EXPLAINED_FROM = "2027-01-01T00:00:00Z"
WRONG = "What goes wrong"
SHOWN = "Before and after"
HEADING = re.compile(r"^(#{1,6})[ \t]+(.*?)[ \t#]*$")
# As FENCE, at any depth: a diagram may sit in a list item.
INNER_FENCE = re.compile(r"^([ \t]*)(`{3,}(?=[^`]*$)|~{3,})")
PICTURE = re.compile(r"!\[[^\]]*\]\([^)\s]|<img\s", re.IGNORECASE)
# What a drawing has and plain output rarely does: a line, an arrow, a box or a mark.
DRAWN = re.compile(r"-{3,}(?!\w)|={3,}(?!\w)|->|<-|=>|\||\^|\[[^\]\n]+\]|[\u2190-\u21ff\u2500-\u257f\u25a0-\u25ff]")
# A block with a shell prompt is a terminal session, not a drawing.
PROMPT = re.compile(r"^[ \t]*\$ ")
DRAWING_FENCES = ("", "text", "txt", "ascii")
DRAW = "guides/diagrams.md"
SIDES = tuple(re.compile(rf"\b{side}\b", re.IGNORECASE) for side in ("before", "after"))
EXPLANATION_PLACEHOLDERS = (
    "<one to three sentences",
    "<one diagram, at most",
    "<command, call or case>",
    "<what it did, with",
    "<what it does now>",
)
# The template quotes this one in a code span itself.
QUOTED_PLACEHOLDER = "<the full 40-character head commit>"


class Refused(Exception):
    """A usage error or a call that failed; the message says which."""


# ---------------------------------------------------------------- reading


def layerfs(caller, *words):
    """One `layerfs` call answering JSON, kept out of the call log."""
    env = dict(os.environ)
    env.pop("LAYERFS_LOGS_TAG", None)
    env["LAYERFS_LOGS"] = "0"
    who = ["--caller", caller] if caller else []
    run = subprocess.run(
        ["layerfs", *words, *who, "--json"],
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )
    try:
        answer = json.loads(run.stdout or "null")
    except json.JSONDecodeError as error:
        raise Refused(f"layerfs {' '.join(words)}: not JSON ({error})") from error
    if run.returncode != 0:
        return {"error": (answer or {}).get("error", f"exit {run.returncode}")}
    return answer


def pages(caller, *words, keep=None):
    """Every item of a paged `layerfs` answer, in the order answered."""
    items, cursor, skipped = [], None, 0
    while True:
        extra = ["--cursor", cursor] if cursor else []
        answer = layerfs(caller, *words, "--limit", "1000", *extra)
        if "error" in answer:
            raise Refused(f"layerfs {' '.join(words)}: {answer['error']}")
        items.extend(item for item in answer.get("items", []) if keep is None or keep(item))
        skipped += answer.get("skipped") or 0
        cursor = answer.get("next_cursor")
        if not cursor:
            return items, skipped


def call_log(caller, tag, pr=False):
    """Keep log order even when a change, remount and check share a second."""
    check_tag = tag + ":check"

    def tagged(line):
        return line.get("tag") == tag or (line.get("tag") == check_tag and line.get("call") == "workspace.exec")

    if pr:
        # Docker can omit workspace IDs. A handle may be unmounted or reused
        # under any tag. Bound the scan to this issue's lifetime.
        base, _ = pages(caller, "home", "log", "--tag", tag)
        if not base:
            return [], [], 0
        since = int(datetime.strptime(base[-1]["logged_at"], STAMP).replace(tzinfo=timezone.utc).timestamp()) * 1000
        scope = ["--since", str(since)]
    else:
        scope = ["--tag", tag.rsplit(":", 1)[0] + ":"]

    def keep(line):
        return tagged(line) or pr and line.get("call") in ("workspace.mount", "workspace.unmount")

    history, skipped = pages(caller, "home", "log", *scope, "--detail", keep=keep)
    history.reverse()
    return [line for line in history if tagged(line)], history, skipped


def refused(line):
    return line.get("outcome") == "refused" or bool(line.get("error"))


def environment(caller, lines):
    """Where the calls ran: build, host, Sandboxes, machines, Stores."""
    version = layerfs(None, "--version")
    env = {
        "layerfs": {"version": version.get("version"), "commit": version.get("commit"), "dirty": version.get("dirty")},
        "host": {"system": platform.system(), "release": platform.release(), "arch": platform.machine()},
        "sandboxes": [],
        "stores": [],
    }
    for name in sorted({line["sandbox"] for line in lines if line.get("sandbox")}):
        box = {"name": name}
        if name != "host":
            got = layerfs(caller, "sandbox", "get", name, "--detail")
            box.update({key: got.get(key) for key in ("machine", "backend", "image") if got.get(key)})
        machine = box.get("machine") or ("macos-host" if platform.system() == "Darwin" else "linux-host")
        got = layerfs(caller, "machine", "get", machine, "--detail", "--with", "live")
        box["machine"] = machine
        box.update({key: got.get(key) for key in ("platform", "cpus", "memory_bytes") if got.get(key)})
        env["sandboxes"].append(box)
    for store in sorted({line["project"].split("/")[0] for line in lines if line.get("project")}):
        got = layerfs(caller, "store", "get", store)
        env["stores"].append({"name": store, "engine": got.get("engine")})
    return env


# ---------------------------------------------------------------- counting


def nearest_rank(values, share):
    ordered = sorted(values)
    return ordered[max(0, -(-len(ordered) * share // 100) - 1)]


def spread(values):
    if not values:
        return None
    return {
        "calls": len(values),
        "p50_ms": nearest_rank(values, 50),
        "p90_ms": nearest_rank(values, 90),
        "p99_ms": nearest_rank(values, 99),
    }


def changes_branch(line, project, branch, on_branch):
    """Whether a line saved a change onto project/branch. A write that
    answered `unchanged` (a merge that found nothing to bring in) left the
    head where it was: the checks before it ran on the same tree."""
    if refused(line) or not line.get("commit") or line.get("outcome") == "unchanged":
        return False
    call, argv = line.get("call", ""), line.get("argv") or []
    family, _, name = call.partition(".")
    if family == "file" and name in FILE_WRITES:
        return argv[2:4] == [project, branch]
    if call == "branch.merge" and len(argv) > 4:
        target = argv[argv.index("--into") + 1] if "--into" in argv else argv[3]
        return argv[2] == project and target == branch
    return call == "workspace.commit" and on_branch


def summarize(lines):
    """Counts, time and speed over every tagged call."""
    used, codes = {}, {}
    exec_ms = commit_ms = other_ms = 0
    families = {}
    for line in lines:
        call, ms = line.get("call", "?"), line.get("duration_ms") or 0
        used[call] = used.get(call, 0) + 1
        if refused(line):
            code = line.get("error") or line.get("outcome")
            codes[code] = codes.get(code, 0) + 1
        if call == "workspace.exec":
            exec_ms += ms
        elif call == "workspace.commit":
            commit_ms += ms
            families.setdefault("workspace commit", []).append(ms)
        else:
            other_ms += ms
            families.setdefault(call.partition(".")[0], []).append(ms)
    commits = {line["commit"] for line in lines if line.get("commit") and not refused(line)}
    commits -= {line.get("commit") for line in lines if line.get("call") == "branch.fork"}
    return {
        "calls": len(lines),
        "callers": len({line.get("caller") for line in lines}),
        "refused": codes,
        "used": used,
        "commits_made": len(commits),
        "time": {"exec_ms": exec_ms, "workspace_commit_ms": commit_ms, "other_ms": other_ms},
        "first_at": lines[0].get("logged_at") if lines else None,
        "last_at": lines[-1].get("logged_at") if lines else None,
        "last_ms": (lines[-1].get("duration_ms") or 0) if lines else 0,
        "speed": {name: spread(values) for name, values in sorted(families.items())},
    }


def final_checks(lines, project, branch, check_tag):
    """The last change and the designated checks on its Branch since then."""
    mounted, last, runs = {}, None, []
    for line in lines:
        call, ws = line.get("call"), line.get("workspace")
        if ws and call in ("workspace.mount", "workspace.unmount") and not refused(line):
            mounted.pop(ws, None)
            if (
                call == "workspace.mount"
                and line.get("tag") == check_tag.removesuffix(":check")
                and (line.get("argv") or [])[2:4] == [project, branch]
            ):
                mounted[ws] = (line.get("workspace_id"), last and last["commit"], "")
        # A handle can be reused by another issue outside this log selection.
        uid = line.get("workspace_id")
        mount_id, synced, after = mounted.get(ws, (None, None, ""))
        on_branch = ws in mounted and (not uid or not mount_id or uid == mount_id)
        if changes_branch(line, project, branch, on_branch):
            last = line
            runs.clear()
        if not on_branch or not last:
            continue
        # A file edit or merge leaves an existing mount behind until its next commit.
        if call == "workspace.commit" and not refused(line) and line.get("commit") == last["commit"]:
            # The log is appended on completion but timestamps mark the start,
            # rounded down to seconds. An overlapping exec may have seen the old tree.
            if not line.get("logged_at") or line.get("duration_ms") is None:
                mounted.pop(ws)
                continue
            start = datetime.strptime(line["logged_at"], STAMP)
            # Both the start second and elapsed milliseconds are truncated.
            end = start + timedelta(seconds=1, milliseconds=line["duration_ms"])
            mounted[ws] = (mount_id, last["commit"], end.strftime(STAMP))
        elif (
            synced == last["commit"]
            and call == "workspace.exec"
            and line.get("tag") == check_tag
            and (line.get("logged_at") or "") > after
        ):
            runs.append(
                {
                    "workspace": ws,
                    "exit_code": None if refused(line) else line.get("exit_code"),
                    "outcome": line.get("error")
                    or ("unknown" if line.get("exit_code") is None and not refused(line) else line.get("outcome")),
                    "duration_ms": line.get("duration_ms"),
                    "at": line.get("logged_at"),
                }
            )
    return last, runs


def exited(run):
    return type(run.get("exit_code")) is int and run.get("outcome") in (None, "ok")


def ran(runs):
    """The final checks that ran to an exit code: a refused `workspace exec` ran nothing."""
    return [run for run in runs if exited(run)]


def failures(lines):
    rows = []
    for line in lines:
        bad_exit = line.get("exit_code") not in (None, 0)
        if refused(line) or bad_exit:
            rows.append(
                {
                    "at": line.get("logged_at"),
                    "call": line.get("call"),
                    "outcome": line.get("error") or line.get("outcome"),
                    "exit_code": line.get("exit_code"),
                    "duration_ms": line.get("duration_ms"),
                }
            )
    return rows


def git_blob(path):
    """The git blob id of a file or symlink, as GitHub reports it."""
    data = os.readlink(path).encode() if path.is_symlink() else path.read_bytes()
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def changed_files(caller, project, branch, base, tree):
    rows, _ = pages(caller, "commit", "diff", project, branch, "--from", base, "--detail")
    files = {}
    for row in rows:
        rel = row["path"].lstrip("/")
        # the same bytes: a new time (`mtime`) or a new inode (`identity`, #1233)
        if row.get("change") in ("mtime", "identity") or rel == ".git" or rel.startswith(".git/"):
            continue
        if "type" not in row:
            raise Refused(f"commit diff --detail answered no type for {rel}: update layerfs")
        # Git lists no folders: an added or removed one is no changed file. A
        # folder's own content is never compared, so a folder row with changed
        # content was a file or symlink before: git sees that one removed (#1639).
        if row["type"] == "dir":
            if row.get("change") == "modified" and row.get("content"):
                files[rel] = None
            continue
        # A removed path is never looked up in the tree: a folder above it may
        # now be a symlink, and the name would resolve through it.
        if row.get("change") in ("removed", "deleted"):
            files[rel] = None
            continue
        local = tree / rel
        if local.exists() or local.is_symlink():
            files[rel] = git_blob(local)
        else:
            raise Refused(f"{rel} is in the diff but not under {tree}: mount the Branch there")
    return dict(sorted(files.items()))


# ---------------------------------------------------------------- writing


def canonical(evidence):
    return json.dumps(evidence, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def digest(evidence):
    return hashlib.sha256(canonical(evidence).encode()).hexdigest()


def duration(ms):
    if ms is None:
        return "—"
    if ms < 1000:
        return f"{ms} ms"
    return f"{ms / 1000:.1f} s" if ms < 60000 else f"{ms / 60000:.1f} min"


def span(summary):
    """From the first call's start to the last call's end."""
    if not summary["first_at"]:
        return None
    first = datetime.strptime(summary["first_at"], STAMP)
    last = datetime.strptime(summary["last_at"], STAMP)
    return int((last - first).total_seconds() * 1000) + summary["last_ms"]


def gib(size):
    return f"{size / 2**30:.1f} GiB"


def environment_line(env):
    build = env["layerfs"]
    parts = [f"LayerFS {build['version']} @ {(build['commit'] or '?')[:10]}{' (dirty)' if build['dirty'] else ''}"]
    host = env["host"]
    parts.append(f"{host['system']} {host['release']} {host['arch']}")
    for box in env["sandboxes"]:
        about = [box.get("backend") or box.get("platform")]
        if box.get("cpus"):
            about.append(f"{box['cpus']} CPUs")
        if box.get("memory_bytes"):
            about.append(gib(box["memory_bytes"]))
        known = ", ".join(word for word in about if word)
        parts.append(f"Sandbox `{box['name']}` on `{box['machine']}`" + (f" ({known})" if known else ""))
    for store in env["stores"]:
        parts.append(f"Store `{store['name']}` ({store['engine'] or '?'})")
    return "**Environment:** " + " · ".join(parts)


def by_count(counts):
    """Most first, then by name: the JSON's own key order is not kept."""
    return sorted(counts.items(), key=lambda item: (-item[1], item[0]))


def calls_line(summary):
    text = f"**Calls:** {summary['calls']} by {summary['callers']} caller{'s' if summary['callers'] != 1 else ''}"
    refusals = summary["refused"]
    if refusals:
        listed = ", ".join(f"`{code}` ×{count}" for code, count in by_count(refusals))
        text += f" · {sum(refusals.values())} refused ({listed})"
    else:
        text += " · none refused"
    return text


def render(evidence):
    """The readable part of the block, made from the JSON alone."""
    summary, out = evidence["summary"], ["## LayerFS evidence", ""]
    out.append(f"Tag `{evidence['tag']}`, read from the call log by `evidence.py`; do not edit this block.")
    out.append("")
    out.append(environment_line(evidence["environment"]) + "  ")
    if evidence["kind"] == "pr":
        work = evidence["work"]
        out.append(
            f"**Work:** `{work['project']}` Branch `{work['branch']}` at `{work['head'][:12]}` · "
            f"{summary['commits_made']} Commits made · {len(evidence['files'])} files changed  "
        )
    time = summary["time"]
    out.append(
        f"**Time:** {duration(span(summary))} from {summary['first_at']} · {duration(time['exec_ms'])} in "
        f"`workspace exec` · {duration(time['workspace_commit_ms'])} in `workspace commit` · "
        f"{duration(time['other_ms'])} in other calls  "
    )
    out.append(calls_line(summary))
    out.append("")
    if evidence["kind"] == "pr":
        out.append("**Final checks:** the `workspace exec` calls on the Branch after its last change at")
        out.append(f"{evidence['last_change_at']}; the Tests section names the commands.")
        out.append("")
        out.append("| # | Workspace | Exit | Time |")
        out.append("| ---: | --- | ---: | ---: |")
        for number, run in enumerate(evidence["final_checks"], 1):
            shown = run["exit_code"] if run["exit_code"] is not None else run["outcome"]
            out.append(f"| {number} | `{run['workspace']}` | {shown} | {duration(run['duration_ms'])} |")
        out.append("")
    else:
        rows = evidence["failures"]
        out.append(f"**Refused or failed calls:** {len(rows)}" + (" (first 50)" if len(rows) > MAX_ROWS else ""))
        out.append("")
        out.append("| Time (UTC) | Call | Outcome | Exit | Time |")
        out.append("| --- | --- | --- | ---: | ---: |")
        for row in rows[:MAX_ROWS]:
            exit_code = "—" if row["exit_code"] is None else row["exit_code"]
            out.append(
                f"| {row['at']} | `{row['call']}` | {row['outcome']} | {exit_code} | {duration(row['duration_ms'])} |"
            )
        out.append("")
    out.append("**LayerFS speed** (every call but `workspace exec`):")
    out.append("")
    out.append("| Calls | Count | p50 | p90 | p99 |")
    out.append("| --- | ---: | ---: | ---: | ---: |")
    for name, row in sorted(summary["speed"].items()):
        out.append(
            f"| {name} | {row['calls']} | {duration(row['p50_ms'])} | {duration(row['p90_ms'])} | "
            f"{duration(row['p99_ms'])} |"
        )
    out.append("")
    out.append("**Calls used:** " + " · ".join(f"`{call}` {count}" for call, count in by_count(summary["used"])))
    return "\n".join(out)


def block(evidence):
    details = []
    if evidence["kind"] == "pr":
        details += ["| Path | Git blob |", "| --- | --- |"]
        details += [f"| `{path}` | {blob or 'removed'} |" for path, blob in evidence["files"].items()]
        details.append("")
    return "\n".join(
        [
            f"<!-- layerfs-evidence v{FORMAT} sha256={digest(evidence)} -->",
            render(evidence),
            "",
            "<details><summary>Changed files and evidence.json</summary>"
            if evidence["kind"] == "pr"
            else "<details><summary>evidence.json</summary>",
            "",
            *details,
            "```json",
            canonical(evidence),
            "```",
            "</details>",
            END,
            "",
        ]
    )


def trailers(evidence):
    work = evidence["work"]
    return (
        f"LayerFS-Branch: {work['project']} {work['branch']}\n"
        f"LayerFS-Commit: {work['head']}\n"
        f"LayerFS-Evidence: sha256:{digest(evidence)}\n"
    )


def make(args):
    if not TAG.fullmatch(args.tag) or len(args.tag.encode()) > 122:
        raise Refused(f"the tag must look like gh:<repo>:<number> (at most 122 bytes before :check), not {args.tag!r}")
    caller = args.caller or os.environ.get("LAYERFS_CALLER")
    if not caller:
        raise Refused("pass --caller or set LAYERFS_CALLER")
    check_tag = args.tag + ":check"
    lines, history, skipped = call_log(caller, args.tag, args.kind == "pr")
    if not lines:
        raise Refused(f"no call carries the tag {args.tag}: set LAYERFS_LOGS_TAG before working")
    if skipped:
        print(f"warning: the call log skipped {skipped} unreadable lines", file=sys.stderr)
    evidence = {
        "format": FORMAT,
        "kind": args.kind,
        "tag": args.tag,
        "environment": environment(caller, lines),
        "summary": summarize(lines),
    }
    if args.kind == "issue":
        evidence["failures"] = failures(lines)
    else:
        if not (args.project and args.branch and args.tree):
            raise Refused("a pull request's evidence needs --project, --branch and --tree")
        tree = Path(args.tree)
        if not tree.is_dir():
            raise Refused(f"{tree} is not a folder")
        head = layerfs(caller, "branch", "get", args.project, args.branch)
        if "error" in head:
            raise Refused(f"branch get {args.project} {args.branch}: {head['error']}")
        last_change, runs = final_checks(history, args.project, args.branch, check_tag)
        if not last_change or not last_change.get("logged_at"):
            raise Refused(f"no tagged call changed {args.project} {args.branch}")
        if last_change["commit"] != head["commit"]:
            raise Refused(f"last tagged change {last_change['commit']} differs from Branch head {head['commit']}")
        if not ran(runs):
            raise Refused(
                f"no `workspace exec` ran to an exit code after the last change with LAYERFS_LOGS_TAG={check_tag}"
            )
        evidence["work"] = {"project": args.project, "branch": args.branch, "head": head["commit"]}
        evidence["last_change_at"] = last_change["logged_at"]
        evidence["final_checks"] = runs
        evidence["files"] = changed_files(caller, args.project, args.branch, args.base, tree)
        if not evidence["files"]:
            raise Refused(f"{args.branch} changes no file against {args.base}")
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    (out / "evidence.json").write_text(json.dumps(evidence, indent=1, sort_keys=True, ensure_ascii=False) + "\n")
    (out / "evidence.md").write_text(block(evidence))
    print(f"wrote {out / 'evidence.json'} and {out / 'evidence.md'}")
    if args.kind == "pr":
        (out / "trailers.txt").write_text(trailers(evidence))
        print(f"wrote {out / 'trailers.txt'}; end the git commit message with it:\n")
        print(trailers(evidence), end="")
    return 0


# ---------------------------------------------------------------- checking


def shape_problems(evidence):
    """What keeps render and check from reading evidence.json; empty when they can (#1639, #1654)."""
    if not isinstance(evidence, dict) or not isinstance(evidence.get("kind"), str) or evidence["kind"] not in FIELDS:
        return ["evidence.json is not the evidence of an issue or a pull request"]
    wrong = [name for name, kind in FIELDS[evidence["kind"]].items() if not isinstance(evidence.get(name), kind)]
    if evidence["kind"] == "pr" and isinstance(evidence.get("work"), dict):
        work = evidence["work"]
        wrong += [f"work.{name}" for name in ("project", "branch", "head") if not isinstance(work.get(name), str)]
    if not wrong and not TAG.match(evidence["tag"]):
        wrong.append("tag")
    if wrong:
        return [f"evidence.json lacks, or holds the wrong kind of value in: {', '.join(wrong)}"]
    try:
        render(evidence).encode()
    except (
        AttributeError,
        IndexError,
        KeyError,
        OverflowError,
        RecursionError,
        TypeError,
        UnicodeEncodeError,
        ValueError,
    ) as error:
        return [f"evidence.json cannot be rendered: {type(error).__name__} {error}"]
    return []


def read_block(body):
    """The evidence in a body and what is wrong with the block itself."""
    body = body.replace("\r\n", "\n")
    found = BEGIN.search(body)
    if not found:
        return None, ["no layerfs-evidence block in the body"]
    end = body.find(END, found.end())
    if end < 0:
        return None, ["the layerfs-evidence block has no end marker"]
    inside = body[found.end() : end]
    fence = JSON_FENCE.search(inside)
    if not fence:
        return None, ["the block holds no evidence.json"]
    try:
        evidence = json.loads(fence.group(1))
    except (ValueError, RecursionError) as error:
        return None, [f"evidence.json does not parse: {error}"]
    problems = []
    if not isinstance(evidence, dict):
        return None, ["evidence.json is not the evidence of an issue or a pull request"]
    version = found.group(1)
    if version != str(FORMAT):
        shown_version = version if len(version) <= 20 else f"{version[:16]}... ({len(version)} digits)"
        problems.append(f"format {shown_version} is not {FORMAT}")
    elif type(evidence.get("format")) is not int or evidence.get("format") != FORMAT:
        problems.append(f"evidence.json format is not {FORMAT}")
    try:
        actual = digest(evidence)
    except (UnicodeEncodeError, RecursionError) as error:
        return None, problems + [f"evidence.json cannot be hashed: {type(error).__name__} {error}"]
    if actual != found.group(2):
        problems.append("evidence.json was edited: its sha256 is not the one in the marker")
    shape = shape_problems(evidence)
    if shape:
        return None, problems + shape
    shown = " ".join(inside[: inside.find("<details>")].split())
    if " ".join(render(evidence).split()) != shown:
        problems.append("the readable part was edited: it is not what evidence.json renders")
    return evidence, problems


def trailer_values(message):
    values = {}
    for line in message.replace("\r\n", "\n").splitlines():
        key, sep, value = line.partition(":")
        if sep and key.startswith("LayerFS-"):
            values[key] = value.strip()
    return values


def check_evidence(body, message, changed):
    """Every problem with a pull request's evidence; empty when it passes."""
    evidence, problems = read_block(body)
    if evidence is None:
        return problems
    if evidence.get("kind") != "pr":
        return problems + [f"the block is a {evidence.get('kind')} block, not a pull request's"]
    number = evidence["tag"].rsplit(":", 1)[1]
    if not re.search(rf"#{number}\b", body):
        problems.append(f"the body does not reference #{number}, the issue in the tag")
    want = {
        "LayerFS-Branch": f"{evidence['work']['project']} {evidence['work']['branch']}",
        "LayerFS-Commit": evidence["work"]["head"],
        "LayerFS-Evidence": f"sha256:{digest(evidence)}",
    }
    have = trailer_values(message)
    for key, value in want.items():
        if have.get(key) != value:
            problems.append(f"head commit trailer {key} is {have.get(key)!r}, the evidence says {value!r}")
    files = evidence["files"]
    for path in sorted(set(files) | set(changed)):
        if path not in changed:
            problems.append(f"{path} is in the evidence but not changed by the pull request")
        elif path not in files:
            problems.append(f"{path} is changed by the pull request but not in the evidence")
        elif files[path] != changed[path]:
            problems.append(f"{path} differs from the content the evidence hashed")
    if not ran(evidence["final_checks"]):
        problems.append("no final checks ran after the last change")
    return problems


def review_report(body):
    """The text under the body's `## Agent review report` heading, or None.

    A heading inside a fenced code block neither starts nor ends it: a
    report may quote a shell script whose comments begin with `#`. With
    several, the last `##` one is the report (an earlier one is superseded);
    a `###` one counts only when there is no `##` one.
    """
    sections, current, fence = [], None, None
    for line in body.replace("\r\n", "\n").split("\n"):
        mark = FENCE.match(line)
        if mark:
            if fence is None:
                fence = mark.group(1)
            elif mark.group(1)[0] == fence[0] and len(mark.group(1)) >= len(fence):
                fence = None
        elif fence is None:
            heading = REVIEW.match(line)
            if heading:
                current = []
                sections.append((len(heading.group(1)), current))
                continue
            if SECTION_END.match(line):
                current = None
        if current is not None:
            current.append(line)
    if not sections:
        return None
    level = min(level for level, _ in sections)
    return "\n".join([lines for found, lines in sections if found == level][-1])


def review_problems(body, head):
    """What keeps a body's Agent review report from covering the head commit.

    The head is the full commit on the report's first `Head` line; a report
    without a `Head` line names it as its first full commit. A maintainer's
    fix commit moves the head without a new contributor review: the
    maintainer adds a `Maintainer fix <new head>` line to the report. A
    commit named elsewhere, such as `fixed in <commit>`, does not count.
    """
    report = review_report(body)
    if report is None:
        missing = (
            "no `## Agent review report` section: a fresh agent session reviews the head commit "
            "before maintainer review (the maintain-layerfs skill, agent-review.md)"
        )
        return [missing]
    problems = []
    head = head.lower()
    text = report.lower()
    lines = text.split("\n")
    heads = [line for line in lines if HEAD_LINE.match(line)]
    named = FULL_SHA.findall(heads[0]) if heads else [sha for line in lines for sha in FULL_SHA.findall(line)]
    first = named[0] if named else None
    fixed = any(MAINTAINER_FIX.match(line) and head in FULL_SHA.findall(line) for line in lines)
    if first != head and not fixed:
        if first:
            problems.append(
                f"the Agent review report is for {first[:12]}, not the head {head[:12]}: "
                "review the new head and replace the report"
            )
        else:
            problems.append(f"the Agent review report names no full head commit; it must name {head}")
    if not FINDINGS.search(report):
        problems.append("the Agent review report has no Findings line (write `none` when it found nothing)")
    unquoted = CODE_SPAN.sub("", text)
    left = [p for p in PLACEHOLDERS if p in unquoted or (p == QUOTED_PLACEHOLDER and p in text)]
    if left:
        problems.append(f"the Agent review report still holds the template's placeholders: {', '.join(left)}")
    return problems


def without_comments(line, hidden):
    """A line outside a fence without its HTML comments, and whether one stays open.

    A `<!--` in a code span opens none, nor does one after other text that the
    line does not close: GitHub shows that one.
    """
    kept, at = [], 0
    spans = CODE_SPAN.sub(lambda span: " " * len(span.group()), line)
    while True:
        if hidden:
            end = line.find("-->", at)
            if end < 0:
                return "".join(kept), True
            at, hidden = end + 3, False
        start = spans.find("<!--", at)
        opens = line.find("-->", start + 4) >= 0 or (start <= 3 and not line[:start].strip())
        if start < 0 or not opens:
            return "".join([*kept, line[at:]]), False
        kept.append(line[at:start])
        at, hidden = start + 4, True


def fence_after(line, fence):
    """The open fence after this line, as (indent, mark), or None outside one.

    A fence closes with its own mark, bare and no deeper than 3 spaces more.
    """
    mark = INNER_FENCE.match(line)
    if not mark:
        return fence
    indent, ticks = len(mark.group(1).expandtabs(4)), mark.group(2)
    if fence is None:
        return indent, ticks
    bare = line.strip().strip(ticks[0]) == ""
    closes = bare and ticks[0] == fence[1][0] and len(ticks) >= len(fence[1]) and indent <= fence[0] + 3
    return None if closes else fence


def body_section(body, title):
    """The lines under the body's `title` heading (level 2 or 3), or None.

    It ends at the next heading of its level or a higher one; a heading inside
    a fenced code block neither starts nor ends it. HTML comments are left out.
    """
    lines, level, fence, hidden = None, 0, None, False
    for line in body.replace("\r\n", "\n").split("\n"):
        if fence is None:
            line, hidden = without_comments(line, hidden)
        was, fence = fence, fence_after(line, fence)
        if was is None and fence is None:
            heading = HEADING.match(line)
            if heading and lines is not None and len(heading.group(1)) <= level:
                break
            if heading and lines is None:
                if len(heading.group(1)) in (2, 3) and heading.group(2).strip("*: ").lower() == title.lower():
                    lines, level = [], len(heading.group(1))
                continue
        if lines is not None:
            lines.append(line)
    return lines


def fenced(lines):
    """The section's fenced blocks as (language, lines), and its lines outside them."""
    blocks, outside, fence = [], [], None
    for line in lines:
        was, fence = fence, fence_after(line, fence)
        if was is None and fence is None:
            outside.append(line)
        elif was is None:
            blocks.append((line.strip().lstrip("`~").strip().lower(), []))
        elif fence is not None:
            blocks[-1][1].append(line)
    return blocks, outside


def is_drawn(language, lines):
    filled = [line for line in lines if line.strip()]
    if language.split(" ")[0] in ("mermaid", "diff"):
        return bool(filled)
    if language not in DRAWING_FENCES or any(PROMPT.match(line) for line in filled):
        return False
    return any(DRAWN.search(line) for line in filled)


def drawings(blocks):
    """The blocks that hold the diagram, or none when they have one line in all."""
    drawn = [block for block in blocks if is_drawn(*block)]
    return drawn if sum(1 for _, lines in drawn for line in lines if line.strip()) >= 2 else []


def draws_both(drawn):
    """Whether the drawings show the change from before to after.

    Two drawings are taken as the two sides, and a `diff` block has both. A
    single drawing names both inside. The text around them is not read: people
    label a drawing in too many ways to tell a label from a sentence.
    """
    if len(drawn) > 1 or any(language.split(" ")[0] == "diff" for language, _ in drawn):
        return True
    named = "\n".join(line for _, lines in drawn for line in lines)
    return all(side.search(named) for side in SIDES)


def before_after_rows(lines):
    """How many filled rows the section's Before | After tables have."""
    rows, at = 0, None
    for line in lines:
        if "|" not in line:
            at = None
            continue
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        if at is None:
            words = [re.split(r"\W", cell.strip("*_` ").lower())[0] for cell in cells]
            if "before" in words and "after" in words:
                at = (words.index("before"), words.index("after"))
        elif max(at) < len(cells) and all(cells[column].strip("-: ") for column in at):
            rows += 1
    return rows


def explanation_problems(body):
    """What keeps a pull request's body from explaining its change.

    It finds a missing part, never a wrong one: whether the diagram is true is
    the reviewer's to say.
    """
    problems = []
    wrong, shown = body_section(body, WRONG), body_section(body, SHOWN)
    if wrong is None:
        problems.append(f"no `## {WRONG}` section: say who does what, and what they get")
    elif not any(line.strip() for line in wrong):
        problems.append(f"the `## {WRONG}` section is empty")
    if shown is None:
        problems.append(f"no `## {SHOWN}` section: one diagram and a Before | After table (templates/pr-body.md)")
    else:
        blocks, outside = fenced(shown)
        if not PICTURE.search(CODE_SPAN.sub("", "\n".join(outside))):
            drawn = drawings(blocks)
            if not drawn:
                problems.append(f"no diagram under `## {SHOWN}`: two lines are enough for a small change ({DRAW})")
            elif not draws_both(drawn):
                problems.append(
                    f"the diagram under `## {SHOWN}` does not show both BEFORE and AFTER: name them in it, or draw one for each ({DRAW})"
                )
        if not before_after_rows(outside):
            problems.append(f"no Before | After table with a filled row under `## {SHOWN}`")
    text = CODE_SPAN.sub("", "\n".join((wrong or []) + (shown or [])).lower())
    left = [placeholder for placeholder in EXPLANATION_PLACEHOLDERS if placeholder in text]
    if left:
        problems.append(f"the explanation still holds the template's placeholders: {', '.join(left)}")
    return problems


def notes_on(evidence):
    """What a reviewer should look at even when the checks pass."""
    notes = []
    runs = evidence.get("final_checks") if evidence.get("kind") == "pr" else []
    for number, run in enumerate(runs, 1):
        if not exited(run) or run["exit_code"] != 0:
            ended = run.get("outcome") if run.get("exit_code") is None else run["exit_code"]
            notes.append(f"final check {number} on {run['workspace']} ended {ended}")
    return notes


def gh(*words):
    run = subprocess.run(["gh", *words], capture_output=True, text=True, check=False)
    if run.returncode != 0:
        raise Refused(f"gh {' '.join(words)}: {run.stderr.strip()}")
    return run.stdout


def pr_changes(repo, number):
    """The pull request's head commit, its message and its files as blob ids."""
    head = json.loads(gh("api", f"repos/{repo}/pulls/{number}"))["head"]["sha"]
    message = json.loads(gh("api", f"repos/{repo}/commits/{head}"))["commit"]["message"]
    changed = {}
    for page in json.loads(gh("api", "--paginate", "--slurp", f"repos/{repo}/pulls/{number}/files")):
        for row in page:
            if row.get("previous_filename"):
                changed[row["previous_filename"]] = None
            changed[row["filename"]] = None if row["status"] == "removed" else row["sha"]
    return head, message, changed


def git(git_dir, *words):
    run = subprocess.run(["git", "-C", git_dir, *words], capture_output=True, text=True, check=False)
    if run.returncode != 0:
        raise Refused(f"git {' '.join(words)}: {run.stderr.strip()}")
    return run.stdout


def git_changes(git_dir, base, head):
    """The head commit, its message and the changed files as blob ids, as pr_changes."""
    sha = git(git_dir, "rev-parse", f"{head}^{{commit}}").strip()
    message = git(git_dir, "log", "-1", "--format=%B", head)
    words = git(git_dir, "diff", "--no-renames", "--name-status", "-z", f"{base}...{head}").split("\0")
    changed = {}
    for status, path in zip(words[0::2], words[1::2]):
        changed[path] = None if status == "D" else git(git_dir, "rev-parse", f"{head}:{path}").strip()
    return sha, message, changed


def docs_only(changed):
    """Whether every changed path is documentation, so no evidence is needed."""
    return bool(changed) and all(path.lower().endswith(DOC_SUFFIXES) for path in changed)


def repo_labels(repo):
    """The names of the repository's labels."""
    pages = json.loads(gh("api", "--paginate", "--slurp", f"repos/{repo}/labels?per_page=100"))
    return {label["name"] for page in pages for label in page}


def first_line(body):
    """The body's first non-blank line, without a Markdown heading mark."""
    for line in body.replace("\r\n", "\n").splitlines():
        if line.strip():
            return line.strip().lstrip("#").strip()
    return ""


def proposed_labels(body):
    """The names on the body's `Proposed labels:` line, or None without one.

    An issue form writes the field as a heading with the value on a later
    line, so an empty line after the words reads the next non-blank one.
    """
    lines = body.replace("\r\n", "\n").splitlines()
    for at, line in enumerate(lines):
        found = PROPOSED.match(line)
        if not found:
            continue
        value = found.group(1).strip()
        if not value:
            value = next((later.strip() for later in lines[at + 1 :] if later.strip()), "")
        if value in ("", "_No response_"):
            return []
        names = [name.strip().strip("`").strip() for name in value.split(",")]
        return [OLD_TYPES.get(name, name) for name in names if name]
    return None


def label_problems(proposed, existing):
    """What is wrong with a body's proposed labels; empty when they are right."""
    if proposed is None:
        return ["no `Proposed labels:` line (one priority, one type, then topics)"]
    problems = []
    for name in proposed:
        if name in RETIRED:
            problems.append(f"proposed label `{name}` is retired (see the label table)")
        elif name in TRIAGE:
            problems.append(f"proposed label `{name}` is set by triage, not proposed")
        elif name not in existing:
            problems.append(f"proposed label `{name}` is not a label of this repository")
    priorities = [name for name in proposed if name in PRIORITIES]
    types = [name for name in proposed if name in TYPES]
    if len(priorities) != 1:
        problems.append(f"proposed labels name {len(priorities)} priorities (P0–P3); exactly one is needed")
    if len(types) != 1:
        problems.append(f"proposed labels name {len(types)} types ({', '.join(TYPES)}); exactly one is needed")
    return problems


def judge_issue(body, repo, number, existing):
    """An issue's route (evidence, cannot-run or feature, or None) and its problems."""
    evidence, problems = read_block(body)
    proposed = proposed_labels(body)
    route = None
    if evidence is not None:
        route = "evidence"
        if evidence.get("kind") != "issue":
            problems.append(f"the block is a {evidence.get('kind')} block, not an issue's")
        want = f"gh:{repo.rsplit('/', 1)[-1]}:{number}"
        if evidence.get("tag") != want:
            problems.append(f"the block's tag is {evidence.get('tag')}, not {want}, this issue's tag")
    elif BEGIN.search(body.replace("\r\n", "\n")):
        pass  # a damaged block: read_block said what is wrong with it
    elif first_line(body).lower() == CANNOT_RUN:
        route, problems = "cannot-run", []
        if "```" not in body:
            problems.append("a `Cannot run LayerFS` report gives the version or install output in a code block")
    elif proposed and set(APPROVED_FIRST) & set(proposed):
        route, problems = "feature", []
    else:
        problems = [
            (
                "no layerfs-evidence block: every issue but a `feat` or a `change` carries one, made under the tag "
                f"gh:{repo.rsplit('/', 1)[-1]}:{number}; if LayerFS will not install or start, "
                "the first line is `Cannot run LayerFS`; a feature request proposes the type `feat`, a change request `change`"
            )
        ]
    return route, evidence, problems + label_problems(proposed, existing)


def judge(args):
    """The route, evidence and problems of the issue or pull request args name."""
    opened = None
    if args.issue:
        body = json.loads(gh("api", f"repos/{args.repo}/issues/{args.issue}"))["body"] or ""
        return judge_issue(body, args.repo, args.issue, repo_labels(args.repo))
    if args.pr:
        pull = json.loads(gh("api", f"repos/{args.repo}/pulls/{args.pr}"))
        body, opened = pull["body"] or "", pull.get("created_at")
        head, message, changed = pr_changes(args.repo, args.pr)
    else:
        if not (args.body_file and args.git_dir and args.base and args.head):
            raise Refused("check needs --pr, --issue, or --body-file with --git-dir, --base and --head")
        body = Path(args.body_file).read_text()
        head, message, changed = git_changes(args.git_dir, args.base, args.head)
    evidence, _ = read_block(body)
    if evidence is None and not BEGIN.search(body.replace("\r\n", "\n")) and docs_only(changed):
        return f"documentation only ({len(changed)} files)", None, []
    problems = check_evidence(body, message, changed)
    if not docs_only(changed):
        problems += review_problems(body, head)
        if opened is None or opened >= EXPLAINED_FROM:
            problems += explanation_problems(body)
    if args.pr:
        problems += label_problems(proposed_labels(body), repo_labels(args.repo))
    return "evidence", evidence, problems


def check(args):
    route, evidence, problems = judge(args)
    for problem in problems:
        print(f"FAIL {problem}")
    for note in notes_on(evidence or {}):
        print(f"NOTE {note}")
    if problems:
        return 1
    if route == "cannot-run":
        print("PASS Cannot run LayerFS: no evidence needed")
    elif route == "feature":
        print("PASS feature or change request: no evidence needed; build nothing before an Implementation approval")
    elif route == "evidence":
        print(f"PASS evidence for {evidence['tag']} ({evidence['kind']})")
    else:
        print(f"PASS {route}: no evidence needed")
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description="write or check the LayerFS evidence of an issue or pull request")
    sub = parser.add_subparsers(dest="command", required=True)
    made = sub.add_parser("make", help="write evidence.json, evidence.md and trailers.txt")
    made.add_argument("--tag", required=True, help="the log tag, gh:<repo>:<number>")
    made.add_argument("--kind", choices=("pr", "issue"), default="pr")
    made.add_argument("--project", help="the task's project, <store>/<name>")
    made.add_argument("--branch", help="the task Branch")
    made.add_argument("--base", default="main", help="the Branch or Commit the pull request applies to")
    made.add_argument("--tree", help="a host mount of the delivered tree, to hash the changed files")
    made.add_argument("--caller", help="the caller for the script's own calls; else LAYERFS_CALLER")
    made.add_argument("--out", required=True, help="the folder to write into")
    checked = sub.add_parser("check", help="check the evidence of a pull request or issue")
    checked.add_argument("--repo", default="Ephemeral-AI-Lab/layerfs")
    checked.add_argument("--pr", type=int)
    checked.add_argument("--issue", type=int)
    checked.add_argument("--body-file")
    checked.add_argument("--git-dir")
    checked.add_argument("--base")
    checked.add_argument("--head")
    args = parser.parse_args(argv)
    try:
        return make(args) if args.command == "make" else check(args)
    except Refused as error:
        print(f"error: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
