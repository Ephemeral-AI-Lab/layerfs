"""Focused tests for the issue and review report checks in evidence.py and the triage plan."""

import argparse
import contextlib
import io
import json
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

import triage

evidence = triage.evidence
REPO = "Ephemeral-AI-Lab/layerfs"
EXISTING = {"P0", "P1", "P2", "P3", "fix", "feat", "change", "docs", "setting", "api/sdk", "enhancement", "postgresql"}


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
        self.assertEqual(evidence.proposed_labels("x\nProposed labels: P2, fix, `api/sdk`\n"), ["P2", "fix", "api/sdk"])
        self.assertEqual(evidence.proposed_labels("### Proposed labels\n\nP3, docs\n"), ["P3", "docs"])
        self.assertEqual(evidence.proposed_labels("### Proposed labels\n\n_No response_\n"), [])
        self.assertIsNone(evidence.proposed_labels("### Summary\n\nnothing\n"))

    def test_the_old_type_names_still_read(self):
        old = "Proposed labels: P2, {}, api/sdk\n"
        for name, now in (("correctness", "fix"), ("bug", "fix"), ("new feature", "feat"), ("optimization", "perf")):
            self.assertEqual(evidence.proposed_labels(old.format(name)), ["P2", now, "api/sdk"])

    def test_problems_name_each_wrong_label(self):
        problems = evidence.label_problems(["fix", "api", "enhancement", "needs-evidence"], EXISTING)
        self.assertIn("proposed label `api` is not a label of this repository", problems)
        self.assertIn("proposed label `enhancement` is retired (see the label table)", problems)
        self.assertIn("proposed label `needs-evidence` is set by triage, not proposed", problems)
        self.assertTrue(any("0 priorities" in problem for problem in problems))
        self.assertEqual(evidence.label_problems(["P2", "fix", "api/sdk", "postgresql"], EXISTING), [])
        self.assertTrue(any("2 types" in p for p in evidence.label_problems(["P2", "fix", "docs"], EXISTING)))
        self.assertTrue(evidence.label_problems(None, EXISTING)[0].startswith("no `Proposed labels:` line"))


class IssueRouteTests(unittest.TestCase):
    def judge(self, body, number=7):
        route, _, problems = evidence.judge_issue(body, REPO, number, EXISTING)
        return route, problems

    def test_block_with_this_issues_tag_passes(self):
        body = "### Summary\n\nx\n\n" + issue_block("gh:layerfs:7") + "\nProposed labels: P2, fix\n"
        self.assertEqual(self.judge(body), ("evidence", []))

    def test_block_from_another_issue_fails(self):
        route, problems = self.judge(issue_block("gh:layerfs:8") + "\nProposed labels: P2, fix\n")
        self.assertEqual(route, "evidence")
        self.assertEqual(problems, ["the block's tag is gh:layerfs:8, not gh:layerfs:7, this issue's tag"])

    def test_edited_block_fails(self):
        body = issue_block("gh:layerfs:7").replace("Calls:** 2", "Calls:** 3") + "\nProposed labels: P2, fix\n"
        self.assertIn("the readable part was edited: it is not what evidence.json renders", self.judge(body)[1])

    def test_cannot_run_must_be_the_first_line_and_show_output(self):
        good = "Cannot run LayerFS\n\n```\nnpm ERR! EBADPLATFORM\n```\n\nProposed labels: P1, fix\n"
        self.assertEqual(self.judge(good), ("cannot-run", []))
        self.assertEqual(
            self.judge("### Cannot run LayerFS\n\n```\nx\n```\nProposed labels: P1, fix\n")[0], "cannot-run"
        )
        route, problems = self.judge("Cannot run LayerFS\n\nit fails\n\nProposed labels: P1, fix\n")
        self.assertEqual(route, "cannot-run")
        self.assertEqual(len(problems), 1)
        route, problems = self.judge("### Summary\n\nCannot run LayerFS — by inspection\n\nProposed labels: P1, fix\n")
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
        body = "Closes #4\n\nProposed labels: P2, fix\n"
        gh = mock.patch.object(evidence, "gh", return_value=json.dumps({"body": body}))
        labels = mock.patch.object(evidence, "repo_labels", return_value=EXISTING)
        with gh, labels:
            with mock.patch.object(evidence, "pr_changes", return_value=(HEAD, "msg", {"a.rs": "1"})):
                _, _, problems = evidence.judge(args)
            self.assertTrue(any(p.startswith("no `## Agent review report` section") for p in problems))
            with mock.patch.object(evidence, "pr_changes", return_value=(HEAD, "msg", {"README.md": "1"})):
                self.assertEqual(evidence.judge(args)[2], [])


DIAGRAM = """```text
BEFORE
 writer A   [read v1]             [write v2]
 writer B             [read v1]              [write v3]
                                                 ^ A's change is lost
AFTER
 writer A   [read v1]             [write v2]
 writer B             [read v1]              [refused]
```"""
SESSION = '```text\n$ layerfs sandbox get tests --json\n{"state": "ready"}\n$ a | b\n```'
OPTIONS = "```text\nadds --with\nadds --json\nadds --limit\n```"
TABLE = "| | Before | After |\n| --- | --- | --- |\n| B writes | A's change is lost | refused |"


