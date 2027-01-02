# file family

> **Status:** Current architecture guide for LayerFS 2.0.2; maintained with the source.

The `file` calls: read a Branch's files at its head or at a Commit without a mount, and change a Branch one Commit per call, within the [SDK](README.md).

| | |
| --- | --- |
| Source | [`crates/layerfs-api/src/families/file`](../../../../api/crates/layerfs-api/src/families/file) (one file per call), [`crates/layerfs-store/src/file`](../../../../control/crates/layerfs-store/src/data/file), [`families/file`](../../../../engine/crates/layerfs-store-service/src/families/file), [`filesystem/`](../../../../engine/crates/layerfs-store-service/src/filesystem), [`change/`](../../../../engine/crates/layerfs-store-service/src/filesystem/change) |
| Runs by default | where the Store's calls run: the caller's process for PostgreSQL and for sqlite on a locally executing machine, else the Store machine's worker (`store.call`). No daemon serves them |
| Design | [Store calls](../../engine/store-calls/README.md), [reads](../../engine/store-calls/reads.md) |

## Calls

```text
 reads: at a Branch's head, or --at C          writes: one Commit on a Branch
 (an immutable snapshot; no lane)              (never main)

   read  stat  list  glob  grep                write  edit  rm  mkdir
   history  blame                              mv  cp  apply (many in one)
                                                       |
                                    private Workspace bound to the Branch head
                                    --> one Commit (a moved head is merged)
                                    --> commit | unchanged | Conflict
```

