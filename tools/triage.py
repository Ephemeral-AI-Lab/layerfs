#!/usr/bin/env python3
"""Label and comment on one LayerFS issue or pull request from its body and labels.

The triage workflow (.github/workflows/triage.yml) runs it on every issue event.
A pull request is triaged after each run of the `pull request` workflow (opened,
edited, reopened or pushed), found by that run's head commit (`--pull-head SHA`):
GitHub restricts `pull_request_target` on public repositories, and a
`pull_request` run gets no token that can label (#1224, #1261). Four times an
hour it also takes the open pull requests updated in the last hour
(`--pulls-updated-within 60`), for runs GitHub drops or holds for a first-time
contributor's approval. A maintainer can run it by hand. It never builds or runs
the contribution: it reads the body, labels, events and comments through the
GitHub API and judges the body with the contribute-to-layerfs evidence check.

    python3 tools/triage.py --repo Ephemeral-AI-Lab/layerfs --number 1234 [--dry-run]
    python3 tools/triage.py --repo Ephemeral-AI-Lab/layerfs --pull-head <sha> [--dry-run]
    python3 tools/triage.py --repo Ephemeral-AI-Lab/layerfs --pulls-updated-within 60 [--dry-run]
    python3 tools/triage.py --repo Ephemeral-AI-Lab/layerfs --claim-comment <comment id> [--dry-run]
    python3 tools/triage.py --repo Ephemeral-AI-Lab/layerfs --release-stale-claims 2880 [--dry-run]

What it does (docs/policy/code-review.md#issue-intake-and-planning):

- `P0` on an issue stays only when an owner (LAYERFS_P0_OWNERS, comma
  separated) added it last; otherwise it is removed.
- `needs-evidence` while the evidence check fails, with one comment listing
  what fails, edited in place on every later run.
- `cannot-run` for a `Cannot run LayerFS` issue; `awaiting-approval` for a
  feature request until a maintainer or an owner (LAYERFS_P0_OWNERS)
  comments `Implementation approval`, and for a `change` until an owner does.
- The labels on the body's `Proposed labels:` line that exist: the priority
  when the item has none, the type when it has none, the topics when it has
  none. A proposed `P0` is never applied to an issue (the owner sets it).
  Labels a person has set are never replaced.

A maintainer claims an open pull request for review with a `/claim` comment
(`--claim-comment ID`, the comment's id, so its body never reaches the shell)
and gives it back with `/unclaim`. A `/claim` assigns the commenter when the
pull request has no assignee, or when its claim is stale: 2 days (48 hours)
since the latest `assigned` event with no `Review record` and no comment from
the assignee since then. A fresh claim, or one held by an owner
(LAYERFS_P0_OWNERS), is left alone and one reply, edited in place, names who
holds it. The scheduled run also releases stale claims
(`--release-stale-claims 2880`), except those held by an owner (#1648).

A closed item is left alone. Exits 0 when it is done, 2 when a call failed.
Python 3 standard library only.
"""

import argparse
import importlib.util
import json
import os
import subprocess
import sys
import urllib.parse
from datetime import datetime, timedelta, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EVIDENCE = ROOT / "skills" / "contribute-to-layerfs" / "scripts" / "evidence.py"
MARKER = "<!-- layerfs-triage -->"
SKILL = "https://github.com/Ephemeral-AI-Lab/layerfs/blob/main/skills/contribute-to-layerfs/SKILL.md"
MAINTAINERS = ("OWNER", "MEMBER", "COLLABORATOR")