def explained(shown=f"{DIAGRAM}\n\n{TABLE}", wrong="Two writers save one file, and one change is lost."):
    return f"## What goes wrong\n\n{wrong}\n\n## Before and after\n\n{shown}\n\n## The change\n\nx\n"


class ExplanationTests(unittest.TestCase):
    def problems(self, body):
        return evidence.explanation_problems(body)

    def one(self, body, start):
        problems = self.problems(body)
        self.assertEqual(len(problems), 1, problems)
        self.assertTrue(problems[0].startswith(start), problems)

    def test_an_explained_change_passes(self):
        self.assertEqual(self.problems(explained()), [])
        self.assertEqual(self.problems(explained().replace("## ", "### ").replace("\n", "\r\n")), [])

    def test_every_kind_of_diagram_counts(self):
        for drawing in (
            "```mermaid\nflowchart LR\n subgraph BEFORE\n a --> b\n end\n subgraph AFTER\n a --> c\n end\n```",
            "**Before**\n\n```text\na --> b\nb --> c\n```\n\n**After**\n\n```text\na --> c\nb is gone\n```",
            "```text\nBEFORE restore --> replaces the Store\nAFTER  restore --> Conflict\n```",
            "```diff\n-  old.rs   40\n+  new.rs   30\n```",
            "~~~\nBEFORE a --> b\nAFTER  a --> c\n       b is gone\n~~~",
            "![before and after](docs/x.png)",
        ):
            with self.subTest(drawing):
                self.assertEqual(self.problems(explained(f"{drawing}\n\n{TABLE}")), [])

    def test_a_missing_or_empty_part_is_named(self):
        problems = self.problems("## Summary\n\nFixes it.\n")
        self.assertEqual(len(problems), 2)
        self.assertTrue(problems[0].startswith("no `## What goes wrong` section"))
        self.assertTrue(problems[1].startswith("no `## Before and after` section"))
        self.one(explained(wrong=""), "the `## What goes wrong` section is empty")
        self.one(explained(wrong="<!-- later -->"), "the `## What goes wrong` section is empty")
        self.one(explained(DIAGRAM), "no Before | After table")
        self.one(
            explained(f"{DIAGRAM}\n\n| | Before | After |\n| --- | --- | --- |\n| B writes | | |"), "no Before | After"
        )

    def test_output_or_a_command_is_no_diagram(self):
        for block in (
            "",
            "```bash\na | b --> c\nx\ny\n```",
            "```text\nok\nok\nok\n```",
            "```text\na --> b\n```",
            "```diff\n-x\n```",
            "```text\nbefore: cargo test -- --nocapture\nafter: cargo test -- --exact\n```",
            "Write `![a](b.png)` to add one.",
            SESSION,
            OPTIONS,
        ):
            with self.subTest(block):
                self.one(explained(f"{block}\n\n{TABLE}"), "no diagram under")

    def test_a_quoted_comment_mark_hides_nothing(self):
        # the arrow of a later diagram once closed a `<!--` quoted before it
        self.assertEqual(self.problems(explained(wrong="The `<!--` marker is lost.")), [])
        marked = "```text\nBEFORE <!-- x\nAFTER  a --> c\n```"
        self.assertEqual(self.problems(explained(f"{marked}\n\n{TABLE}")), [])
        self.assertEqual(self.problems("<!-- a\n## What goes wrong\n-->\n" + explained(wrong="x <!-- y --> z")), [])
        self.assertEqual(len(self.problems("<!-- never closed\n" + explained())), 2)
        for shown in ("Lines with <!-- are lost.", "The ``<!--`` marker is lost.", "Lost:\n\n    <!-- x\n"):
            with self.subTest(shown):
                self.assertEqual(self.problems(explained(wrong=shown)), [])

    def test_other_ways_to_write_it_pass(self):
        steps = (
            "**Before**\n\n```text\nunmount --> busy\n```\n\n**After** (this change)\n\n```text\nunmount --> done\n```"
        )
        for shown in (
            f"{steps}\n\n{TABLE}",
            f"- the order:\n\n    ```text\n    BEFORE a --> b\n    AFTER  a --> c\n    ```\n\n{TABLE}",
            f"{DIAGRAM}\n\n| | Before (`#1848`, main) | After (this) |\n|---|---|---|\n| x | a | b |",
            f"{DIAGRAM}\n\n| `Before` | **After** |\n|---|---|\n| a | b |",
            f"{DIAGRAM}\n\nBefore | After\n---|---\na | b",
            f"```text\nBEFORE daemon <-- reply\nAFTER  daemon <-- two replies\n```\n\n{TABLE}",
            f"```text\nBEFORE a --> b\n     ```\n## no heading\nAFTER  a --> c\n```\n\n{TABLE}",
            (
                "**Before** (main at 2d742f7d, with a writeback Workspace)\n\n```\na --> b\n```\n\n"
                f"After the fix:\n\n```\na --> c\n```\n\n{TABLE}"
            ),
        ):
            with self.subTest(shown):
                self.assertEqual(self.problems(explained(shown)), [])
        self.assertEqual(self.problems(explained().replace("Before and after\n", "Before and after:\n")), [])

    def test_two_drawings_are_the_two_sides_whatever_labels_them(self):
        block = "```text\nx --> y\ny --> z\n```"
        for before, after in (
            ("**Before the fix**", "**After the fix**"),
            ("Before this change", "After this change"),
            ("#### Before the fix", "#### After the fix"),
            ("**Before** — main", "**After** — this change"),
            ("Before the fix.", "After the fix."),
            ("1. Before", "2. After"),
            ("_Before_", "_After_"),
            ("<summary>Before</summary>", "<summary>After</summary>"),
            ("**Before**\n\nAfter a full disk, every Commit is refused:", "**After**"),
            ("**Before**", "**After**\n\nBefore it publishes, the daemon now checks:"),
        ):
            with self.subTest(before):
                self.assertEqual(self.problems(explained(f"{before}\n\n{block}\n\n{after}\n\n{block}\n\n{TABLE}")), [])
                self.one(explained(f"{before}\n{after}\n\n{block}\n\n{TABLE}"), "the diagram under")
        captions = f"{block}\n\nBefore\n\n{block}\n\nAfter\n\n{TABLE}"
        self.assertEqual(self.problems(explained(captions)), [])

    def test_a_reason_does_not_replace_the_diagram(self):
        self.one(explained(f"No diagram: one message changed.\n\n{TABLE}"), "no diagram under")

    def test_a_drawing_of_one_side_is_not_enough(self):
        for side in ("BEFORE a --> b\n       b --> c", "a --> b\nb --> c", "AFTER  a --> c\n       b is gone"):
            with self.subTest(side):
                self.one(explained(f"```text\n{side}\n```\n\n{TABLE}"), "the diagram under")
        for prose in ("It fails before the retry and after it.", "Before the fix it hangs.\nAfter it, it does not."):
            with self.subTest(prose):
                self.one(explained(f"{prose}\n\n```text\na --> b\nb --> c\n```\n\n{TABLE}"), "the diagram under")

    def test_every_example_of_the_guides_passes(self):
        guides = triage.EVIDENCE.parent.parent / "guides"
        for name in ("diagrams.md", "perf-scenarios.md"):
            blocks, _ = evidence.fenced((guides / name).read_text().split("\n"))
            self.assertGreaterEqual(len(blocks), 6, name)
            for language, lines in blocks:
                drawing = "\n".join([f"```{language}", *lines, "```"])
                with self.subTest(name, title=lines[0]):
                    self.assertEqual(self.problems(explained(f"{drawing}\n\n{TABLE}")), [])

    def test_headings_in_a_fence_neither_start_nor_end_a_section(self):
        quoted = "```markdown\n## What goes wrong\n\n## Before and after\n```\n"
        self.assertEqual(len(self.problems(quoted)), 2)
        script = "```bash\n# build\n## test\n```\n\n"
        self.assertEqual(self.problems(explained(f"{script}{DIAGRAM}\n\n{TABLE}")), [])

    def test_the_template_as_shipped_fails_and_names_every_placeholder(self):
        template = (triage.EVIDENCE.parent.parent / "templates" / "pr-body.md").read_text()
        problems = self.problems(template)
        self.assertIn("placeholders", problems[-1])
        for placeholder in evidence.EXPLANATION_PLACEHOLDERS:
            with self.subTest(placeholder):
                self.assertIn(placeholder, problems[-1])

    def test_only_code_opened_from_the_day_on_is_asked(self):
        args = argparse.Namespace(repo=REPO, pr=5, issue=None)
        labels = mock.patch.object(evidence, "repo_labels", return_value=EXISTING)
        for opened, path, asked in (
            ("2026-12-31T23:59:59Z", "a.rs", False),
            ("2027-01-01T00:00:00Z", "a.rs", True),
            ("2027-01-01T00:00:00Z", "README.md", False),
        ):
            pull = json.dumps({"body": "Closes #4\n\nProposed labels: P2, fix\n", "created_at": opened})
            gh = mock.patch.object(evidence, "gh", return_value=pull)
            changes = mock.patch.object(evidence, "pr_changes", return_value=(HEAD, "msg", {path: "1"}))
            with self.subTest(opened, path=path), gh, labels, changes:
                found = [p for p in evidence.judge(args)[2] if "What goes wrong" in p]
                self.assertEqual(bool(found), asked)


