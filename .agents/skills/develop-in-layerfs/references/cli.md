# The `layerfs` command

Every call an agent needs, with its options. When the build in front of you
differs, `layerfs help <family> <call>` wins
([your build](../SKILL.md#your-build)).

**Contents:** [Shape](#the-shape-of-a-call) · [Output and exits](#output-and-exits) · [Files and history](#files-and-history) · [Run commands](#run-commands) · [Set up and look after](#set-up-and-look-after) · [Sharp edges](#sharp-edges)

## The shape of a call

```text
layerfs <family> <call> <arguments> --caller <caller> [options]
layerfs help                      # the families and their calls
layerfs help <family> <call>      # one call's arguments, options and answer
```

- Options may come before or after the arguments.
- A project is `<store>/<name>`; a Workspace is `<sandbox>:<name>`; a Commit
  is its id or a prefix of 8 or more characters.
- A folder on this computer is an absolute path; a path in a project starts
  at its root (`/src/lib.rs`).
- `--caller <caller>` on every call ([SKILL.md](../SKILL.md#the-caller)).

## Output and exits

| Option | Effect |
| --- | --- |
| (none) | readable text |
| `--json` | one line of JSON, for a script (`jq -r .commit`) |
| `--detail` | every key of the answer, and a refusal's `detail` |
| `--with a,b` | extra sections a call lists (`store get --with stats`) |

On some calls only: `--expected <commit>` (`branch merge`, `branch publish`,
`workspace commit`, file writes: refuse `Conflict` unless the Branch's head
is that Commit; a file write checks the head it starts from, and a Commit
that lands while it runs is merged, `merged: true`; on a file write use
`--unchanged-since` instead) and
`--progress` (long calls: progress on stderr).

| Exit | Meaning |
| --- | --- |
| 0 | done; `workspace exec` exits with the command's own code instead |
| 1 | a doctor's rollup reached its `--fail-on` status |
| 2 | the command line is wrong; nothing was called. `unknown option`: an older build ([your build](../SKILL.md#your-build)) |
| 3 | the outcome is unknown (a second signal ended the call before its answer): read the state before acting |
| 125 | refused or failed; the reason is on stderr ([refusals](diagnose.md#read-the-refusal)) |
| 130 | stopped at a checkpoint on the first `SIGINT`/`SIGTERM`; `--detail` says whether it had already committed |

## Files and history

No mount needed. Each write is one Commit on the Branch; a write to `main`
is refused.

| Call | Note |
| --- | --- |
| `file read <project> <branch> <path> [--line N] [--limit N] [--at <commit>]` | one window of lines, about 46 KB; `size` is the whole file's bytes, `next_line` the line to read next: page with `--line <next_line> --at <commit>` until there is none ([`whole`](work.md#read-and-edit)). A binary file answers `binary: true` and its size |
| `file grep <project> <branch> <regex> [path ...] [--include G] [--exclude G] [--fixed] [--ignore-case] [-C N] [--files-only] [--count]` | a regular expression unless `--fixed`; line numbers always print (there is no `-n`) |
| `file glob <project> <branch> '<glob>' [path]`; `file list <project> <branch> <dir>` | paths, paged with `--limit`/`--cursor`; no `{a,b}` (it matches nothing): one glob per call |
| `file stat <project> <branch> <path>` | `type`, `size`, `mode` |
| `file edit <project> <branch> <path> --old-string S --new-string T [--replace-all] -m M` | the old text must occur exactly once; several pairs in one call |
| `file write <project> <branch> <path> [--create \| --unchanged-since <commit>] -m M <<'EOF'` | content on stdin (or `--from <file>`); replaces the whole file. `--create`: refused `Conflict` if the path exists |
| `file apply <project> <branch> --patch - [--unchanged-since <commit>] -m M <<'EOF'` | a unified diff on stdin (or `--patch <file>`): all files or none, one Commit |
| `file apply <project> <branch> [--unchanged-since <commit>] -m M <<'EOF'` | without `--patch`: a JSON list of changes, applied in order, such as `[{"op":"edit","path":"/a.js","old_string":"x","new_string":"y"}]`; `op` is `write` (`path`, `content`), `edit`, `rm`, `mv` (`from`, `to`), `cp` (`path`, `to`, and `from` a Branch or Commit, `overwrite`), `mkdir` or `chmod`; all or none |
| `file rm <path> [--recursive]`, `file mkdir <path>`, `file mv <from> <to>`, `file cp <path> <to>` | after `<project> <branch>`; one Commit each |
| `file cp <project> <branch> <path> <to> --from <ref> [--overwrite] [--unchanged-since <commit>] -m M` | copies `<path>` as `<ref>` (a Branch, `main` or a Commit) holds it, a folder with everything under it, binary too, read at one Commit; no bytes leave the Store. An existing `<to>` is refused `Exists` unless `--overwrite`. `<to>` may be `<path>`: take `main`'s version |
| `file history <project> <branch> <path>`; `file blame <project> <branch> <path>` | which Commits changed a file; who wrote each line |
| `branch fork <project> <name> [from] [--at <commit>]` | from `from` (`main` when left out), or an older Commit |
| `branch get <project> <branch>` | the head `commit`; `--detail` adds where it forked from |
| `branch list <project> [--prefix P]` | Branches and heads |
| `branch merge <project> <into> <from> [--into <new>] [--expected <commit>] -m M` | merges `<from>` into `<into>`, or into a new Branch with `--into`; `main` changes only by publish |
| `branch publish <project> <branch> [--at <commit>] --expected <main's head>` | moves `main` to that Commit; never `--force` |
| `branch remove <project> <branch>` | only when the user asks: every Branch, plumbing included, is kept |
| `commit list <project> <branch> [--limit N]` | message, caller, time of the Commits made since the Branch forked; a fresh fork has none, and older history is on the Branch it forked from |
| `commit get <project> <commit> [--branch B]` | one Commit; `--branch` refuses unless it is in that Branch's history. `--detail` adds stored bytes and `base`: the Branch's fork point, the same on all its Commits, not the head a write started from (that is `parent`) |
| `commit diff <project> <ref> [--from <ref>] [--path P] [--with patch]` | changed paths, 100 a page (`--limit` up to 1000, `--cursor`); `--with patch` for the text |
| `project init <project> <folder> [--progress]`; `project export <project> <folder> [--branch B] [--at C] [--path P] [--build-against C]` | import; export: a copy of a committed tree on this computer, into an absent or empty folder (`--path` one folder or file; a file needs an absent destination) ([work](work.md#run-on-this-computer)) |
| `project get <project>`; `project stats <project> [--branch B]` | state; sizes (of `main` unless `--branch`) |

`--unchanged-since <commit>` (`file write`, `edit`, `apply`, `rm`, `mv`,
`cp`) refuses `Conflict` if a path the call changes differs, at the head the
call starts from, from that Commit; unrelated Commits do not matter. A file
time alone counts as a difference: after a `workspace commit` took in the
file and gave it a new time, read it again. A Commit that lands on the same
file while the call runs is merged with the change, a text file line by line
(`merged: true`): only a change to the same lines, or to a binary or
oversized file, is refused `Conflict`.

**A write's answer:** `commit`, the new head; `unchanged: true` when nothing
changed (no Commit; `commit` is the head); `merged: true` when the Branch
gained Commits during the call (for `workspace commit`, since the mount) and
the change was merged with them; `overwritten`, the paths a `/.lww` rule
gave the newer write in that merge (first 20, then `overwritten_count`);
`displaced`, the head a `workspace commit --force` replaced: work no
longer in this Branch, so report it.
An empty `overwritten` does not mean nothing was replaced: a `file write`
over another agent's file shows nothing there (rule 9).

**A patch:** `--- a/<path>` and `+++ b/<path>` per file; a new file is
`--- /dev/null`, a deleted one `+++ /dev/null`. `diff --git` and `index`
lines are accepted; non-standard `diff --git` headers whose two names differ
(`git diff -R`, `diff.mnemonicPrefix`, or mismatched custom or empty
`--src-prefix`/`--dst-prefix`, including single-side `x/f b/f` adds and
`a/f x/f` deletes), identical `b/<path> b/<path>` adds and
`a/<path> a/<path>` deletes (ambiguous between `--no-prefix` under `/b/` or
`/a/` and `git diff --no-index --no-prefix a b` targeting `/<path>`; any
other identical pair is read as `--no-prefix`, so
`--src-prefix=x/ --dst-prefix=x/` targets `/x/<path>`),
`diff -r …` and `Only in …` lines are refused `InvalidInput`. Context
and removed lines must match the head exactly, at the hunk's own line
numbers: there is no fuzz, so a hunk whose lines moved is refused
`Conflict` and is rebuilt from the head. Take a base with
`jq -j .text`, every page of it for a file past one window
([`whole`](work.md#read-and-edit)).

## Run commands

| Call | Note |
| --- | --- |
| `sandbox create <name> --machine M [--image I] [--workspaces K]` | `K`: Workspaces per daemon (one daemon per Store), default 16 |
| `sandbox list [--project P]`; `sandbox get <sandbox> [--with stats]` | Sandboxes, their Workspaces, running commands, overlay sizes |
| `workspace mount <project> <branch> --sandbox S --name N [--writeback]` | answers `workspace` (the `<ws>` handle) and `path` |
| `workspace mount <project> <branch> --host --path <empty folder> --name N [--allow-other]` | a host mount, `host:<name>`; for git and pull requests; `--allow-other` lets Windows programs open it on WSL2 (needs `user_allow_other` in `/etc/fuse.conf`) |
| `workspace exec <ws> '<command>' [--cwd D] [--env K=V]... [--stdin]` | one `bash -c` in the Workspace's root; prints its output when it ends and exits with its code |
| `workspace cancel <ws> [--exec E]` | ends every running command of the Workspace, or one |
| `workspace commit <ws> -m M` | saves the mount's changes; takes in Commits its Branch gained, and gives each file whose content that changed the time of the merge. With no edits of your own it still makes one Commit of those times; `unchanged: true` when the mount already shows the head's content |
| `workspace status <ws> [--path P]` | uncommitted changes (first 20), and `branch_moved` when the mount is behind |
| `workspace changes <ws>` | every uncommitted path, paged |
| `workspace unmount <ws>` | stops commands and permanently drops uncommitted changes, even during Commit |
| `workspace list [--sandbox S] [--project P] [--by <caller>]` | mounted Workspaces |

## Set up and look after

| Call | Note |
| --- | --- |
| `home get [--with platforms]`; `home init` | the home's state; what this computer supports |
| `machine list --with live`; `machine start <machine>` | machines and their state |
| `machine create <name> apple-container\|lima [--cpus N] [--memory 8G] [--disk 60G]` | a VM of your own |
| `machine stats <machine> [--with space]` | processors, memory, free disk; `--with space`: disk by Store, Sandbox and image |
| `machine images <machine>`; `machine load-image <machine> <image>` | images there; copy one from the host's Docker |
| `store create <store> --machine M` | a SQLite Store |
| `store connect <store> <url> --user U --password-stdin`; `store attach <store> --machine M [--dry-run]` | a PostgreSQL Store, and each machine that reaches it |
| `store list`; `store get <store> [--with live,stats]` | Stores, their machines and projects |
| `home doctor`, `machine doctor <m>`, `store doctor <s>`, `sandbox doctor <s>`, `workspace doctor <ws>` | read-only checks ([diagnose](diagnose.md#doctors)) |
| `home log [--by <caller>] [--since <ms since 1970>] [--call file.write] [--project P] [--outcome O]` | the call log, newest first |
| `sandbox log <sandbox>`; `machine log <machine>` | what a daemon or worker printed |

The user's alone: `store remove`, `compact`, `upgrade`, `verify`;
`machine stop`, `remove`, `update`; `project delete`; the `backup` family.

## Sharp edges

| Edge | What to do |
| --- | --- |
| A mount does not follow its Branch | `workspace commit` it or mount again after `file` writes or a merge |
| `file write` and `file apply` read stdin when no file is given | pass `--from <file>` or `--patch <file>`; a bare call waits for input |
| `file write` over an existing file, and `file apply`, land on whatever the head is | guard them ([rule 9](../SKILL.md#rules)): without a guard another agent's newer Commit is replaced, with no warning |
| `branch list` answers one page (`more: … --cursor`) | for one Branch's head use `branch get <project> <branch> --json \| jq -r .commit`, never `branch list \| awk`; check a looked-up id is non-empty before passing it to a guard |
| `jq -r .text` adds a newline at the end | pipe a file's text with `jq -j .text` |
| `file read --json \| jq` keeps only the first window | one read answers about 46 KB (`size` is the whole file): copy between Branches with `file cp --from <ref> --overwrite`; for the text, page with [`whole`](work.md#read-and-edit) |
| `file grep` takes a regular expression and has no `-r` | `--fixed` for literal text, `-i` (`--ignore-case`), `-A`/`-B`/`-C N` for context; line numbers always print (`-n` is accepted and changes nothing), folders are searched whole; `layerfs help file grep` |
| `workspace exec` answers its output at the end, up to 1 MiB (past that, its last 1 MiB and the file that holds all of it) | write a log to `$HOME` and read it with another `exec`, or read the named file with `sandbox files` |
| `workspace exec` exits with the command's code, which may itself be 2 or 125 | add `--json` when a script must tell a refusal from the command's code |
| Unmount stops commands and discards all uncommitted changes | finish any Commit you need before unmounting your Workspace |
| A mount's path follows the Workspace's name | read it from the mount's answer; keep the name fixed |
| `--force` discards work: publish over `main`, commit over a moved head, mount ends the Sandbox's daemon, `sandbox remove` drops uncommitted changes | never pass it |
| `--writeback` on a macOS host mount | refused; use it in a Sandbox |
| A password on a command line | `--password-stdin` only |
