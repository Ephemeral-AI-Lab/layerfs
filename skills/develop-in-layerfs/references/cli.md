# The `layerfs` command

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. The usage
> lines are the 2026-12-11 build's `layerfs help <family> <call>`; when the
> build in front of you differs, its help wins. A sharp edge names the
> issue that tracks it, and is dropped from this page when it is fixed.

**Contents:** [Shape](#the-shape-of-a-call) · [Callers](#callers) · [Output and exits](#output-and-exits) · [Files and history](#files-and-history) · [Run commands](#run-commands) · [Set up and look after](#set-up-and-look-after) · [Sharp edges](#sharp-edges)

## The shape of a call

```text
layerfs <family> <call> <arguments> [options]
layerfs help                      # the families and their calls
layerfs help <family> <call>      # one call's arguments and options
```

- A project is `<store>/<project>`; a Workspace is `<sandbox>:<name>`; a
  Commit is its id or a prefix of 8 or more characters.
- Project and folder paths are absolute; a path inside a project starts at
  its root (`/src/lib.rs`).
- The root is `LAYERFS_ROOT`, else `~/.layerfs`; its home is `<root>/home`.
- Old names are gone, with no alias: `sandbox close` is `sandbox remove`,
  `machine space` is `machine stats --with space`, `--author` is `--caller`.

## Callers

Every call names who makes it: `--caller <name>` on the call (the form this
skill uses), or `LAYERFS_CALLER` in the environment. A call
with none, an empty one, one over 255 bytes or one with a control character
is refused `InvalidInput` before it has any effect.

| Who | Name |
| --- | --- |
| an agent | `<agent>_<session id>`, such as `claude_code_9f2c…` or `codex_…` |
| an in-session fork | `<parent>_fork_<name>` |
| a subagent | `<parent>_agent_<name>` |
| a side question | `<parent>_btw` |
| a person | `user_<login>` |
| an unattended job | its own job name |

If your harness already sets a caller, keep it. The parent gives a piece its
name in the piece's instructions. The caller is recorded with every Commit (`commit list`,
`commit get`) and in the call log (`home log --by <caller>`); it is never
checked and grants nothing.

## Output and exits

| Option | Effect |
| --- | --- |
| (none) | readable text |
| `--json` | one line of JSON, for a script |
| `--detail` | every key of the result, and a refusal's `detail` |
| `--with a,b` | the extra sections a call lists (`store get --with stats`) |
| `--progress` | progress lines on stderr for a long call |
| `--expected <commit>` | refuse `Conflict` instead of landing on a head that moved |