class FinalCheckTests(unittest.TestCase):
    """Which `workspace exec` calls count as the final checks (#1289)."""

    TAG, CHECK = "gh:layerfs:7", "gh:layerfs:7:check"

    def lines(self, merge_outcome):
        mount = {"call": "workspace.mount", "workspace": "box:task", "argv": ["workspace", "mount", "s/p", "task"]}
        edit = {"call": "file.edit", "commit": "c1", "argv": ["file", "edit", "s/p", "task", "/a"]}
        check = {"call": "workspace.exec", "workspace": "box:task", "exit_code": 0, "logged_at": "t3"}
        check["tag"] = self.CHECK
        merge = {
            "call": "branch.merge",
            "outcome": merge_outcome,
            "commit": "c1" if merge_outcome == "unchanged" else "c2",
            "argv": ["branch", "merge", "s/p", "task", "main", "--message", "<9 bytes>"],
            "logged_at": "t4",
        }
        edit["logged_at"] = "t1"
        return [dict(edit, tag=self.TAG), dict(mount, tag=self.TAG), check, dict(merge, tag=self.TAG)]

    def test_an_unchanged_merge_keeps_the_checks_before_it(self):
        last, runs = evidence.final_checks(self.lines("unchanged"), "s/p", "task", self.CHECK)
        self.assertEqual(last["logged_at"], "t1")
        self.assertEqual([run["at"] for run in runs], ["t3"])

    def test_missing_exit_is_unknown_even_on_a_successful_call(self):
        edit, mount, check, _ = self.lines("unchanged")
        lines = [edit, mount, dict(check, outcome="ok", exit_code=None)]
        _, runs = evidence.final_checks(lines, "s/p", "task", self.CHECK)
        self.assertEqual(evidence.ran(runs), [])
        self.assertEqual(runs[0]["outcome"], "unknown")

    def test_a_merge_that_moved_the_branch_needs_new_checks(self):
        last, runs = evidence.final_checks(self.lines("merged"), "s/p", "task", self.CHECK)
        self.assertEqual(last["logged_at"], "t4")
        self.assertEqual(runs, [])

    def test_one_stream_keeps_same_second_order_and_only_this_issues_calls(self):
        edit, mount, check, _ = self.lines("unchanged")
        edit["logged_at"] = check["logged_at"] = "2027-01-01T00:00:00Z"
        ordinary = dict(check, tag=self.TAG, exit_code=2)
        failed = dict(check, exit_code=1)
        unrelated = [dict(check, tag=tag) for tag in ("gh:layerfs:70", "gh:layerfs:8:check", self.CHECK + ":later")]
        first = {"items": [failed, *unrelated, ordinary, dict(edit, tag=self.CHECK)], "next_cursor": "c2", "skipped": 1}
        second = {"items": [mount, edit, check, mount], "skipped": 2}
        with mock.patch.object(evidence, "layerfs", side_effect=[{"items": [edit]}, first, second]) as call:
            lines, history, skipped = evidence.call_log("me", self.TAG, pr=True)
        self.assertEqual(history, lines)
        words = ("me", "home", "log", "--since", "1798761600000", "--detail", "--limit", "1000")
        self.assertEqual(call.call_args_list[1:], [mock.call(*words), mock.call(*words, "--cursor", "c2")])
        self.assertEqual((lines, skipped), ([mount, check, edit, mount, ordinary, failed], 3))
        _, runs = evidence.final_checks(lines, "s/p", "task", self.CHECK)
        self.assertEqual([run["exit_code"] for run in runs], [1])
        self.assertEqual(evidence.notes_on({"kind": "pr", "final_checks": runs}), ["final check 1 on box:task ended 1"])

    def test_issue_keeps_reproduction_failures(self):
        edit, _, check, _ = self.lines("unchanged")
        failed = dict(check, exit_code=1)
        with mock.patch.object(evidence, "layerfs", return_value={"items": [failed, edit]}):
            lines, _, _ = evidence.call_log("me", self.TAG)
        self.assertEqual([x["exit_code"] for x in evidence.failures(lines)], [1])

    def test_an_untagged_remount_invalidates_a_handle_without_ids(self):
        edit, mount, check, _ = self.lines("unchanged")
        edit["logged_at"] = "2027-01-01T00:00:00Z"
        items = [check, dict(mount, tag=None), mount, edit]
        with mock.patch.object(evidence, "layerfs", side_effect=[{"items": [edit]}, {"items": items}]):
            lines, history, _ = evidence.call_log("me", self.TAG, pr=True)
        self.assertEqual(lines, [edit, mount, check])
        self.assertEqual(evidence.final_checks(history, "s/p", "task", self.CHECK), (edit, []))

    def test_a_mounted_branch_needs_sync_after_a_file_edit(self):
        edit, mount, check, _ = self.lines("unchanged")
        sync = {"call": "workspace.commit", "workspace": "box:task", "commit": "c1", "outcome": "unchanged"}
        sync.update(logged_at="2027-01-01T00:00:02Z", duration_ms=1000)
        overlap = dict(check, logged_at="2027-01-01T00:00:01Z")
        ambiguous = dict(check, logged_at="2027-01-01T00:00:04Z")
        lines = [mount, edit, check, sync, overlap, ambiguous, dict(check, logged_at="2027-01-01T00:00:05Z")]
        last, runs = evidence.final_checks(lines, "s/p", "task", self.CHECK)
        self.assertEqual(last, edit)
        self.assertEqual([run["at"] for run in runs], ["2027-01-01T00:00:05Z"])

    def test_unmount_and_handle_reuse_end_the_old_mount(self):
        edit, mount, check, _ = self.lines("unchanged")
        unmount = {"call": "workspace.unmount", "workspace": "box:task", "tag": self.TAG}
        other = dict(mount, argv=["workspace", "mount", "s/p", "other"])
        lines = [
            edit,
            mount,
            dict(unmount, error="Busy"),
            check,
            unmount,
            dict(check, logged_at="unmounted"),
            other,
            dict(check, logged_at="other"),
            dict(mount, workspace_id="new"),
            dict(check, logged_at="old", workspace_id="old"),
            dict(check, logged_at="new", workspace_id="new"),
        ]
        _, runs = evidence.final_checks(lines, "s/p", "task", self.CHECK)
        self.assertEqual([run["at"] for run in runs], ["t3", "new"])


