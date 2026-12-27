"""Focused tests for the issue and review report checks in evidence.py and the triage plan."""

import argparse
import contextlib
import io
import json
import unittest
from unittest import mock

import triage

evidence = triage.evidence
REPO = "Ephemeral-AI-Lab/layerfs"
EXISTING = {"P0", "P1", "P2", "P3", "correctness", "feat", "change", "docs", "setting", "api/sdk", "enhancement", "postgresql"}


def issue_block(tag, kind="issue"):
    """A real block made by evidence.block, for an issue with no failures."""
    made = {
        "format": evidence.FORMAT,
        "kind": kind,
        "tag": tag,
        "environment": {
            "layerfs": {"version": "2.0.0", "commit": "0123456789abcdef", "dirty": False},
            "host": {"system": "Linux", "release": "6.8", "arch": "x86_64"},
            "sandboxes": [],
            "stores": [],
        },
        "summary": {
            "first_at": "2026-12-12T00:00:00Z",
            "last_at": "2026-12-12T00:00:01Z",
            "last_ms": 5,
            "calls": 2,
            "callers": 1,
            "refused": {},
            "time": {"exec_ms": 1, "workspace_commit_ms": 0, "other_ms": 4},
            "speed": {},
            "used": {"file read": 2},
        },
        "failures": [],
    }
    return evidence.block(made)


def item(body, labels=(), pr=False):
    made = {"body": body, "labels": [{"name": name} for name in labels], "state": "open"}
    if pr:
        made["pull_request"] = {}
    return made


class ProposedLabelTests(unittest.TestCase):
    def test_inline_line_and_form_heading_both_read(self):
        self.assertEqual(evidence.proposed_labels("x\nProposed labels: P2, correctness, `api/sdk`\n"), ["P2", "correctness", "api/sdk"])
        self.assertEqual(evidence.proposed_labels("### Proposed labels\n\nP3, docs\n"), ["P3", "docs"])
        self.assertEqual(evidence.proposed_labels("### Proposed labels\n\n_No response_\n"), [])
        self.assertIsNone(evidence.proposed_labels("### Summary\n\nnothing\n"))

    def test_the_old_type_names_still_read(self):
        old = "Proposed labels: P2, {}, api/sdk\n"
        for name, now in (("bug", "correctness"), ("new feature", "feat"), ("optimization", "perf")):
            self.assertEqual(evidence.proposed_labels(old.format(name)), ["P2", now, "api/sdk"])

    def test_problems_name_each_wrong_label(self):
        problems = evidence.label_problems(["correctness", "api", "enhancement", "needs-evidence"], EXISTING)
        self.assertIn("proposed label `api` is not a label of this repository", problems)
        self.assertIn("proposed label `enhancement` is retired (see the label table)", problems)
        self.assertIn("proposed label `needs-evidence` is set by triage, not proposed", problems)
        self.assertTrue(any("0 priorities" in problem for problem in problems))
        self.assertEqual(evidence.label_problems(["P2", "correctness", "api/sdk", "postgresql"], EXISTING), [])
        self.assertTrue(any("2 types" in p for p in evidence.label_problems(["P2", "correctness", "docs"], EXISTING)))
        self.assertTrue(evidence.label_problems(None, EXISTING)[0].startswith("no `Proposed labels:` line"))


class IssueRouteTests(unittest.TestCase):
    def judge(self, body, number=7):
        route, _, problems = evidence.judge_issue(body, REPO, number, EXISTING)
        return route, problems

    def test_block_with_this_issues_tag_passes(self):
        body = "### Summary\n\nx\n\n" + issue_block("gh:layerfs:7") + "\nProposed labels: P2, correctness\n"
        self.assertEqual(self.judge(body), ("evidence", []))

    def test_block_from_another_issue_fails(self):
        route, problems = self.judge(issue_block("gh:layerfs:8") + "\nProposed labels: P2, correctness\n")
        self.assertEqual(route, "evidence")
        self.assertEqual(problems, ["the block's tag is gh:layerfs:8, not gh:layerfs:7, this issue's tag"])

    def test_edited_block_fails(self):
        body = issue_block("gh:layerfs:7").replace("Calls:** 2", "Calls:** 3") + "\nProposed labels: P2, correctness\n"
        self.assertIn("the readable part was edited: it is not what evidence.json renders", self.judge(body)[1])

    def test_cannot_run_must_be_the_first_line_and_show_output(self):
        good = "Cannot run LayerFS\n\n```\nnpm ERR! EBADPLATFORM\n```\n\nProposed labels: P1, correctness\n"
        self.assertEqual(self.judge(good), ("cannot-run", []))
        self.assertEqual(
            self.judge("### Cannot run LayerFS\n\n```\nx\n```\nProposed labels: P1, correctness\n")[0], "cannot-run"
        )
        route, problems = self.judge("Cannot run LayerFS\n\nit fails\n\nProposed labels: P1, correctness\n")
        self.assertEqual(route, "cannot-run")
        self.assertEqual(len(problems), 1)
        route, problems = self.judge("### Summary\n\nCannot run LayerFS — by inspection\n\nProposed labels: P1, correctness\n")
        self.assertIsNone(route)
        self.assertTrue(problems[0].startswith("no layerfs-evidence block"))

    def test_feature_request_needs_no_block(self):
        self.assertEqual(self.judge("### Problem\n\nx\n\nProposed labels: P3, feat, api/sdk\n"), ("feature", []))

    def test_every_report_placeholder_can_match_the_template(self):
        template = (triage.EVIDENCE.parent.parent / "templates" / "pr-body.md").read_text().lower()
        for placeholder in evidence.PLACEHOLDERS:
            with self.subTest(placeholder=placeholder):
                self.assertIn(placeholder, template)

    def test_change_request_needs_no_block(self):
        self.assertEqual(self.judge("### Today\n\nx\n\nProposed labels: P3, change, api/sdk\n"), ("feature", []))