def load_evidence():
    spec = importlib.util.spec_from_file_location("evidence", EVIDENCE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


evidence = load_evidence()


def gh(*words, data=None):
    """One `gh api` call; its parsed JSON answer, or None for an empty one."""
    run = subprocess.run(
        ["gh", "api", *words, *(["--input", "-"] if data is not None else [])],
        input=json.dumps(data) if data is not None else None,
        capture_output=True,
        text=True,
        check=False,
    )
    if run.returncode != 0:
        raise evidence.Refused(f"gh api {' '.join(words)}: {run.stderr.strip()}")
    return json.loads(run.stdout) if run.stdout.strip() else None


def every(path):
    """Every item of a paginated list."""
    return [item for page in gh("--paginate", "--slurp", path) for item in page]


def last_labeller(repo, number, name):
    """Who added the label `name` to the item most recently, or None."""
    added = [e for e in every(f"repos/{repo}/issues/{number}/events?per_page=100") if e.get("event") == "labeled"]
    added = [e for e in added if e.get("label", {}).get("name") == name]
    return (added[-1].get("actor") or {}).get("login") if added else None


def approved(comments, owners):
    """Whether a maintainer or an owner has answered the request.

    An owner counts by login: a private member of the organization is
    `CONTRIBUTOR` to the workflow's token, so its association alone would
    never see the owner's approval.
    """
    return any(
        (c.get("author_association") in MAINTAINERS or (c.get("user") or {}).get("login") in owners)
        and (c.get("body") or "").lstrip().startswith("Implementation approval")
        for c in comments
    )


def comment_text(kind, problems, p0_removed):
    lines = [MARKER]
    if p0_removed:
        lines += [
            "",
            (
                "`P0` was removed: on an issue it means data loss, corruption or a security breach, "
                "and only the owner sets it."
            ),
        ]
    if problems:
        lines += ["", f"This {kind} does not meet the contribution rules yet:", ""]
        lines += [f"- {problem}" for problem in problems]
        lines += [
            "",
            f"Please read and use [contribute-to-layerfs]({SKILL}) for issue and pull request submission. "
            "Edit the body to fix these; this check runs again on every edit. "
            + (
                "A pull request that fails is not reviewed."
                if kind == "pull request"
                else "An issue that still fails after 7 days is closed as not planned."
            ),
        ]
    elif not p0_removed:
        lines += ["", "The contribution checks pass."]
    return "\n".join(lines)


def is_topic(name):
    return name.split("/", 1)[0] in ("core", "engine", "control", "api") and "/" in name


def from_proposal(body, existing, labels, is_pr):
    """The proposed labels to apply: each kind only while the item has none of it."""
    usable = [
        name
        for name in evidence.proposed_labels(body) or []
        if name in existing and name not in evidence.RETIRED and name not in evidence.TRIAGE
    ]
    add = set()
    priorities = [name for name in usable if name in evidence.PRIORITIES]
    if len(priorities) == 1 and not labels & set(evidence.PRIORITIES) and (is_pr or priorities[0] != "P0"):
        add.add(priorities[0])
    types = [name for name in usable if name in evidence.TYPES]
    if len(types) == 1 and not labels & set(evidence.TYPES):
        add.add(types[0])
    if not any(is_topic(name) for name in labels):
        add |= {name for name in usable if is_topic(name)}
    return add


def plan(repo, number, item, existing, comments, p0_labeller, owners):
    """The labels to add and remove and the comment to write, from what was read."""
    is_pr = "pull_request" in item
    labels = {label["name"] for label in item.get("labels", [])}
    args = argparse.Namespace(repo=repo, issue=None if is_pr else number, pr=number if is_pr else None)
    if is_pr:
        route, _, problems = evidence.judge(args)
    else:
        route, _, problems = evidence.judge_issue(item.get("body") or "", repo, number, existing)
    p0_removed = not is_pr and "P0" in labels and p0_labeller not in owners
    after = set(labels) - ({"P0"} if p0_removed else set())
    after -= set(evidence.TRIAGE)
    if problems:
        after.add("needs-evidence")
    if route == "cannot-run":
        after.add("cannot-run")
    proposed = set(evidence.proposed_labels(item.get("body") or "") or [])
    # A `change`, by its label or its body, waits for an owner; a maintainer's yes does not count.
    change = "change" in labels | proposed
    waits = route == "feature" or change or "feat" in proposed
    counted = [c for c in comments if (c.get("user") or {}).get("login") in owners] if change else comments
    if waits and not is_pr and not approved(counted, owners):
        after.add("awaiting-approval")
    after |= from_proposal(item.get("body") or "", existing, after, is_pr)
    mine = next((c for c in comments if (c.get("body") or "").startswith(MARKER)), None)
    text = comment_text("pull request" if is_pr else "issue", problems, p0_removed)
    if mine is None and not (problems or p0_removed):
        text = None  # nothing to say and nothing said before
    elif mine is not None and mine.get("body") == text:
        text = None  # already says this
    return {
        "add": sorted(after - labels),
        "remove": sorted(labels - after),
        "comment": text,
        "comment_id": mine.get("id") if mine else None,
        "route": route,
        "problems": problems,
    }


def apply(repo, number, steps):
    for name in steps["remove"]:
        gh("-X", "DELETE", f"repos/{repo}/issues/{number}/labels/{urllib.parse.quote(name, safe='')}")
    if steps["add"]:
        gh("-X", "POST", f"repos/{repo}/issues/{number}/labels", data={"labels": steps["add"]})
    if steps["comment"] is not None:
        if steps["comment_id"]:
            gh("-X", "PATCH", f"repos/{repo}/issues/comments/{steps['comment_id']}", data={"body": steps["comment"]})
        else:
            gh("-X", "POST", f"repos/{repo}/issues/{number}/comments", data={"body": steps["comment"]})


def recent(pulls, minutes, now):
    """The numbers of the pull requests updated in the last `minutes`."""
    since = now - timedelta(minutes=minutes)
    return [
        pull["number"]
        for pull in pulls
        if datetime.fromisoformat(pull["updated_at"].replace("Z", "+00:00")) >= since
    ]


def headed(pulls, sha):
    """The numbers of the pull requests whose head commit is `sha`.

    A `workflow_run` names the commit its `pull_request` run ran on, not the pull
    request: a fork's run carries no pull request number. A head that has moved
    on since was triaged by its own, later run.
    """
    return [pull["number"] for pull in pulls if (pull.get("head") or {}).get("sha") == sha]


def triage(repo, number, owners, dry_run):
    """Triage one item; 0 when done, 2 when a call failed."""
    try:
        item = gh(f"repos/{repo}/issues/{number}")
        if item.get("state") != "open":
            print(f"#{number} is {item.get('state')}: left alone")
            return 0
        names = {label["name"] for label in item.get("labels", [])}
        p0_labeller = last_labeller(repo, number, "P0") if "P0" in names else None
        comments = every(f"repos/{repo}/issues/{number}/comments?per_page=100")
        steps = plan(repo, number, item, evidence.repo_labels(repo), comments, p0_labeller, owners)
        print(json.dumps({"number": number, **{key: value for key, value in steps.items() if key != "comment_id"}}, indent=2))
        if not dry_run:
            apply(repo, number, steps)
    except evidence.Refused as error:
        print(f"error: #{number}: {error}", file=sys.stderr)
        return 2
    return 0


CLAIM_MARKER = "<!-- layerfs-claim -->"
CLAIM_STALE_MINUTES = 2880  # 2 days
WRITE = ("admin", "maintain", "write")


def stamp(text):
    return datetime.fromisoformat(text.replace("Z", "+00:00"))


def login_of(thing):
    return ((thing or {}).get("user") or {}).get("login") or ""


def assignees_of(item):
    return [a["login"] for a in item.get("assignees") or [] if a and a.get("login")]


def claim_command(body):
    """`claim` or `unclaim` when the comment starts with that command, else None."""
    text = (body or "").lstrip()
    for command in ("claim", "unclaim"):
        word = "/" + command
        if text == word or (text.startswith(word) and text[len(word)].isspace()):
            return command
    return None


def maintainer(repo, comment, owners):
    """Whether the comment's author may claim: a maintainer association, an owner, or write access."""
    login = login_of(comment)
    if comment.get("author_association") in MAINTAINERS or login in owners:
        return True
    if not login:
        return False
    try:
        answer = gh(f"repos/{repo}/collaborators/{urllib.parse.quote(login, safe='')}/permission")
    except evidence.Refused as error:
        if "404" in str(error) or "Not Found" in str(error):
            return False
        raise
    return (answer or {}).get("permission") in WRITE


def latest_assigned(repo, number, assignees):
    """When the current claim began: the latest `assigned` event, or None when there is none."""
    current = {name.lower() for name in assignees}
    events = [
        e
        for e in every(f"repos/{repo}/issues/{number}/events?per_page=100")
        if e.get("event") == "assigned" and e.get("created_at")
    ]
    mine = [e for e in events if ((e.get("assignee") or {}).get("login") or "").lower() in current] or events
    return max((stamp(e["created_at"]) for e in mine), default=None)


def progressed(comments, assignees, since):
    """Whether a `Review record` or a comment by a current assignee came at or after `since`."""
    holders = {name.lower() for name in assignees}
    for comment in comments:
        if not comment.get("created_at") or stamp(comment["created_at"]) < since:
            continue
        body = comment.get("body") or ""
        # the bot's own replies name the rule; they are not progress
        if body.startswith((MARKER, CLAIM_MARKER)):
            continue
        if "Review record" in body or login_of(comment).lower() in holders:
            return True
    return False


def stale(repo, number, assignees, owners, now, minutes=CLAIM_STALE_MINUTES):
    """(is the claim stale, when it began). A claim held by an owner is never stale."""
    if {name.lower() for name in assignees} & {owner.lower() for owner in owners}:
        return False, latest_assigned(repo, number, assignees)
    since = latest_assigned(repo, number, assignees)
    if since is None or now - since < timedelta(minutes=minutes):
        return False, since
    comments = every(f"repos/{repo}/issues/{number}/comments?per_page=100")
    return not progressed(comments, assignees, since), since


def say_claim(repo, number, comments, text, dry_run):
    """Post or edit in place the one claim reply, so repeated refusals do not pile up."""
    text = CLAIM_MARKER + "\n\n" + text
    mine = next((c for c in comments if (c.get("body") or "").startswith(CLAIM_MARKER)), None)
    if mine is not None and mine.get("body") == text:
        print(f"#{number}: claim reply already says this")
        return
    if dry_run:
        print(f"#{number}: would {'edit' if mine else 'post'} claim reply: {text!r}")
    elif mine is not None:
        gh("-X", "PATCH", f"repos/{repo}/issues/comments/{mine['id']}", data={"body": text})
    else:
        gh("-X", "POST", f"repos/{repo}/issues/{number}/comments", data={"body": text})


def claim(repo, comment_id, owners, dry_run, now=None):
    """Answer one `/claim` or `/unclaim` comment on a pull request; 0 when done, 2 when a call failed."""
    now = now or datetime.now(timezone.utc)
    try:
        comment = gh(f"repos/{repo}/issues/comments/{comment_id}")
        command = claim_command(comment.get("body"))
        if command is None:
            print(f"comment {comment_id} is not a /claim or /unclaim: left alone")
            return 0
        number = int(comment["issue_url"].rstrip("/").rsplit("/", 1)[1])
        item = gh(f"repos/{repo}/issues/{number}")
        if "pull_request" not in item or item.get("state") != "open":
            print(f"#{number} is not an open pull request: /{command} left alone")
            return 0
        who = login_of(comment)
        if not maintainer(repo, comment, owners):
            print(f"#{number}: /{command} by {who or 'unknown'}, not a maintainer: ignored")
            return 0
        holders = assignees_of(item)
        if command == "unclaim":
            if who.lower() not in {h.lower() for h in holders}:
                print(f"#{number}: {who} is not assigned: nothing to unclaim")
                return 0
            print(f"#{number}: /unclaim removes {who} from {holders}")
            if not dry_run:
                gh("-X", "DELETE", f"repos/{repo}/issues/{number}/assignees", data={"assignees": [who]})
            return 0
        if [h.lower() for h in holders] == [who.lower()]:
            print(f"#{number}: already claimed by {who}")
            return 0
        if holders:
            old, since = stale(repo, number, holders, owners, now)
            if not old:
                names = ", ".join(f"@{h}" for h in holders)
                at = f" at {since.strftime('%Y-%m-%dT%H:%M:%SZ')}" if since else ""
                owner_held = {h.lower() for h in holders} & {o.lower() for o in owners}
                why = " for owner confirmation" if owner_held else ""
                text = (
                    f"@{who}: this pull request is claimed by {names}{at}{why}. "
                    "A claim is stale after 2 days (48 hours) without a `Review record` or a comment from its assignee."
                )
                print(f"#{number}: /claim by {who} refused; held by {holders}")
                comments = every(f"repos/{repo}/issues/{number}/comments?per_page=100")
                say_claim(repo, number, comments, text, dry_run)
                return 0
            print(f"#{number}: /claim by {who} takes over the stale claim of {holders}")
        else:
            print(f"#{number}: /claim assigns {who}")
        if not dry_run:
            gh("-X", "PATCH", f"repos/{repo}/issues/{number}", data={"assignees": [who]})
    except evidence.Refused as error:
        print(f"error: comment {comment_id}: {error}", file=sys.stderr)
        return 2
    return 0


def release_stale_claims(repo, minutes, owners, dry_run, now=None):
    """Clear the assignees of open pull requests whose claim is `minutes` old without progress."""
    now = now or datetime.now(timezone.utc)
    try:
        pulls = every(f"repos/{repo}/pulls?state=open&per_page=100")
    except evidence.Refused as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    assigned = [p for p in pulls if assignees_of(p)]
    print(f"{len(assigned)} of {len(pulls)} open pull requests have assignees")
    lowered = {o.lower() for o in owners}
    status = 0
    for pull in assigned:
        number, holders = pull["number"], assignees_of(pull)
        if {h.lower() for h in holders} & lowered:
            print(f"#{number}: assigned to an owner {holders}: kept (owner handoff)")
            continue
        try:
            old, since = stale(repo, number, holders, owners, now, minutes)
            if since is None:
                print(f"#{number}: assigned to {holders}, no assigned event: kept")
            elif not old:
                print(f"#{number}: claim by {holders} since {since.isoformat()} is fresh or has progress: kept")
            else:
                print(f"#{number}: claim by {holders} since {since.isoformat()} is stale: {'would release' if dry_run else 'released'}")
                if not dry_run:
                    gh("-X", "DELETE", f"repos/{repo}/issues/{number}/assignees", data={"assignees": holders})
        except evidence.Refused as error:
            print(f"error: #{number}: {error}", file=sys.stderr)
            status = 2
    return status


def main(argv=None):
    parser = argparse.ArgumentParser(description="label and comment on issues and pull requests")
    parser.add_argument("--repo", required=True)
    which = parser.add_mutually_exclusive_group(required=True)
    which.add_argument("--number", type=int, help="one issue or pull request")
    which.add_argument(
        "--pull-head",
        metavar="SHA",
        help="the open pull requests whose head commit is SHA (after a pull request event)",
    )
    which.add_argument(
        "--pulls-updated-within",
        type=int,
        metavar="MINUTES",
        help="every open pull request updated in the last MINUTES (the scheduled run)",
    )
    which.add_argument(
        "--claim-comment",
        type=int,
        metavar="ID",
        help="answer the /claim or /unclaim comment with this id on an open pull request",
    )
    which.add_argument(
        "--release-stale-claims",
        type=int,
        metavar="MINUTES",
        help="release claims on open pull requests MINUTES old without progress (2880: 2 days)",
    )
    parser.add_argument("--dry-run", action="store_true", help="print what would change; change nothing")
    args = parser.parse_args(argv)
    owners = {name.strip() for name in os.environ.get("LAYERFS_P0_OWNERS", "").split(",") if name.strip()}
    if args.number is not None:
        return triage(args.repo, args.number, owners, args.dry_run)
    if args.claim_comment is not None:
        return claim(args.repo, args.claim_comment, owners, args.dry_run)
    if args.release_stale_claims is not None:
        if args.release_stale_claims < 0:
            parser.error("--release-stale-claims takes minutes, 0 or more")
        return release_stale_claims(args.repo, args.release_stale_claims, owners, args.dry_run)
    try:
        pulls = every(f"repos/{args.repo}/pulls?state=open&sort=updated&direction=desc&per_page=100")
    except evidence.Refused as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    if args.pull_head is not None:
        numbers = headed(pulls, args.pull_head)
        print(f"{len(numbers)} of {len(pulls)} open pull requests at {args.pull_head}")
    else:
        numbers = recent(pulls, args.pulls_updated_within, datetime.now(timezone.utc))
        print(f"{len(numbers)} of {len(pulls)} open pull requests updated in the last {args.pulls_updated_within} min")
    # every one is tried, so one failing call does not hold back the rest
    return max([triage(args.repo, number, owners, args.dry_run) for number in numbers], default=0)


if __name__ == "__main__":
    sys.exit(main())
