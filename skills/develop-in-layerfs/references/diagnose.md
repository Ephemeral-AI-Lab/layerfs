# Diagnose

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. Doctors first,
> then the refusal's own fix, then a known failure. Every call is one
> attempt; nothing retries.

## Doctors first

| Doctor | Checks |
| --- | --- |
| `layerfs home doctor [--full]` | the home, its machines, Stores and buckets; `--full` every level below |
| `layerfs machine doctor <machine>` | a machine's worker, images and run folders |
| `layerfs store doctor <store> [--machine M]` | a Store, its projects and their records |
| `layerfs sandbox doctor <sandbox> [--full]` | a Sandbox and its daemons; `--full` their Workspaces |
| `layerfs project doctor <project>` | a project's record, its Store's list and its manifest |
| `layerfs workspace doctor <ws>` | one Workspace: listed by its daemon, its root answers, no uncertain outcome |

A doctor changes nothing: it takes no lock, removes nothing and starts
nothing. Each finding has a severity, the entity and a `fix` naming the call
(or the by-hand step) that clears it. Exit is 0 once the report is made,
whatever it found; `--fail-on error|warning|not_checked` makes a script exit
1 when the rollup reaches that severity. `error` is what refuses calls;
`warning` is left over or out of date.

## Read the refusal

Exit 125 is a refusal, 130 `Stopped`, 3 an unknown outcome
([exit codes](cli.md#output-and-exits)). `workspace exec` exits with the
command's own code, which may be any of these numbers.

A `Stopped` refusal's `detail` (with `--detail`) is `{ phase, committed,
where }`: `committed: true` means the change landed before the stop, so read
the entity before running the call again.

A refusal is `{error, message}` with `fix` when LayerFS knows one runnable
line, and the fields the next call needs (`commit` on a `Conflict`, `op` on
`Busy`). `--detail` adds `detail`.

| Code | What to do |
| --- | --- |
| `InvalidInput` | the request is wrong for this name or kind: read the message, fix the argument; nothing happened |
| `NotFound` | a name or path does not exist: list its parent, then retry |
| `Exists` | the name is taken: choose another, or unmount the old Workspace |
| `InUse` | something else holds it: commit or unmount the Workspaces it lists |
| `Busy` | another operation runs on it: wait, then retry; nothing happened |
| `Dirty` | uncommitted changes stand in the way: commit or `--discard` |
| `Conflict` | the head moved or a merge conflicts: merge from the new head; `--force` is not the fix |
| `Capacity` | a limit: Workspaces per Sandbox, or free space; free one and retry |
| `Unsupported` | not possible on this machine or platform: read `detail`, use another machine |
| `Unavailable` | a machine, worker or server cannot be reached: start it, or fix its address |
| `Unresolved` | an earlier operation never settled: read the entity's state, then run the call its message names |
| `Failed` | tried and did not happen: whatever exists is kept; read the state before trying again |
| `Stopped` | the call ended at a checkpoint on a stop request (exit 130): read `detail.committed`, then the entity's state, before acting again |
| `Unknown` | the outcome is not known: **inspect, do not retry.** Use `list`, `get` or `status`, then act once |

A refusal with `attempted: true` (a `Failed`, or an `Unavailable` that ended
the connection) is uncertain the same way. Nothing is resent by LayerFS.

## Common failures

| Failure | Tells | What to do |
| --- | --- | --- |
| A Sandbox lost after a machine or VM restart | mounts and `exec` fail; `sandbox get` is `broken`/`missing`, `sandbox doctor` says it has no record | one agent recreates it: `sandbox get <s> --detail` for its machine and image, `sandbox remove <s>`, `sandbox create <s> --machine <m> --image <image>`; every agent remounts under the same names; refill Sandbox-local caches |
| A Store unreachable from one machine | `store get` is `blocked`; calls from that machine are `Unavailable` | `machine start <m>`; `store connect` with a URL that machine reaches (no loopback for a VM); `store attach --dry-run` |
| A busy unmount | `Unresolved`/`Busy` on `workspace unmount`, naming a phase | find the holder (`lsof +D <folder>`), stop only your own process, unmount again; `--discard --force` only on your own mount, last |
| A mount that does not show an edit | the edit is on the Branch, not in the mount | `workspace commit` the mount, or unmount and mount again |
| Build output treated as stale or as fresh wrongly | rebuilds too little, or everything | the freshness step ([work](work.md#freshness)); record what the tool compares; same mount names and flags as the last build |
| A tool missing, or a test killed | `command not found`; exit 137 or a killed process in a large run | check the Sandbox's environment ([setup](setup.md#5-the-sandboxs-environment)); cap the run's parallelism from free memory ([work](work.md#test)) |
| Slow commits | `workspace commit` takes seconds or more | the overlay holds too much: prune, commit less, `--discard` throwaway output |
| Disk full | `Capacity`, or `machine stats <m> --with space` near the disk | unmount Workspaces, `machine prune <m> --unused`, clear caches outside the Store; ask the owner before compaction |
| A 17th Workspace | `Capacity` on mount | unmount one; the limit is per Sandbox (default 16) |
| `publish` refused `Conflict` | `main` gained a publication | deliver again on a new delivery Branch ([init and export](init-export.md#deliver-to-main)); never `--force` |
| `branch remove` says mounts active after a lost Sandbox | no such Workspace in `workspace list` | `store repair-mount-holders <project> <branch> preview`, then `settle` and `release` its rows; this is an operator call, so report it |
| `sandbox create` says a runtime path exists | a lost Sandbox's folder is still on the machine | report it to whoever owns the machine; do not delete another agent's runtime folder |
| An image is refused for its architecture | `Unsupported` with `architecture` (`os` for another OS) | create on a machine of that architecture, or use its own image |

## What a run did

Everything here is a read; it changes nothing.

| Question | Call |
| --- | --- |
| which calls ran, by whom, how long, and which failed | `layerfs home log --by <caller> --since <time> [--outcome O] [--writes]` |
| what each step committed | `layerfs commit list <p> <b> --detail` (message, caller, time, new stored bytes per Commit); `commit diff <p> <C>` |
| who changed a file, and when | `layerfs file history <p> <b> <path>`; `file blame <p> <b> <path>` |
| what a mount holds uncommitted | `layerfs workspace status <ws>`; `workspace changes <ws>` |
| what runs where, and overlay sizes | `layerfs sandbox get <s> --with stats`; `workspace list --by <caller>` |
| how big the Store is, how well it deduplicates | `layerfs store get <s> --with stats --detail`; `machine stats <m> --with space` |
| what the Sandbox's daemon or a worker printed | `layerfs sandbox log <s>`; `machine log <m>`; `sandbox files <s> <path>` |

Save `sandbox log` before a Sandbox is removed: removal deletes its run
folder. Ask agents to put a step label in each Commit message, so `commit
list` reads as the run. One run's numbers are diagnostic, not a benchmark.

## Before acting again

1. Read the entity: `sandbox get`, `branch get`, `workspace status`,
   `store get`, `machine get`.
2. Read what happened ([above](#what-a-run-did)): `layerfs home log --limit
   20` names the calls, their callers and outcomes.
3. Only then act once. After `Unknown`/`attempted`, never repeat the write
   blindly: check whether it landed.
4. Never stop a machine or remove a Sandbox another agent uses, and never
   clear another agent's uncertain operation.