| Call | Kind | Answer | MCP |
| --- | --- | --- | --- |
| [`file.read`](#fileread) | read, line window | `text` and `size`, or `binary` and `size` | `work` |
| [`file.stat`](#filestat) | read | `type`, `size`, `mode` | `admin` |
| [`file.list`](#filelist) | read, paged | `{path, type}` rows | `work` |
| [`file.glob`](#fileglob) | read, paged | `{path, type}` items | `work` |
| [`file.grep`](#filegrep) | read, paged | `{path, line, text}` rows | `work` |
| [`file.history`](#filehistory) | read, paged | `{commit, change}` rows | `admin` |
| [`file.blame`](#fileblame) | read, line window | `ranges`, `commits` | `admin` |
| [`file.write`](#filewrite) | write | `commit` | `work` |
| [`file.edit`](#fileedit) | write | `commit` | `work` |
| [`file.rm`](#filerm) | write | `commit` | `work` |
| [`file.mkdir`](#filemkdir) | write | `commit` | `admin` |
| [`file.mv`](#filemv) | write | `commit` | `work` |
| [`file.cp`](#filecp) | write | `commit` | `admin` |
| [`file.apply`](#fileapply) | write | `commit` | `admin` |

Each call file builds one request and calls
[`layerfs_store::calls::file`](../../../../control/crates/layerfs-store/src/data/file)
(`read.rs` for the reads, `write.rs` for the writes), which sends one
`StoreOp::File` operation on the project's Store and maps its answer to the
call's long form. The Store explicitly classifies each file method as a read
or write. An unclassified method cannot trigger project settlement and fails
with `UnknownMethod` before worker selection or lease acquisition. The worker
read allowlist and engine dispatch check methods independently.
A native worker accepts byte-bounded default read
windows as well as explicit line windows. Its write header checks the
fields of each edit pair, while streamed file bodies and apply lists
remain separate from the header.

Shared rules:

| Rule | Detail | Source |
| --- | --- | --- |
| Version | a read reads the Branch's head, or `--at C`: a full Commit id or a prefix of 8 or more characters (a prefix more than one Commit starts with is `InvalidInput` with `matches`; a Branch name or a shorter prefix is `InvalidInput`, never read as a Branch). Every long form names the Commit read as `commit` (its full id), its `root` and the `path`. Reads never see a live Workspace | [`filesystem/root.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/root.rs) |
| Paths | absolute, starting with `/`, at most 4096 bytes, no NUL, no trailing `/`, no empty, `.` or `..` component | [`change/run.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/run.rs) |
| Pages | `list`, `glob`, `grep` and `history` answer `items` and `next_cursor`; `limit` is 1 to 1000 (100 by default), and a page also ends early at the reply budget, with a cursor. The cursor carries the call's filters and the Commit its first page read, so a later page reads the same tree while the Branch moves on. A cursor given with other filters or another pin, or to another call, is `InvalidInput`; one whose Commit is gone, `NotFound` | [`read.rs`](../../../../control/crates/layerfs-store/src/data/file/read.rs), [`cursor.rs`](../../../../control/crates/layerfs-home/src/reply/cursor.rs) |
| Line windows | `read` and `blame` take `--line` (1-based, default 1) and `--limit` (`read` 1 or more, `blame` 1 to 2,000); `read` also takes `--offset` with `--at` to resume directly at a line byte offset authenticated by `--offset-proof`. A read returns up to 48 KiB whatever its line limit (the Store's reply budget, `window::BYTES`, bounds the answer, not the line count), and blame returns up to 2,000 lines. Both answer `next_line` (and `read` can answer `next_offset` and `next_offset_proof`) while lines are left | [`text/window.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/window.rs) |
| Writes | through a private Workspace bound to the Branch's head, then one Commit through the Store's single writer. A write to `main` is `InvalidInput` (raised `ReadOnly`) with a `fix` that forks a Branch; `main` changes only through `branch.publish`. The bind registers a mount admission, so a live Init of the project, a removal of the Branch or project, or a Store compaction refuses it; a publish or merge of any Branch, this one's included, does not (both only hold GC away, and the Commit meets a moved head as it always does) | [`change/run.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/run.rs) |
| Write answer | `commit`, the new Commit's full id; `unchanged` when nothing changed (`commit` is then the Branch's head as `branch get` names it: its head Commit, else the Layer it stands on, such as the one it was forked at); `merged` when the Branch moved during the call and the change was merged; `overwritten` (the first 20, then `overwritten_count`) for the paths `.lww` rules took. The long form adds `outcome` (`committed`, `merged` or `unchanged`), `branch`, `parent`, `root`, `message` and `created_at` | [`write.rs`](../../../../control/crates/layerfs-store/src/data/file/write.rs) |
| Head guard | `--expected C`: the head the call's private Workspace bound to must be `C` (an id or prefix), else `Conflict` naming the head as `commit`. It is checked at the bind only: a Commit that lands after the bind merges with the call's change (`merged`), and the call is not refused for it (the Commit is made with no expected head; `workspace commit --expected` is checked again at publication). An empty `C` (as a failed shell lookup leaves it) is `InvalidInput`, refused before any route is chosen, as an empty `--unchanged-since`, `--at` or `cp --from` is: a guard given is never dropped | same, [`arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs) |
| Path guards | `--unchanged-since C` (`write`, `edit`, `rm`, `mv`, `cp`, `apply`): every path the call changes must be at the head as it was at `C`, else `Conflict`; Commits that changed other paths do not refuse it. `C` is an id or a prefix of 8 or more characters and must be in the Branch's history, else `NotFound` (raised `NotInHistory`). A path absent at both is unchanged; a folder `rm` removes, `mv` moves away or `cp` copies onto counts with everything under it; a folder `chmod` or `mkdir` changes counts alone; `cp`'s source is read, not changed. `--create` (`write`): the path must not exist at the head, else `Conflict`. Both are checked against the head the private Workspace bound to, where `--expected` is, and may be given with it. A Commit that lands after that bind merges with the call's change as every write does: a text file both changed merges line by line, so only a change to the same lines (or a binary, oversized or type change) is the merge's `Conflict`, and nothing is lost either way (a path a `.lww` rule takes is overwritten, as always, and named in `overwritten`). The refusal names the paths in its message and as `conflicts` (the first 20, then `conflicts_count`), the head as `commit`; its detail adds `reason` (`exists` or `changed`), `branch`, `head`, `since` and the whole `conflicts` list | [`change/guard.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/guard.rs) |
| Message | `-m` in the shell; without one the Commit message is `Apply filesystem changes` | same |
| Mode | octal text, four digits `0000` to `7777` (`"0644"`), as `stat` answers it. A new file is `0644` and an existing one keeps its mode; a folder `mkdir` makes gets `--mode`, missing parents `0755` | [`change/mutation.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/mutation.rs) |
| Scope | every path must be the scope's folder or under it; Branch names, `file.cp`'s `from` and a `cp` change's `from` included, are composed into the scope's namespace; `file.history` is refused (`out of scope: history`) | [`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs) |

### file.read

Read a text file, or a window of its lines.

```text
CLI     layerfs file read <project> <branch> <path> [--at C] [--line 1] [--limit N] [--offset B] [--offset-proof P]
Node    await layerfs.file.read(project, branch, path, { at, line, limit, offset, offset_proof })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `path` | text | an absolute path |
| `at` option | name | read as of this Commit: a full id, or a prefix of 8 or more characters |
| `line` option | int | the first line, 1-based; default `1` |
| `limit` option | int | the most lines in the window, 1 or more (it was 1 to 2,000 before call surface 31). The window ends at EOF or 48 KiB either way, and `next_line` says where the rest starts |
| `offset` option | int | byte offset matching `line` at a pinned Commit (`--at`). Use the returned `next_offset`, or `0` for line 1. |
| `offset_proof` option | text | the returned `next_offset_proof` for a positive offset |

| Answer | Keys |
| --- | --- |
| short | `text` for text files, including an empty string, and `size`, the whole file's bytes. Other keys when set: `start_line`, `commit` (when paged), `next_line`, `next_offset`, `next_offset_proof`, `line_truncated`, `binary` |
| long | `text, next_line, next_offset, next_offset_proof, line_truncated, binary, size, commit, root, path, start_line, end_line` |
| call | a line window: `line`, `limit` and optional `offset` with `offset_proof`; writes one call-log line; MCP `work` |

`text` is the window's lines (an empty file is `""`); `next_line` and
`next_offset` give the next line and, when available, its byte offset.
`next_offset_proof` authenticates the byte offset and the validated text prefix.
`line_truncated` says a long line was cut. A file that is not text answers
`binary: true` instead of `text`. Every answer carries `size`, the whole
file's bytes, so a window that is not the whole text shows it: one read
answers at most about 48 KiB of text, and a caller that pipes one
`--json` answer on gets only that window. To take a whole file from another
Branch or Commit, copy it with `file cp --from` (no bytes leave the Store);
to read all of its text, page with `--line <next_line> --at <commit>` until
no `next_line` is left. The CLI numbers each displayed line and
prints the pinned next command (`--at`, `--offset`, `--offset-proof`, `--line`) on stderr. In
JSON, resume with `next_line` as `line`, `next_offset` as `offset`, `next_offset_proof` as `offset_proof`, and the returned
`commit` as `at`. The long form also includes `end_line`.

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs file read shop/api agent /README.md
     1	# x
$ layerfs file read shop/api agent /docs/a.txt --line 2 --limit 1 --detail --json
{"text":"two\n","next_line":null,"line_truncated":false,"binary":false,"size":8,"commit":"123bef1a0b054d1a99e54867b7d9aa77affb40ac0e6ebb9c2d55ca158db3bc19bd","root":"746473234fcd23a82857b1b05761ef2a9781d2076ad84d008d11e14562f2d2f2","path":"/docs/a.txt","start_line":2,"end_line":2}
```

### file.stat

A path's type, size and mode.

```text
CLI     layerfs file stat <project> <branch> <path> [--at C]
Node    await layerfs.file.stat(project, branch, path, { at })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `path` | text | an absolute path |
| `at` option | name | read as of this Commit: a full id, or a prefix of 8 or more characters |

| Answer | Keys |
| --- | --- |
| short | `type`, `size`, `mode` |
| long | `type, size, mode, commit, root, path, inode, modified_at` |
| call | writes one call-log line; MCP `admin` |

`type` is `file`, `dir` or `symlink`; `mode` is octal text (`"0644"`). The
long form adds `inode` (the entry's stable serial) and `modified_at`, the
saved modification time in UTC to the nanosecond, always with nine
fractional digits (`2026-12-02T00:22:21.136661629Z`), so two times that
differ below a second read apart (layerfs-project#280). The SDK answer
carries it as `modified_at` (ISO-8601 timestamp).

```console
$ layerfs file stat shop/api agent /docs/a.txt
{"type":"file","size":8,"mode":"0644"}
```

### file.list

A folder's entries.

```text
CLI     layerfs file list <project> <branch> <path> [--at C] [--limit 100] [--cursor C]
Node    await layerfs.file.list(project, branch, path, { at, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `path` | text | an absolute path of a folder |
| `at` option | name | read as of this Commit: a full id, or a prefix of 8 or more characters |
| `limit` option | int | the most rows in one page, 1 to 1000; default `100` |
| `cursor` option | text | the `next_cursor` of the page before; it carries the pinned Commit and the filters |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor` |
| long | `items, next_cursor, commit, root, path, skipped_hidden` |
| `items[]` short | `path`, `type` |
| `items[]` long | `path, type, inode` |
| call | pages by `limit` and `cursor`; writes one call-log line; MCP `work` |

A row is `{path, type}` (the listing reads no size or mode); the long row
adds `inode`. The long answer adds `skipped_hidden`, the entries
`project hide-path` hides. Resumed `file.list` cursors carry the last entry's
name (`afterName` / `nextAfterName`) so later pages seek directly in the
directory B-tree without re-scanning earlier entries; legacy numeric cursors
remain supported.

```console
$ layerfs file list shop/api agent /
{"items":[{"path":"/README.md","type":"file"},{"path":"/docs","type":"dir"}]}
```

### file.glob

Paths under a folder that match a glob.

```text
CLI     layerfs file glob <project> <branch> <pattern> [pattern ...] [path] [--exclude G] [--at C] [--limit 100] [--cursor C]
Node    await layerfs.file.glob(project, branch, pattern, path?, { patterns, exclude, at, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `pattern` | text | a glob |
| `path` | text | the folder searched; optional, default `/` |
| `patterns` option | JSON | more globs; a path matches when any glob does. Give them positionally in the CLI |
| `exclude` option | text | a glob of paths to leave out, such as node_modules |
| `at` option | name | read as of this Commit: a full id, or a prefix of 8 or more characters |
| `limit` option | int | the most rows in one page, 1 to 1000; default `100` |
| `cursor` option | text | the `next_cursor` of the page before; it carries the pinned Commit and the filters |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor` |
| long | `items, next_cursor, commit, root, path, skipped_hidden` |
| `items[]` short | `path`, `type` |
| `items[]` long | `path, type, inode` |
| call | pages by `limit` and `cursor`; writes one call-log line; MCP `work` |

A row is `{path, type}` as a `file list` entry is (`type` is `file`, `dir`
or `symlink`; the long row adds `inode`); before call surface 31 it was the
path as a plain string. A glob is in the `.lww` rules syntax and is matched
against the whole absolute path: one that holds a `/` is matched from `/`
whether or not it starts with one (`src/*.ts` is `/src/*.ts`, even with a
`path`), and one without a `/` matches a name at any depth (`*.md`). In the
CLI every word after the first pattern is one more pattern, except a last
word that starts with `/` and holds no `*`, `?` or `[`, which is the folder
`path`; the patterns travel as `patterns`, and the cursor carries them.
`--exclude` takes a glob in the `.lww` rules syntax that
matches a path or one of its folders, so `--exclude node_modules` leaves out
every `node_modules` folder and the walk does not enter it. In the long
answer, `skipped_hidden` counts the remaining matches hidden by
`project hide-path` across the full query. The count is independent of page
size and cursor position. Each call uses the project's current removal markers.
See the [Store visibility walk](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/visibility.rs).

```console
$ layerfs file glob shop/api agent '**/*.txt' '*.md' --json
{"items":[{"path":"/README.md","type":"file"},{"path":"/docs/a.txt","type":"file"}]}
```

### file.grep

Search one or more files or folders at a pinned snapshot.

```text
CLI     layerfs file grep <project> <branch> <pattern> [path ...] [--fixed] [-A N] [-B N] [-C N] [--files-only] [--count] [--include G] [--exclude G] [-i] [--at C] [--limit 100] [--cursor C]
Node    await layerfs.file.grep(project, branch, pattern, path?, { paths, fixed, before_context, after_context, context, files_only, count, include, exclude, ignore_case, at, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `pattern` | text | a regular expression, or literal text with `fixed` |
| `path` | text | an optional absolute file or folder. The default is `/` when no roots are given |
| `paths` option | JSON | additional absolute files or folders. Repeat paths positionally in the CLI |
| `fixed` option | bool | match literal text |
| `before_context`, `after_context`, `context` | int | up to 2,000 surrounding lines. CLI flags are `-B`, `-A`, and `-C`, respectively |
| `files_only`, `count` | bool | return matching paths or counts of matching lines per path |
| `include` option | text | search only paths that match this glob, such as *.ts |
| `exclude` option | text | a glob of paths to leave out, such as node_modules |
| `ignore_case` option | bool | match letters of either case; `-i` or `--ignore-case` in the CLI |
| `at` option | name | read as of this Commit: a full id, or a prefix of 8 or more characters |
| `limit` option | int | the most matching lines in one page, 1 to 1000; default `100` |
| `cursor` option | text | the `next_cursor` of the page before; it carries the pinned Commit and the filters |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor` |
| long | `items, next_cursor, commit, root, path, skipped_binary` |
| `items[]` short | always `path`. Line rows add `line`, `text` and where applicable `context` or `line_truncated`. Count rows add `count` |
| `items[]` long | `path, line, text, line_truncated, context, count` |
| call | pages by `limit` and `cursor`; writes one call-log line; MCP `work` |

Matching lines print as `path:line:text` and context lines as
`path-line-text`: every match answers its line, so the CLI accepts `-n` and
it changes nothing. A line longer than the displayed prefix is marked
`line_truncated`. Regex and context scans refuse lines beyond 1 MiB.
Resumed `file.grep` cursors carry keyset coordinates (`path`, optional `root`,
either `done: true` when the previous file finished or `offset`/`line` and
remaining `-A` `following` lines for mid-file splits, plus `skipped`), so later
pages do not re-scan earlier files or earlier bytes of a large file.
`--include` and `--exclude` use the same globs as `file glob`. The long
answer adds `skipped_binary`.
If a scan reaches a binary window, `--count` keeps matches from earlier
windows and `skipped_binary` includes that file.

```console
$ layerfs file grep shop/api agent 'two|three' /docs/a.txt /src
/docs/a.txt:2:two
```

### file.history

The Commits that changed one path, newest first.

```text
CLI     layerfs file history <project> <branch> <path> [--at C] [--traversal provenance] [--limit 100] [--cursor C]
Node    await layerfs.file.history(project, branch, path, { at, traversal, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `path` | text | an absolute path |
| `at` option | name | start at this Commit instead of the Branch's head: a full id, or a prefix of 8 or more characters |
| `traversal` option | text | `provenance` follows the path into the Branches it came from; `branch` stays on this Branch's own Commits; default `provenance` |
| `limit` option | int | the most rows in one page, 1 to 1000; default `100` |
| `cursor` option | text | the `next_cursor` of the page before; it carries the pinned Commit and the filters |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor` |
| long | `items, next_cursor, commit, root, path` |
| `items[]` short | `commit`, `change`; when set: `message` |
| `items[]` long | `commit, change, message, parent, created_at, type, size, mode, content, metadata, identity` |
| call | pages by `limit` and `cursor`; writes one call-log line; MCP `admin` |

The Commits that changed one path, newest first. A row is `{commit,
change}` with its `message`; `change` is `added`, `modified` or `removed`.
The long row adds `parent`, `created_at`, the path's `type`, `size` and
`mode` after the Commit, and which of `content`, `metadata` and `identity`
changed. A publication on `main` has no `message` or `created_at`.
`--traversal provenance` (the default) follows a path through merges into
the Branches it came from; `--traversal branch` stays on the Branch's own
Commits ([`paged/revision.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/paged/revision.rs)).
It was `file.revision`, removed with no alias.

```console
$ layerfs file history shop/api agent /docs/a.txt
{"items":[{"commit":"125470c85d202c48b9d6e8f7c9632e4981412d22596bb3cfd36c2eebe3e0ee3f00","change":"modified","message":"edit a"},{"commit":"32919f5590656a0ee8daeae5a82fe8a3ecd320349b661147c5bc3b7f912997ae6c","change":"added"}]}
```

### file.blame

The Commit that last changed each line of a text file.

```text
CLI     layerfs file blame <project> <branch> <path> [--at C] [--line 1] [--limit 2000]
Node    await layerfs.file.blame(project, branch, path, { at, line, limit })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `path` | text | an absolute path |
| `at` option | name | read as of this Commit: a full id, or a prefix of 8 or more characters |
| `line` option | int | the first line, 1-based; default `1` |
| `limit` option | int | the most lines, 1 to 2000; default `2000` |

| Answer | Keys |
| --- | --- |
| short | `ranges`, `commits`; when set: `next_line`, `partial` |
| long | `ranges, commits, next_line, partial, commit, root, path` |
| `ranges[]` short | `start`, `end`; when set: `commit` |
| `ranges[]` long | `start, end, commit` |
| `commits[]` short | `commit`; when set: `message` |
| `commits[]` long | `commit, message, created_at` |
| call | a line window: `line` and `limit`; writes one call-log line; MCP `admin` |

`ranges` are runs of lines with one owner (`{start, end, commit}`; a range
without `commit` has none found); `commits` lists each owner once
(`{commit, message}`; the long form adds `created_at`). `partial` says the
history budget ran out or a line was cut. Blame runs at immutable roots,
never at a live Workspace
([`text/blame.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/text/blame.rs)).

```console
$ layerfs file blame shop/api agent /docs/a.txt
{"ranges":[{"start":1,"end":1,"commit":"32919f5590656a0ee8daeae5a82fe8a3ecd320349b661147c5bc3b7f912997ae6c"},{"start":2,"end":2,"commit":"125470c85d202c48b9d6e8f7c9632e4981412d22596bb3cfd36c2eebe3e0ee3f00"}],"commits":[{"commit":"32919f5590656a0ee8daeae5a82fe8a3ecd320349b661147c5bc3b7f912997ae6c"},{"commit":"125470c85d202c48b9d6e8f7c9632e4981412d22596bb3cfd36c2eebe3e0ee3f00","message":"edit a"}]}
```

### file.write

Write a file; one Commit.

```text
CLI     layerfs file write <project> <branch> <path> [--mode M] [--create] [--expected C] [--unchanged-since C] [-m msg] [--from <file>] (content from stdin)
Node    await layerfs.file.write(project, branch, path, content, { mode, create, expected, unchanged_since, message })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `path` | text | an absolute path |
| `content` | content | the file's bytes, text or bytes; the shell reads stdin or `--from <file>` |
| `mode` option | text | permission bits in octal, such as 0644, spelled as `file stat` answers them; a new file is 0644 and an existing one keeps its mode |
| `create` option | bool | refuse `Conflict` if the path exists when the call starts: write only a new file; a file added there later refuses `Conflict` unless it holds the same bytes |
| `expected` option | name | refuse `Conflict` unless the Branch's head is this Commit when the call starts; a Commit that lands later merges with the change, and refuses `Conflict` only where it cannot merge |
| `unchanged_since` option | name | refuse `Conflict` if a path this call changes differs from this Commit (an id or a prefix of 8 or more characters, in the Branch's history) at the head the call starts on; a Commit that lands later merges, as for `expected` |
| `message` option | text | the Commit message; `-m` in the shell; default `Apply filesystem changes` |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `merged`, `overwritten`, `overwritten_count` |
| long | `commit, unchanged, merged, overwritten, overwritten_count, outcome, branch, parent, root, message, created_at` |
| call | writes one call-log line; MCP `work` |

Creates or replaces a file's whole content. In the shell the content comes
from stdin, or from `--from <file>`; a fourth positional is a wrong command
line (exit 2). The file is written in pieces of at most 65,519 bytes, and a
piece equal to what is there is not rewritten. Missing parents are created
with mode `0755`. A parent that is not a folder
or a folder at `path` is `InvalidInput`.

A whole-file write replaces what is at the head, which may be another
writer's newer version. On a shared Branch write a new file with `--create`
and replace a file with `--unchanged-since` the Commit it was read at
([path guards](#calls), the shared rules):

| Refusal | When | Next |
| --- | --- | --- |
| `Conflict` | `--create` and the path exists at the head: `<path> already exists at the head of Branch <branch>; nothing was committed`, `reason` `exists` | `commit` (the head), `conflicts` |
| `Conflict` | `--unchanged-since C` and the path changed since `C`: `1 path changed on Branch <branch> since <C>: <path>; nothing was committed`, `reason` `changed` | `commit` (the head), `conflicts` |

Run on macOS (`macos-host`) with a debug build (content on stdin):

```console
$ layerfs file write shop/api agent /src/new.js --create --json
{"commit":"12296eeb10fe4f5da81549d5c84091e4ac1e947fe9a41e7c2be4d51e5303adba67"}
$ layerfs file write shop/api agent /src/new.js --create --json
{"error":"Conflict","message":"/src/new.js already exists at the head of Branch agent; nothing was committed","commit":"12296eeb10fe4f5da81549d5c84091e4ac1e947fe9a41e7c2be4d51e5303adba67","conflicts":["/src/new.js"]}
```

Run on macOS (`macos-host`) with a debug build (content on stdin):

```console
$ layerfs file write shop/api agent /README.md -m 'Update the title'
{"commit":"12c19c069d2e56f16561e40ba8d85223b7ed0440c94027f0e6407eb9e185d2acf7"}
$ layerfs file write shop/api agent /README.md --detail
{"commit":"123bef1a0b054d1a99e54867b7d9aa77affb40ac0e6ebb9c2d55ca158db3bc19bd","unchanged":false,"merged":false,"overwritten":[],"overwritten_count":null,"outcome":"committed","branch":"agent","parent":"12c19c069d2e56f16561e40ba8d85223b7ed0440c94027f0e6407eb9e185d2acf7","root":"746473234fcd23a82857b1b05761ef2a9781d2076ad84d008d11e14562f2d2f2","message":"Apply filesystem changes","created_at":"2026-11-18T22:04:15Z"}
```

### file.edit

Apply replacement pairs to a file in one Commit. Each pair sees earlier
replacements. The SDK accepts text or matched lists of text for
`old_string` and `new_string`. A failed pair leaves the Branch unchanged.
The answer includes the head and a bounded `changed_lines` list with
`path`, `edit` (1-based), `op`, `line` and `text`. Line numbers refer to
each operation's before or after version. `changed_lines_omitted` indicates
an incomplete preview.

```text
CLI     layerfs file edit <project> <branch> <path> --old-string S ... --new-string S ... [--replace-all] [--expected C] [--unchanged-since C] [-m msg]
Node    await layerfs.file.edit(project, branch, path, { old_string, new_string, replace_all, expected, unchanged_since, message })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `path` | text | an absolute path |
| `old_string` option | text | the text to replace; required |
| `new_string` option | text | its replacement; required |
| `replace_all` option | bool | replace every occurrence instead of exactly one |
| `expected` option | name | refuse `Conflict` unless the Branch's head is this Commit when the call starts; a Commit that lands later merges with the change, and refuses `Conflict` only where it cannot merge |
| `unchanged_since` option | name | refuse `Conflict` if a path this call changes differs from this Commit (an id or a prefix of 8 or more characters, in the Branch's history) at the head the call starts on; a Commit that lands later merges, as for `expected` |
| `message` option | text | the Commit message; `-m` in the shell; default `Apply filesystem changes` |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `replaced`, `changed_lines`, `changed_lines_omitted`, `merged`, `overwritten`, `overwritten_count` |
| long | `commit, unchanged, replaced, changed_lines, changed_lines_omitted, merged, overwritten, overwritten_count, outcome, branch, parent, root, message, created_at` |
| call | writes one call-log line; MCP `work` |

The scan finds non-overlapping matches from left to right. A plain edit
requires exactly one match. `--replace-all` replaces all of them. The long
form reports the count as `replaced` (1 for a plain edit). The short form
shows it only when more than one match was replaced. The file is
scanned and its tail shifted in 128 KiB windows. Replace-all keeps
the byte offsets it needs to shift the tail ([`change/edit.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/edit.rs)).

**Large replacements.** Since v2.0.2, pass the entire replacement as
`new_string`. If it exceeds the [256 KiB write window](../../../../engine/crates/layerfs-overlay/src/contract/types.rs),
the [Store writes it in pieces](../../../../engine/crates/layerfs-store-service/src/filesystem/change/mutation.rs)
within the same Commit. There is no need to read and rewrite the whole file.
This Node example replaces the single occurrence of `two` with 300 KiB of text.

```js
import { file } from "@layerfs/node";

await file.edit("shop/api", "agent", "/docs/a.txt", {
  caller: "docs-example",
  old_string: "two",
  new_string: "x".repeat(300 * 1024),
});
```

The `v2.0.1` release predates this change. It rejects a single replacement
larger than 256 KiB with `InvalidInput`.

A refused edit can help locate the intended text. For multiple matches the
message lists the first eight distinct starting lines (1-based), with
`...` for more. `matches` counts non-overlapping occurrences, including
repeats on the same line. For example, `aa` matches twice in `aaaa`.
For no match it may show up to three numbered lines around the closest
match, using the existing text preview. It must fit one 128 KiB read
window. Tabs are shown as they are. When only one side ends its lines in
CRLF, the message says `closest match (its lines end in CRLF)`, or `LF`.
A tie or an exhausted search budget leaves the original message alone. These hints never select a replacement. The call log omits the
message.

With more than one pair, a refused pair is named first in the message,
`--old-string 2 of 3: the old text is not in /app.js`, and by its 0-based
`index` in the detail.

| Refusal | When | Next |
| --- | --- | --- |
| `NotFound` | the old text is not in the file (raised `NoMatch`), or the path is missing | |
| `InvalidInput` | the old text occurs more than once without `--replace-all` (`matches`, a count); the file is not text or not a file | `fix`: the same edit with `--replace-all` |

```console
$ layerfs file edit shop/api agent /docs/a.txt --old-string two --new-string three -m 'edit a'
{"commit":"125470c85d202c48b9d6e8f7c9632e4981412d22596bb3cfd36c2eebe3e0ee3f00"}
$ layerfs file edit shop/api agent /docs/a.txt --old-string nope --new-string three
{"error":"NotFound","message":"the old text is not in /docs/a.txt"}
```

### file.rm

Remove a path; one Commit.

```text
CLI     layerfs file rm <project> <branch> <path> [--recursive] [--expected C] [--unchanged-since C] [-m msg]
Node    await layerfs.file.rm(project, branch, path, { recursive, expected, unchanged_since, message })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `path` | text | an absolute path |
| `recursive` option | bool | remove a folder with everything in it |
| `expected` option | name | refuse `Conflict` unless the Branch's head is this Commit when the call starts; a Commit that lands later merges with the change, and refuses `Conflict` only where it cannot merge |
| `unchanged_since` option | name | refuse `Conflict` if a path this call changes differs from this Commit (an id or a prefix of 8 or more characters, in the Branch's history) at the head the call starts on; a Commit that lands later merges, as for `expected` |
| `message` option | text | the Commit message; `-m` in the shell; default `Apply filesystem changes` |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `merged`, `overwritten`, `overwritten_count` |
| long | `commit, unchanged, merged, overwritten, overwritten_count, outcome, branch, parent, root, message, created_at` |
| call | writes one call-log line; MCP `work` |

`/` is refused. A folder that is not empty needs `--recursive`
(`InvalidInput` with a `fix` that adds it); it is then removed depth first,
one page of entries per level at a time
([`change/recursive.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/recursive.rs)).

```console
$ layerfs file rm shop/api agent /src --recursive
{"commit":"1244862d14dfce305c52f94fea57d0a31815c22d7d7cb8d03f1568433a06200a65"}
```

### file.mkdir

Make a folder and its missing parents; one Commit.

```text
CLI     layerfs file mkdir <project> <branch> <path> [--mode M] [--expected C] [-m msg]
Node    await layerfs.file.mkdir(project, branch, path, { mode, expected, message })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `path` | text | an absolute path |
| `mode` option | text | permission bits of the folder when it is made, in octal, such as 0755; missing parents get 0755 |
| `expected` option | name | refuse `Conflict` unless the Branch's head is this Commit when the call starts; a Commit that lands later merges with the change, and refuses `Conflict` only where it cannot merge |
| `message` option | text | the Commit message; `-m` in the shell; default `Apply filesystem changes` |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `merged`, `overwritten`, `overwritten_count` |
| long | `commit, unchanged, merged, overwritten, overwritten_count, outcome, branch, parent, root, message, created_at` |
| call | writes one call-log line; MCP `admin` |

`--mode` applies to `path` only; missing parents get `0755`. An existing
folder keeps its mode and the call answers `unchanged`; a file or symlink at
`path` or at a parent is `InvalidInput`.

```console
$ layerfs file mkdir shop/api agent /src/lib
{"commit":"128ee09ba9808b5a908d949bf541bd24416f1283b6f3575fe4c15ce089a3246c09"}
```

### file.mv

Move a path; one Commit.

```text
CLI     layerfs file mv <project> <branch> <from> <to> [--expected C] [--unchanged-since C] [-m msg]
Node    await layerfs.file.mv(project, branch, from, to, { expected, unchanged_since, message })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `from` | text | the absolute path moved |
| `to` | text | the absolute path it moves to |
| `expected` option | name | refuse `Conflict` unless the Branch's head is this Commit when the call starts; a Commit that lands later merges with the change, and refuses `Conflict` only where it cannot merge |
| `unchanged_since` option | name | refuse `Conflict` if a path this call changes differs from this Commit (an id or a prefix of 8 or more characters, in the Branch's history) at the head the call starts on; a Commit that lands later merges, as for `expected` |
| `message` option | text | the Commit message; `-m` in the shell; default `Apply filesystem changes` |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `merged`, `overwritten`, `overwritten_count` |
| long | `commit, unchanged, merged, overwritten, overwritten_count, outcome, branch, parent, root, message, created_at` |
| call | writes one call-log line; MCP `work` |

One rename: the entry keeps its inode serial. `to` must not exist and must
not be `from` or under it (`Exists`, `InvalidInput`).

```console
$ layerfs file mv shop/api agent /src/lib/a.txt /src/lib/b.txt
{"commit":"126c1e9504d75d9d52ab2037db141f6ca96a8118de9519809ea01f3411e6fce4ed"}
```

### file.cp

Copy a path, a folder with everything in it; one Commit.

```text
CLI     layerfs file cp <project> <branch> <path> <to> [--from R] [--overwrite] [--expected C] [--unchanged-since C] [-m msg]
Node    await layerfs.file.cp(project, branch, path, to, { from, overwrite, expected, unchanged_since, message })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name, the one written |
| `path` | text | the absolute path copied |
| `to` | text | the absolute path of the copy |
| `from` option | name | copy `path` as this Branch, `main` or Commit (an id or a prefix of 8 or more characters; under a folder scope a full id only, any other value is a Branch of its namespace) holds it; the Branch's own head when left out |
| `overwrite` option | bool | replace what `to` holds instead of refusing `Exists` |
| `expected` option | name | refuse `Conflict` unless the Branch's head is this Commit when the call starts; a Commit that lands later merges with the change, and refuses `Conflict` only where it cannot merge |
| `unchanged_since` option | name | refuse `Conflict` if a path this call changes differs from this Commit (an id or a prefix of 8 or more characters, in the Branch's history) at the head the call starts on; a Commit that lands later merges, as for `expected` |
| `message` option | text | the Commit message; `-m` in the shell; default `Apply filesystem changes` |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `merged`, `overwritten`, `overwritten_count` |
| long | `commit, unchanged, merged, overwritten, overwritten_count, outcome, branch, parent, root, message, created_at` |
| call | writes one call-log line; MCP `admin` |

Copies a path, a folder with everything in it, with `mv`'s path rules. New
entries get new inode serials and keep their modes; a multiply linked
regular file (`namespace_refs` > 1 in the Workspace, `namespace_ref_count`
> 1 in the `from` tree) seen twice in one copy becomes a link to its first
copy, tracked in one private in-memory map held only for that copy (a
single-file root, directories, symlinks and single-name files are not
entered). Memory scales with the distinct multiply linked source inodes
encountered; because another name of one inode can lie outside the copied
subtree, the map can grow to one entry per copied file. The map is dropped
as soon as the copy succeeds or fails, releasing its ownership immediately
(process RSS can stay elevated while the allocator retains freed pages);
it touches no overlay operation record and queues no record reclaim.
Bytes are copied in 128 KiB windows, binary or text alike, inside the
Store: none pass through the caller.

With `--from R` the path is read from another tree. Under a folder scope,
a full 66-character Commit id stays unchanged. Every other value, including
`main` and short prefixes, names a Branch in the scope's namespace. Without
a scope, `R` is `main`, a Branch name, or a Commit id or prefix of 8 or more
characters, as for `commit diff`. The call resolves `R` once at the start to
the one Commit it stands at, and every byte is read from that Commit's
immutable tree, so a Branch that moves meanwhile cannot tear the copy. `to`
may then equal `path` (`take main's version`), and nothing under `path` in
the written Branch is read. An unknown `R` is `NotFound` (detail `code`
`NoSuchBranch`, or `NoSuchCommit` for an id), a path `R` does not hold
`NotFound` naming it (`/a.txt does not exist at main@32bec26c8d9fe7`), one
the project hides at `R` `NotFound` (raised `Removed`). The Commit that
follows chunks the copy as any write's, so the content objects `R` already
holds are reused, not stored again: a 200,000-byte binary copied to a new
path grew a test Store by 7 small objects (1,273 canonical bytes).

`to` must not exist, else `Exists`, unless `--overwrite`: a file copied
onto a file is refilled in place (its inode kept; only the windows that
differ are written, and its mode set to the source's), anything else at
`to` is removed with everything under it first. Without `--from`,
`--overwrite` refuses a `path` inside `to` (`InvalidInput`, `source and
destination overlap`). `--unchanged-since` covers `to`, with everything
under it; `path` is only read. A copy that leaves the Branch as it was
answers `unchanged`. The parent of `to` must exist, as without `--from`.

```console
$ layerfs file cp shop/api agent /docs/a.txt /src/lib/a.txt
{"commit":"12d6ccf6b37d590640d1bddd29622928ad04aa505886f8000d4c8b0bc56af0aa3c"}
$ layerfs file cp s/p task /big.txt /big.txt --from main --overwrite --unchanged-since "$H" --json
{"commit":"1287f36f5840b64b883a1e33d662dbcdd7f4894dd27f6a30f334904ebf61dc7203"}
```

### file.apply

Apply a unified diff or a list of changes as one Commit.

```text
CLI     layerfs file apply <project> <branch> [--expected C] [--unchanged-since C] [-m msg] [--patch [<file>|-]] [--from <file>]
Node    await layerfs.file.apply(project, branch, changes, { expected, unchanged_since, message })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch name |
| `changes` | JSON | a list of changes or unified diff text. The CLI accepts the diff with `--patch <file>` or `--patch -` |
| `expected` option | name | refuse `Conflict` unless the Branch's head is this Commit when the call starts; a Commit that lands later merges with the change, and refuses `Conflict` only where it cannot merge |
| `unchanged_since` option | name | refuse `Conflict` if a path this call changes differs from this Commit (an id or a prefix of 8 or more characters, in the Branch's history) at the head the call starts on; a Commit that lands later merges, as for `expected` |
| `message` option | text | the Commit message; `-m` in the shell; default `Apply filesystem changes` |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `merged`, `overwritten`, `overwritten_count`, `changed_lines`, `changed_lines_omitted` |
| long | `commit, unchanged, merged, overwritten, overwritten_count, outcome, branch, parent, root, message, created_at, changed_lines, changed_lines_omitted` |
| call | writes one call-log line; MCP `admin` |

A list of changes applied in order as one Commit: each change sees the ones
before it, and the first refused change stops the call with nothing
committed. The refusal keeps its own code; its message starts with the
change's 0-based index in the list and, when known, its `op` and path,
`changes[1] (edit /src/app.js): the old text is not in /src/app.js`, and its
detail carries `index`, `op` and `path` (a `cp` names the path copied and
an `mv` its `from` as `path`, with `to`). An `edit` can show the same [location hints](#fileedit)
as `file.edit`. Line numbers refer to the file after all preceding changes
in this call, even though the refusal discards them. An empty list commits
nothing and answers `unchanged`.
`layerfs help file apply` shows both input forms with an example of each.
Text output echoes the first 20 changed lines, then how many more; `--json`
answers every line the answer holds. In the shell
the JSON comes from stdin, or from `--from <file>`. A unified diff can
add, modify or delete UTF-8 regular files. The input and each target are
limited to 1 MiB. Each original line and hunk position must match exactly.
Use absolute project paths or standard Git `a/` and `b/` headers.
Non-standard `diff --git` headers whose two names differ (`git diff -R`,
`diff.mnemonicPrefix`, or mismatched custom or empty
`--src-prefix`/`--dst-prefix`, including single-side `x/f b/f` adds and
`a/f x/f` deletes) are refused `InvalidInput`. Identical `b/<path> b/<path>`
adds and `a/<path> a/<path>` deletes are also refused `InvalidInput`,
because `--no-prefix` (paths under `/b/` or `/a/`) and
`git diff --no-index --no-prefix a b` (targeting `/<path>`) emit the same
header; any other identical pair is read as `--no-prefix` (so
`--src-prefix=x/ --dst-prefix=x/` targets `/x/<path>`).
Patch additions and destination records for writes, copies and moves create
missing parents in the same Commit. A folder scope's ancestors must
already exist. The result includes the
same bounded numbered preview as `file.edit` for text edits and patches.

| `op` | Fields | Effect |
| --- | --- | --- |
| `write` | `path`, `content` (text or bytes), `mode` | create or replace a file |
| `edit` | `path`, `old_string`, `new_string`, `replace_all` | replace a text |
| `mkdir` | `path`, `mode` | make it and missing parents |
| `chmod` | `path`, `mode` | set permission bits |
| `rm` | `path`, `recursive` | remove a path; a folder that is not empty only with `recursive: true` |
| `cp` | `path`, `to`, `from`, `overwrite` | copy, keeping hard links: `file.cp`'s fields, `from` the Branch or Commit copied from; one without `path` is refused `InvalidInput` |
| `mv` | `from`, `to` | move |
| `patch` | `path`, `action` (`modify`, `add` or `delete`), `patch` (its hunks), `mode` (permission bits: an `add` or a `modify` sets them, a `delete` ignores them; the diff form gives them only for an added file) | one file of a unified diff, as the diff form gives it |

A change takes `op` and its own row's fields only, each once. A non-null
field from another row (such as `overwrite` on a `write`) gives `InvalidInput`
naming the field and listing the allowed fields. A repeated field in a Rust
change gives `InvalidInput` naming the duplicate. The CLI rejects repeated
JSON keys while reading the input. A known field given as `null` counts as
omitted. In particular, `"recursive": null` leaves `rm` non-recursive.
A field the table does not name is refused whatever its value
([`data/file/apply.rs`](../../../../control/crates/layerfs-store/src/data/file/apply.rs)).

For a [large replacement](#fileedit), keep one `op: "edit"` entry with the
full `new_string`. Since v2.0.2, all its pieces and the other changes in the
list share one Commit.

Run (content shown as in the [2.0.0 manual](../../../versioned/2.0.0/calls.md#file-14); not run for this page):

```bash
printf '%s' '[{"op":"write","path":"/b.txt","content":"b\n"},{"op":"mkdir","path":"/src"},{"op":"mv","from":"/docs/a.txt","to":"/src/a.txt"}]' \
  | layerfs file apply shop/api agent -m batch    # (not run)
```

## Family errors

| Error | When | Source |
| --- | --- | --- |
| `InvalidInput` | a bad argument, change or cursor; a write to `main` (raised `ReadOnly`); a folder where a file is needed, a binary file read as text, a non-empty folder without `--recursive`; a path outside a folder scope (`out of scope: path`); an `--unchanged-since` that is not a Commit id or a prefix of 8 or more characters | [`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs), [`families/args.rs`](../../../../engine/crates/layerfs-store-service/src/families/args.rs) |
| `NotFound` | the Store, project, Branch, Commit or path is missing; a path the project hides; an `--unchanged-since` Commit that is not in the Branch's history (raised `NotInHistory`) | [`resolve.rs`](../../../../control/crates/layerfs-store/src/admin/route/resolve.rs), [`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs) |
| `Exists` | `mv`, or `cp` without `--overwrite`, onto a path that exists | [`change/run.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/run.rs) |
| `Conflict` | the head is not `--expected`; a path the call changes changed since `--unchanged-since` (`reason` `changed`), or exists with `--create` (`reason` `exists`); or the Branch moved during the write and a changed path conflicts; nothing is committed; `commit` names the head and `conflicts` the paths (a head guard names none) | same, [`change/guard.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/guard.rs) |
| `Capacity` | the Store had no room, or the disk that holds the change filled up before the Commit; nothing was changed | same |
| `Failed` | a read failed, or a write failed before its Commit became visible (a lost connection, an unreadable object, a disk that filled up in the Commit): nothing was changed on the Branch, and the call may be made again | same |
| `Busy`, `Unresolved`, `Unavailable` | a move or remove holds the Store; the worker is not reached. A write's bind refused by a live Init, removal or compaction is `Busy` with the holder's `entity`, `phase` and `op` and the message "Branch B is busy: a live init at p (phase init, op …) holds it. Nothing was changed; retrying the call is safe once that operation ends"; an owner gone or uncertain is `Unresolved` ("Branch B is held by an earlier … whose owner is gone or uncertain. Nothing was changed; a retry meets it again until it is settled (`layerfs store repair-mount-holders`)") | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs), [`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs), [`src/lookup.rs`](../../../../engine/crates/layerfs-store-service/src/lookup.rs) `bind_admission` |
| `Unknown` | a read's worker answer was lost (call again); a write's Commit ended unknown or its answer was lost: the Commit may exist, so read `branch get` or `commit list` before writing again | [`change/run.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/run.rs), [`guest/client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs) |

## Related

- [branch family](branch.md), [commit family](commit.md) (`commit diff --path` compares one path between two Commits), [workspace family](workspace.md) for mounted writes.
- [Store calls](../../engine/store-calls/README.md), [reads](../../engine/store-calls/reads.md).
- [Errors and events](../calls/errors-and-events.md).