| Exit | Meaning |
| --- | --- |
| 0 | done; `workspace exec` exits with the command's own code instead |
| 1 | a doctor's rollup reached its `--fail-on` status |
| 2 | the command line is wrong; nothing was called |
| 3 | a second signal ended the process before its answer: the outcome is unknown, inspect before acting |
| 125 | refused or failed; the reason is on stderr ([refusal codes](diagnose.md#read-the-refusal)) |
| 130 | `Stopped` at a checkpoint on the first `SIGINT`/`SIGTERM`; `--detail` adds `{ phase, committed, where }` |

## Files and history

These need no mount; each write is one Commit on the Branch. A write to
`main` is refused.

| Call | Note |
| --- | --- |
| `file read <p> <b> <path> [--at C] [--line 1] [--limit N]` | a window of lines; a binary file answers `binary: true` and its `size`, no text |
| `file grep <p> <b> <pattern> [path ...] [--include G] [--exclude G] [--ignore-case] [--fixed] [-A N] [-B N] [-C N] [--files-only] [--count] [--at C]` | a regular expression unless `--fixed`; `--exclude <folder>` skips a tree |
| `file glob <p> <b> <pattern> [path] [--exclude G]`; `file list <p> <b> <path>` | paths, paged with `--limit`/`--cursor` |
| `file stat <p> <b> <path>` | size, mode, kind |
| `file edit <p> <b> <path> --old-string S --new-string T [--replace-all] [-m M]` | the old text must occur exactly once unless `--replace-all`; several `--old-string`/`--new-string` pairs in one call |
| `file write <p> <b> <path> [--from <file>] [--mode M] [-m M]` | content from stdin or `--from` |
| `file apply <p> <b> [--patch [<file>\|-]] [-m M]` | a unified diff (or a list of changes): all or none, one Commit; the easiest form for a multi-file change |
| `file rm <p> <b> <path> [--recursive]`; `file mkdir`; `file mv <from> <to>`; `file cp <from> <to>` | one Commit each |
| `file history <p> <b> <path>`; `file blame <p> <b> <path>` | which Commits changed a file, and its lines |
| `branch fork <p> <name> [from] [--at C]` | a new Branch from `from` (default `main`) or an older Commit; no copy |
| `branch list <p> [--prefix P]`; `branch get <p> <b>` | the head, its Commit and caller |
| `branch merge <p> <branch> <from> [--into NEW] [--expected C] [-m M]` | merges `from` into `branch`, or into a new Branch with `--into`; `main` takes changes only by publish |
| `branch publish <p> <branch> [--expected C]` | moves `main` to the Branch's head; never `--force` |
| `commit list <p> <b> [--limit N]`; `commit get <p> <C>` | history, with message, caller, time and storage counters (`--detail`) |
| `commit diff <p> <ref> [--from R] [--path P] [--with patch]` | changed paths; `--with patch` for the text |
| `project init <p> <folder> [--progress]`; `project export <p> <destination> [--branch B] [--at C]`; `project get`; `project stats` | import, export, state |

## Run commands

| Call | Note |
| --- | --- |
| `sandbox create <name> [--machine M] [--image I] [--workspaces K]` | an isolated place to run commands; bound to no project; share it |
| `sandbox list [--machine M]`; `sandbox get <s> [--with stats]` | Sandboxes, their Workspaces, running commands, overlay sizes |
| `workspace mount <p> <b> --sandbox <s> [--name N] [--writeback]` | answers the handle `<s>:<name>` and the mount path; starts the Store's daemon there if none runs |
| `workspace mount <p> <b> --host --path <empty folder> [--name N]` | a host mount, handle `host:<name>`; for git, a pull request, a host-only check |
| `workspace exec <ws> '<command>' [--cwd D] [--env K=V]... [--stdin] [--stream]` | one `bash -c` in the mount's root; output after it ends unless `--stream`; `--stdin` passes your stdin |
| `workspace cancel <ws> [--exec E]` | ends a running command (all of the Workspace's, or one) |
| `workspace commit <ws> [-m M] [--expected C]` | saves the mount's changes as a Commit; takes the Branch's newer Commits into the mount |
| `workspace status <ws>`; `workspace changes <ws> [--path P]` | the first 20 uncommitted entries; every changed path, paged |
| `workspace unmount <ws> [--discard]` | `--discard` drops uncommitted changes; refused `Busy` while a command runs |
| `workspace list [--sandbox S] [--project P] [--by <caller>]` | mounted Workspaces |

## Set up and look after

| Family | Calls you need | Note |
| --- | --- | --- |
| `home` | `get [--with platforms,tree]`, `init`, `doctor`, `log` | `home log --by <caller> --since T` is the call log: each call, its outcome and duration |
| `machine` | `list [--with live]`, `start`, `create <name> <platform>`, `stats <m> [--with space]`, `log <m>`, `doctor` | `stats --with space` shows disk by Store, Sandbox and image |
| `store` | `create <s> [--machine M]`, `connect <s> <url> --user U --password-stdin`, `attach <s> --machine M [--dry-run]`, `list`, `get <s> [--with live,stats,format]`, `doctor` | `remove`, `compact`, `upgrade`, `verify` are the owner's |
| `sandbox` | `doctor <s>`, `log <s>`, `files <s> [path]`, `remove <s>` | remove only a Sandbox you made |
| `backup` | — | the owner's |

## Sharp edges

| Edge | What to do | Tracked by |
| --- | --- | --- |
| A mount does not follow its Branch | `workspace commit` the mount, or remount, after `file` writes or a merge | #1103 |
| A merge stamps the files it changed with the merge time | the freshness step ([work](work.md#freshness)) | #350 |
| `file read` answers a window, not the whole file | page with `--line`/`--limit` | — |
| `file write` and `file apply` read stdin | use `--from <file>`, a heredoc, or `--patch -`; a bare call waits for input | — |
| `file grep` takes a regular expression | `--fixed` for literal text | — |
| A shell tool call is a new process | pass `--caller` on every call; an exported `LAYERFS_CALLER` or `LAYERFS_ROOT` lasts only for that tool call | — |
| `workspace exec` keeps output to the end; over 1 MiB goes to a file the answer names | `--stream`, or redirect to a log in the Sandbox and read it with another `exec` | — |
| `workspace exec` exits with the command's code, which may itself be 125 | use `--json` when a script must tell a refusal from the command's code | — |
| A command outlives the client that started it | `workspace cancel <ws>` ends it; unmount is `Busy` until it ends | — |
| A mount's path follows the Workspace's name | read it from the `workspace mount` answer; keep the name fixed, never hard-code the path | — |
| `--force` means four things: publish overwrites `main`, commit overwrites a moved head, unmount drops the connection, mount ends the Sandbox's Store daemon | never on publish, commit, another agent's mount, or a mount in a shared Sandbox | — |
| `--writeback` on a macOS host mount | refused `Unsupported`; use it in a Sandbox | — |
| A password on a command line | `--password-stdin` only | — |
