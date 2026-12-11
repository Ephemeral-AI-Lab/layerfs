# Example: several agents on one project

A lead splits a task into pieces (modules, services, tests); each piece is a
subagent working at the same time on its own Branch. Add `--caller` to
every call.

**Contents:** [Who owns what](#who-owns-what) · [Instructions](#the-leads-instructions-to-each-piece) · [Steps](#steps) · [Watch the pieces](#watch-the-pieces) · [Change a contract](#change-a-contract) · [Check](#check) · [Pitfalls](#pitfalls)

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
- the Sandbox, its own mount names (`<task>-a`) and its own build Branch,
  distinct from every other piece's;
- its own files in the Sandbox's shared `$HOME`: the log
  `$HOME/<task>-a.log`, everything else under `$HOME/<task>-a/`, removed
  when it is done ([work](../references/work.md#run-commands));
- how to wait: in a bounded loop with a deadline, then report
  ([work](../references/work.md#run-commands));
- the checks to run, as a [gate](../references/work.md#a-gate) with the
  freshness step first;
- the report: its head Commit, the gate's output with its counts, anything
  changed beyond its files, anything it could not do.

## Steps

1. **Lead:** fork `<task>` and merge newer `main` into it. Write the shared
   skeleton (router, schema, layout, helpers) on `<task>` before launching
   any piece: without it, pieces race to write it or draft their own. Note
   the head Commit and write each piece's instructions with it.
2. **Piece:** fork its Branch at that Commit; edit only its files with
   `file` calls; build and test in the Sandbox under its own mount names;
   end with nothing mounted; report its head.
3. **Lead, while the pieces run:** [watch them](#watch-the-pieces), and
   send each [contract change](#change-a-contract) to every piece as it
   lands.
4. **Lead:** merge each piece into `<task>`, one at a time:
   `layerfs branch merge --caller <caller> <project> <task> <task>-a`. On
   `Conflict`, [resolve it](../references/work.md#resolve-a-conflict) on
   `<task>`, or send it back to the piece that owns the file.
5. **Lead:** build `<task>` with the freshness step (the merges changed
   files), run the [gate](../references/work.md#a-gate), read its counts,
   then [deliver](../references/deliver.md) with them in the message.

Piece Branches stay as the record, like task Branches.

## Watch the pieces

A piece can stop moving without a word: one once made no call for 50
minutes in a stalled turn; another sat idle 21 minutes on a watcher that
never fired. From time to time (every 10 minutes or so), read each piece's
last call:

```bash
layerfs home log --caller <caller> --by <caller>_agent_a --limit 1    # LOGGED AT: piece A's last call
layerfs home log --caller <caller> --by <caller>_agent_ --limit 50    # every piece's calls, newest first
```

- A call is logged when it ends: a build in one `workspace exec` shows only
  when it finishes. `sandbox get <sandbox> --with stats` answers
  `usage_reason: no_command` for each Workspace with nothing running.
- **A piece is stuck** when its last call is older than the longest step
  its instructions expect and none of its Workspaces runs a command.
- **Restart it:** stop it in your harness. Its Workspaces
  (`workspace list --by <caller>_agent_a`) are then the lead's
  ([safety](../SKILL.md#safety)): `workspace cancel`, then unmount
  `--discard`; uncommitted work in them is lost. Start a new piece with the
  same instructions, a new caller (`<caller>_agent_a2`) and the note to
  [resume](../references/work.md#resume-a-task) `<task>-a`: its Commits
  are kept.

## Change a contract

A contract is what pieces build against: a trait, a schema, an API, a
shared type. Only the lead changes it, on `<task>`. A lead once added a
required trait method without telling the pieces.

1. Change it on `<task>` with `file` calls; note the new head.
2. **In the same step, tell every piece:** what changed, at which Commit,
   and who must act. For example: every piece implementing the store trait
   adds `flush`; merge `<task>` into your Branch
   (`layerfs branch merge --caller <caller>_agent_a <project> <task>-a <task>`).
   Pieces it does not touch hear that too, and do nothing.
3. Each piece that must act merges, mounts again with the freshness step
   (as after [newer `main`](../references/work.md#take-newer-main)), adapts,
   and reports its new head.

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
