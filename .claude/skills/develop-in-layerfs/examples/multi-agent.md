# Tricky: several agents on one project

> **Status:** Current general guide.

## When

A task splits into pieces — modules, crates, services, tests — and more than
one agent works at the same time. One writer per Branch and a brief per piece
keep the work mergeable.

## Setup

| Piece | Branch | Caller | Owns |
| --- | --- | --- | --- |
| lead | `<task>` | `<agent>_<session>` | the briefs, the merges, the delivery |
| piece A | `<task>-a`, forked from `<task>` | `<lead>_agent_a` | the files listed in its brief |
| piece B | `<task>-b`, forked from `<task>` | `<lead>_agent_b` | the files listed in its brief |

A brief says: the goal, the files owned (and the files not to touch), the
Branch, the caller name, the checks to run and the shape of the report
([template](../assets/BRIEF.md)).

## Steps

1. **Lead:** fork `<task>` from `main`; if `main` moved, merge it in first;
   write one brief per piece.
2. **Piece:** fork its Branch from `<task>`; set its caller on every call;
   edit only its files; commit each change; run its checks; report its head
   Commit.
3. **Lead:** merge each piece into `<task>`, one at a time
   (`layerfs branch merge <project> <task> <piece>`); resolve conflicts with
   `file` calls on `<task>`; build and test once.
4. **Lead:** deliver `<task>` ([init and export](../references/init-export.md#deliver-to-main)).

## Check

- `commit list` shows each piece's Commits under its own caller.
- `branch get <project> <task>` shows the merge heads in the order they were
  merged.
- The task Branch's tree passed the full check after the last merge.

## Pitfalls

- **Two agents writing one Branch.** The second Commit can overwrite the
  first agent's head; a merge is the only way pieces meet.
- **Two agents building on one output Branch.** A build tree is not
  mergeable while it is being written: give each its own, or take turns.
- **A piece reading another piece's uncommitted work.** It cannot: a mount
  sees only Commits. The other piece commits and reports its head.
- **Pieces forked from a moving task Branch.** Fork from the head the lead
  names; if the task moved, the lead merges `main` and says so.
