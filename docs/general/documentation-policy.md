# LayerFS documentation policy

> **Status:** Current documentation policy.

## Documentation classes

- `docs/README.md` is the documentation entry point.
- `docs/versioned/<release>/` is the immutable user and operator manual for a
  release.
- `docs/roadmap/` was removed from `main` by #398 (2026-10-22); its plans,
  checklists, proposals and dated checkpoints are archived at commit
  `792715f00a` (see [the docs entry point](../README.md#removed-roadmap-and-raw-evidence)).
  Do not commit raw run output (`.json`, `.jsonl`, logs, databases) as
  documentation; keep the `.md` record and link to retained evidence.
- `core/docs/` was removed by #671; its records stay at commit `af2ad92bce`.
  New issue, fix and decision records go in the GitHub issue or pull request,
  not in the tree. One exception, by owner decision (2026-11-14): the
  garbage-collection design for layerfs-project#41 lives at
  `core/docs/issues/project-41/LayerFS-GC-spec.md` until the feature lands
  and its architecture pages replace it.
- `docs/architecture/<layer>/` is the maintained design reference for the
  current source, one folder per topic of `core`, `engine`, `control` and
  `api`, with cross-layer flows under `docs/architecture/flows/`. A change that
  alters a component's boundary, format, algorithm or named limit updates its
  page in the same commit.
- `docs/general/` contains maintained project practices and concepts.
- `docs/lesson/<category>/` contains lessons: one short rule per file, learned
  in merged work or a measured finding (open ones marked open) and indexed by
  category and symptom in
  [the lesson index](../lesson/README.md). Lessons are informative, never
  override AGENTS.md or a policy, and are not product contracts.
- `docs/recursive_development/` is a skill (`SKILL.md` and `references/`) for
  developing projects inside LayerFS, LayerFS itself included: layouts per
  language, the workflow and measured costs. Informative, not a product
  contract.
- `docs/plugins/` contains the plugin listing guide, its template and checker;
  the listings themselves are `plugins/<plugin-id>/` at the repository root.
- `docs/research/` contains informative studies and historical design material.
- `docs/release-notes/<release>/` contains release evidence and announcements.
- benchmark and research directories contain supporting evidence or design
  exploration, not released product contracts.

## Status banners

Every maintained document begins with an explicit status banner. Use one of:

```text
Status: Released for LayerFS <release>.
Status: Release candidate for LayerFS <release>.
Status: Current planning checklist; no release candidate exists.
Status: Dated planning checkpoint; not release evidence or a product contract.
Status: Current general guide.
Status: Current architecture guide for LayerFS <release>; maintained with the source.
Status: Outline; planned architecture page, not yet written. Not a product contract.
Status: Proposal; target LayerFS <release>; not a released contract.
Status: Research; informative and not a product contract.
Status: Lesson; distilled from merged work, informative and not a product contract.
Status: Archived; retained for historical evidence only.
```

The banner must make authority clear without requiring repository history.

## Writing rules

- Describe the current product positively and directly.
- Put release-specific commands, APIs, schemas, and limitations in the
  versioned manual.
- Keep examples executable and use public SDK or CLI entry points.
- Use typed entity names exactly as the source defines them.
- Link benchmark summaries to raw evidence rather than copying unattested
  numbers into several files.
- Use repository-relative links and verify them before review.
- Avoid treating an experiment, handoff prompt, or planning target as a
  released capability.

## Review checklist

For every documentation update, verify:

1. all local links resolve;
2. command grammar matches the CLI parser;
3. Rust examples match public reexports and method signatures;
4. schema counts and runtime settings match the Store source;
5. limitations do not imply unsupported guarantees;
6. the document has exactly one clear status.
