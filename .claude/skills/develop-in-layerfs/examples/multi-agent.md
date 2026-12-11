# Example: several agents on one project

A lead splits a task into pieces (modules, services, tests); each piece is a
subagent working at the same time on its own Branch. Add `--caller` to
every call.

## Who owns what

| Who | Branch | `--caller` | Owns |
| --- | --- | --- | --- |
| lead | `<task>` | `<caller>` | the instructions, the merges, the delivery |
| piece A | `<task>-a`, forked from `<task>` | `<caller>_agent_a` | the files its instructions list |
| piece B | `<task>-b`, forked from `<task>` | `<caller>_agent_b` | the files its instructions list |

## The lead's instructions to each piece

- the path of this skill (`skills/develop-in-layerfs/SKILL.md`), to read
  first;
- the goal, and what "done" means;
- the files it owns, and the files not to touch;
- its Branch and how to fork it:
  `layerfs branch fork --caller <caller>_agent_a <project> <task>-a <task> --at <commit>`;
- its `--caller`;
- the Sandbox, and its own mount names (`<task>-a`), distinct from every
  other piece's;
- the checks to run;
- the report: its head Commit, the checks' results, anything changed beyond
  its files, anything it could not do.

## Steps

1. **Lead:** fork `<task>` and merge newer `main` into it. Write the shared
   skeleton (router, schema, layout, helpers) on `<task>` before launching
   any piece: without it, pieces race to write it or draft their own. Note
   the head Commit and write each piece's instructions with it.
2. **Piece:** fork its Branch at that Commit; edit only its files with
   `file` calls; build and test in the Sandbox under its own mount names;
   end with nothing mounted; report its head.
3. **Lead:** merge each piece into `<task>`, one at a time:
   `layerfs branch merge <project> <task> <task>-a`. On `Conflict`,
   [resolve it](../references/work.md#resolve-a-conflict) on `<task>`, or
   send it back to the piece that owns the file.
4. **Lead:** build and run the tests the change touches on `<task>`, then
   [deliver](../references/deliver.md).

Piece Branches stay as the record, like task Branches.

## Check

- `commit list <project> <task>` shows each piece's Commits under its own
  caller, and one merge Commit per piece.

## Pitfalls

- **Two agents on one Branch:** a broken file stops both, and an unguarded
  write replaces the other's work. Pieces meet only through merges; a lead
  who shares a Branch anyway follows rules 3 and 9
  ([SKILL.md](../SKILL.md#rules)).
- **Two builds into one build Branch:** give each piece its own, or take
  turns.
- **A piece cannot see another's uncommitted work.** The other commits and
  reports its head first.
