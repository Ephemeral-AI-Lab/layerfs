# home calls

> **Status:** Current general guide for the LayerFS 2.0 call surface. Part of
> the `layerfs-js-sdk` skill. Outputs marked "seen" were printed by the built
> `layerfs` command on a throwaway home on 2026-11-18 (the home's path is
> `/tmp/demo/home`); the rest is from the table, the spec rows and the
> manual. 1.x `logs.list` and `logs.reset` are `home.log` and
> `home.clear_log`; `doctor.fix` is gone (LayerFS removes leftovers itself); the `logs` and `doctor`
> families are gone, with no alias. An agent working on a project rarely
> needs this family; a folder scope refuses it.

```js
home.init({ adopt })            // { adopt: true } writes the marker for a home whose data is there
home.get({ with: ["platforms", "tree"] })
home.log({ call, project, client, tag, store, outcome, by, workspace, not_by, not_tag, untagged, writes, since, limit, cursor })
home.clear_log()
home.doctor({ full, on_progress })
home.move(to)
```

The home is found in the LayerFS root, `LAYERFS_ROOT` (default
`~/.layerfs`), or the `root` of `layerfs.client({ root })`: it is
`<root>/home`, or the root while it holds `layerfs.json` (a legacy home,
which `home.move` moves into `<root>/home`). Its layout and settings are in the manual's
[home page](../../../../../docs/versioned/2.0.0/home.md).

## `home.init` and `home.get`

