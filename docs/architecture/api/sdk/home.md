# home family

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The `home` calls: set a home up on purpose, read its state and what this
build would use with it without changing anything, read and clear its call
log, check it and move it, within the [SDK](README.md). What interrupted operations
left on disk LayerFS removes itself (spec v20;
[Checks: leftovers](../../control/doctor/checks.md#leftovers)): there is no
call to list or remove it. `home.doctor` is one of
[the doctors](../../control/doctor/README.md).

| | |
| --- | --- |
| Source | [`crates/layerfs-api/src/families/home`](../../../../api/crates/layerfs-api/src/families/home) (one file per call), [`src/home/get.rs`](../../../../control/crates/layerfs-inspect/src/home/get.rs), [`src/home/relocate.rs`](../../../../control/crates/layerfs-inspect/src/home/relocate.rs), [`src/home/tree.rs`](../../../../control/crates/layerfs-inspect/src/home/tree.rs), [`src/log/calls.rs`](../../../../control/crates/layerfs-home/src/log/calls.rs), [`layerfs-home/src/record/generation.rs`](../../../../control/crates/layerfs-home/src/record/generation.rs) |
| Runs by default | the caller's process; `doctor` also asks each running machine's worker. `init`, `get`, `doctor` and `move` are not opened by the dispatcher (`Call.opens` is false): `init` opens the home itself, the others never do. `get`, `log`, `clear_log` and `move` are `quiet`: they write no call-log line |
| Design | [Home](../../control/home/README.md), [opening a home](../../control/home/README.md#opening-a-home), [Doctors](../../control/doctor/README.md) |
| Clients | `layerfs.home` is this family (`layerfs.home.get()`, `layerfs.home.init()`); a client's home is the one given to `client()` and is no field of it |

## Calls

```text
 home.get        reads layerfs.json, the folder's mode, the generation file,
                 bundle.json, the host machine's record and the daemon file -> changes nothing
   --with platforms   the platforms this computer supports
   --with tree        the home's records: machines > Stores, Sandboxes; buckets
 home.init       home::open (create an empty home; an older one refused),
                 or --adopt for a home whose data is there but whose
                 layerfs.json is missing          -> {outcome: created | adopted | unchanged}
 home.doctor     the home's own checks, then each machine, PostgreSQL Store
                 and bucket, shallowly                    -> the doctor report
 home.move <to>  under the home lock, nothing running: rename the home's own
                 entries into <to>, rewrite the paths records hold
                                         -> {home: <to>, left: client folders}

 every other call ---- one line when it ends ----> <home>/trace/calls.jsonl
                                                    (calls.1.jsonl past 16 MiB)
 home.log        (filters, newest first, by cursor) <------- reads both files
 home.clear_log  (truncate calls.jsonl, remove calls.1.jsonl) -> {ok}
```

| Call | Short form | Long form |
| --- | --- | --- |
| [`home.init`](#homeinit) | `{ home }` + `unchanged` when true, and `id`, `id_source`, `warnings` for an adopted home | `{ home, unchanged, outcome, layout, version, id, id_source, warnings }` |
| [`home.get`](#homeget) | `{ home, state, version }` + `generation`, `reason`, `fix` when news | `{ home, state, version, generation, reason, fix, message, layout, mode, bundle, daemon, cache }` |
| [`home.log`](#homelog) | `{ items }` + `next_cursor` when there is a next page | `{ items, next_cursor, skipped }` |
| [`home.clear_log`](#homeclear_log) | `{ ok: true }` | `{ ok, outcome: "cleared", line_count }` |
| [`home.doctor`](#homedoctor) | `{ ok: true }` or `{ id: "home", … }` with paths to findings | `{ id: "home", status, observed_at, took_ms, … }` with all walked nodes |
| [`home.move`](#homemove) | `{ home }` + `left` when anything stayed | `{ home, from, outcome: "moved", moved, left, rewritten }` |

All six are `admin` in the MCP server.

### home.init

Create this home, or adopt one whose data is there but whose `layerfs.json`
is missing; a current home is left as it is.

```text
CLI     layerfs home init [--adopt]
Node    await layerfs.home.init({ adopt })
```

| Answer | Keys |
| --- | --- |
| short | `home`; when set: `unchanged`; for an adopted home also `id`, `id_source`, `warnings` |
| long | `home, unchanged, outcome, layout, version, id, id_source, warnings` |
| call | writes one call-log line; MCP `admin` |

Makes the home ready for calls, as the first call of any other kind does: an
empty or missing folder is created (0700, `layerfs.json`, `machine/macos-host/` or `machine/linux-host/`
and `machine/docker/` with the `machine` feature). A current home is left
as it is. `outcome` is `created`, `unchanged` or `adopted`; `version` is
this build's version and `layout` the home's layout. It writes one call-log
line, and the records it writes move the generation. Nothing is converted
(owner, 2026-11-19).

A home that lost its `layerfs.json` is not empty and not foreign: its own
data (`store/`, `machine/`, `sandbox/`, `backup/`, `secret/`, `trace/`,
`log/`, `incoming/`, `generation`, with at least one machine, Store or
Sandbox record that decodes) is there without a marker. Every call
on it is refused `Unsupported` with the fix `layerfs home init --adopt`,
writing nothing; with `--adopt` the call takes the home lock, detects the
folder again, writes `layerfs.json` only and audits it read only. The id is
the whole home id the machine records keep (`home_id`, written by this
build; `id_source: "records"`). Records an earlier build made keep only a
provider-name prefix — a machine's `vm_name` or a Sandbox daemon's name,
`layerfs-<16 hex>-` or the earlier eight-hex forms — so their id is the
longest prefix they agree on plus a random tail (`"prefix"`); with no such
record it is a fresh random id (`"fresh"`). Records that
disagree or cannot be read are refused `Failed` and no marker is written
(the home lock, `layerfs.lock`, may be).
`warnings` reports a missing or unreadable part or `*/record.json`, a part
not 0700, a temporary a killed init left, and an `incoming/init-*` copy. The
data is never moved, rewritten or initialized. Only a `prefix` id differs
from the home's old one, so only then will an older backup's
`layerfs-exported-from` not match.

Refused `InvalidInput` inside a machine's worker root this process serves;
`Unsupported` for a folder that is not a LayerFS 2.0 home (a `layerfs.json`
of another layout, or stray files with no `layerfs.json`),
with the fix `mv <home> <home>.old && layerfs home init`, writing nothing;
`Unsupported` for a home whose data is there but whose marker is missing
without `--adopt`, with the fix `layerfs home init --adopt`; `Unsupported`
for a machine's worker root this process does not serve, with the fix
`unset LAYERFS_HOME` and never `mv` or `home init`, writing nothing; and as
opening a home is refused otherwise (an unreadable `layerfs.json` is
`Failed`) ([opening a home](../../control/home/README.md#opening-a-home)).

```console
$ layerfs home init
{"home":"/tmp/demo/home"}
$ layerfs home init --adopt
{"home":"/tmp/demo/home","id":"2f51a567b6f153b6e914393cab0904b6","id_source":"records","warnings":["…"]}
```

### home.get

The home's state and build; with --with, the platforms this computer supports or the tree of everything in the home.

```text
CLI     layerfs home get [--with platforms,tree]
Node    await layerfs.home.get({ with })
```

| Answer | Keys |
| --- | --- |
| short | `home`, `state`, `version`; when set: `generation`, `reason`, `fix` |
| long | `home, state, version, generation, reason, fix, message, layout, mode, bundle, daemon, cache` |
| `--with platforms` | adds `host`, `items` |
| `--with tree` | adds `machines`, `stores`, `buckets` |
| call | writes no call-log line; MCP `admin` |

The home's state and what this build would use with it. It reads files only
(no process, Docker, network, lock or call-log line), so a client can poll it,
and it answers for a home that does not exist yet, creating nothing.

| Field | Meaning |
| --- | --- |
| `home` | the home's path |
| `state`, `reason`, `fix` | `ready`, or `broken` with why and the one shell line that fixes it ([`state.rs`](../../../../control/crates/layerfs-home/src/reply/state.rs)): `missing` (no folder, or one holding only `layerfs.lock`, the integration folders `runtime/`, `job/`, `stat/`, `preset/` and `.DS_Store`; `layerfs home init`; or a home whose data is there but whose `layerfs.json` is missing, `layerfs home init --adopt`), `outdated` (a folder that is not a LayerFS 2.0 home: a `layerfs.json` of another layout, or other files and no `layerfs.json`; `mv <home> <home>.old && layerfs home init`), `unsupported` (a machine's worker root, its data disk's content; `unset LAYERFS_HOME`, never `mv` or `home init`), `failed` (a `layerfs.json` this build cannot read; `message` says why; no fix line) |
| `version` | this build's version |
| `generation` | the home's [generation](../../control/home/README.md#the-generation-counter): a number that moves when a record is written or removed and never for a read. Null unless the home is ready |
| `message` | a sentence saying what is wrong, null when ready |
| `layout`, `mode` | the layout `layerfs.json` records, and the folder's permission bits as text (`"0700"`); `layout` is null for a missing or foreign home, `mode` when there is no folder. Whether the mode is owner-only is the doctor's finding, not this call's |
| `bundle` | The Linux bundle this build would deploy: `{ path, source, present, commit, dirty, matches }`; `source` is `runtime` (the build's own, `bundle/linux-<arch>` beside the `bin/` the running `layerfs` sits in, links resolved) or `env:LAYERFS_BUILD` (the build folder the internal setting names, for a process that sits in no build folder, such as node or a test binary; a `layerfs` with a sealed bundle beside it ignores it); there is no cache place; `commit` and `dirty` from `bundle.json` `source` |
| `daemon` | macOS: `macos-host`'s daemon, `{ path, source, present, commit, dirty, matches }`, `source` `default` (the `layerfs-daemon` beside the running `layerfs`) or `env:LAYERFS_BUILD` (`bin/layerfs-daemon` of the build folder the internal setting names); a `daemon` an older home's record holds is ignored. Null elsewhere |
| `cache` | `{ path }`: `XDG_CACHE_HOME`, else `~/.cache` |

What is wrong with a bundle, a daemon or the folder's mode is the home
doctor's to report; this call answers the facts. `matches` compares a part
with the build making the call: false when the commits differ, true when
they are equal and both trees were clean, null when either commit is unknown
or a tree was dirty. The build's commit is the one the build tools set
(`LAYERFS_BUILD_COMMIT`, `tools/linux_bundle.py`); a plain `cargo build` names
none, so its answers are null. The daemon's commit is the text after
`layerfs-build-identity:` in its file, stamped by its build script the same
way; `tools/linux_bundle.py` writes the bundle's `source.dirty`. A mismatch
is reported, not refused: a bundle from another commit with the same worker
protocol still starts.

**`--with platforms`** adds `platforms: { host, items }`: `host` is this
computer's system and `items` one row per platform this build knows (under
ten, not paged). A row's short form is `{ platform, ready }` with `missing`
when it is not empty; `ready` stays when false. Its long form is `platform,
how, backend, route, sqlite, postgresql, ready, missing, version, options,
description, socket, candidates`. It needs no home; a build without the
`machine` feature (a machine's worker) refuses it `Unsupported`. The rows
were `machine.platforms`, removed with no alias.

**`--with tree`** adds `tree: { machines, stores, buckets }` from the home's
records only ([`tree.rs`](../../../../control/crates/layerfs-inspect/src/home/tree.rs)):
it dials nothing, and is null unless the home is ready.

| Node | Long form | Short form |
| --- | --- | --- |
| machine | `machine, platform, cpus, memory_bytes, state, op, reason, fix, stores, sandboxes` | `machine`, `platform`; its state and companion unless ready; `cpus`, `memory_bytes`, `stores` and `sandboxes` when set |
| Store | `store, engine, projects, machines, state, op, blocked_by, reason, fix` | `store`, `engine`; `projects` and `machines` (the attached machines' names) unless empty; its state unless ready |
| Sandbox | `sandbox, project, image, workspaces, workspaces_not_listed, state, op, blocked_by, reason, fix` | `sandbox`, `project`; `image`, `workspaces` (`[{ workspace, branch }]`) unless empty; `workspaces_not_listed` when true; its state unless ready |
| bucket | `bucket, provider, url, access_key` | `bucket`, `provider` |

A bucket's `url` is the URL `backup connect` was given (`r2://<account>/<bucket>/<prefix>`,
with `?jurisdiction=`, or `http(s)://<host>/<bucket>/<prefix>`) and its
`access_key` is the key's id, both from its record and null where the record
cannot be read or names none; the key's secret is never answered.

A sqlite Store is under its machine; a PostgreSQL Store lives on no machine
and is in the top-level `stores`, with `machines` naming the machines
attached to it (`store attach`); `store get` answers each one's reach. A Sandbox's `workspaces` are listed
only where the home keeps their records (on the host machine, or a Sandbox reached
directly); otherwise `workspaces_not_listed` is true, and for a blocked
Sandbox `workspaces` is null. States come from the records: a recorded
operation whose process lives is `busy` with `op { name, phase, started_at }`,
one whose process is gone with its outcome unknown is `broken` `unresolved`;
a machine of a removed platform is `broken` `unsupported`; a machine recorded
stopped is `stopped`; a machine that only a Store or Sandbox names is listed
too (the host machine ready and `docker` stopped, which exist with or without a
record; any other `broken` `missing`), so nothing is left out of the tree; a
Sandbox recorded gone is `broken` `missing`. A Store or Sandbox on a machine
that is not ready is `blocked`, `blocked_by { machine, reason }` naming it. A
live probe is `machine get --with live`'s and `store get --with live`'s, not
this call's.

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs home get
{"home":"/tmp/demo/home","state":"ready","version":"2.0.0","generation":2}
$ layerfs home get --with tree
{"home":"/tmp/demo/home","state":"ready","version":"2.0.0","generation":43,"tree":{"machines":[{"machine":"docker","platform":"docker","state":"stopped"},{"machine":"macos-host","platform":"host","stores":[{"store":"shop","engine":"sqlite","projects":["api"]}]}],"stores":[],"buckets":[]}}
$ layerfs home get --with platforms
{"home":"/tmp/demo/home","state":"ready","version":"2.0.0","generation":43,"platforms":{"host":"macos","items":[{"platform":"host","ready":true},{"platform":"docker","ready":true},{"platform":"apple-container","ready":true},{"platform":"lima","ready":true}]}}
$ layerfs home get --with live
layerfs: home.get: --with names `live`; this call takes platforms, tree
```

The last is a wrong command line (exit 2); from Node the same
request is refused `InvalidInput`.

### home.log

The calls made against this home, newest first.

```text
CLI     layerfs home log [--call C] [--project P] [--client C] [--tag T] [--store S] [--outcome O] [--by callers] [--workspace W] [--not-by callers]... [--not-tag T]... [--untagged] [--writes] [--since T] [--limit 200] [--cursor C]
Node    await layerfs.home.log({ call, project, client, tag, store, outcome, by, workspace, not_by, not_tag, untagged, writes, since, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `call` option | text | only this call: a family alone (`file`), or `family.call` (`file.write`) |
| `project` option | project | only calls that named this project |
| `client` option | name | only calls from this front end: cli, node or rust |
| `tag` option | text | only calls made with this log tag: the whole tag, or a prefix that ends in `:` |
| `store` option | name | only calls that named this Store: one of its projects, the Store argument of a `store` or `backup` call, or the value of `--store` |
| `outcome` option | text | only calls with this outcome word or refusal code |
| `by` option | text | only calls made by these callers: a whole caller, a prefix ending in `_` that also matches the bare name, or a comma list |
| `workspace` option | text | only calls that named this Workspace, by handle or 64-hex id |
| `not_by` option | text, repeatable | leave out calls by these callers, each matched as `by` matches |
| `not_tag` option | text, repeatable | leave out calls made with this log tag: the whole tag, or a prefix that ends in `:` |
| `untagged` option | bool | only calls made with no log tag |
| `writes` option | bool | only calls of the write class, whatever their outcome |
| `since` option | int | only calls at or after this time, in milliseconds since 1970, as today |
| `limit` option | int | the most lines in one page, 1 to 1000; default `200`; a page ends early only past 1 MiB of stored lines |
| `cursor` option | text | the `next_cursor` of the page before; it carries the filters |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor` |
| long | `items, next_cursor, skipped` |
| `items[]` short | `call`, `outcome`, `logged_at`, `caller`; when set: `project`, `error` |
| `items[]` long | `call, outcome, logged_at, caller, project, error, duration_ms, client, argv, commit, tag, workspace, workspace_id, sandbox, exit_code, fast_forward` |
| call | pages by `limit` and `cursor`; writes no call-log line; MCP `admin` |

The calls made against this home, newest first, from `trace/calls.jsonl`
then `trace/calls.1.jsonl`. Every option given must match.

| Option | Rule |
| --- | --- |
| `call` | `family` or `family.call` (`file`, `file.write`; `-` and `_` are the same) |
| `project` | lines whose `argv` names this project |
| `client` | `cli`, `node` or `rust` (a line from before the Python binding was removed may say `python`) |
| `tag` | an exact tag, or a prefix ending in `:` |
| `store` | a word of the line's `argv` after the call: a project `<store>/<name>` of this Store, the Store argument of a `store` call (its first positional), of `backup create` (the first) or of `backup restore` (the third), or the word after `--store`; a machine or bucket of the same name does not match. A word shaped like a project (a path `src/x` matches a Store `src`) counts, as it does for `project`. No project list is read, so a removed project's calls still match; a Workspace call that names only its handle does not (match it with `workspace`). Refused `InvalidInput` when it is no Store name |
| `outcome` | a row's `outcome` (`ok`, `refused`, a result's word such as `committed`) or its `error` (a public refusal code) |
| `by` | each comma-separated entry matches the whole caller; one ending in `_` also matches the bare name without that `_` |
| `workspace` | the line's Workspace handle, or its 64-hex `workspace_id` |
| `not_by` | leaves out a line whose caller matches an entry as `by` matches it; a comma list, and the option may repeat (the entries add up); a line with no caller stays |
| `not_tag` | leaves out a line whose tag is an entry, or starts with one ending in `:`; the option may repeat; a line with no tag stays; an entry that is empty, over 128 bytes or holds a control character is refused `InvalidInput` |
| `untagged` | only lines with no tag; refused `InvalidInput` with `tag` |
| `writes` | only calls whose table entry is of the write class (the table's `writes`, true for every call but the read class, such as the lists, gets, reads, trees, doctors, logs, stats and verifies; `form.writes` says it for each call. A read may still refresh a recorded state or reason, as `sandbox.get` and `machine.get`/`list --with live` do, or export to a host folder, as `project.export` does), refused ones included; the class is this build's, applied at read time, so older lines are classed too, and a call this build does not know is left out |
| `since` | lines that started at or after this time (ms since 1970) |
| `limit` | 1 to 1000 (`MAX_LIMIT`); default 200 (`DEFAULT_LIMIT`) |
| `cursor` | `next_cursor` from a previous page |

A stored line is `{ v, at, ms, client, argv, outcome, kind?, commit?, layer?,
tag?, caller?, workspace?, workspace_id?, sandbox?, exit_code?, fast_forward? }` ([the call log](../calls/README.md#the-call-log)). A row answers it
as:

| Row key | From the line |
| --- | --- |
| `call` | `family.call`, from the first two words of `argv` |
| `outcome` | `refused` for a refused call; else the line's `kind` in snake_case (`Committed` → `committed`); else `ok` |
| `logged_at` | `at`, as UTC text to the second (`2026-11-18T09:16:59Z`) |
| `project` | the first `<store>/<project>` word of `argv`, or null |
| `error` | a refused call's code, folded to its public one; null otherwise |
| `duration_ms`, `client`, `argv`, `commit`, `tag` | `ms`, `client`, `argv` (redacted arguments as byte counts), `commit`, `tag` |
| `caller` | the checked caller of the call, whole; null when the call was refused before one was read |
| `workspace`, `workspace_id`, `sandbox` | the Workspace the call named or resolved, its record id, and its Sandbox; null when none applied |
| `exit_code`, `fast_forward` | the answer's exit code of `workspace.exec`, or fast-forward flag of `branch.merge`; null otherwise |

`skipped` (long form) counts lines of the page that do not parse (a torn
tail after a crash), which are never answered. A page ends at `limit` rows,
or early past 1 MiB of stored lines (`PAGE_BYTES`, so a page of 1000 lines
of up to 1 KiB each is whole), with a cursor: a
page shorter than `limit` with a `next_cursor` is that budget, never a
partial scan. The filters are applied while the log is read, however far
back the next match is. `next_cursor` carries
the call it is for and the filters that made it: a later call may leave the
filters out, a filter given again must be the same, and a cursor of another
call is refused. Errors: `InvalidInput` (a bad option, `limit` out of range,
a malformed cursor, a cursor given with other filters, or a stale one: "the
cursor is stale (the call log was rotated or cleared); read from the
start"); `Failed` (a log file cannot be read).

```console
$ layerfs home log --limit 3
{"items":[{"call":"home.doctor","outcome":"ok","logged_at":"2026-11-19T03:50:01Z"},{"call":"home.doctor","outcome":"ok","logged_at":"2026-11-19T03:50:01Z"},{"call":"home.doctor","outcome":"ok","logged_at":"2026-11-19T03:50:01Z"}],"next_cursor":"eyJmb3IiOiJob21lLmxvZyIsImF0IjoiYzEuMC40M2U4NjgwOC45NjMzMWYxOWRiMzQxZGIwLjY4In0"}
```

It was `logs.list`, removed with no alias (the shell's `--op` is `--call`).

### home.clear_log

Clear this home's call log.

```text
CLI     layerfs home clear-log
Node    await layerfs.home.clear_log()
```

| Answer | Keys |
| --- | --- |
| short | `ok` |
| long | `ok, outcome, line_count` |
| call | writes no call-log line; MCP `admin` |

Clears the call log: truncates `trace/calls.jsonl` in place and removes
`trace/calls.1.jsonl`. Machine and Sandbox logs are not touched.
`line_count` (long form) is the lines both files held, torn ones included.
It holds `trace/calls.lock`, waiting for it, so a line another process
writes meanwhile lands before or after the clear and is never torn. A
`home.log` cursor from before the clear is stale afterwards. Error: `Failed`
(the lock or a file cannot be opened, truncated or removed). It was
`logs.reset`, removed with no alias.

### home.doctor

```text
layerfs home doctor [--full] [--progress] [--detail] [--fail-on STATUS]
layerfs.home.doctor({ full: true, detail: true, signal })
```

Check the home and its machines, Stores and buckets.
The default checks one level of children. `--full` checks all descendants.

The short answer is `{"ok":true}` when every node is `ok` or `notice`.
Otherwise it includes the paths to findings. The root is identified by
`"id":"home"`. A detailed answer includes every walked node, a rollup where
children were walked or a list could not be read, and the root's observation
time and duration. Child lists appear when they contain entries. In the CLI,
`--fail-on` chooses the finding status that exits 1. An SDK abort returns
the partial report. See the [finding contract](../../control/doctor/findings.md).

Source: [`home.doctor`](../../../../api/crates/layerfs-api/src/families/home/doctor.rs).

### home.move

Move this home into another folder on the same filesystem; client folders stay.

```text
CLI     layerfs home move <to>
Node    await layerfs.home.move(to)
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `to` | text | absolute, no `..`; a new or empty folder whose parent exists, on the home's filesystem, not inside one of the home's own entries |

| Answer | Keys |
| --- | --- |
| short | `home`; when set: `left` |
| long | `home, from, outcome, moved, left, rewritten` |
| call | writes no call-log line; MCP `admin` |

The supported way to move a home, such as a legacy `~/.layerfs` into
`~/.layerfs/home`, the default home since 2026-11-28
([opening a home](../../control/home/README.md#the-default-home)). Under
the home lock it renames the home's own top-level entries (`moved`:
LayerFS's names and the integration folders `runtime/`, `job/`, `stat/`,
`preset/`) one by one into `<to>`, `layerfs.json` last, so `<to>` may sit
inside the old folder. Every other entry, a client's `dsh/` or `connect/`,
stays where it is (`left`). Then it rewrites the absolute paths into moved
entries that records hold (`rewritten`, paths relative to the new home): a
machine record's `daemon` and `image_archive`, every text in a Sandbox
record's `daemon` (layout 3) and `environment`, the `directory`, `inner`
and `labels` of each of its Store daemons' records
(`sandbox/<n>/daemon/<store>/record.json`, records layout 4), each run
folder's `owner` marker. A path into a folder
that stayed is left as it is. It never copies: a copy would keep the id and
drive the same machines.

| Refused | Code | Before any effect |
| --- | --- | --- |
| no home there; a foreign folder; a LayerFS root opened as a home | `NotFound`; `Unsupported`; `InvalidInput` | yes |
| an older layout | `InvalidInput`, fix `layerfs home init` | yes |
| `<to>` relative, holding `..`, inside a moved entry, or its parent missing | `InvalidInput` | yes |
| `<to>` not empty | `Exists` | yes |
| `<to>` on another filesystem | `Unsupported` | yes |
| an open host-machine Sandbox (its record has a runtime `id` or an `op`; the built-in host environment only while a daemon of it is not gone: a gone one holds nothing, a busy one holds, one-root §3.4a) | `InUse`, fix `layerfs sandbox remove <name>` for each other one, chained; never for the host environment, which is never removed: the message says what frees it ([`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) `freed_by`) | yes |
| a live Store lease, the host worker running, or a backup restore downloading into the home (the lock of its folder under `store/` is held) | `InUse` | yes |
| a rename fails | `Failed`; the entries already moved are put back | the move is undone |
| a path cannot be rewritten | `Failed`, naming the new home | the home has moved |

It writes no call-log line: the home it names is gone from that path when it
ends. Run on macOS with a release build, a legacy home beside a client's
folder:

```console
$ layerfs home move ~/.layerfs/home
{"home":"/Users/me/.layerfs/home","left":["dsh"]}
$ layerfs home doctor
{"ok":true}
```

`home.leftovers` and `home.prune` were removed in spec v20 (owner
2026-11-19) with no alias: `layerfs home leftovers` and `layerfs home prune`
exit 2. LayerFS removes what interrupted operations left itself, at fixed
points in later calls and only where it can prove nothing owns it; each
removal is a line of `log/sweep.jsonl`
([Checks: leftovers](../../control/doctor/checks.md#leftovers)).

## Related

- [Home](../../control/home/README.md), [opening a home](../../control/home/README.md#opening-a-home).
- [Doctors](../../control/doctor/README.md), [checks](../../control/doctor/checks.md).
- [Calls: the call log](../calls/README.md#the-call-log).