HEAD = "89ce17bb31deb4f964886d1533dd0c9b2b6e44f6"
OLDER = "f7c2364be51b59b7383e6b6bce4a29fb69412656"


def report(*lines):
    return "## Tests\n\nok\n\n## Agent review report\n\n" + "\n".join(lines) + "\n\n## AI usage\n\nnone\n"


class ReviewReportTests(unittest.TestCase):
    def test_a_report_naming_the_head_with_findings_passes(self):
        body = report(f"- **Head:** `{HEAD}`", "- **Findings:**", "  1. a race: fixed in `abc1234`")
        self.assertEqual(evidence.review_problems(body, HEAD), [])
        self.assertEqual(evidence.review_problems(report(f"Head {HEAD.upper()}", "Findings: none"), HEAD), [])

    def test_no_section_fails(self):
        problems = evidence.review_problems("## Summary\n\nAgent review report: trust me\n", HEAD)
        self.assertEqual(len(problems), 1)
        self.assertTrue(problems[0].startswith("no `## Agent review report` section"))

    def test_a_report_for_another_commit_is_stale(self):
        problems = evidence.review_problems(report(f"- **Head:** `{OLDER}`", "- **Findings:** none"), HEAD)
        self.assertEqual(
            problems,
            [
                f"the Agent review report is for {OLDER[:12]}, not the head {HEAD[:12]}: review the new head and replace the report"
            ],
        )

    def test_a_short_or_missing_head_fails(self):
        problems = evidence.review_problems(report(f"- **Head:** `{HEAD[:12]}`", "- **Findings:** none"), HEAD)
        self.assertEqual(problems, [f"the Agent review report names no full head commit; it must name {HEAD}"])

    def test_the_head_outside_the_section_does_not_count(self):
        body = f"Head {HEAD}\n\n" + report("- **Findings:** none")
        self.assertTrue(
            evidence.review_problems(body, HEAD)[0].startswith("the Agent review report names no full head")
        )

    def test_headings_in_code_fences_neither_start_nor_end_the_report(self):
        quoted = "```markdown\n## Agent review report\n\n- **Head:** `" + OLDER + "`\n```\n\n"
        script = ["```bash", "# build first", "## then test", "cargo test", "```"]
        body = quoted + report(f"- **Head:** `{HEAD}`", *script, "- **Findings:** none")
        self.assertEqual(evidence.review_problems(body, HEAD), [])
        self.assertIn("cargo test", evidence.review_report(body))
        self.assertNotIn(OLDER, evidence.review_report(body))

    def test_a_stale_report_naming_the_new_head_elsewhere_still_fails(self):
        stale = f"the Agent review report is for {OLDER[:12]}, not the head {HEAD[:12]}"
        fixed_in = report(f"- **Head:** `{OLDER}`", "- **Findings:**", f"  1. a race: fixed in `{HEAD}`")
        not_checked = report(f"- **Head:** `{OLDER}`", "- **Findings:** none", f"- **Not checked:** `{HEAD}`")
        for body in (fixed_in, not_checked):
            self.assertTrue(evidence.review_problems(body, HEAD)[0].startswith(stale))

    def test_every_template_placeholder_left_fails_but_a_quoted_one_does_not(self):
        partly = report(
            f"- **Head:** `{HEAD}`",
            "- **Reviewer:** Claude Code, a fresh session",
            "- **Read:** <the diff from `<base>`; the review policy; the AGENTS.md files>",
            "- **Findings:**",
            "  1. a race: <fixed in `<commit>`, or not changed: why>",
            "- **Not checked:** <what it could not check, or none>",
        )
        problems = evidence.review_problems(partly, HEAD)
        self.assertEqual(len(problems), 1)
        for placeholder in ("<the diff from", "<fixed in", "<what it could not check"):
            self.assertIn(placeholder, problems[0])
        quoted = report(f"- **Head:** `{HEAD}`", "- **Findings:** the template's `<finding>` text is fine")
        self.assertEqual(evidence.review_problems(quoted, HEAD), [])

    def test_inline_backticks_open_no_fence(self):
        body = "```x``` runs first.\n\n" + report(f"- **Head:** `{HEAD}`", "- **Findings:** none")
        self.assertEqual(evidence.review_problems(body, HEAD), [])

    def test_only_the_head_line_names_the_head(self):
        unnamed = f"the Agent review report names no full head commit; it must name {HEAD}"
        for line in ("- **Head:** `bbbbbbbbbbbb`", "- **Head:** `<the full 40-character head commit>`"):
            body = report(line, "- **Findings:**", f"  1. a race: fixed in `{HEAD}`")
            self.assertEqual(evidence.review_problems(body, HEAD)[0], unnamed, line)
        base_first = report(f"- **Read:** the diff from `{OLDER}`", f"- **Head:** `{HEAD}`", "- **Findings:** none")
        self.assertEqual(evidence.review_problems(base_first, HEAD), [])

    def test_the_quoted_head_placeholder_is_a_leftover(self):
        body = report("- **Head:** `<the full 40-character head commit>`", "- **Findings:** none")
        self.assertIn("<the full 40-character head commit>", evidence.review_problems(body, HEAD)[-1])

    def test_the_last_level_two_report_wins(self):
        current = report(f"- **Head:** `{HEAD}`", "- **Findings:** none")
        superseded = f"## Agent review report (round 1, superseded)\n\n- **Head:** `{OLDER}`\n\n"
        self.assertEqual(evidence.review_problems(superseded + current, HEAD), [])
        subsection = f"## Changes\n\n### Agent review report changes\n\n- **Head:** `{OLDER}`\n\n"
        self.assertEqual(evidence.review_problems(subsection + current, HEAD), [])

    def test_no_findings_and_heading_variants_pass(self):
        for heading in ("## Agent review report", "### Agent review report", "## Agent review report:"):
            body = f"{heading}\n\n- **Head:** `{HEAD}`\n\nNo findings.\n"
            self.assertEqual(evidence.review_problems(body, HEAD), [], heading)

    def test_a_documentation_only_pull_request_with_a_block_needs_no_report(self):
        args = argparse.Namespace(repo=REPO, pr=5, issue=None)
        block = f"<!-- layerfs-evidence v1 sha256={'0' * 64} -->\nx\n<!-- layerfs-evidence end -->\n"
        body = "Closes #4\n\n" + block + "Proposed labels: P3, docs\n"
        gh = mock.patch.object(evidence, "gh", return_value=json.dumps({"body": body}))
        labels = mock.patch.object(evidence, "repo_labels", return_value=EXISTING)
        changes = mock.patch.object(evidence, "pr_changes", return_value=(HEAD, "msg", {"README.md": "1"}))
        with gh, labels, changes:
            problems = evidence.judge(args)[2]
        self.assertTrue(problems)  # the damaged block still fails
        self.assertFalse([p for p in problems if "Agent review report" in p])

    def test_findings_must_be_written_even_when_none(self):
        problems = evidence.review_problems(report(f"- **Head:** `{HEAD}`", "- **Tier:** P2"), HEAD)
        self.assertEqual(
            problems, ["the Agent review report has no Findings line (write `none` when it found nothing)"]
        )

    def test_a_maintainer_fix_line_names_the_new_head(self):
        body = report(
            f"- **Head:** `{OLDER}`", "- **Findings:** none", f"Maintainer fix `{HEAD}`: covered by the review record"
        )
        self.assertEqual(evidence.review_problems(body, HEAD), [])

    def test_the_template_as_shipped_fails(self):
        template = (triage.EVIDENCE.parent.parent / "templates" / "pr-body.md").read_text()
        problems = evidence.review_problems(template, HEAD)
        self.assertTrue(problems[0].startswith("the Agent review report names no full head commit"))
        self.assertIn("placeholders", problems[-1])

    def test_a_pull_request_needs_the_report_but_documentation_only_does_not(self):
        args = argparse.Namespace(repo=REPO, pr=5, issue=None)
        body = "Closes #4\n\nProposed labels: P2, correctness\n"
        gh = mock.patch.object(evidence, "gh", return_value=json.dumps({"body": body}))
        labels = mock.patch.object(evidence, "repo_labels", return_value=EXISTING)
        with gh, labels:
            with mock.patch.object(evidence, "pr_changes", return_value=(HEAD, "msg", {"a.rs": "1"})):
                _, _, problems = evidence.judge(args)
            self.assertTrue(any(p.startswith("no `## Agent review report` section") for p in problems))
            with mock.patch.object(evidence, "pr_changes", return_value=(HEAD, "msg", {"README.md": "1"})):
                self.assertEqual(evidence.judge(args)[2], [])


