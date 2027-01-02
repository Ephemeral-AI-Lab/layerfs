# Diagnose

When a call is refused or something looks wrong. Every call is attempted
once; nothing in LayerFS retries. Add `--caller <caller>` to every call.

**Contents:** [Before acting again](#before-acting-again) · [Doctors](#doctors) · [Read the refusal](#read-the-refusal) · [Common failures](#common-failures) · [What a run did](#what-a-run-did)

## Before acting again

1. **Read the state** of what the call touched: `branch get`,
   `workspace status`, `sandbox get`, `store get`, `machine list --with
   live`.
2. **Read what happened:** `layerfs home log --by <caller> --limit 20` lists
   your calls with their outcomes.
3. **Act once.** After exit 3, `Unknown` or a refusal with `attempted:
   true`, first check whether the call landed; never repeat a write blind.
4. **Never** stop a machine, remove a Sandbox another agent uses, or settle
   another agent's unfinished operation.

## Doctors

A doctor reports problems without settling operations or deleting leftovers.
A PostgreSQL reachability check can take the Store's record lock to save
the result in the local `observed.json` file for `store get`.

An `error` means the affected node is unusable. A `warning` means it is
still usable. The short report includes `fix` only for a proven remedy.
For an error or warning, use `--detail` to see the `remedy` or, when there
is none, `no_fix_reason`.

| Doctor | Checks |
| --- | --- |
| `layerfs home doctor [--full]` | the home, its machines, Stores and buckets |
| `layerfs machine doctor <machine>` | a machine, its worker, its Sandboxes and the Stores it reaches |
| `layerfs store doctor <store>` | a Store and its projects |
| `layerfs sandbox doctor <sandbox> [--full]` | a Sandbox, its daemons and (with `--full`) Workspaces |
| `layerfs project doctor <project>` | one project's records |
| `layerfs workspace doctor <ws>` | one Workspace: listed by its daemon, answering, nothing uncertain |

A doctor exits 0 whatever it found; `--fail-on error` makes it exit 1 on an
error.

## Read the refusal

A refusal (exit 125) is `{error, message}` on stderr, with `fix` when
LayerFS knows the next call, and the fields that call needs: `commit` (the
head found) on a `Conflict`, `conflicts` (paths) on a merge conflict, `op`
on `Busy`. `--detail` adds `detail`. Exit 2 with `unknown option` is no
refusal: nothing was called, and the installed build is older than the
skill ([your build](../SKILL.md#your-build)).

| Code | What to do |
| --- | --- |
| `InvalidInput` | the request is wrong: read the message, fix the argument; nothing happened |
| `NotFound` | a name or path does not exist: list its parent (`branch list`, `file list`) |
| `Exists` | the name is taken: choose another name, or unmount your old Workspace of that name |
| `InUse` | something holds it: commit or unmount the Workspaces the message lists, if they are yours |
| `Busy` | another operation runs on it (a command in the mount, another call): wait for it, or `workspace cancel` your own command. A `file` write refused `Busy` (`BusyOp`) while another agent publishes is safe to run again after a few seconds |
| `Dirty` | uncommitted changes stand in the way: commit, or unmount |
| `Conflict` | from `branch merge`: [resolve the merge](work.md#resolve-a-conflict). From `workspace commit`: unmount, mount again, redo the step ([work](work.md#resolve-a-conflict)). From a `file` write: the path exists (`--create`), changed since `--unchanged-since` (a new file time counts), or the head is not `--expected` when the call starts, or a Commit that landed while it ran changed the same lines; read the file again and redo the change. Never `--force` |
| `Capacity` | a limit: the Workspaces a daemon holds (default 16), or disk; free one |
| `Unsupported` | not possible on this machine or platform: read `detail`, use another machine |
| `Unavailable` | a machine, worker or server cannot be reached: start it, or fix its address |
| `Unresolved` | an earlier operation never settled: read the state, then run the call the message names |
| `Failed` | tried and did not happen; whatever existed is kept: read the state before trying again |
| `Stopped` | stopped at a checkpoint (exit 130): `--detail` says whether it committed; read the state |
| `Unknown` | the outcome is not known: **read the state, do not retry** |

Patch refusals from `file apply --patch` ([format](cli.md#files-and-history)):

| Refusal | What to do |
| --- | --- |
| `Conflict`: `patch does not match <path> at line N` | the file at the head differs from the patch's base there: another Commit changed it, or the base was taken with `jq -r`. Read it at the head again, rebuild the patch, apply with `--unchanged-since` |
| `NotFound`: `NoSuchPath`, `<path> does not exist` | the patch changes a path that does not exist: a new file needs `--- /dev/null` |
| `InvalidInput`: `expected the "--- " patch file header` | a line before a file's `---` header is not a diff header: drop `diff -r …` and `Only in …` lines |
| `InvalidInput`: `a git patch must name its files a/<path> and b/<path>` | an add or delete uses a non-standard `diff --git` header whose two names differ (`-R`, `diff.mnemonicPrefix`, mismatched custom or empty `--src-prefix`/`--dst-prefix`, single-side `x/f b/f` or `a/f x/f`) or an ambiguous `b/<path> b/<path>` add / `a/<path> a/<path>` delete (`--no-prefix` or `--no-index --no-prefix a b`): regenerate with `--src-prefix=a/ --dst-prefix=b/` (for `-R`, swap them: `--src-prefix=b/ --dst-prefix=a/`), or for `--no-index a b` rewrite `---`/`+++` to absolute project paths |
| `InvalidInput`: `patch paths differ: use a/ and b/ prefixes, or file mv to rename` | a modify's `---` and `+++` paths differ: regenerate with `a/` and `b/` prefixes as in the row above (`--src-prefix=b/ --dst-prefix=a/` with `-R`), or rename with `file mv` |

## Common failures

| Failure | Signs | What to do |
| --- | --- | --- |
| A Sandbox lost after a machine restart | mounts and `exec` fail; `sandbox doctor` says it has no record | one agent recreates it: `sandbox get <sandbox> --detail` for its machine and image, `sandbox remove <sandbox>`, `sandbox create <sandbox> --machine <machine> --image <image>`; every agent mounts again under the same names; caches in `$HOME` are gone |
| Mounts closed by a machine restart | a mount gone from `workspace list`; `exec` fails; unmount answers `NotFound`, or `Busy` naming `machine.start` while it restarts; `sandbox doctor` is `ok` | wait for `machine.start` to finish, then mount again under the same names (under a second); its uncommitted work is lost, so commit often; a recreated Sandbox has an empty `$HOME`, so `mkdir -p` your `$HOME/<task>/` again and keep nothing there you can't rebuild |
| A Store not reachable from a machine | `store get` is `blocked`; calls are `Unavailable` | `machine start <machine>`; a PostgreSQL URL the machine's VM can reach (no `localhost`); `store attach <store> --machine <machine> --dry-run` |
| Unmount pending | the daemon still holds cleanup or a detach was refused | check the exact Workspace and retry only a confirmed refusal. Look up an uncertain Commit by its attempt key |
| A mount does not show an edit | the edit is on the Branch, not yet in the mount | `workspace commit <ws> -m sync`, or mount again |
| A build rebuilds everything, or uses stale output | wrong mount name; merge times: a gate runs far fewer tests than the last full run (64 of 2031) | the same mount names and flags as the last build; the freshness step ([work](work.md#freshness)) |
| A tool missing | `command not found` | [the Sandbox's image](setup.md#3-the-sandboxs-image-and-environment) |
| A test killed | exit 137 in a large run | cap its parallelism from free memory ([work](work.md#test)) |
| Slow commits | `workspace commit` takes long | the mount holds too much: prune first, unmount to drop throwaway output |
| Disk full | `Capacity`; `machine stats <machine> --with space` near full | unmount your Workspaces (an overlay keeps its peak size until unmount); delete caches in your own Sandbox's `$HOME`; tell the user what takes the space. Removing images, Branches or compaction is the user's call |
| `publish` refused `Conflict` | `main` gained a publication | [deliver again](deliver.md#when-delivery-fails); never `--force` |
| `branch remove` says mounts are active, but `workspace list` has none | a lost Sandbox left a holder | report it to the user; the repair (`store repair-mount-holders <project> <branch> preview`, then `drop --op <hex> --expect-dead` for a proven-dead holder) is an operator's |
| An image refused for its architecture | `Unsupported` with `architecture` | an image built for the machine's architecture |

## What a run did

All reads.

| Question | Call |
| --- | --- |
| which calls ran, by whom, and which failed | `layerfs home log --by <caller> --since <ms since 1970> [--outcome Conflict] [--call branch.merge]` |
| what each step committed | `layerfs commit list <project> <branch>`; `commit get <project> <commit> --detail`; `commit diff <project> <commit>` |
| who changed a file | `layerfs file history <project> <branch> <path>`; `file blame <project> <branch> <path>` |
| what a mount holds uncommitted | `layerfs workspace status <ws>`; `workspace changes <ws>` |
| what runs where, and overlay sizes | `layerfs sandbox get <sandbox> --with stats`; `workspace list --by <caller>` |
| how large a Store is | `layerfs store get <store> --with stats`; `machine stats <machine> --with space` |
| what a daemon or worker printed | `layerfs sandbox log <sandbox>`; `machine log <machine>` |

`sandbox remove` deletes the Sandbox's logs: read them first.