class PlanTests(unittest.TestCase):
    def plan(self, made, comments=(), labeller=None, owners=("owner",)):
        return triage.plan(REPO, 7, made, EXISTING, list(comments), labeller, set(owners))

    def test_p0_added_by_someone_else_is_removed(self):
        body = "Cannot run LayerFS\n\n```\nx\n```\nProposed labels: P1, fix\n"
        steps = self.plan(item(body, ["P0", "fix"]), labeller="maintainer")
        self.assertIn("P0", steps["remove"])
        self.assertIn("P1", steps["add"])
        self.assertIn("only the owner sets it", steps["comment"])
        kept = self.plan(item(body, ["P0", "fix"]), labeller="owner")
        self.assertNotIn("P0", kept["remove"])
        self.assertEqual(kept["add"], ["cannot-run"])
        self.assertIsNone(kept["comment"])

    def test_failing_issue_gets_label_type_and_one_comment_edited_in_place(self):
        body = "### Summary\n\nbroken\n\nProposed labels: P2, fix\n"
        steps = self.plan(item(body))
        self.assertEqual(steps["add"], ["P2", "fix", "needs-evidence"])
        self.assertTrue(steps["comment"].startswith(triage.MARKER))
        self.assertIsNone(steps["comment_id"])
        again = self.plan(item(body, steps["add"]), comments=[{"id": 9, "body": steps["comment"]}])
        self.assertEqual((again["add"], again["remove"], again["comment"]), ([], [], None))

    def test_passing_issue_clears_triage_labels_and_says_so(self):
        body = issue_block("gh:layerfs:7") + "\nProposed labels: P2, fix\n"
        old = {"id": 9, "body": triage.MARKER + "\n\nold problems"}
        steps = self.plan(item(body, ["needs-evidence", "P2", "fix"]), comments=[old])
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
        body = "Cannot run LayerFS\n\n```\nx\n```\nProposed labels: P2, fix, api/sdk, postgresql\n"
        self.assertEqual(self.plan(item(body))["add"], ["P2", "api/sdk", "cannot-run", "fix"])
        corrected = self.plan(item(body, ["P1", "setting", "engine/commit", "cannot-run"]))
        self.assertEqual((corrected["add"], corrected["remove"]), ([], []))

    def test_proposed_p0_is_applied_to_a_pr_but_never_an_issue(self):
        body = "Cannot run LayerFS\n\n```\nx\n```\nProposed labels: P0, fix\n"
        self.assertEqual(self.plan(item(body))["add"], ["cannot-run", "fix"])
        self.assertTrue(triage.from_proposal("Proposed labels: P0, fix\n", EXISTING, set(), True) >= {"P0"})

    def test_unknown_proposed_names_are_skipped_and_reported(self):
        body = "Cannot run LayerFS\n\n```\nx\n```\nProposed labels: fix, api, build\n"
        steps = self.plan(item(body))
        self.assertEqual(steps["add"], ["cannot-run", "fix", "needs-evidence"])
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