class FinalCheckTests(unittest.TestCase):
    """Which `workspace exec` calls count as the final checks (#1289)."""

    PROJECT, BRANCH = "s/p", "task"

    def lines(self, merge_outcome):
        mount = {"call": "workspace.mount", "workspace": "box:task", "argv": ["workspace", "mount", "s/p", "task"]}
        edit = {"call": "file.edit", "commit": "c1", "argv": ["file", "edit", "s/p", "task", "/a"]}
        check = {"call": "workspace.exec", "workspace": "box:task", "exit_code": 0, "logged_at": "t3"}
        merge = {
            "call": "branch.merge",
            "outcome": merge_outcome,
            "commit": "c1" if merge_outcome == "unchanged" else "c2",
            "argv": ["branch", "merge", "s/p", "task", "main", "--message", "<9 bytes>"],
            "logged_at": "t4",
        }
        edit["logged_at"] = "t1"
        return [edit, mount, check, merge]

    def test_an_unchanged_merge_keeps_the_checks_before_it(self):
        last, runs = evidence.final_checks(self.lines("unchanged"), self.PROJECT, self.BRANCH)
        self.assertEqual(last, "t1")
        self.assertEqual([run["at"] for run in runs], ["t3"])

    def test_a_merge_that_moved_the_branch_needs_new_checks(self):
        last, runs = evidence.final_checks(self.lines("merged"), self.PROJECT, self.BRANCH)
        self.assertEqual(last, "t4")
        self.assertEqual(runs, [])


