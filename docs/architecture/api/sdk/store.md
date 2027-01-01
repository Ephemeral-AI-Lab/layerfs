# store family

> **Status:** Current architecture guide for LayerFS 2.0.2; maintained with the source.

The `store` calls: list and read Stores, create a sqlite Store, connect a PostgreSQL database as a Store with its login, attach machines to it, move, remove, compact, upgrade and check a Store, within the [SDK](README.md). `store.doctor` is one of [the doctors](../../control/doctor/README.md).

| | |
| --- | --- |
| Source | [`crates/layerfs-api/src/families/store`](../../../../api/crates/layerfs-api/src/families/store) (one file per call), [`layerfs-store/src`](../../../../control/crates/layerfs-store/src) (`sqlite/`, `postgresql/`, `list.rs`, `get.rs`, `state.rs`, `live.rs`, `stats.rs`, `intent.rs`, `settle.rs`, `compact.rs`, `upgrade.rs`), [`src/admin/with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs) |
| Runs by default | the caller's process (records, locks, leases, saved passwords, PostgreSQL connections); a sqlite Store's file steps run in its machine's worker when it is not on a locally executing machine |
| Design | [Stores and projects](../../control/stores-and-projects/README.md) (records, placement, leases), [SQLite and PostgreSQL](../../control/stores-and-projects/sqlite-and-postgresql.md), [Engine: Store](../../engine/store/README.md) |

## Calls

```text
  reads, any time:  list [--with stats,format]    get [--with live,stats,format]    doctor
                         |
     sqlite              |                 PostgreSQL
     ------              |                 ----------
     create [--machine]  |                 connect <store> <url> --user U --password-stdin
        |                |                 connect <store> <url> (change address, login, setting)
        v                |                 attach <store> --machine M (checked from M)
     move <store> <machine>                detach <store> --machine M
     move <store> macos-host (back)        disconnect (login and attachments go; data stays)
        |                |
        v
     remove (file + projects)
     compact (both engines: reclaim dead bytes)
     upgrade (both engines: an older format to the latest, in place)
```

| Call | Engine | Short answer | MCP |
| --- | --- | --- | --- |
| [`store.list`](#storelist) | both | `{ items: [{ store, engine }] }` | `admin` |
| [`store.get`](#storeget) | both | `{ engine, state }` | `admin` |
| [`store.create`](#storecreate) | sqlite | `{ ok }` | `admin` |
| [`store.connect`](#storeconnect) | PostgreSQL | `{ projects }`, or `{ ok }` | `admin` |
| [`store.disconnect`](#storedisconnect) | PostgreSQL | `{ ok }` | `admin` |
| [`store.attach`](#storeattach) | PostgreSQL | `{ ok, outcome }` | `admin` |
| [`store.detach`](#storedetach) | PostgreSQL | `{ ok }` | `admin` |
| [`store.move`](#storemove) | sqlite | `{ moved_bytes }` | `admin` |
| [`store.remove`](#storeremove) | sqlite | `{ ok }`, or `{ left }` | `admin` |
| [`store.repair_mount_holders`](#storerepair_mount_holders) | both | a page of holders or done rows (`items`, `next_cursor`), or one settled/released op | `admin` |
| [`store.compact`](#storecompact) | both | `{ freed_bytes }` | `admin` |
| [`store.upgrade`](#storeupgrade) | both | `{ outcome }` | `admin` |
| [`store.doctor`](#storedoctor) | both | the doctor report | `admin` |
| [`store.verify`](#storeverify) | both | the data audit report | `admin` |

A sqlite Store is opened with the Normal profile (WAL,
`synchronous=NORMAL`), the only SQLite Store profile; its record carries the
label `normal`, and a record written before 2026-11-23 that says `disposable`
answers `normal` (it is never rewritten for it). Durable execution is `NOT_RUN — disabled by owner until
explicit reauthorization`. A PostgreSQL Store has no profile: its write
setting is `synchronous_commit`. A Store name is 1 to 63 of
`a-z 0-9 _ . -`, starting and ending with a letter or digit, not a Windows
device name ([`names.rs`](../../../../control/crates/layerfs-home/src/names.rs)).
A folder scope refuses every `store` call.

**A Store's state** ([`state.rs`](../../../../control/crates/layerfs-store/src/admin/status/state.rs))
comes from its records only, with no probe, first match wins: `busy` while
an operation it records (`op { name, phase, started_at }`: a move, a remove,
a create on a machine, a compaction, an upgrade, a backup or a restore) has a live
owner; `blocked` when a sqlite Store's machine is not ready, with
`blocked_by { machine, reason }`; `broken` with the reason the last live read found (`missing`,
`unreachable`) or `unsupported` for a record kind this build does not read;
else `ready`. A dead Store `op` never makes the Store `broken` `unresolved` or
blocks subsequent calls: the next call that takes the Store's record for an
operation settles the dead `op` under the Store's lock into `last_op { name, phase, at, outcome: "stopped" }`
alongside any implied `leftovers`. Engine maintenance uses the published
format or run marker. An upgrade already at the target format finishes
without a stopped result. An uncertain compaction still at its
initial mark leaves the previous `last_op` untouched.
A later successful completion of the same
operation clears `last_op` while preserving any `last_op` of another operation. A live exclusive operation (move, remove,
upgrade, restore) refuses `Busy` for reads; a live compaction or backup does
not refuse reads. This is the one records-only derivation `store list`,
`store get` and the Store nodes of `home get --with tree` use
([`children.rs`](../../../../control/crates/layerfs-inspect/src/node/children.rs)).

### store.list

Every Store, from the home's records.

```text
CLI     layerfs store list [--machine M] [--with stats]
Node    await layerfs.store.list({ machine, with })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `machine` option | name | only the sqlite Stores on this machine |

| Answer | Keys |
| --- | --- |
| short | `items` |
| long | `items` |
| `items[]` short | `store`, `engine`; when set: `state`, `machine`, `user`, `machines`, `projects`, `projects_count`, `backups`, `op`, `blocked_by`, `reason`, `fix`, `observed_at` |
| `items[]` long | `store, engine, state, machine, url, user, password_saved, password_changed_at, binding, reach, machines, projects, projects_count, backups, op, blocked_by, reason, fix, observed_at, profile, synchronous_commit, sqlite_version, created_at, last_transfer` |
| `items[].projects[]` short | each a `project` |
| `items[].machines[]` short | each a `machine` (the attached machines' names) |
| `items[].backups[]` short | `bucket` |
| `items[].backups[]` long | `bucket, file, sha256, heads_sha256, last, attempt` |
| `--with stats` | adds `size` |
| call | writes one call-log line; MCP `admin` |

Reads every `store/*/record.json`; a machine's state is derived once for
all its Stores. Each item is as `get` answers it, with `store` first,
except that a PostgreSQL Store's `machines` are the attached machines'
names, with no reach.
`--machine M` keeps the sqlite Stores on `M`. `--with stats` adds each
item's `size` (file plus write-ahead log) from one `stat` on its machine,
starting nothing; null for a PostgreSQL Store and for a machine that does
not answer. With `stats` or `format` the Stores are probed by the server
they wait on (a sqlite Store's machine, a PostgreSQL Store's host and
port), up to 8 servers at the same time and each server's Stores one after
another, so a server that does not answer costs one wait, not one per Store,
and the call takes about as long as its slowest server (#1287). It changes
nothing and is not paged
([`list.rs`](../../../../control/crates/layerfs-store/src/admin/status/list.rs)).

```console
$ layerfs store list
{"items":[{"store":"shop","engine":"sqlite","machine":"macos-host","projects":["api"]}]}
```

### store.get

A Store's record and state.

```text
CLI     layerfs store get <store> [--with live,stats,format]
Node    await layerfs.store.get(store, { with })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | a Store name |

| Answer | Keys |
| --- | --- |
| short | `engine`, `state`; when set: `machine`, `url`, `user`, `machines`, `projects`, `projects_count`, `backups`, `op`, `blocked_by`, `reason`, `fix`, `observed_at`, `last_op`, `leftovers`, `leftover_bytes` |
| long | `engine, state, machine, url, user, password_saved, password_changed_at, binding, reach, machines, projects, projects_count, backups, op, blocked_by, reason, fix, observed_at, store, profile, synchronous_commit, sqlite_version, created_at, last_transfer, last_op, leftovers, leftover_bytes` |
| `projects[]` short | each a `project` |
| `reach` | `at, ok, latency_ms, server_version, error` |
| `machines[]` short | `machine`; when set: `reached` |
| `machines[]` long | `machine, reached, reach` |
| `backups[]` short | `bucket` |
| `backups[]` long | `bucket, file, sha256, heads_sha256, last, attempt` |
| `leftovers[]` short | `kind`, `on`; when set: `by`, `at`, `size`, `project`, `copy` |
| `leftovers[]` long | `kind, on, by, at, size, project, copy` |
| `--with live` | adds `live`: `holders`, `phases`, `behind`, `server_version`, `latency_ms`, `gc_audit`, each only when set (the whole section left out when none is) |
| `live.gc_audit` short | when set: `items`, `has_more` |
| `live.gc_audit` long | `items, page, limit, has_more` |
| `--with stats` | adds `size`, `logical_bytes`, `canonical_bytes`, `stored_bytes`, `metadata_bytes`, `file_bytes`, `reusable_bytes`, `dedupe`, `compression`, `init` |
| `--with format` | adds `format`: `version`, `latest`, `status`, `fix` |
| call | writes one call-log line; MCP `admin` |

A Store's record and records-only state
([`get.rs`](../../../../control/crates/layerfs-store/src/admin/status/get.rs)). A sqlite
Store answers `machine`, `profile` and `sqlite_version`; a PostgreSQL Store
`url` (its address exactly as connected, never a login), `user`,
`password_saved` (whether this home holds its password), `password_changed_at`
(when it was last saved), `binding` (long form: the first 8 bytes of the id
in its schema as 16 hex, the open-Store cache's key), `reach` (this
computer's last reach), `machines` and `synchronous_commit`; the other
engine's keys are null. `machines` lists each attached machine by name as
`{ machine, reached, reach }`: the last reach seen from it and its word
(`ok`, `failed`, null). Reaches live in the Store's observation file,
`store/<store>/observed.json` (`here` and `reach.<machine>`, each `{ at, ok,
latency_ms, server_version, error }`;
[`observed.rs`](../../../../control/crates/layerfs-store/src/admin/status/observed.rs)):
`store connect` records its check as this computer's, `store attach` its
check from the machine, `store doctor` each reach (this
computer's measured with the same check), and a Sandbox create on a machine
`{ at, ok: true }` after its reply. A writer takes the Store's lock after its
Store I/O and writes nothing once the record is gone; a live read's `at`
merges without a lock, as a read takes none. None of it moves the home's
`generation`. A record without a `user`, or whose password this home does
not hold, has no state of its own: a call that dials it is refused
`InvalidInput` with `store connect <store> <url> --password-stdin` as its
fix ([`login.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/login.rs)
`dial`). `projects` shows at
most 20 names, `projects_count` only when there are more. A `backups` row's
long form is `bucket, file, sha256, heads_sha256, last, attempt`: `last` the
last transfer that worked (`{ call, ended_at, size }`), `attempt` the last
one that did not (`{ call, ended_at, error }`). `last_transfer` is the last move. `last_op` (`{ name, phase, at, outcome }`, `at` in ISO-8601 UTC) is the most recently settled Store operation from the record (cleared once that same operation later succeeds). `leftovers` lists the visible leftover residues (`{ kind, on, by, at, size, project, copy }`), and `leftover_bytes` sums their known sizes (`null` when none is known): an entry's own, else for a `store_copy` the bytes of the move that left it (`last_transfer`), else, on a machine whose calls run here, the file's.

**`--with live`** ([`live.rs`](../../../../control/crates/layerfs-store/src/admin/status/live.rs))
reads the Store where it lives, starting nothing: a sqlite Store's file,
compaction record and heads through its machine (in this process on
the host machine, else its recorded worker), a PostgreSQL Store's server from this
computer. `blocked` comes first, with nothing asked, while a sqlite Store's
machine is not ready; then `broken` `missing` (no file where the record
says), `broken` `unreachable` (the server does not answer), `busy`
from a live compaction's own record beside the file (a run
live there is `busy` even when this home's record holds its owner dead),
or `unknown` with when LayerFS last knew, when the machine or
worker does not answer. A dead compaction record does not mark the Store
`broken` `unresolved` (it reads `ready`). The read observes only: it never
settles a dead `op` into `last_op` and writes no `attempt` (R4; the next call
taking the Store's record does that under lock). The record is written only
when what the read found wrong changed, which moves the home's `generation`;
`observed_at` goes to `store/<store>/observed.json` (keeping the reaches
there), which does not. The `live`
section: `holders` (pids of other live processes holding the Store's lease;
[`lease.rs`](../../../../control/crates/layerfs-store/src/admin/open/lease.rs)),
`phases` (a running compaction's phases), `behind` (the buckets whose backup
heads differ from the Store's; null for PostgreSQL or unread heads),
`server_version` and `latency_ms` (PostgreSQL only), and `gc_audit`, a sqlite
Store's retained done operator-audit rows (layerfs-project#227 §5): the first
page of 16, `{ items, page, limit, has_more }`, null for PostgreSQL or when it
could not be read
([`status.rs`](../../../../control/crates/layerfs-inspect/src/store/status.rs)).
The short form leaves out what is not news, an empty first page of
`gc_audit` included, and the whole section when nothing in it is.

**`--with stats`** ([`stats.rs`](../../../../control/crates/layerfs-store/src/admin/status/stats.rs))
opens the Store, as a Store call does (refused while a move or remove holds
it), and reads its statistics totals in constant work: `size`,
`logical_bytes`, `canonical_bytes`, `stored_bytes`, `metadata_bytes`,
`file_bytes`, `reusable_bytes` (null for PostgreSQL), `dedupe` and
`compression` (ratios as text, six decimals) and `init` (the first project
init's figures, or null). `logical_bytes` sums saved trees over every
Commit, so it is not a deduplication numerator.

**`--with format`** (#804) reads the Store's format without opening it,
starting nothing: a sqlite Store's file header on a raw read-only
connection (through its machine's worker, `store.format`, on another
machine), one `SELECT` on a PostgreSQL Store. So it answers on a Store this
build refuses to open, where `--with live` and `--with stats` fail. The
`format` section: `version` (one integer per engine: SQLite 2 to 5;
PostgreSQL 2 to 8; null when unrecognized), `latest` (the format this build
writes), `status` (`current`; `outdated`, an upgrade path exists;
`unsupported`, none: below the floor, transient or unrecognized; `newer`,
written by a newer build) and `fix` (`layerfs store upgrade <store>` when
outdated, `layerfs store disconnect <store>` for an unsupported PostgreSQL
Store, else null). An unsupported sqlite Store has no fix, as `store remove`
would delete its file (#1706). Neither has a PostgreSQL Store of format 3 to 5:
[an earlier release upgrades it](../../engine/store/README.md#a-store-written-before-layerfs-200).
`store list --with format` adds each
item's `format`; a machine or PostgreSQL server that did not answer one
Store's read (for PostgreSQL: no answer within the dial limit, or a
refusal with no SQLSTATE) is not asked again for its other Stores, which
answer `unknown`. A server that answered with an error (a login, a missing
database) is asked again for each Store.

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs store get shop
{"engine":"sqlite","state":"ready","machine":"macos-host","projects":["api"]}
$ layerfs store get shop --with live,stats
{"engine":"sqlite","state":"ready","machine":"macos-host","projects":["api"],"observed_at":"2026-11-18T22:05:32Z","stats":{"size":307200,"logical_bytes":199,"canonical_bytes":6815,"stored_bytes":3354,"metadata_bytes":278242,"file_bytes":307200,"reusable_bytes":28672,"dedupe":"0.029200","compression":"2.031902"}}
```

`store.status` and `store.stats` were merged into this call, with no alias.

### store.create

An empty sqlite Store.

```text
CLI     layerfs store create <name> [--machine M]
Node    await layerfs.store.create(name, { machine })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `name` | name | the new Store's name |
| `machine` option | name | make it on this machine; this computer (the host machine) when left out |

| Answer | Keys |
| --- | --- |
| short | `ok` |
| long | `ok, outcome, store, engine, machine, profile, sqlite_version, created_at` |
| call | writes one call-log line; MCP `admin` |

A new empty sqlite Store, ready for `project init`: on the host machine, or with
`--machine M` made on that machine directly through its worker (a running
machine), recording a `create` operation while it runs. On the host machine, under
the home lock, the call makes `store/` and `store/<name>/` (`0700`), checks
the folder with the kernel guard, builds the empty file as
`store.sqlite.creating` (`0600`) and renames it to `store.sqlite`. A failure
before the file exists removes `store/<name>/` only when this call made it
([`sqlite/create.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/create.rs)).
The long form is `ok, outcome ("created"), store, engine, machine, profile,
sqlite_version, created_at`.

Refusals: `Exists` (a Store of that name, of either engine, or a file at the
target; or a `store/<name>/` with no record that still holds project records
once the ended restore folders are swept, the message naming what it holds); `Unsupported` (the kernel guard refuses `store/<name>/`: not on a
local lock-carrying filesystem, or an existing folder not owned by this user,
a symlink, or with group or other access); `Unavailable` (the machine is
stopped, or a lock is held too long).

```console
$ layerfs store create shop
{"ok":true}
$ layerfs store create shop
{"error":"Exists","message":"a Store named shop exists"}
```

### store.connect

Connect a PostgreSQL database as a Store, or change a connected one's address, login or setting.

```text
CLI     layerfs store connect <store> <url> [--user U] [--password-stdin] [--synchronous-commit local] [--dry-run]
Node    await layerfs.store.connect(store, url, { user, password, synchronous_commit, dry_run })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | the Store's name in this home |
| `url` | text | a `postgresql://` address: host, port, database and TLS settings, with no user or password |
| `user` option | text | the PostgreSQL role; required on a Store's first connect, else the saved one is kept |
| `password` option | content | its password; required on a Store's first connect, else the saved one is kept; the shell reads it from stdin with `--password-stdin` |
| `synchronous_commit` option | text | off, local, remote_write, on or remote_apply; a new Store takes `local`, a connected one keeps its own when omitted |
| `dry_run` option | bool | check from this computer and each attached machine, and save nothing |

| Answer | Keys |
| --- | --- |
| short | each when set: `ok`, `projects`, `projects_count`; a dry run's also `outcome`, `here`, `machines` |
| long | `ok, projects, projects_count, outcome, store, engine, url, user, synchronous_commit, machines, here` |
| call | writes one call-log line; MCP `admin` |

This computer is the one place a PostgreSQL Store's address and login are
saved (owner, 2026-11-24); every attached machine dials with them
([`postgresql/connect.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/connect.rs)).
The record keeps the URL exactly as given, the `user` and
`synchronous_commit`, and the Store's `binding`. The password is kept in the
home's secret folder as secret kind `login` under the Store's name
(`secret/login/<store>.json`, mode `0600` in a `0700` folder, `{ password,
changed }`), never answered, logged or written into a record; user and
password are put into the URL only when the Store is dialled
([`login.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/login.rs)
`dial`). A URL that may hold a login is `InvalidInput`: one holding an `@`,
one the PostgreSQL client reads a user or a password in, one it does not
read, or one whose percent-decoded text holds a login key (`user`,
`password`, `passfile`, `sslkey`, `sslcert`, `sslpassword`,
`oauth_client_secret`) and `=` anywhere, in any case
(`postgres://h/db&password=p`, `postgres://h/db?application_name=me?password=p`);
so is one holding a `#` (written `%40` or `%23` when part of the address).
A URL is read only as that client reads it and shown exactly as written;
none is ever rewritten. The client takes `sslmode`
`disable`, `prefer` or `require` and no certificate or key file:
`sslmode=require` verifies the server's certificate chain and host name, and
`sslmode=verify-full`, `verify-ca`, `sslrootcert`, `sslcert` and `sslkey` are
refused, the refusal naming the one it met. A private CA is trusted where
the Store is dialled: on Linux, where `native-tls` is OpenSSL, in the
system's trusted roots (`SSL_CERT_FILE` reaches only calls in the process
that reads it: a Sandbox's daemon starts with a cleared environment); on
macOS, where it is the Security framework, in the login or system
keychain.

On a Store's first connect `--user` and the password are required and are
checked from this process before anything is saved; `--synchronous-commit`
defaults to `local`. It creates the `layerfs` schema in an empty database or
reads the Store's id from it; an existing database's projects become this
home's project records. A `store/<store>/` folder with no record is swept
first, under the home lock, as `store.create` sweeps it; project records it
still holds refuse `Exists` and nothing is recorded, so a new Store never
takes over records its schema does not list. Short: `projects` (the first 20 names,
`projects_count` only past those), or `{"ok":true}` for an empty database.
The long `outcome` is `connected`.

On a connected Store `connect` changes its address, user, password or
`synchronous_commit`: an omitted user or password keeps the saved one, and
the server must be reached with the result and hold the same Store (its
`binding`) before anything is saved. A change is saved [only while nothing
uses the
Store](../../control/stores-and-projects/sqlite-and-postgresql.md#changing-the-address-or-login-of-a-used-store)
(owner 2026-12-28, layerfs-project#542): under the home and Store locks it
is refused `InUse`, as `store disconnect` is, while another process holds
the Store or a Sandbox records a daemon of it (idle, on a machine that does
not answer, or the host environment's while it runs or a host mount is on
its way), naming them, with the safe way through (set the old password back
first on the PostgreSQL server itself, commit, remove the Sandboxes, then
change it on the server and connect with the new values; `sandbox remove
--force` loses uncommitted changes). The same values are always let in and
write nothing; so is the first password of a home that holds none, its
address, user and setting unchanged. A connect whose record or saved
password another connect changed while it was checked is `Conflict`. A saved
change closes the Store's open connections in this process and gives it a
new `login_revision`. Then, as a first connect does, the projects the schema holds that this home
has no record of become its project records: those another home made since
this one connected (#1372). Only missing records are added: a project
already recorded is left as it is, its `stack` too, so one another home
removed and made again under the same name is not matched again here. The
schema is listed with no lock held and the Store's record read again under
the home lock: when it was disconnected or connected to another database
meanwhile, nothing is recorded. A schema of an older format that `store
upgrade` brings forward records none and answers as before (the upgrade
records them). Any other failure
there refuses the connect with its own code, saying the update was saved
and the projects not recorded. Short `{"ok":true}`, or `projects` (and
`projects_count`) when it recorded any; long `outcome` `updated`. A connect
that is saved, first or not, records its check as this computer's reach
(`store get`'s `reach`: `ok` and how long the check took), as `store doctor`
does; a refused connect records nothing, except that one refused only at
recording projects keeps its saved update and reach. Attachments are kept: each
attached machine dials the new address and login from its next connection.
So a change of the address, user or password is checked from every
attached machine too, one after another, after this computer's check and
before anything is saved
([`src/admin/with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs)
`connect`): one that fails refuses the connect `Conflict`, naming the
machines, with `machines` (`[{ machine, ok: false, step, message }]`) beside
it and `layerfs store detach <store> --machine <first>` as its fix; nothing
is saved, so no attached machine is cut off unseen. A change of
`synchronous_commit` alone checks no machine. A sqlite Store of that name
is `Exists`.

Every refused check names the connection step it stopped at as `step`,
flat beside `error` and `message`: one of the doctor's
`store.connection.<step>` words, decided by the one classifier both use
([`layerfs-persistence` `ConnectionStep`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/server/reach.rs)).
`configuration` is the address, its options or the saved login before any
dial; `transport` no server answered (the driver makes DNS, TCP and TLS as
one step, so a TLS failure is `transport` too); `authentication` a login
the server refused; `database` a database it does not have; `schema` no
Store schema, or a role that may not use it or lacks a privilege a
Sandbox needs; `identity` a schema holding another Store's id.

`--dry-run` makes the same checks and saves and records nothing (no
record, password or reach), and no check refuses it. It answers `{ ok,
outcome: "tested", store, url, here, machines }`: `here` this computer's
check, `{ ok: true, latency_ms, server_version }` or `{ ok: false, step,
code, message }` (`code` the refusal's public code); `machines` one such row per attached machine with its
`machine` (each checked for any change, the setting alone included), or,
when this computer's check failed, each with `ok: null` and no dial; `ok`
whether every check passed. A first connect's dry run checks from this
computer only and makes no schema: an empty database answers
`here.empty: true`. The password comes from stdin as usual; a connected
Store's saved one is used when none is given. Input refusals (`InvalidInput`,
`Exists`) refuse a dry run as they do a connect.

| Refusal | When |
| --- | --- |
| `InvalidInput` | a URL that is not PostgreSQL, names a user or holds a password, holds an `@` or `#`, or that the PostgreSQL client does not read; a bad `--synchronous-commit`; `--user` or the password missing on a first connect; a connected Store whose record names no user or whose password this home does not hold, when none is given |
| `Exists` | a sqlite Store of that name, or another Store of this home with that database's id |
| `Unavailable` | no server answered, the server refused the login or the database, or the address holds another Store; `step` says which |
| `InUse` | a change of the address, user, password or `synchronous_commit` while the Store is used (`store disconnect`'s check); the message names what uses it and the safe way through |
| `Conflict` | an attached machine does not reach a new address or login (`machines`); the Store was disconnected or connected to another database meanwhile, or another connect changed its record or saved password while this one was checked |
| the failure's own | an update was saved, but the projects made in the Store since could not be recorded ("was updated, but the projects made in it since were not recorded") |

Run on macOS (`macos-host`) against a local `postgres:17`, with a debug build:

```console
$ layerfs store connect shop-pg 'postgresql://postgres:pw@127.0.0.1:55231/shop'
{"error":"InvalidInput","message":"the URL names a user or holds a password (or a password file); give the address alone and the login with --user and --password-stdin; an `@` or `#` that is part of the address is written %40 or %23"}
$ printf '%s' "$PGPASSWORD" | layerfs store connect shop-pg postgresql://127.0.0.1:55231/shop --user layerfs --password-stdin
{"ok":true}
```

### store.disconnect

Forget a PostgreSQL Store, its saved login and its attachments; its data stays.

```text
CLI     layerfs store disconnect <store>
Node    await layerfs.store.disconnect(store)
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | a Store name |

| Answer | Keys |
| --- | --- |
| short | `ok` |
| long | `ok, outcome, store` |
| call | writes one call-log line; MCP `admin` |

Forgets a PostgreSQL Store in this home with its saved password and its
attachments; the database keeps every byte and `store connect` can record it
again. No server is contacted and no outcome is uncertain. The long form is
`ok, outcome ("disconnected"), store`.

Refusals: `InvalidInput` (a sqlite Store: `store remove` deletes one);
`InUse` (a Sandbox or Workspace uses the Store, another process holds its
lease, or a call in this process is running on it;
[`cache.rs`](../../../../control/crates/layerfs-store/src/admin/open/cache.rs);
a host mount on its way holds it from its admission until it returns, with or without its daemon entry (layerfs-project#542, `built_ins::holds`); a gone host daemon (daemon liveness, one-root §3.4a: it ended itself idle, crashed or was killed, or was never recorded; a busy one holds) holds it no longer, whatever Workspace records it left: once the Store is free, the call closes it with its Workspaces, their overlays with them (one-root §3.4a; `built_ins::forget_gone`, [sandboxes](../../control/sandboxes/README.md))).

### store.attach

Let a machine run Sandboxes of a PostgreSQL Store, checked from that machine first.

```text
CLI     layerfs store attach <store> --machine M [--dry-run]
Node    await layerfs.store.attach(store, { machine, dry_run })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | a PostgreSQL Store |
| `machine` option | name | the machine; required |
| `dry_run` option | bool | check from the machine as attach does, and record nothing |

| Answer | Keys |
| --- | --- |
| short | `ok`, `outcome`; when set: `latency_ms` |
| long | `ok, outcome, store, machine, latency_ms, server_version` |
| call | writes one call-log line; MCP `admin` |

A machine runs Sandboxes of a PostgreSQL Store only once it is attached
([`src/admin/with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs)
`attach`). The machine must exist and its platform run PostgreSQL Sandboxes
on this host; the Store is then checked from the machine with the URL and
login this computer saved, as its Sandboxes dial them
([`src/table/reach.rs`](../../../../control/crates/layerfs-machine/src/table/reach.rs)).
Only after the check succeeds is the machine added to the record's
`attached` list
([`postgresql/check.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/check.rs)
`attach`) and its reach written to `store/<store>/observed.json`
(`reach.<machine>`). Attaching an attached machine checks it again: the
outcome is `checked` instead of `attached`, and a failed check is recorded
as its reach while the attachment stays. A machine that reaches the server
only through this computer's loopback is refused with advice to connect the
Store again with an address the machine reaches. The host machine is attached,
checked and detached like any other machine, its platform deciding whether
a loopback URL is allowed (it shares this computer's loopback on macOS and
Linux); its reach is its own, apart from this computer's. `store connect`
attaches nothing.

A refused check names the `machine` and the connection `step` it stopped at
(as `store connect`'s do), flat beside `error` and `message`; a loopback
address the machine does not share is refused `Unsupported` at
`configuration`, before any dial, and a machine whose worker was not reached
names no step. `--dry-run` makes the same checks (the Store, the machine's
platform, the check from the machine) and records nothing: neither
`attached` nor the reach. It answers `outcome: tested` or the refusal attach
would give, and takes no lock, so dry runs of several machines of one Store
may run at once (the UI's per-machine Test).

| Refusal | When |
| --- | --- |
| `InvalidInput` | a sqlite Store (`store move` moves one to a machine) |
| `NotFound` | no such Store or machine |
| `Unsupported` | the machine's platform runs no PostgreSQL Sandboxes on this host |
| `Unavailable` | the machine is stopped or does not answer; the server does not answer the machine, or holds another Store |
| `Denied` | the server refuses the login from the machine, or the role lacks a privilege the Store needs |
| `Conflict` | the Store was disconnected or connected again meanwhile |

### store.detach

Stop a machine running Sandboxes of a PostgreSQL Store; refused while one runs there.

```text
CLI     layerfs store detach <store> --machine M
Node    await layerfs.store.detach(store, { machine })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | a PostgreSQL Store |
| `machine` option | name | the machine; required |

| Answer | Keys |
| --- | --- |
| short | `ok` |
| long | `ok, outcome, store, machine` |
| call | writes one call-log line; MCP `admin` |

Removes the machine from the record's `attached` list and forgets its reach;
no server or machine is contacted. Refused `InUse` while a Sandbox of the
Store's projects is on the machine (the message counts and names them, `next`
lists them, and the `fix` removes them before the detach;
[`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs)
`store_idle_on`; a host mount on its way holds it from its admission until it returns, with or without its daemon entry (layerfs-project#542, `built_ins::holds`); a gone host daemon (daemon liveness, one-root §3.4a: it ended itself idle, crashed or was killed, or was never recorded; a busy one holds) holds it no longer, whatever Workspace records it left: once the Store is free, the call closes it with its Workspaces, their overlays with them (one-root §3.4a; `built_ins::forget_gone`, [sandboxes](../../control/sandboxes/README.md))), `NotFound` when the machine is not attached, and
`InvalidInput` for a sqlite Store. The long form is `ok,
outcome ("detached"), store, machine`.

### store.move

Move a sqlite Store between this computer and a machine.

```text
CLI     layerfs store move <store> <machine> [--progress]
Node    await layerfs.store.move(store, machine, { on_progress })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | a Store name |
| `machine` | name | the machine it moves to; the host machine (`macos-host` or `linux-host`) moves it to this computer |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | `moved_bytes` |
| long | `moved_bytes, outcome, store, from, to, heads_sha256` |
| call | sends progress; writes one call-log line; MCP `admin` |

Moves a sqlite Store's file between this computer and a machine, checked
byte for byte. One side is always the host machine: a Store on a machine moves to
another by `store move <store> macos-host` (or `linux-host`) first (refused `InvalidInput` naming
that call; [`backend/sqlite/move_leftover.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/move_leftover.rs)).
`moved_bytes` is the bytes moved (`0` when the Store is already on `machine`); the long form adds `outcome` (`moved`, or `unchanged` when already on `machine`),
`store`, `from`, `to` and `heads_sha256`, the digest of the Store's heads
and hidden paths, checked on the target (null when `unchanged`). The source
takes `heads` from its snapshot and the target computes it again from the
staged copy, each with the LayerFS it runs, so a Store that hides a path
passes `verify` only between two machines whose LayerFS count the heads
alike. Progress phases: `check`, `snapshot`, `send`,
`verify`, `install`, `record`, `retire`; `done` and `total` are bytes while a
phase moves bytes, else null. Each step runs once and a lost worker answer
is never resent; every refusal's message starts `store move, <phase>:` and
carries `detail.phase`
([`move_phases.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/move_phases.rs)).
A dead move whose owner is gone settles on the next call that takes the
Store's record for an operation (`settle::touch`), converting `op` into
`last_op` and recording any leftover copies in `leftovers` before the one
cleanup, `leftovers::clean`, deletes them (still reading legacy `incoming_on`
and `last_transfer.retired: false`) at the start of the next `store move`,
`store compact`, `store upgrade`, `backup create` or `backup restore`, or
`store remove` deletes them (`store doctor` reports them, as
`store.leftovers`, and deletes nothing)
([Store leftovers](../../control/doctor/checks.md#store-leftovers)); a succeeding `store.move` (including `unchanged`)
clears a prior `store.move` `last_op`. A move to a machine's worker writes
the project entries that worker keeps beside the Store (a Sandbox there and
`project doctor` read them) after `install`, best effort: an entry not
written is a line of `log/repair.jsonl` and fails nothing. A move to the
machine a worker-held Store is already on writes the ones missing or
incomplete there (the repair for a Store moved before moves wrote them,
which `project doctor`'s `project.manifest` names); it answers `unchanged`,
and `Unavailable` when that machine's worker does not answer. It replaces `store.push` and `store.pull`, removed with no alias.

| Refusal | When |
| --- | --- |
| `InvalidInput` | a PostgreSQL Store; neither side is the host machine |
| `NotFound` | no such Store or machine; no Store file at snapshot |
| `InUse` | a live process holds the Store, or a Sandbox of one of its projects is recorded (`detail.related`); the next field `sandboxes` names them, and when no process holds it the `fix` removes them (`layerfs sandbox remove a && layerfs sandbox remove b`; [`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) `store_idle`); a host mount on its way holds it from its admission until it returns, with or without its daemon entry (layerfs-project#542, `built_ins::holds`); a gone host daemon (daemon liveness, one-root §3.4a: it ended itself idle, crashed or was killed, or was never recorded; a busy one holds) holds it no longer, whatever Workspace records it left: once the Store is free, the call closes it with its Workspaces, their overlays with them (one-root §3.4a; `built_ins::forget_gone`, [sandboxes](../../control/sandboxes/README.md)). |
| `Exists` | the target already holds a Store file of that name |
| `Capacity` | the target's free disk is below the bytes plus max(1 GiB, 10%) |
| `Unavailable` | the machine is stopped or its worker gone; `fix: layerfs machine start <machine>` |
| `Busy` | a compaction runs on the Store's machine |
| `Failed` | a `-wal` no open-and-close could checkpoint; a digest mismatch at `verify`; I/O |
| `Stopped` | stopped by the caller (`detail { phase, committed, where }`; `committed` is `false` and `where` is `from` before `record`, then `committed: true` and `where: to` during `retire`) |
| `Unknown` | a worker's answer was lost, or a failure of `record` (both copies exist): both copies are kept and the `op` stays uncertain; move again, which first deletes the copy the record does not name |

```bash
layerfs store move shop dev --progress    # (not run)
```

### store.remove

Delete a sqlite Store with every project in it.

```text
CLI     layerfs store remove <store>
Node    await layerfs.store.remove(store)
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | a Store name |

| Answer | Keys |
| --- | --- |
| short | `ok`; `left` when only its records went |
| long | `ok, outcome, store, left` |
| call | writes one call-log line; MCP `admin` |

Deletes a sqlite Store, wherever its file is, with every project in it. What goes: the
file with its `-wal` and `-shm`, `store/<name>/` in the home (record and
project entries), its folder under a worker's root, and any leftover copies
a move left elsewhere (from `leftovers` as well as legacy records). What stays: its backups in their buckets
([`sqlite/remove.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/remove.rs)).
The long form is `ok, outcome ("removed"), store, left`. Two cases take
the Store's records alone and answer `left`, each sentence about what may
remain: a record this build does not read (its kept Store file, with the
`rm -f` line that removes it), and a Store on a machine whose record has
no 2.0 name (its file stays on that machine, which no call reaches; RV3
FAIL 1, and so does a copy an ended move left on another such machine; a
copy left on the machine whose calls run in this process is the Store file
in the home and goes with `store/<name>/`, layerfs-project#373 review
item 5).

| Refusal | When |
| --- | --- |
| `InvalidInput` | a PostgreSQL Store (`store disconnect` forgets one) |
| `NotFound` | no Store of that name |
| `Busy` | another live process's operation runs on the Store |
| `InUse` | a live process, or this one, holds it; a Sandbox of one of its projects is recorded: the next field `sandboxes` names them, and when no process holds it the `fix` removes them ([`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) `store_idle`); a host mount on its way holds it from its admission until it returns, with or without its daemon entry (layerfs-project#542, `built_ins::holds`); a gone host daemon (daemon liveness, one-root §3.4a: it ended itself idle, crashed or was killed, or was never recorded; a busy one holds) holds it no longer, whatever Workspace records it left: once the Store is free, the call closes it with its Workspaces, their overlays with them (one-root §3.4a; `built_ins::forget_gone`, [sandboxes](../../control/sandboxes/README.md)). |
| `Conflict` | the Store moved to another machine meanwhile; nothing removed |
| `Failed` | before anything is deleted, an ended restore folder of this Store could not be removed (one naming another Store, or none, holds no remove): nothing changed, the next `store remove` sweeps again. After the deletes, the last step refused (a restore folder left, a lock's 120 s wait, the Store's folder could not be deleted), or a delete was refused after a leftover copy on another machine went: `detail.deleted` names the machines whose file or copy went (the machine whose calls run in this process too once the Store file in the home went, the Store's own or a copy an earlier move left), `detail.cause {code, message, detail}` why the rest did not (`detail` only when the cause has one), and the `op` stays uncertain after the last step; never "nothing was changed" |
| `Unknown` | the worker's answer was lost; the `op` stays uncertain; remove again. After a leftover copy went, it names it too (`detail.deleted`, `detail.cause`) |

```console
$ layerfs store remove nope
{"error":"NotFound","message":"no Store named nope"}
```

### store.repair_mount_holders

Explicit, operator-only repair of the admissions that hold one Branch: its
mount rows, and the Init, merge and removal rows at the Branch or its
project. An operation row records no place, so when its owner ran in another
PID namespace or on another host nothing can prove it gone, and this call is
how it is cleared (#776 G1). Nothing is automatic: list, preview and audit write nothing, the doctor only
reports the same rows without releasing them, and no action deletes a live
row.

```text
CLI     layerfs store repair-mount-holders <project> <branch> <action> [--op HEX] [--legacy] [--force] [--expect-dead] [--operator NAME] [--limit 100] [--cursor C]
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | the Branch whose holders are repaired; `audit` reads the rows recorded under this name, so a removed Branch's rows stay readable |
| `action` | name | `list`, `preview`, `settle`, `release`, `settle_legacy` or `audit` |
| `op` option | text | the holder `settle` and `release` act on: 16 bytes of hex |
| `legacy` option | bool | `settle` only a mount row without owner or place evidence |
| `force` option | bool | `settle` a holder that still looks `live` |
| `expect_dead` option | bool | on `settle` or `release`, require current liveness `dead` or refuse `Conflict`. Incompatible with `force` and `legacy` |
| `operator` option | text | the label a release records: at most 128 characters, no control characters; empty is `local`; not an authenticated principal |
| `limit` option | int | rows of one page (`list`, `preview`, `audit`): 1 to 1000, default 100 |
| `cursor` option | text | the `next_cursor` of the page before; it carries the project, Branch and action, and the place the page ended (the last holder op, or for `audit` the last row's `updated_ms` and op) |

| Action | Effect |
| --- | --- |
| `list` | one page of holders by op, read-only |
| `preview` | the same page (what `settle` and `release` would act on), read-only |
| `settle` | marks exactly `--op` uncertain, answering `{ action, operation, status: "uncertain" }`; a holder whose `liveness` is `live` is refused `InUse` unless `--force` (or `--legacy` for a row without evidence); a row released since it was listed is `NotFound`; a later call reports `Unresolved`, never `Busy`. A Commit of that mount that starts later and has something to publish is refused (`holder label is gone`), so use `--force` only for a mount that is gone, or whose uncommitted files you have copied out |
| `release` | needs the preceding settle; retains the row with status `done` and `action=release;operator=NAME;op=HEX` in `evidence` (replacing the `place:v1;...` place tokens a live row keeps there) and clears the owner columns, so the unique owner key cannot block a remount, answering `{ action, operation, status: "done" }`. The row is stamped no earlier than one millisecond after the Branch's newest done row, so a host whose clock is behind still ranks it newest. A Branch keeps its newest 100 done rows: a release deletes the oldest beyond them, never the row it retains. On PostgreSQL the holder's own session keeps its advisory keys until the owner releases its op (that release unlocks them and leaves the done row) or the session closes |
| `settle_legacy` | marks only mount rows with missing owner or place evidence: `{ action, settled }` |
| `audit` | one page of the Branch's retained `done` rows, oldest first by `(updated_ms, op)`; the next page starts strictly after the last row, so a release between two pages repeats no row and skips none of the Branch's own (releases are serialized and each is stamped after its Branch's newest done row). The audit selects by project and Branch name, while the stamp follows only the current Branch's rows: after a Branch (or its project) is removed and created again under the same names, a release of the new Branch whose host clock is not past the earlier Branch's newest stamp sorts among the earlier rows, and a cursor already past them misses it; a read without `cursor` returns every retained row. Changes nothing |

A page answers `{ action, items, next_cursor }`. Each holder row carries its
`kind` (`mount`, `init`, `merge` or `removal`), the typed view (`operation`, `project`, `branch`, `workspace`, `sandbox`, `machine`,
`owner_runtime`, `owner_boot`, `machine_incarnation`, `sandbox_generation`,
`legacy`, never true for an operation row) and three words: `status`, the row's own state (`live`, or
`uncertain` once settled); `liveness`, what admission would say of it now
from the owner check and this home's place view (`live`, `uncertain` or
`dead`; a shared PostgreSQL Store proves no death from a place, so there a
row is never `dead` from its place evidence, which gives `uncertain` at most,
and only this process's own owner check can call one `dead`; a holder on
another host stays `live`, so most PostgreSQL settles need `--force`); and
`safe`, true unless it still looks
`live`. An `audit` row is a retained `done` row: `operation`, `kind`,
`scope_kind`, `scope_id`, `project`, `branch`, `machine`, `sandbox`, `phase`,
`evidence` and `updated_ms`. A row's own word is `status` and its id
`operation` (DECISIONS.md RM-2): `state` and `op` are the state table's. A
worker's call is sent the place view of the calling home. Every
call is in the home's `trace/calls.jsonl` call log. On a SQLite Store the call
runs on the machine that holds the file through its worker; a PostgreSQL Store
runs in the calling process.

| Answer | Keys |
| --- | --- |
| short | `action`; when set: `items`, `next_cursor`, `operation`, `status`, `settled` |
| long | `items, next_cursor, action, operation, status, settled` |
| `items[]` short | `operation`, `kind`; when set: `status`, `liveness`, `safe`, `legacy`, `project`, `branch`, `workspace`, `sandbox`, `machine`, `phase`, `evidence`, `updated_ms` |
| `items[]` long | `operation, kind, status, liveness, safe, legacy, project, branch, workspace, sandbox, machine, owner_runtime, owner_boot, machine_incarnation, sandbox_generation, scope_kind, scope_id, phase, evidence, updated_ms` |
| call | writes one call-log line; MCP `admin` |

| Error | When |
| --- | --- |
| `InvalidInput` | an unknown action; a missing or malformed `--op`; a bad operator label; a `limit` out of range; a cursor of another action, project or Branch, or one whose place cannot be read |
| `NoSuchStore` | no Store of that name in this home |
| `NoSuchProject` | no project of that name in the Store |
| `NoSuchBranch` | no Branch of that name (every action but `audit`, which reads the names the rows recorded) |
| `NotFound` | no holder with that op at the Branch or its project (for a settle or release: already released, on either Store kind) |
| `InUse` | `settle` of a holder that still looks `live`; `fix: … settle --op HEX --force` |
| `Conflict` | release before settle |
| `Unavailable`, `Unknown` | the owning worker is not reachable or its answer was lost |

### store.compact

Reclaim dead bytes from one Store.

```text
CLI     layerfs store compact <store> [--progress]
Node    await layerfs.store.compact(store, { on_progress })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | a Store name |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | `freed_bytes` |
| long | `freed_bytes, outcome, store, generation_before, generation_after, dead_bytes, discarded_bytes, reusable_bytes, kept_waste, delta_base_references, delta_base_references_count, peak_temp_bytes, residue_bytes, residue_artifacts, residue_reason, estimate, zero_reasons` |
| call | sends progress; writes one call-log line; MCP `admin` |

Reclaims one Store's dead bytes by rebuilding it from its live history: the
only byte-reclaiming call, with no confirm, force or dry run and no
automatic collection ([`compact.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/compact.rs)).
It records a `compact` operation in the Store's record while it runs.
On SQLite, `store get --with live` shows `mark` throughout a new run.
Progress callbacks still name the current step. A legacy marker shows its
recorded phase. The engine records admission beside the file, verifies the
rebuild, saves the report and installs by rename. A definite failure before
the rename keeps the old Store and its generation. After an uncertain
install, the next call can return the saved report. A Store with less
than 10% dead bytes is `unchanged` and the mark rolls back without writing
the Store or creating scratch. On SQLite the dead bytes include the dead records inside packs the
run keeps, and the rebuild writes each such pack again without them;
`kept_waste` (`{dead_in_retained_packs_bytes, delta_bases_bytes,
inode_blocks_bytes}`) reports what the rebuild still kept. A sqlite Store on
another machine is compacted by that machine's worker, which sends the same
phases. The call starts no machine. The next `store compact` adopts the
engine's marker under the writer lane. A confirmed clean report also clears
any legacy duplicate `compaction` entry from the Store's `leftovers`
([`compact_report.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/compact_report.rs)).
Progress phases: `mark`, `build` (byte-counted on SQLite from retained pack
bytes), `verify`, `install` (SQLite; an `unchanged` run sends `mark` only),
and `mark`, `build`, `swap`, `cleanup` (PostgreSQL). Phases without byte
counts emit `{ phase, done: null, total: null, alive_ms }` every 3 s while
active.

| Refusal | When | Next |
| --- | --- | --- |
| `Unavailable` | the Store's machine is stopped, records no worker, or its worker does not answer (the Store is `blocked`) | `fix: layerfs machine start <machine>` |
| `Unavailable` | the machine's worker is of another build | no `fix`: the message names `layerfs machine start <machine>` with the CLI meant, which replaces the worker and closes the Sandboxes on the machine |
| `Unavailable` | the machine's record has no `vm_name` (the Store is `blocked`, `outdated`), or a live read found its VM gone (`blocked`, `missing`; LF14); it carries `blocked_by {machine, reason}` and nothing is dialled (LF10) | `fix`: the machine's own, `layerfs store remove <store> && … && layerfs machine remove <machine>` (UI2-8) |
| `Busy` | a machine operation holds the machine, or a compaction of the Store runs here or in the worker; it carries `op` (`{name: compact, phase, started_at}`) | |
| `Busy` | PostgreSQL: an import into the Store runs, on any host (raised `BusyOp`). It can name an older import that was killed; if that one was marked uncertain, the kind is `Unresolved` | run it again after the import |
| `Busy` | PostgreSQL: another connection held a table for longer than the lock timeout (30 s unless set); it carries no detail | run it again |
| `InUse` | Workspaces of the Store are mounted (raised `MountsActive`) | |
| `Stopped` | stopped by the caller before install (`detail { phase, committed: false, where }`, where `where` is the Store's machine for sqlite and `null` for PostgreSQL) | |
| `Unresolved` | the engine's admission met the label of another operation that is marked uncertain (PostgreSQL); it carries the intent's `{entity, phase, op}` | of an import or a compaction: run it again once that has ended, and it removes the label. Of a mount, a merge or a removal: `store repair-mount-holders`, which lists such labels and releases one by its `op` |
| `Unknown` | the reply was lost after the request went out; the dead `op` settles to `last_op` on the next call that takes the record for an operation (and the next `store compact` adopts leftovers) | `fix: layerfs store compact <store>` |
| `Failed` or `Unknown` | PostgreSQL compaction settled, but releasing its exclusive intent was refused or the release reply was lost. `cleanup` carries `phase: release`, the operation ID (`op`), and the installed `generation`. | `fix: layerfs store compact <store>` |
| `Capacity` | a real allocation refusal during the rebuild; the old Store is kept | |
| `Conflict` | the sealed state changed at install | |

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs store compact shop --progress
{"phase":"mark","done":null,"total":null}
{"freed_bytes":0}
```

### store.upgrade

Bring an older Store to the latest format, in place.

```text
CLI     layerfs store upgrade <store> [--progress]
Node    await layerfs.store.upgrade(store, { on_progress })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | a Store name |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | `outcome` |
| long | `outcome, store, engine, format_before, format_after, steps, warnings` |
| call | sends progress; writes one call-log line; MCP `admin` |

Brings a Store written in an earlier format in place, in one transaction,
to the latest format this build writes, keeping everything it holds (#804;
[`upgrade.rs`](../../../../api/crates/layerfs-api/src/families/store/maintenance/upgrade.rs), one
call of [`src/admin/with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs)
`upgrade`). After readiness is confirmed, any dead operation on the record
is settled via `settle::touch` into `last_op` (never refusing `Unresolved`).
Nothing else converts a Store: open refuses an older one
(`OldStore`, whose `fix` names this call when a step exists; the message of
a Store written before LayerFS 2.0.0, SQLite 2 to 4 or PostgreSQL 3 to 5,
says to keep it and to run this call on it once with the release it names). The steps
today: PostgreSQL 6 → 7 → 8. SQLite has none: this release writes the format
LayerFS 2.0.0 wrote, so a Store of 2.0.0 or later answers `current`. It runs where the Store's record
says: a sqlite Store on the host machine in this process, on another machine in that
machine's worker, a PostgreSQL Store from this process. `outcome` is
`upgraded`, or `current` for a Store already at the latest format, which is
not changed; `steps` lists the steps applied (`["6->7", "7->8"]`, `[]` when
current) and `warnings` what failed after COMMIT (a busy checkpoint, a
sidecar left, the confirming open), which never fails the call. Progress
phases, sent as each starts with null counts (and `alive_ms` heartbeats every 3 s
while a phase stays active): `check`, `convert`, `verify`, `commit`
(SQLite), `check`, `convert` (PostgreSQL); `commit` is the point of no return.

**Stop.** `store.upgrade` takes a per-call stop request (`Events::stopped()`,
triggered in Node by `{ signal }`, and in the `layerfs` CLI by the first
`SIGINT` or `SIGTERM`; a second signal before the answer is written in full
exits at once with 3, the outcome unknown, and once it is written changes
nothing: owner decision I2).
Before `commit`, a stop request ends the call with `Stopped` and
`detail { phase, committed: false, where }` (`where` is the Store's machine for
sqlite, or `null` for PostgreSQL or before resolving the Store), leaving the
Store unchanged (and CLI exits 130).
Ctrl-D does nothing: the call reads no input. On a worker a stop or cancel is
the request `store.cancel { op }` on a second connection; on PostgreSQL the
connection's cancel handle ends the statement, and an `Ok` reply is `upgraded`
whatever was asked. A lost reply or killed process leaves `Unknown` with
`fix: layerfs store upgrade <store>`.

| Refusal | When | Next |
| --- | --- | --- |
| `InUse` | a Workspace of the Store is mounted, a lease is held, a Sandbox uses it, or (sqlite) another process has the file open; a host mount on its way holds it from its admission until it returns, with or without its daemon entry (layerfs-project#542, `built_ins::holds`); a gone host daemon (daemon liveness, one-root §3.4a: it ended itself idle, crashed or was killed, or was never recorded; a busy one holds) holds it no longer, whatever Workspace records it left: once the Store is free, the call closes it with its Workspaces, their overlays with them (one-root §3.4a; `built_ins::forget_gone`, [sandboxes](../../control/sandboxes/README.md)). | the call that releases it, when known |
| `Busy` | another Store op runs (named, with `op`), the Writer lane or a lock was not granted at once, or live or uncertain `gc_intent` rows this run's process cannot prove dead name this Store (#300: rows proven dead — another boot of this machine, or a vanished, ended or reused pid in this PID namespace, or this kernel on macOS; a pid this process may not read proves nothing — settle with the upgrade; an uncertain row, and one this build cannot read, is never settled by the upgrade) | this build does not open the Store before its upgrade: release the rows with the build that wrote it, then upgrade again. An owner that still runs releases its own; a Branch's or project's row whose owner is gone takes `store repair-mount-holders` `settle`, then `release` (a settle alone leaves it uncertain, which still holds the Store); a Store-scope row is cleared at the engine with `gc_mark_uncertain`, then `gc_release`. The refusal names at most three rows this build cannot read and counts the rest |
| `Unavailable` | the Store's machine is stopped, its worker is of another build, or the OS refused to start the run's cancel watcher thread over a worker (no upgrade request was sent) | as for `store.compact` |
| `Unsupported` | not a format this build can upgrade: an unrecognized source, a version with no step, a 1.x Store, one written before LayerFS 2.0.0 (the message names the release that upgrades it), or one newer than this build (said as such) | `fix: layerfs store disconnect <store>` (PostgreSQL, but not for formats 3 to 5); none for a sqlite Store (#1706) or a newer one. For a LayerFS format without a step the message says to keep the Store; a foreign file gets no such words |
| `Failed` | a check before COMMIT failed (named), or the OS refused to start the run's cancel watcher thread in this process (named; SQLite changed nothing and PostgreSQL sent no conversion request) | |
| `Stopped` | stopped by the caller before `commit` (`detail { phase, committed: false, where }`, where `where` is the Store's machine for sqlite, `null` for PostgreSQL), by a per-call stop request, a worker's `store.cancel`, or a PostgreSQL cancel request | |
| `Unknown` | a lost reply or a killed process; the Store is wholly old or wholly new | `fix: layerfs store upgrade <store>`, which answers `current` or does the work |

```console
$ layerfs store upgrade shop --progress
{"phase":"check","done":null,"total":null}
{"phase":"convert","done":null,"total":null}
{"phase":"verify","done":null,"total":null}
{"phase":"commit","done":null,"total":null}
{"outcome":"upgraded"}
$ layerfs store upgrade shop
{"outcome":"current"}
```

(The console lines are the contract's shape; a run on this build is
recorded at integration.)

### store.tree

```text
layerfs store tree <store> [--full]
layerfs.store.tree("store")
```

List the Store and its recorded children. `--full` descends every level.
See the [tree answer](../../control/doctor/README.md#tree-and-doctor) and the
[`store.tree` call](../../../../api/crates/layerfs-api/src/families/store/status/tree.rs).

### store.doctor

```text
layerfs store doctor <store> [--machine M] [--full] [--progress]
layerfs.store.doctor("store")
```

Check the Store and its projects. `--machine M` adds a reach check for an attached PostgreSQL Store.
The default checks one level of children. `--full` checks all descendants.

The doctor is read-only: a dead owner's `op` and the Store's leftovers are a
`store.leftovers` warning whose evidence holds the `op`, the `leftovers` and
`leftover_bytes` that `store get` shows, and the call that settles and deletes
them (`store compact`); it settles and deletes nothing
([Store leftovers](../../control/doctor/checks.md#store-leftovers)).

The [finding contract](../../control/doctor/findings.md) defines status, rollup, evidence and
remedies. `--detail` includes all checked nodes. In the CLI, `--fail-on`
sets which finding status exits 1.

Source: [`store.doctor`](../../../../api/crates/layerfs-api/src/families/store/status/doctor.rs).

## Family errors

| Error | When | Source |
| --- | --- | --- |
| `InvalidInput` | a bad name or option; a folder scope | [`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs) |
| `NotFound` | no Store of that name | [`store.rs`](../../../../control/crates/layerfs-store/src/admin/record/store.rs) |
| `Busy`, `Unresolved` | another operation's `op`; an unresolved one is shown by `store get` and cleared by the call its `fix` names | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs) |
| `Unavailable` | a stopped machine; a machine whose record has no `vm_name` or whose VM is gone, with `blocked_by {machine, reason: outdated \| missing}` and the machine's fix (LF10, LF14); a server that does not answer | [`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs), [`postgresql/open.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/open.rs) |
| `Unsupported` | new work on a removed platform's machine | [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs), [`guard/platform_policy.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/platform_policy.rs) |
| `Unknown` | a step's answer was lost; an uncertain move or remove appends to `log/uncertain.jsonl`, and nothing is cleaned up on a guess | [`sqlite/family.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/family.rs) |

### store.verify

Audits one Store’s physical integrity, schema, history and every stored object, including objects retained outside all live heads.

```js
const report = await layerfs.store.verify("shop", {
  on_progress: console.log,
  signal: controller.signal,
});
```

**Reading a lineage finding.** Run `layerfs store verify shop --json` and
check the report's `status`. The [CLI](../../../../api/crates/layerfs-cli/src/run.rs)
can exit 0 even when the report says `error`. Check `layers` and
`problems_count` too. The [report](../../../../control/crates/layerfs-store/src/admin/verify/layers.rs)
lists only the first 64 problems.

After a merge and publish, look for these [fields](../../../../control/crates/layerfs-store/src/admin/verify/reach.rs)
together in one `problems` entry.

| Field | Value |
| --- | --- |
| `layer` | `structural` |
| `check` | `store.history.lineage` |
| `message` | `absorption differs from independent authoritative-graph reconstruction` |

In the 2.0.1 release this can be a false positive. For example, fork
`piece` from `task` at a Commit, commit on `piece` first, then on `task`,
merge `piece` into `task` and publish `task`. The [publication walk](../../../../engine/crates/layerfs-persistence/src/history/lineage/records.rs)
can save a redundant absorption row. The [lineage check](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/lineage.rs)
in that release reports the same message for this row and for a missing
row. A clean [`store doctor`](../../control/doctor/checks.md#what-is-not-a-doctor-check)
does not rule out a history problem.

Keep the JSON report, the output of `layerfs --version` and the order
of the fork, Commits, merge and publish. Investigate other findings
separately. Do not edit Store records based on this message alone.

The result and cancellation rules are in [data verification](../../../versioned/2.0.0/calls.md#data-verification).
Source: [`store.verify`](../../../../api/crates/layerfs-api/src/families/store/status/verify.rs).

## Related

- [Stores and projects](../../control/stores-and-projects/README.md), [SQLite and PostgreSQL](../../control/stores-and-projects/sqlite-and-postgresql.md).
- [Engine: Store](../../engine/store/README.md), [Store calls](../../engine/store-calls/README.md).
- [backup family](backup.md), [machine family](machine.md), [Doctors](../../control/doctor/README.md).