def pr_block(runs):
    """A real pull request block made by evidence.block, and its trailers."""
    made, _ = evidence.read_block(issue_block("gh:layerfs:7"))
    del made["failures"]
    made["summary"]["commits_made"] = 1
    work = {"project": "s/p", "branch": "task", "head": "c1"}
    made.update(kind="pr", work=work, last_change_at="t1", final_checks=runs, files={"a.py": "1"})
    return evidence.block(made), evidence.trailers(made)


def raw_block(made):
    """A block around this evidence.json with its own sha256, as anyone could write one."""
    return (
        f"<!-- layerfs-evidence v1 sha256={evidence.digest(made)} -->\n## LayerFS evidence\n\n<details>\n\n"
        f"```json\n{evidence.canonical(made)}\n```\n</details>\n<!-- layerfs-evidence end -->\n"
    )


# git hash-object of each file's bytes, or of each symlink's target
BLOBS = {
    "x\n": "587be6b4c3f93f93c489c0111bba5596147a26cb",
    "y\n": "975fbec8256d3e8a3797e7a3611380f27c49f4ac",
    "kept": "1cff52e8f9895f9fc09c3ba990196819913e9c83",
    "README": "100b93820ade4c16225673b4ca62bb3ade63c313",
}


class ChangedFileTests(unittest.TestCase):
    """Folders are left out by their `commit diff --detail` type, not by the disk (#1639)."""

    ROWS = (
        {"path": "/foo", "change": "removed", "type": "dir", "content": False},
        {"path": "/foo/a.txt", "change": "removed", "type": "file", "content": False},
        {"path": "/empty", "change": "added", "type": "dir", "content": False},
        {"path": "/kept", "change": "modified", "type": "dir", "content": False},
        {"path": "/README", "change": "modified", "type": "dir", "content": True},
        {"path": "/README/inner.txt", "change": "added", "type": "file", "content": False},
        # a folder that became a file: the file is hashed, what was under the folder is removed
        {"path": "/lib", "change": "modified", "type": "file", "content": True},
        {"path": "/lib/old.txt", "change": "removed", "type": "file", "content": False},
        # a folder that became a symlink to `kept`, which holds a file and a folder of the removed names
        {"path": "/alias", "change": "modified", "type": "symlink", "content": True},
        {"path": "/alias/inner.txt", "change": "removed", "type": "file", "content": False},
        {"path": "/alias/sub", "change": "removed", "type": "file", "content": False},
        {"path": "/link", "change": "added", "type": "symlink", "content": False},
    )

    def files(self, rows):
        with tempfile.TemporaryDirectory() as folder:
            tree = Path(folder)
            for name in ("empty", "kept", "kept/sub", "README"):
                (tree / name).mkdir()
            (tree / "README" / "inner.txt").write_text("x\n")
            (tree / "kept" / "inner.txt").write_text("x\n")
            (tree / "lib").write_text("y\n")
            (tree / "alias").symlink_to("kept")
            (tree / "link").symlink_to("README")
            with mock.patch.object(evidence, "pages", return_value=(rows, 0)) as pages:
                files = evidence.changed_files("me", "s/p", "task", "main", tree)
        return files, pages.call_args.args

    def test_a_removed_folder_is_no_removed_file(self):
        files, words = self.files(self.ROWS)
        self.assertIn("--detail", words)
        # an added or mode-changed folder is left out; a file that became a folder is that file removed;
        # a removed name is never read through the symlink that took the place of a folder above it
        want = {
            "README": None,
            "README/inner.txt": BLOBS["x\n"],
            "alias": BLOBS["kept"],
            "alias/inner.txt": None,
            "alias/sub": None,
            "foo/a.txt": None,
            "lib": BLOBS["y\n"],
            "lib/old.txt": None,
            "link": BLOBS["README"],
        }
        self.assertEqual(files, want)

    def test_every_page_is_read_with_detail(self):
        first = {"items": [self.ROWS[1]], "next_cursor": "c2"}
        second = {"items": [self.ROWS[7]], "next_cursor": None}
        with mock.patch.object(evidence, "layerfs", side_effect=[first, second]) as call:
            files = evidence.changed_files("me", "s/p", "task", "main", Path("."))
        self.assertEqual(files, {"foo/a.txt": None, "lib/old.txt": None})
        words = [made.args for made in call.call_args_list]
        self.assertTrue(all("--detail" in said for said in words), words)
        self.assertEqual(words[1][-2:], ("--cursor", "c2"))

    def test_a_row_without_its_type_is_refused(self):
        with self.assertRaises(evidence.Refused):
            self.files([{"path": "/foo", "change": "removed"}])