class PlanTests(unittest.TestCase):
    def plan(self, made, comments=(), labeller=None, owners=("owner",)):
        return triage.plan(REPO, 7, made, EXISTING, list(comments), labeller, set(owners))

    def test_p0_added_by_someone_else_is_removed(self):
        body = "Cannot run LayerFS\n\n```\nx\n```\nProposed labels: P1, correctness\n"
        steps = self.plan(item(body, ["P0", "correctness"]), labeller="maintainer")
        self.assertIn("P0", steps["remove"])
        self.assertIn("P1", steps["add"])
        self.assertIn("only the owner sets it", steps["comment"])
        kept = self.plan(item(body, ["P0", "correctness"]), labeller="owner")
        self.assertNotIn("P0", kept["remove"])
        self.assertEqual(kept["add"], ["cannot-run"])
        self.assertIsNone(kept["comment"])

    def test_failing_issue_gets_label_type_and_one_comment_edited_in_place(self):
        body = "### Summary\n\nbroken\n\nProposed labels: P2, correctness\n"
        steps = self.plan(item(body))
        self.assertEqual(steps["add"], ["P2", "correctness", "needs-evidence"])
        self.assertTrue(steps["comment"].startswith(triage.MARKER))
        self.assertIsNone(steps["comment_id"])
        again = self.plan(item(body, steps["add"]), comments=[{"id": 9, "body": steps["comment"]}])
        self.assertEqual((again["add"], again["remove"], again["comment"]), ([], [], None))

    def test_passing_issue_clears_triage_labels_and_says_so(self):
        body = issue_block("gh:layerfs:7") + "\nProposed labels: P2, correctness\n"
        old = {"id": 9, "body": triage.MARKER + "\n\nold problems"}
        steps = self.plan(item(body, ["needs-evidence", "P2", "correctness"]), comments=[old])
        self.assertEqual((steps["add"], steps["remove"]), ([], ["needs-evidence"]))
        self.assertEqual(steps["comment_id"], 9)
        self.assertIn("checks pass", steps["comment"])

    def test_feature_waits_for_a_maintainers_approval(self):
        body = "### Problem\n\nx\n\nProposed labels: P3, feat\n"
        self.assertIn("awaiting-approval", self.plan(item(body))["add"])
        stranger = {"id": 1, "author_association": "NONE", "body": "Implementation approval: approved"}
        self.assertIn("awaiting-approval", self.plan(item(body), comments=[stranger])["add"])
        maintainer = {"id": 2, "author_association": "MEMBER", "body": "Implementation approval: approved"}
        steps = self.plan(item(body, ["awaiting-approval", "P3", "feat"]), comments=[maintainer])
        self.assertEqual(steps["remove"], ["awaiting-approval"])

    def test_a_change_waits_for_an_owners_approval(self):
        body = "### Today\n\nx\n\nProposed labels: P3, change\n"
        self.assertIn("awaiting-approval", self.plan(item(body))["add"])
        maintainer = {
            "id": 2,
            "author_association": "MEMBER",
            "user": {"login": "someone"},
            "body": "Implementation approval: approved",
        }
        owner = dict(maintainer, user={"login": "owner"})
        waiting = ["awaiting-approval", "P3", "change"]
        self.assertEqual(self.plan(item(body, waiting), comments=[maintainer])["remove"], [])
        self.assertEqual(self.plan(item(body, waiting), comments=[owner])["remove"], ["awaiting-approval"])
        # the label and the body name different types: one `change` is enough
        feature = body.replace("change", "feat")
        self.assertEqual(self.plan(item(feature, waiting), comments=[maintainer])["remove"], [])
        from_feature_form = ["awaiting-approval", "P3", "feat"]
        self.assertEqual(self.plan(item(body, from_feature_form), comments=[maintainer])["remove"], [])

    def test_a_feature_with_evidence_still_waits_for_approval(self):
        body = issue_block("gh:layerfs:7") + "\nProposed labels: P3, feat\n"
        steps = self.plan(item(body))
        self.assertEqual(steps["route"], "evidence")
        self.assertIn("awaiting-approval", steps["add"])

    def test_a_body_without_proposed_labels_is_reported(self):
        for body in (None, "", "just text"):
            with self.subTest(body=body):
                self.assertIn("needs-evidence", self.plan(item(body))["add"])

    def test_an_owner_approves_whatever_its_association(self):
        # a private member of the organization reads as CONTRIBUTOR to the workflow
        body = "### Problem\n\nx\n\nProposed labels: P3, feat\n"
        owner = {
            "id": 3,
            "author_association": "CONTRIBUTOR",
            "user": {"login": "owner"},
            "body": "Implementation approval\n\nApproved as proposed.",
        }
        steps = self.plan(item(body, ["awaiting-approval", "P3", "feat"]), comments=[owner])
        self.assertEqual(steps["remove"], ["awaiting-approval"])
        other = dict(owner, user={"login": "someone"})
        self.assertIn("awaiting-approval", self.plan(item(body), comments=[other])["add"])

    def test_the_scheduled_run_takes_pull_requests_updated_within_the_window(self):
        now = triage.datetime(2026, 12, 13, 12, 0, tzinfo=triage.timezone.utc)
        pulls = [
            {"number": 1, "updated_at": "2026-12-13T11:59:00Z"},
            {"number": 2, "updated_at": "2026-12-13T11:00:00Z"},
            {"number": 3, "updated_at": "2026-12-13T10:59:59Z"},
        ]
        self.assertEqual(triage.recent(pulls, 60, now), [1, 2])
        self.assertEqual(triage.recent([], 60, now), [])

    def test_the_event_run_takes_the_pull_requests_at_its_head_commit(self):
        pulls = [
            {"number": 1, "head": {"sha": "a" * 40}},
            {"number": 2, "head": {"sha": "b" * 40}},
            {"number": 3, "head": {"sha": "a" * 40}},
            {"number": 4, "head": None},
        ]
        self.assertEqual(triage.headed(pulls, "a" * 40), [1, 3])
        # a head that moved on since the event is left to its own, later run
        self.assertEqual(triage.headed(pulls, "c" * 40), [])
        self.assertEqual(triage.headed([], "a" * 40), [])

    def test_the_event_run_triages_only_the_pull_requests_at_its_head(self):
        pulls = [{"number": 5, "head": {"sha": "a" * 40}}, {"number": 6, "head": {"sha": "b" * 40}}]
        seen = []

        def triaged(repo, number, owners, dry_run):
            seen.append((repo, number, dry_run))
            return 0

        out = io.StringIO()
        with (
            mock.patch.object(triage, "every", return_value=pulls),
            mock.patch.object(triage, "triage", side_effect=triaged),
            contextlib.redirect_stdout(out),
        ):
            self.assertEqual(triage.main(["--repo", "o/r", "--pull-head", "a" * 40, "--dry-run"]), 0)
            # a head that moved on or closed: nothing triaged, said so, exit 0
            self.assertEqual(triage.main(["--repo", "o/r", "--pull-head", "c" * 40]), 0)
        self.assertEqual(seen, [("o/r", 5, True)])
        self.assertIn(f"1 of 2 open pull requests at {'a' * 40}", out.getvalue())
        self.assertIn(f"0 of 2 open pull requests at {'c' * 40}", out.getvalue())

    def test_one_of_number_head_or_window_is_required(self):
        with self.assertRaises(SystemExit):
            triage.main(["--repo", "o/r", "--number", "1", "--pull-head", "a" * 40])
        with self.assertRaises(SystemExit):
            triage.main(["--repo", "o/r"])

    def test_proposed_labels_fill_only_empty_kinds(self):
        body = "Cannot run LayerFS\n\n```\nx\n```\nProposed labels: P2, correctness, api/sdk, postgresql\n"
        self.assertEqual(self.plan(item(body))["add"], ["P2", "api/sdk", "cannot-run", "correctness"])
        corrected = self.plan(item(body, ["P1", "setting", "engine/commit", "cannot-run"]))
        self.assertEqual((corrected["add"], corrected["remove"]), ([], []))

    def test_proposed_p0_is_applied_to_a_pr_but_never_an_issue(self):
        body = "Cannot run LayerFS\n\n```\nx\n```\nProposed labels: P0, correctness\n"
        self.assertEqual(self.plan(item(body))["add"], ["cannot-run", "correctness"])
        self.assertTrue(triage.from_proposal("Proposed labels: P0, correctness\n", EXISTING, set(), True) >= {"P0"})

    def test_unknown_proposed_names_are_skipped_and_reported(self):
        body = "Cannot run LayerFS\n\n```\nx\n```\nProposed labels: correctness, api, build\n"
        steps = self.plan(item(body))
        self.assertEqual(steps["add"], ["cannot-run", "correctness", "needs-evidence"])
        self.assertIn("proposed label `api` is not a label of this repository", steps["problems"])



