# Extra: callers, sharp edges, front ends, LayerFS itself

> **Status:** Current general guide. LayerFS 2.0, 2026-12-11. A sharp edge
> names the issue that tracks it when one exists; it is dropped from this
> page when it is fixed.

## Callers

Every call names who makes it, `--caller <name>` or `LAYERFS_CALLER`, set
once per shell or task (#1104). If your harness already sets a caller, keep
it and do not override it; otherwise set `LAYERFS_CALLER`. A call with no
caller, or one whose caller is empty, over 255 bytes or holds a control
character, is refused `InvalidInput` before it has any effect.

| Who | Name |
| --- | --- |
| an agent | `<agent>_<session id>`, such as `agent_9f2c…` |
| an in-session fork | `<parent>_fork_<name>` |
| a subagent | `<parent>_agent_<name>` |
| a side question | `<parent>_btw` |
| a person | `user_<login>` |
| an unattended job | its own job name |

- The parent puts the name in the piece's brief ([template](../assets/BRIEF.md)).
- A tool call does not keep shell variables, so a name exported in one call
  may be absent from the next: set it on every command, or in the harness's
  environment for the whole task.
- The caller is recorded with every Commit and shown by `commit get` and
  `commit list`; it is never checked against anything and grants nothing.
  A Commit made before it existed has `null`.

## The CLI's sharp edges

This page and the calls it names are the 2026-12-11 build's. A 1.x build
spelled two of them differently: `sandbox close` for `sandbox remove`, and
`machine space` for `machine stats --with space`. Neither name exists in
this build (both exit 2, no alias), so `layerfs help` is the list of the
build in front of you.

| Edge | What to do | Tracked by |
| --- | --- | --- |
| A Commit drops a change to a file's time alone (a bare touch, an identical rewrite), and a merge stamps the files it changed with the merge time | the freshness step ([work](work.md#freshness)); keep the build tool's own time record in the Workspace if it needs one | #350 |
| A mount does not follow its Branch; it sees new Commits only at its next commit | commit from the mount, or remount after a merge or another agent's Commits | #1103 |
| `file read` returns a window, not the whole file; a binary file answers `binary: true` and its `size`, with no `text` | page with `--line`/`--limit`; open a binary in a Workspace | — |
| `file edit` replaces one text per call; the text must occur once | use `--replace-all` for every occurrence, or `file apply` for several edits | — |
| `file grep` is a regular expression | `--fixed` for literal text; `--include`/`--exclude` take a glob | — |
| `file write` reads content from stdin | use `--from <file>`, or a heredoc; a bare call waits for input | — |
| A shell call is a new process | export the caller and the root on every command; nothing survives between calls | — |
| `workspace exec` prints output after the command ends; a stream over 1 MiB is kept to a file | redirect a long log to a file in the Workspace and `file read` it, or use `--stream` | — |
| `workspace exec` exits with the command's own code; 125 still means a refusal | test `125` before the code, or use `--json` | — |
| `--force` means different things: publish overwrites `main`, commit overwrites a moved head, unmount ends the connection, and mount ends the Store daemon in that Sandbox and closes every Workspace it serves | never `--force` on publish, commit, another agent's mount, or a mount in a shared Sandbox | — |
| `--expected <commit>` checks the head a write binds to | pass it when another agent may write the same Branch | — |
| Project calls take absolute paths; a Workspace command uses paths relative to its root | read the mount's path from the `workspace mount` answer; it follows the Workspace's name, so keep the name fixed rather than hard-coding the path | — |
| `sandbox create --image` is refused by the macOS host environment | create on a machine that runs images, or use the host mount | — |
| A password is read from stdin only | `--password-stdin`; never on a command line | — |
| Text is the default output; `--json` is for a script | add `--json` and `--detail` when parsing | — |

## The Node and Python front ends

The same call table is available as `@layerfs/node` and the Python `layerfs`
package: `layerfs.file.read(project, branch, path)` and the rest, with the
same positionals and the same options spelled with `_`. They are a library
for a script that makes many calls; a recipe that prints each call it makes
is still a recipe, not a second interface.

- `layerfs.client({ home, scope })` binds one project (and optionally one
  folder and Branch namespace) for a script; the shell equivalent is
  `--scope`, `--scope-project` and `--scope-branch`.
- A refusal throws `LayerFSError` with `code`, `message`, `fix` and `detail`.
- Results are plain objects with snake_case keys; ids are strings, sizes may
  be `bigint`.

## Developing LayerFS itself

When the project *is* LayerFS, one more rule applies: **the runtime you use
is older than the code you develop.**

- Stage a new runtime in its own folder, from its own build; never overwrite
  the runtime other agents are using.
- Replay an upgrade on a scratch home first, then plan the switch with the
  other agents (their Sandboxes run the old runtime).
- Never test a change against the Store you work in: use a scratch home,
  scratch Store and a throwaway project.
- Stay off the user's default root, ports and credentials unless the task is
  about them.
- Publish only when the user asks for a delivery.

## Where this page comes from

The measured numbers are from the #887 lab (2026-12-02 to 2026-12-04), the
build-lane work in #350 (2026-12-08/09) and a TypeScript repository
(2026-12-03). They are observations on one host, not product limits. When a
number moves, change it here with its new date and source.