class RefusedFinalCheckTests(unittest.TestCase):
    """A refused `workspace exec` ran nothing, so it is no final check (#1639)."""

    def problems(self, runs):
        body, message = pr_block(runs)
        return evidence.check_evidence("Closes #7\n\n" + body, message, {"a.py": "1"})

    def test_check_needs_a_final_check_that_exited(self):
        refused = {"workspace": "box:task", "exit_code": None, "outcome": "Busy", "duration_ms": 1, "at": "t2"}
        exited = dict(refused, exit_code=0, outcome="ok")
        self.assertEqual(self.problems([refused]), ["no final checks ran after the last change"])
        self.assertEqual(self.problems([refused, exited]), [])

    def test_a_bool_is_no_exit_code_and_a_failed_check_still_ran(self):
        ran = {"workspace": "box:task", "outcome": "ok", "duration_ms": 1, "at": "t2"}
        self.assertEqual(self.problems([dict(ran, exit_code=True)]), ["no final checks ran after the last change"])
        self.assertEqual(self.problems([dict(ran, exit_code=1)]), [])
        body, _ = pr_block([dict(ran, exit_code=None, outcome="Busy"), dict(ran, exit_code=1)])
        notes = evidence.notes_on(evidence.read_block(body)[0])
        self.assertEqual(notes, ["final check 1 on box:task ended Busy", "final check 2 on box:task ended 1"])

    def test_make_refuses_when_every_exec_was_refused(self):
        self.assert_make_refused({"error": "Busy"}, "c1", "ran to an exit code")

    def test_make_refuses_an_ordinary_exec_or_a_missing_result(self):
        self.assert_make_refused({"tag": "gh:layerfs:7", "exit_code": 0}, "c1", "ran to an exit code")
        self.assert_make_refused({}, "c1", "ran to an exit code")

    def test_make_refuses_a_branch_that_moved_without_a_tagged_write(self):
        self.assert_make_refused({"exit_code": 0}, "c2", "last tagged change c1 differs from Branch head c2")

    def assert_make_refused(self, result, head, reason):
        mount = {"call": "workspace.mount", "workspace": "box:task", "argv": ["workspace", "mount", "s/p", "task"]}
        edit = {"call": "file.edit", "commit": "c1", "argv": ["file", "edit", "s/p", "task", "/a"], "logged_at": "t1"}
        run = {"call": "workspace.exec", "workspace": "box:task", "tag": "gh:layerfs:7:check", "logged_at": "t2"}
        mount["tag"] = edit["tag"] = "gh:layerfs:7"
        run.update(result)
        with tempfile.TemporaryDirectory() as out:
            args = argparse.Namespace(
                tag="gh:layerfs:7", caller="me", kind="pr", project="s/p", branch="task", tree=".", base="main", out=out
            )
            with (
                mock.patch.object(evidence, "call_log", return_value=([edit, mount, run], [edit, mount, run], 0)),
                mock.patch.object(evidence, "environment", return_value={}),
                mock.patch.object(evidence, "layerfs", return_value={"commit": head}),
                mock.patch.object(evidence, "changed_files", return_value={"a.py": "1"}) as changed,
                self.assertRaisesRegex(evidence.Refused, reason),
            ):
                evidence.make(args)
        changed.assert_not_called()