NOW = triage.datetime(2026, 12, 27, 12, 0, tzinfo=triage.timezone.utc)


def ago(hours):
    return (NOW - triage.timedelta(hours=hours)).strftime("%Y-%m-%dT%H:%M:%SZ")


class FakeGitHub:
    """Just enough of `gh api` for claims: one pull request, its comments and events."""

    def __init__(self, assignees=(), comments=(), events=(), pr=True, state="open", permissions=None, pulls=None):
        self.item = {"state": state, "assignees": [{"login": name} for name in assignees]}
        if pr:
            self.item["pull_request"] = {}
        self.comments = [dict(c) for c in comments]
        self.events = list(events)
        self.permissions = permissions or {}
        self.pulls = pulls or []
        self.by_number = {}
        self.writes = []
        self.trigger = None

    def __call__(self, *words, data=None):
        method = words[1] if words[0] == "-X" else "GET"
        path = words[-1].split("?")[0]
        if method != "GET":
            self.writes.append((method, path, data))
            if method == "PATCH" and path.endswith("/issues/7") or (method == "PATCH" and "/issues/" in path and "comments" not in path):
                self.item["assignees"] = [{"login": n} for n in data["assignees"]]
            return {}
        if path.startswith("repos/o/r/issues/comments/"):
            return self.trigger
        if "/collaborators/" in path:
            login = path.split("/")[-2]
            if login not in self.permissions:
                raise evidence.Refused(f"gh api {path}: gh: Not Found (HTTP 404)")
            return {"permission": self.permissions[login]}
        if path == "repos/o/r/pulls":
            return [self.pulls]
        parts = path.split("/")
        number = int(parts[4])
        target = self.by_number.get(number, self)
        if parts[-1] == "events":
            return [target.events]
        if parts[-1] == "comments":
            return [target.comments]
        return target.item