`init` creates the home and leaves a current home as it is. Short:
`{ home }`, with `unchanged: true` for a current home; long `outcome` is
`created`, `unchanged` or `adopted`. A folder that is not a LayerFS 2.0 home
(an older LayerFS's included) is not converted or written: it is refused
`Unsupported` with the `fix` `mv <home> <home>.old && layerfs home init`,
which moves it aside and makes a new home.

A real home whose data is there (only a home's own entries, `store/`,
`machine/`, `sandbox/`, `backup/`, `secret/`, `trace/`, `log/`, `incoming/`,
`generation`, and at least one machine, Store or Sandbox record that
decodes; folder names alone prove nothing) but whose `layerfs.json` is
missing is not empty and not foreign: it is refused `Unsupported` with
`fix: layerfs home init --adopt` (never `mv`). With `adopt: true` the call
writes the marker and nothing else: the id is the whole home id its machine records keep (`id_source: "records"`); for records an earlier build made, which keep only a provider-name prefix, it is the longest prefix they agree on plus a random tail (`"prefix"`); fresh when no record names the home (`"fresh"`);
`warnings` is a read only audit (missing/unreadable parts and records, a
part not 0700, a leftover temporary, an `incoming/init-*` copy); records
that disagree or cannot be read are refused. The data is never moved or
rewritten. Only a `prefix` id differs from the old one, so only then will an
older backup's `layerfs-exported-from` not match. `mv` is only for when you
do not want the data.

`get` answers the home's state and build. Short: `{ home, state, version }`,
with `generation` when ready (a counter that moves each time a record of the
home is written or removed; a caller that kept a tree reads it again only
when the number differs), and `reason` and `fix` when broken. Long adds
`message`, `layout`, `mode`, `bundle`, `daemon` and `cache`.

```bash
$ layerfs home get                                                             # seen, before init
{"home":"/tmp/demo/home","state":"broken","version":"2.0.0","reason":"missing","fix":"layerfs home init"}
$ layerfs home init                                                            # seen
{"home":"/tmp/demo/home"}
$ layerfs home get                                                             # seen
{"home":"/tmp/demo/home","state":"ready","version":"2.0.0","generation":2}
```

Sections:

- `with: ["platforms"]` adds `platforms: { host, items }`, one row per
  platform this build knows (short `{ platform, ready }`, with `missing`).
  It was 1.x `machine.platforms`.
- `with: ["tree"]` adds `tree: { machines, stores, buckets }` from the
  home's records only: each machine with its sqlite `stores` and its
  `sandboxes`, the PostgreSQL Stores (on no machine) and the buckets; a node's
  state shows only when it is not `ready`.

```bash
$ layerfs home get --with tree                                                 # seen
{"home":"/tmp/demo/home","state":"ready","version":"2.0.0","generation":43,"tree":{"machines":[{"machine":"docker","platform":"docker","state":"stopped"},{"machine":"native","platform":"native","stores":[{"store":"shop","engine":"sqlite","projects":["api"]}]}],"stores":[],"buckets":[]}}
$ layerfs home get --with platforms                                            # seen
{"home":"/tmp/demo/home","state":"ready","version":"2.0.0","generation":43,"platforms":{"host":"macos","items":[{"platform":"native","ready":true},{"platform":"docker","ready":true},{"platform":"apple-container","ready":true},{"platform":"lima","ready":true}]}}
```

## `home.log`

The calls made against this home, newest first, from its call log
(`trace/calls.jsonl`, then the one file it rotates to). Filters, each of
which must match: `call` (such as `file.write`), `project`, `client` (`cli`,
`node`, `rust`), `tag` (exact, or a prefix ending in `:`), `store` (calls
that named the Store or one of its projects), `outcome` (a row's `outcome`
or its `error`), `by` (callers: whole, a prefix ending in `_`, or a comma
list), `workspace` (handle or id), `writes` (only calls that may change
state, refused ones too) and `since` (milliseconds since 1970). Exclusions:
`not_by` (callers, as `by`) and `not_tag` (tags, as `tag`) take one text or
a list, and `untagged: true` keeps only untagged calls. `limit` is 1 to
1000, default 200; a page ends early, with `next_cursor`, only past 1 MiB of
stored lines.

A row's short form is `{ call, outcome, logged_at }`, with `project` when
the call named one and `error` (the public code) when it was refused; the
long form adds `duration_ms`, `client`, `argv`, `commit` and `tag`, and the
answer's long form `skipped` (lines that could not be read). `outcome` is
`refused` for a refused call, else the result's word in snake_case, else
`ok`. A redacted argument (a path, a command, a message, edit text, a URL, a
pattern, content, a cursor) is in `argv` as its byte count. The next page is
`cursor: next_cursor`; a cursor from before a rotation or a `clear_log` is
stale (`InvalidInput`). `get`, `log` and `clear_log` write no line of their
own.

```bash
$ layerfs home log --limit 3                                           # seen 2026-11-19
{"items":[{"call":"home.doctor","outcome":"ok","logged_at":"2026-11-19T03:50:01Z"},{"call":"home.doctor","outcome":"ok","logged_at":"2026-11-19T03:50:01Z"},{"call":"home.doctor","outcome":"ok","logged_at":"2026-11-19T03:50:01Z"}],"next_cursor":"eyJmb3Ii…"}
```

```js
// every write of one Store, leaving out the plugin's own caller, newest first
const writes = await layerfs.home.log({ store: "shop", writes: true, not_by: ["dsh-admin"], limit: 1000 });

// every refused call of one project, newest first
let cursor;
do {
  const page = await layerfs.home.log({ project: "shop/api", outcome: "refused", limit: 1000, cursor, detail: true });
  for (const row of page.items) console.log(row.logged_at, row.call, row.error);
  cursor = page.next_cursor;
} while (cursor);
```

A caller tags its lines with the `log_tag` option on any call (shell: the
`LAYERFS_LOGS_TAG` setting).

## `home.clear_log`

Truncates the call log in place and removes the rotated file. Short:
`{"ok":true}`; long: `{ ok, outcome: "cleared", line_count }`.

## `home.doctor`

Checks the home, then each machine, PostgreSQL Store and bucket, shallowly.
The report is the [doctors'](doctor.md) shared shape.

```bash
$ layerfs home doctor                                                          # seen
{"ok":true}
```

## `home.move`

Moves this home (such as a legacy `~/.layerfs`) into `<to>` on the same
filesystem by renaming LayerFS's own entries and rewriting internal record
paths; client folders stay (`left`). `<to>` must be an absolute path without
`..` to a new or empty directory whose parent exists, outside the entries being
moved. Never copies and writes no call-log line; MCP `admin`. Short:
`{ home, left? }`; long adds `from`, `outcome` (`"moved"`), `moved`, `left`,
`rewritten`. Preflight refusals include missing home (`NotFound`), foreign
folder or another filesystem (`Unsupported`), older layout or bad `<to>`
(`InvalidInput`), non-empty `<to>` (`Exists`), and an open host-machine
Sandbox, live Store lease or running host worker (`InUse`). A failed rename
puts back the entries already moved; a failed path rewrite returns `Failed` and
names the new home, where the entries now live
([home.move](../../../../../docs/architecture/api/sdk/home.md#homemove)).

## Leftovers

There is no call for them: `home.leftovers` and `home.prune` were removed
in spec v20 (owner 2026-11-19) with no alias, and `layerfs home leftovers`
and `layerfs home prune` exit 2. LayerFS removes what interrupted operations
left (a Sandbox's run folder or empty private root, an image unpack
temporary or export container, a staged backup snapshot, an Init's folder
copy on a machine) itself, at fixed points in later calls and only where it
can prove nothing owns it; each removal is a line of `log/sweep.jsonl`
([Checks: leftovers](../../../../../docs/architecture/control/doctor/checks.md#leftovers)).