class MisshapenBlockTests(unittest.TestCase):
    """A block whose evidence.json lacks a field is a problem, never a crash of triage (#1639)."""

    def test_missing_or_misshapen_fields_are_problems(self):
        made, _ = evidence.read_block(issue_block("gh:layerfs:7"))
        no_time = json.loads(json.dumps(made))
        del no_time["summary"]["time"]
        broken = {
            "no summary": {key: value for key, value in made.items() if key != "summary"},
            "a pr without its work": dict(made, kind="pr"),
            "no summary time": no_time,
            "not an object": [made],
            "a kind that is a list": dict(made, kind=[]),
            "a kind that is an object": dict(made, kind={}),
        }
        for name, shape in broken.items():
            body = raw_block(shape) + "\nProposed labels: P2, fix\n"
            with self.subTest(name):
                route, _, problems = evidence.judge_issue(body, REPO, 7, EXISTING)
                self.assertIsNone(route)
                self.assertTrue(any(problem.startswith("evidence.json ") for problem in problems), problems)
                self.assertTrue(evidence.check_evidence("Closes #7\n\n" + body, "", {"a.py": "1"}))
                self.assertIn("needs-evidence", triage.plan(REPO, 7, item(body), EXISTING, [], None, set())["add"])


class MalformedBlockTests(unittest.TestCase):
    """Malformed evidence blocks are reported as problems, never uncaught exceptions (#1654)."""

    @staticmethod
    def wrap_raw(raw, version="1", sha="0" * 64):
        return (
            f"<!-- layerfs-evidence v{version} sha256={sha} -->\n```json\n{raw}\n```\n<!-- layerfs-evidence end -->\n"
        )

    def assert_damaged_issue(self, body, expected_prefix="evidence.json "):
        full = body + "\nProposed labels: P2, fix\n"
        got, problems = evidence.read_block(full)
        self.assertIsNone(got)
        self.assertTrue(any(p.startswith(expected_prefix) for p in problems), problems)
        for problem in problems:
            problem.encode("utf-8")
        route, _, issue_problems = evidence.judge_issue(full, REPO, 7, EXISTING)
        self.assertIsNone(route)
        self.assertTrue(any(p.startswith(expected_prefix) for p in issue_problems), issue_problems)
        self.assertTrue(evidence.check_evidence("Closes #7\n\n" + full, "", {"a.py": "1"}))
        self.assertIn("needs-evidence", triage.plan(REPO, 7, item(full), EXISTING, [], None, set())["add"])
        return problems

    def test_lone_surrogate_in_evidence_json_is_reported(self):
        self.assert_damaged_issue(self.wrap_raw('{"work":{"branch":"bad\\ud800branch"}}'))
        made, _ = evidence.read_block(issue_block("gh:layerfs:7"))
        raw = evidence.canonical(made).replace("file read", "file\\ud800read")
        self.assert_damaged_issue(self.wrap_raw(raw))
        made["environment"]["host"]["release"] = "bad\ud800"
        shape = evidence.shape_problems(made)
        self.assertTrue(any("UnicodeEncodeError" in p for p in shape), shape)

    def test_oversized_marker_version_and_json_integer_are_reported(self):
        problems = self.assert_damaged_issue(self.wrap_raw("{}", version="9" * 5000), expected_prefix="format ")
        self.assertTrue(all(len(problem) < 200 for problem in problems), problems)
        valid = issue_block("gh:layerfs:7")
        huge_ver = valid.replace("<!-- layerfs-evidence v1 ", f"<!-- layerfs-evidence v{'9' * 5000} ", 1)
        _, ver_problems = evidence.read_block(huge_ver)
        self.assertTrue(any(p.startswith("format ") and len(p) < 200 for p in ver_problems), ver_problems)
        self.assertIn(
            "needs-evidence",
            triage.plan(REPO, 7, item(huge_ver + "\nProposed labels: P2, fix\n"), EXISTING, [], None, set())["add"],
        )
        self.assert_damaged_issue(self.wrap_raw('{"x":' + "9" * 5000 + "}"))

    def test_non_integer_or_non_canonical_format_is_rejected(self):
        made, _ = evidence.read_block(issue_block("gh:layerfs:7"))
        _, problems = evidence.read_block(raw_block(dict(made, format=True)))
        self.assertTrue(any("format" in p for p in problems), problems)
        leading_zero = issue_block("gh:layerfs:7").replace("<!-- layerfs-evidence v1 ", "<!-- layerfs-evidence v01 ", 1)
        _, zero_problems = evidence.read_block(leading_zero)
        self.assertIn("format 01 is not 1", zero_problems)

    def test_huge_integers_that_overflow_rendering_are_reported(self):
        base, _ = evidence.read_block(issue_block("gh:layerfs:7"))
        bad_failure = {
            "at": "2026-12-27T00:00:00Z",
            "call": "workspace.exec",
            "outcome": "failed",
            "exit_code": 1,
            "duration_ms": 10**400,
        }
        for name, mutate in (
            ("failure duration_ms", lambda o: o["failures"].append(dict(bad_failure))),
            (
                "sandbox memory_bytes (gib)",
                lambda o: o["environment"]["sandboxes"].append(
                    {"name": "box", "machine": "linux-host", "memory_bytes": 10**400}
                ),
            ),
            ("summary last_ms (span)", lambda o: o["summary"].__setitem__("last_ms", 10**400)),
            ("summary time exec_ms", lambda o: o["summary"]["time"].__setitem__("exec_ms", 10**400)),
            (
                "summary speed p50_ms",
                lambda o: o["summary"]["speed"].__setitem__(
                    "branch", {"calls": 1, "p50_ms": 10**400, "p90_ms": 0, "p99_ms": 0}
                ),
            ),
            (
                "summary refused mixed huge int and float",
                lambda o: o["summary"].__setitem__("refused", {"Busy": 10**400, "Other": 1.0}),
            ),
        ):
            shape = json.loads(json.dumps(base))
            mutate(shape)
            with self.subTest(name):
                problems = self.assert_damaged_issue(raw_block(shape))
                self.assertTrue(any("OverflowError" in p for p in problems), problems)

    def test_deeply_nested_json_recursion_error_is_reported(self):
        self.assert_damaged_issue(self.wrap_raw("[" * 10000 + "0" + "]" * 10000))
        if sys.version_info >= (3, 14):
            made, _ = evidence.read_block(issue_block("gh:layerfs:7"))
            raw = evidence.canonical(made).replace('"2.0.0"', "[" * 5000 + "0" + "]" * 5000, 1)
            body = self.wrap_raw(raw)
            outcome = {}

            def run():
                try:
                    outcome["problems"] = self.assert_damaged_issue(body)
                except (AssertionError, RecursionError) as error:
                    outcome["error"] = error

            previous = threading.stack_size(1024 * 1024)
            try:
                worker = threading.Thread(target=run)
                worker.start()
                worker.join()
            finally:
                threading.stack_size(previous)
            if "error" in outcome:
                raise outcome["error"]
            self.assertIn("problems", outcome)
            self.assertTrue(any("RecursionError" in p for p in outcome["problems"]), outcome["problems"])
        valid = issue_block("gh:layerfs:7")
        for fn in ("render", "digest"):
            with self.subTest(fn), mock.patch.object(evidence, fn, side_effect=RecursionError("depth")):
                problems = self.assert_damaged_issue(valid)
                self.assertTrue(any("RecursionError" in p for p in problems), problems)

    def test_malformed_pr_block_fails_check_cli_and_triage_without_crashing(self):
        made, _ = evidence.read_block(pr_block([])[0])
        made["final_checks"] = [
            {"workspace": "box:task", "exit_code": 0, "outcome": "ok", "duration_ms": 10**400, "at": "t2"}
        ]
        body = "Closes #7\n\n" + raw_block(made) + "\nProposed labels: P2, fix\n"
        out = io.StringIO()
        args = argparse.Namespace(repo=REPO, pr=5, issue=None)
        with (
            mock.patch.object(evidence, "gh", return_value=json.dumps({"body": body})),
            mock.patch.object(evidence, "repo_labels", return_value=EXISTING),
            mock.patch.object(evidence, "pr_changes", return_value=(HEAD, "msg", {"a.py": "1"})),
            contextlib.redirect_stdout(out),
        ):
            self.assertEqual(evidence.check(args), 1)
            steps = triage.plan(REPO, 5, item(body, pr=True), EXISTING, [], None, set())
        self.assertIn("FAIL evidence.json cannot be rendered: OverflowError", out.getvalue())
        self.assertIn("needs-evidence", steps["add"])


if __name__ == "__main__":
    unittest.main()