def comment(cid, login, body, hours=0, association="MEMBER"):
    return {
        "id": cid,
        "user": {"login": login},
        "author_association": association,
        "body": body,
        "created_at": ago(hours),
        "issue_url": "https://api.github.com/repos/o/r/issues/7",
    }


def assigned(login, hours):
    return {"event": "assigned", "assignee": {"login": login}, "created_at": ago(hours)}


class ClaimTests(unittest.TestCase):
    def run_claim(self, fake, body="/claim", login="bob", association="MEMBER", dry_run=False, owners=("yifanxuaaa",)):
        fake.trigger = comment(99, login, body, association=association)
        out = io.StringIO()
        with mock.patch.object(triage, "gh", side_effect=fake), contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = triage.claim("o/r", 99, set(owners), dry_run, NOW)
        return code, out.getvalue()

    def test_claim_on_an_unassigned_pull_request_assigns_the_commenter(self):
        fake = FakeGitHub()
        code, _ = self.run_claim(fake)
        self.assertEqual(code, 0)
        self.assertEqual(fake.writes, [("PATCH", "repos/o/r/issues/7", {"assignees": ["bob"]})])

    def test_claim_by_the_current_holder_is_idempotent(self):
        fake = FakeGitHub(assignees=["bob"], events=[assigned("bob", 1)])
        self.assertEqual(self.run_claim(fake, body="  /claim please")[0], 0)
        self.assertEqual(fake.writes, [])

    def test_claim_is_blocked_by_a_fresh_claim_and_replies_once(self):
        fake = FakeGitHub(assignees=["alice"], events=[assigned("alice", 3)])
        code, out = self.run_claim(fake)
        self.assertEqual(code, 0)
        self.assertEqual(len(fake.writes), 1)
        method, path, data = fake.writes[0]
        self.assertEqual((method, path), ("POST", "repos/o/r/issues/7/comments"))
        self.assertTrue(data["body"].startswith(triage.CLAIM_MARKER))
        self.assertIn("@alice", data["body"])
        self.assertIn(ago(3), data["body"])
        self.assertIn("refused", out)
        # the same refusal again edits nothing new
        fake.comments.append({"id": 5, "body": data["body"], "created_at": ago(0)})
        fake.writes.clear()
        self.run_claim(fake)
        self.assertEqual(fake.writes, [])

    def test_claim_takes_over_a_claim_stale_for_two_days(self):
        fake = FakeGitHub(assignees=["alice"], events=[assigned("alice", 48)])
        self.run_claim(fake)
        self.assertEqual(fake.writes, [("PATCH", "repos/o/r/issues/7", {"assignees": ["bob"]})])
        fresh = FakeGitHub(assignees=["alice"], events=[assigned("alice", 47.9)])
        self.run_claim(fresh)
        self.assertEqual([w[0] for w in fresh.writes], ["POST"])

    def test_an_old_claim_with_progress_is_not_taken_over(self):
        for progress in (
            comment(1, "alice", "still running the sandbox", hours=2),
            comment(2, "carol", "Review record for abc", hours=2),
        ):
            with self.subTest(progress=progress["body"]):
                fake = FakeGitHub(assignees=["alice"], events=[assigned("alice", 60)], comments=[progress])
                self.run_claim(fake)
                self.assertEqual([w[0] for w in fake.writes], ["POST"])
        # progress before the claim began does not count
        old = FakeGitHub(assignees=["alice"], events=[assigned("alice", 60)], comments=[comment(3, "alice", "earlier", hours=61)])
        self.run_claim(old)
        self.assertEqual(old.writes, [("PATCH", "repos/o/r/issues/7", {"assignees": ["bob"]})])
        # the bot's own refusal names `Review record` but is not progress
        bot = FakeGitHub(
            assignees=["alice"],
            events=[assigned("alice", 60)],
            comments=[comment(4, "github-actions[bot]", triage.CLAIM_MARKER + "\n\nno `Review record`", hours=1)],
        )
        self.run_claim(bot)
        self.assertEqual([w[1] for w in bot.writes], ["repos/o/r/issues/7"])

    def test_a_claim_held_by_an_owner_is_never_taken_over(self):
        fake = FakeGitHub(assignees=["yifanxuaaa"], events=[assigned("yifanxuaaa", 200)])
        self.run_claim(fake)
        self.assertEqual([w[0] for w in fake.writes], ["POST"])
        self.assertIn("owner confirmation", fake.writes[0][2]["body"])

    def test_claim_by_a_non_maintainer_is_ignored(self):
        fake = FakeGitHub()
        code, out = self.run_claim(fake, login="mallory", association="NONE")
        self.assertEqual((code, fake.writes), (0, []))
        self.assertIn("not a maintainer", out)
        # a contributor with write access counts
        writer = FakeGitHub(permissions={"dana": "write"})
        self.run_claim(writer, login="dana", association="CONTRIBUTOR")
        self.assertEqual(writer.writes, [("PATCH", "repos/o/r/issues/7", {"assignees": ["dana"]})])
        reader = FakeGitHub(permissions={"erin": "read"})
        self.run_claim(reader, login="erin", association="CONTRIBUTOR")
        self.assertEqual(reader.writes, [])
        # an owner counts by login whatever the association
        owner = FakeGitHub()
        self.run_claim(owner, login="yifanxuaaa", association="CONTRIBUTOR")
        self.assertEqual(owner.writes, [("PATCH", "repos/o/r/issues/7", {"assignees": ["yifanxuaaa"]})])

    def test_unclaim_removes_only_the_commenter(self):
        fake = FakeGitHub(assignees=["bob", "alice"])
        self.run_claim(fake, body="/unclaim")
        self.assertEqual(fake.writes, [("DELETE", "repos/o/r/issues/7/assignees", {"assignees": ["bob"]})])
        other = FakeGitHub(assignees=["alice"])
        self.run_claim(other, body="/unclaim")
        self.assertEqual(other.writes, [])
        stranger = FakeGitHub(assignees=["mallory"])
        self.run_claim(stranger, body="/unclaim", login="mallory", association="NONE")
        self.assertEqual(stranger.writes, [])

    def test_closed_pull_requests_issues_and_other_comments_are_left_alone(self):
        for fake in (FakeGitHub(state="closed"), FakeGitHub(pr=False)):
            self.assertEqual(self.run_claim(fake)[0], 0)
            self.assertEqual(fake.writes, [])
        fake = FakeGitHub()
        self.run_claim(fake, body="/claimfoo")
        self.assertEqual(fake.writes, [])
        self.assertEqual(triage.claim_command("/unclaim\n"), "unclaim")
        self.assertIsNone(triage.claim_command("please /claim"))

    def test_dry_run_changes_nothing(self):
        fake = FakeGitHub()
        self.run_claim(fake, dry_run=True)
        blocked = FakeGitHub(assignees=["alice"], events=[assigned("alice", 1)])
        self.run_claim(blocked, dry_run=True)
        held = FakeGitHub(assignees=["bob"])
        self.run_claim(held, body="/unclaim", dry_run=True)
        self.assertEqual((fake.writes, blocked.writes, held.writes), ([], [], []))

    def test_the_command_line_takes_a_claim_comment(self):
        fake = FakeGitHub()
        fake.trigger = comment(99, "bob", "/claim")
        with mock.patch.object(triage, "gh", side_effect=fake), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(triage.main(["--repo", "o/r", "--claim-comment", "99"]), 0)
        self.assertEqual(fake.writes[0][2], {"assignees": ["bob"]})
        with self.assertRaises(SystemExit):
            triage.main(["--repo", "o/r", "--claim-comment", "99", "--number", "7"])


class ReleaseStaleClaimTests(unittest.TestCase):
    def pull(self, number, assignees):
        return {"number": number, "assignees": [{"login": n} for n in assignees]}

    def release(self, fake, dry_run=False, owners=("yifanxuaaa",)):
        out = io.StringIO()
        with mock.patch.object(triage, "gh", side_effect=fake), contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = triage.release_stale_claims("o/r", 2880, set(owners), dry_run, NOW)
        return code, out.getvalue()

    def repo(self, cases):
        pulls = [self.pull(n, a) for n, a, _, _ in cases]
        fake = FakeGitHub(pulls=pulls)
        for n, a, events, comments in cases:
            one = FakeGitHub(assignees=a, events=events, comments=comments)
            fake.by_number[n] = one
        return fake

    def test_releases_only_stale_claims_without_progress_and_not_owner_handoffs(self):
        fake = self.repo([
            (1, ["alice"], [assigned("alice", 49)], []),
            (2, ["alice"], [assigned("alice", 10)], []),
            (3, ["alice"], [assigned("alice", 72)], [comment(1, "alice", "progress", hours=1)]),
            (4, ["alice"], [assigned("alice", 72)], [comment(2, "bob", "Review record", hours=1)]),
            (5, ["yifanxuaaa"], [assigned("yifanxuaaa", 500)], []),
            (6, [], [], []),
            (7, ["alice", "bob"], [assigned("alice", 90), assigned("bob", 80)], []),
        ])
        code, out = self.release(fake)
        self.assertEqual(code, 0)
        self.assertEqual(
            fake.writes,
            [
                ("DELETE", "repos/o/r/issues/1/assignees", {"assignees": ["alice"]}),
                ("DELETE", "repos/o/r/issues/7/assignees", {"assignees": ["alice", "bob"]}),
            ],
        )
        self.assertIn("6 of 7 open pull requests have assignees", out)
        self.assertIn("#5: assigned to an owner", out)

    def test_dry_run_reports_but_releases_nothing(self):
        fake = self.repo([(1, ["alice"], [assigned("alice", 49)], [])])
        code, out = self.release(fake, dry_run=True)
        self.assertEqual((code, fake.writes), (0, []))
        self.assertIn("would release", out)

    def test_no_assigned_event_keeps_the_claim(self):
        fake = self.repo([(1, ["alice"], [], [])])
        self.release(fake)
        self.assertEqual(fake.writes, [])

    def test_the_command_line_releases_stale_claims(self):
        fake = self.repo([(1, ["alice"], [assigned("alice", 49)], [])])
        with (
            mock.patch.object(triage, "gh", side_effect=fake),
            mock.patch.object(triage, "datetime", wraps=triage.datetime) as clock,
            mock.patch.dict("os.environ", {"LAYERFS_P0_OWNERS": "yifanxuaaa"}),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            clock.now.return_value = NOW
            self.assertEqual(triage.main(["--repo", "o/r", "--release-stale-claims", "2880"]), 0)
        self.assertEqual(len(fake.writes), 1)

if __name__ == "__main__":
    unittest.main()
