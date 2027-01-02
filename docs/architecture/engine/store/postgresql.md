# PostgreSQL

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The PostgreSQL backend of the [Store](README.md): one schema in a PostgreSQL database, reached over a connection string. A Commit locks only its Branch (an advisory key, #389); Store-wide work (compaction, Branch removal, epoch changes) takes the `store_lane` row.

| | |
| --- | --- |
| Source | [`backend/postgresql/`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql), [`config/postgresql.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql.rs), [`sql/postgresql/`](../../../../engine/crates/layerfs-persistence/sql/postgresql) |

The backend is always compiled beside SQLite; it adds the `postgres`,
`postgres-native-tls` and `native-tls` dependencies
([`Cargo.toml`](../../../../engine/crates/layerfs-persistence/Cargo.toml)).
There is no `postgresql` cargo feature: every build serves both Store kinds.

## Schema

```text
 one PostgreSQL database
 +--------------------------------------------------------------+
 | schema <selection.schema>      (one Store; [a-z_][a-z0-9_]*) |
 |  store_lane (id=1)   <-- locked by Store-wide writers        |
 |  store_policy, pack, object_location, inode_value_block,     |
 |  content_signature, store_totals                             |
 |  history_meta, layer_stack, layer, "commit", branch,         |
 |  scope_allocator, binding_hint_block                         |
 |  layer_lineage, commit_lineage, absorbed, reach, file_digest |
 |  init_operation, init_entry, init_host_file   (if created)   |
 +--------------------------------------------------------------+
```

| Difference from SQLite | PostgreSQL | Source |
| --- | --- | --- |
| Types and order | `bigint`, `bytea`; history names `COLLATE "C"`, so paging matches SQLite byte order | [`store.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/schema/store.sql) |
| Pack bodies | one `bytea` per pack, `STORAGE EXTERNAL` (uncompressed, out of line) for ranged `substring` reads; no `pack_unit` table; beside it `directory`, the pack's header and group directory (`body[0..body_offset)`, `STORAGE PLAIN`), which a CHECK holds to the body's prefix (see [delta chains](#delta-chains)) | same |
| Object locations | narrow rows; a unique key `object_location_object_id` on the id (schema 7, #389), the one index every id lookup and the mark's walk use (schema 8 dropped the 8-byte-prefix index `object_location_prefix`, #1417); a location is inserted with `ON CONFLICT (object_id) DO NOTHING`, so the first writer of an id keeps it and a later one is answered lost; each row also carries `ancestors`, its record's delta chain as a physical list (see [delta chains](#delta-chains)) | [`objects/publish.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/publish.rs), [`metadata/locations.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/metadata/locations.rs) |
| Short values | bounded `bytea`/`text` columns and both block bodies are `STORAGE PLAIN` (column storage in `CREATE TABLE`, PostgreSQL 16 or newer), so those tables have no TOAST relation | [`store.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/schema/store.sql) |
| Merge records | none on the server: a merge's records stay in the merging process in a private index that grows on demand ([Store: merge records](README.md#merge-records)); a merge sends no record statement | [`merge_records.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/merge_records.rs) |
| Schema version | `SCHEMA_VERSION = 8` (version 8, #1417: no `object_location_prefix` index; version 7, #389: the unique `object_location_object_id` key, the `history_serial_seq` and `binding_hint_seq` sequences and 64 `store_totals` shards; version 3's ancestor lists and pack directories, #758, plus each Commit's attempt, `commit.attempt` with the partial unique index `commit_attempt`, #776 R1, plus each Commit's author of #1104 renamed its caller, `commit.caller`, null or 1 to 255 bytes); 27 tables, or 30 with acquisition; version 1 is refused (`Integrity`); versions 2 to 7 are refused as `Refused`, each by its own name ("PostgreSQL Store schema version 2 …: not supported by this release and not migrated; create a new Store", "… 3 …" to "… 5 …: written before LayerFS 2.0.0 and not opened by this release; keep it, unmount its Workspaces and run `layerfs store upgrade <store>` on it once with …", and "… 6 …" and "… 7 …: not opened by this release; upgrade it in place with `layerfs store upgrade <store>`") by the Full, Light and diagnostic checks before any source comparison; an open converts nothing (only `store upgrade` converts versions 6 and 7, see [Format upgrade](#format-upgrade)), and runs no in-place migration first, so a version 2 Store that predates the GC, `kept_node` or position additions gets the same named refusal (#776); the checks read `store_policy.trace_salt` through the row's JSON form, so a Store without that column still reaches the version check | [`schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/schema.rs) |
| File operations | none: no seal, snapshot, heads digest, checkpoint or reclamation (`Handles::file` is `None`) | [`selection.rs`](../../../../engine/crates/layerfs-persistence/src/config/selection.rs) |

## Authority and access

```text
 PostgresHandles::create(selection, policy, history)    (Init only)
   schema exists in pg_namespace? --> Refused "schema exists", nothing written
   one Stage transaction: CREATE SCHEMA, Store + acquisition tables,
   store_policy row, history_meta row (catalog id, incarnation, binding)
   then open with the Full check

 open_writable / open_read_only / attach_read_only(selection)
   one simple-query round trip, as selection.check says:
     Full : REPEATABLE READ snapshot; exact table set; live column
            definition (the rows of information_schema.columns, read
            from pg_class, pg_attribute and pg_type) vs the recorded text;
            history_meta and policy rows; server_version
     Light: one autocommit statement; history_meta and policy rows,
            recorded source length, acquisition tables by to_regclass,
            server_version
   wrong binding, catalog id, incarnation, identity format or schema
   version: Integrity; a policy row that does not validate: Malformed
```

| Call | What it answers | Source |
| --- | --- | --- |
| `create` | A new empty Store with Init's acquisition tables; projects reach it only by Init, nothing converts a SQLite Store | [`config/postgresql.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql.rs) |
| `Full` check (default) | Init, Store connect, the host's Store service and the CLI's one-shot Store reads; the only check that finds a column changed by hand | [`schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/schema.rs) |
| `Light` check | A Sandbox daemon's writer, Workspace and control readers, and `attach_read_only`; a hand-changed column fails the statement that uses it instead | [`open.rs`](../../../../engine/crates/layerfs-store-service/src/store/open.rs), [`lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) |
| `binding(selection)` | The binding key a schema records, read in one read-only session, so a home that did not create it can open it | [`config/postgresql.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql.rs) |
| `attach_read_only(selection)` | One read-only session under the recorded binding, returned for the caller to compare with its own | same |
| `postgresql_access(url, schema)` | Server version, one round trip's latency, `current_user`, whether the schema exists, and each privilege a Sandbox's reads and writes need that the role lacks: the schema's `USAGE` and `CREATE`, the database's `TEMP` (merges stage in temporary tables), each table's `SELECT`/`INSERT`/`UPDATE`/`DELETE` and each sequence's `USAGE`. What only a compaction needs (the database's `CREATE`, `pg_read_all_stats`) is not asked: `compaction_missing` checks it when a compaction starts | [`access.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/server/access.rs) |
| `postgresql_status(url, schemas)` | Server version, one round trip's latency and each named schema's size | [`status.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/server/status.rs) |

Each direct CLI one-shot read (`is_one_shot_read`, the host worker's read list) holds the Store's lease
while one read-only PostgreSQL session checks the live schema and binding and
serves the entire query. Each invocation performs the Full check with the
configured TLS mode. It closes the session before releasing the lease.

The host worker's route for the same reads (#819 P-B) keeps such sessions
open between calls: each is opened once with the Full check, then lent to
one call at a time. Before a held session serves another call,
`PostgresStorage::current` runs the Light check's one statement on it,
answered within `READER_CHECK_TIMEOUT` (5 s, counted in
`SqlWork::round_trips`), and compares what it reads with the open: the
schema and format version, the recorded binding and the catalog id derived
from it, `catalog_incarnation` and the policy. It does not ask when its
backend started, as the open does: a connection keeps its backend, and
`pg_stat_activity` took the server most of the check's time (1.0 of 1.2 ms).
A quarantined session, a
closed or silent connection, a late answer, a compaction swap, an upgrade,
or a schema dropped and initialized again (even at the same incarnation,
for another binding) quarantines it. The control layer's pool then closes
the Store's other idle sessions and opens one new session for the call, at
most one check per call: a route decision, as the mount reader's `usable()`
above is, so nothing is retried. A read's first statement goes in the
check's message when the connection has prepared it: the history context of a
file read or of one Branch (`HistoryCatalog::read_context`), else the project
by its name (`FirstRead`,
[`first.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/first.rs)):
one round trip answers both. The check alone decides, and the 5 s are its
own: once it passed, the read's reply is waited for on that session as a
read's sent alone is, with no limit but the connection's, so a read that
takes longer than the check may is still sent once. The call takes the
reply where it would have sent the statement. It answers that call's first
statement only: any other use of the session (another statement, the next
check, `usable()`) forgets it, so it never answers a later read with what
was true at the check. A session that fails its check is closed at once and
takes the reply with it. The control layer's pool owns the sessions
([PostgreSQL credentials](../../control/stores-and-projects/sqlite-and-postgresql.md#credentials)).
The in-process Store service still owns writable sessions and the Light
checks for its control and pooled readers. The Sandbox reach and held-head
paths keep their existing Light sessions.

`access` and `status` open one connection for the call and close it, run
read-only queries only and never retry. An authentication or unknown
database error is `Denied`; any other connection failure `Unreachable`,
including a server silent past the 5 s connect-and-login limit
(`POSTGRESQL_HANDSHAKE`). The driver bounds only the socket, so every new
connection is waited for within that limit: a session's ordinary connection
is dialled on its own runtime under a timer, which drops the dial at the
limit; a synchronous client (the lane, `access`, `status`, compaction
recovery) is dialled on its own thread, and a dial left waiting ends when the
server answers or the socket closes. The
diagnostic driver gives its connect and login the same limit under a longer
deadline. `Connector::new` pairs a single `localhost` host (with no
`hostaddr`) with `127.0.0.1` and `::1` via `hostaddr` while keeping
`localhost` for TLS verification, so roots without `/etc/hosts` reach
either IPv4 or IPv6 loopback without DNS. Before that expansion, writable
sessions (`Connector::new(..., true)`) and `store.connect`
([`address.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/address.rs)
`refuse_multihost`) refuse any URL that lists more than one `host`,
`hostaddr` or `port`, or enables `load_balance_hosts` (#812): in
persistence `BackendError::MultiHost`, a `Refused` status that names the
cause and the reconnect, so a Store saved with such a URL before #812 says
why its writer no longer opens; `InvalidInput` with a `<one-server-url>`
fix at `store.connect`. A writer and its
lane connection dial independently, so a client-side host list could put
them on different servers during split brain. A single host name resolving
to multiple DNS addresses is not covered at URL parse time; HA deployments
must put failover behind one address (a VIP or a proxy in session mode)
with a single writable primary. The
session keeps the frozen policy and server version the open check read, so
`PackPersistence::policy` costs no round trip afterwards.
`compaction_missing(session)` checks what a compaction needs Store-wide on
the compaction session in one read-only round trip: the schema's `USAGE` and
`CREATE`, the database's `CREATE` (the scratch schema) and `TEMP` (its
visited set), `pg_read_all_stats` (the recorded owner's `pg_stat_activity`
row and its `pg_terminate_backend`) and ownership of the Store's tables,
before the intent, the mark and the `lfs_gc_<hex>` scratch schema; the first
privilege the role lacks is
`Unsupported`, naming it (AC-44). It is reachable from a session because a
compaction holds one already and never retains the URL.
`PostgresSelection`'s `Debug` redacts the URL.

## Session

```text
 postgresql::Session
   admission: Admission          FIFO turn, as on SQLite
   state: Mutex<State>           client: the ordinary driver
                                 (tokio-postgres on the session's own
                                 current-thread runtime) or the
                                 diagnostic one; statement cache 256,
                                 quarantined, the connection's backend
                                 (pid, start), the closed connections'
                                 backends not yet ended, work counters
   held_ops, orphans             ops with their held keys (empty key list
                                 after reconnect); orphan labels to delete
   lane: Mutex<Option<LaneConnection>>
                                 second connection, opened on first
                                 hold_lane (the synchronous postgres
                                 client), with the id of its open
                                 lane transaction
   settings: schema, synchronous_commit, lock_timeout_ms, keepalive, keepalive_local
   connector: Config; TLS as its sslmode says (`session/tls.rs`)
```

| Event or counter | Meaning | Source |
| --- | --- | --- |
| New connection answered with an error | `Rejected` | [`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/connection.rs) |
| No connection made, or none made and logged in within 5 s (the URL's `connect_timeout` when set; LF13) | `Closed` | same |
| Lost reply inside a transaction, or a SQLSTATE without a definite rule (class 58, class XX, ...) | `Unknown`; session quarantined and its connection closed (below) | [`transaction.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/transaction.rs), [`rows.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/rows.rs) |
| A statement refused with a reply in class 21, 22, 23, 42, P0 (PL/pgSQL, such as the `pack_immutable` trigger's `P0001`) or 54 outside the capacity codes | `Integrity`, definite; the transaction is rolled back | [`rows.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/rows.rs) |
| `COMMIT` refused (deferred constraint) | the error; counted as a rollback | same |
| A body that ignored a statement's refusal and returned success (#768) | The transaction ends with `SELECT 1; COMMIT`: in an aborted transaction the `SELECT` answers `25P02` and the `COMMIT` never runs, so the session sends `ROLLBACK` and answers the first refusal it saw in that transaction (else `Integrity`), definite and counted as a rollback. That holds when the body sent nothing after the refused statement: a statement it sends after it answers `25P02`, which has no definite rule, so the transaction is `Unknown` and the session quarantined. A bare `COMMIT` there would be answered with the tag `ROLLBACK` and no error, which reads as success. A failed `ROLLBACK` quarantines: `Unknown` | [`transaction.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/transaction.rs) |
| The guard `SELECT` itself refused with another definite error (a `statement_timeout`, a cancel) | The server skipped the `COMMIT` and left the transaction aborted: the session sends `ROLLBACK` and answers that error, definite. After a refused `COMMIT` (a deferred constraint) the same `ROLLBACK` finds no transaction and only warns. A failed `ROLLBACK` quarantines. Not covered by a test: neither error can be made to hit the instant `SELECT 1` deterministically | [`transaction.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/transaction.rs) |
| `round_trips` | each exchange that waits for the server; the handshake is not one | same |
| `prepares`, `connects` | statement-cache misses and COPY statements; new connections (session and lane, a reopen included) | same |
| `connect_ns`, `probe_connects`, `returned_bytes` | connection handshake wall time, `Connector::ask` connections (the pooler probe, and those that end a lost reply's backend; separate from `connects`), and wire column payload bytes returned (layerfs-project#290 R0) | [`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/connection.rs), [`rows.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/rows.rs) |
| `reopens`, `last_reopen_ms` | writer reopens that settled and served (a failed attempt is not counted), and the wall-clock time of the last one in ms since the Unix epoch ([Writer reopen](#writer-reopen)) | [`reopen.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/reopen.rs) |
| TCP keepalives and `tcp_user_timeout` | Client socket on TCP (`SO_KEEPALIVE` 10 s idle / 3 s interval / 3 probes via driver keepalive config; client `TCP_USER_TIMEOUT` 30 s on Linux only — `tokio-postgres` `connect_socket.rs` applies it under `#[cfg(target_os = "linux")]` and leaves it unset elsewhere), never startup options; server GUCs (`tcp_keepalives_idle` 10, `tcp_keepalives_interval` 3, `tcp_keepalives_count` 3, `tcp_user_timeout` 30000) sent as session `SET` inside messages already sent: the open's check (`Full` before `COMMIT`, `Light` after its `SELECT`), the peer's and reopen's `read_backend` before its `SELECT`, and `SET LOCAL` in `lane_begin`/`branch_lane_begin`, so no extra round trip and a default PgBouncer session pooler accepts them. A URL (`postgres://`/`postgresql://`) or keyword conninfo setting a keepalive parameter key (`keepalives*` or `tcp_user_timeout`, percent-decoded in URLs) or an `options` GUC assignment (`-c`/`--` setting `tcp_user_timeout` or `tcp_keepalives_*`, with `-` in the GUC name left of `=` treated as `_` as PostgreSQL's `ParseLongOption` does, after URL decoding and conninfo unescaping) gets neither client nor server change; values merely naming them (such as `application_name=keepalives_probe` or `application_name=x#keepalives_idle=7`) do not opt out. A URL's query is the text after the first `?` after any credentials (credentials before the first `@` are skipped), split on `&` with keys and values percent-decoded and no `#` fragment cut (tokio-postgres's `UrlParser` has no fragment handling, so `#` stays in a parameter value). Handles that never reopen get them at their open check: compaction's session never reopens ([`compact/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/run.rs) never calls `enable_reopen`, and product `enable_reopen` calls are at [`store/open.rs`](../../../../engine/crates/layerfs-store-service/src/store/open.rs) `:439` and `:458` plus the delegating `peer.enable_reopen()` at [`reopen.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/reopen.rs) `:190`), so `held_op_ids` on it equals the ops holding advisory keys | [`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/connection.rs), [`profile.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/profile.rs), [`schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/schema.rs) |

The ordinary driver is a tokio-postgres client on a current-thread runtime
the session owns, with its connection as a task on it
([`driver.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/driver.rs));
each call blocks on that runtime, so the socket is served only while a call
waits, as the synchronous `postgres` client (the same client polled inline)
did before. Every call except a pipeline or read-only autocommit flight waits
for its reply before the next is sent. `Session::pipeline`
([`pipeline.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/pipeline.rs))
stays writable-only (rejecting read-only sessions with `ReadOnly`) and
sends several requests (prepared statements with binary parameters, and
simple-protocol text) before awaiting any reply and collects every reply in
order, never stopping at the first error: each request ends in its own
`Sync`, so inside a transaction the requests after a failed one answer
`25P02` and a `COMMIT` rolls it back. It counts one round trip for the
flight, plus one for preparing every statement not yet cached, all in one
flight of their own (`prepares` counts each). A request that cannot be
encoded (a value that does not convert, or an `io::Error` while encoding: a
NUL byte in a text, a message past the protocol's length) stops the flight
before it: it and every later request never went out and are refused
definitely (`Integrity`, `sent` false), and when earlier requests went out,
one `ROLLBACK` follows. Only a sent request's lost reply quarantines the
session (an unsent one lost nothing); a reply the server gave is the
caller's to classify. A prepare flight follows the same rule. The fused Workspace Commit uses it
([Fused Commit](#fused-commit), #768 stage 2), sending every request of its
one transaction in one flight; `postgresql_pipeline.rs` proves that a flight is one network wait by
holding every server byte at a proxy until the server shows the whole
flight ran.

A writer turn (`Session::decided_turn`) can also carry one write unit
(#818 I3b): one transaction spread over several flights of the turn, each
sent once the previous flight's replies are read, so a later flight can use
an earlier one's answers. `DecidedTurn::prepare_unit` prepares the unit's
statements in one flight before the transaction opens, outside any
transaction, and the turn holds their handles, so a statement-cache clear
between flights cannot drop one. `DecidedTurn::send_in_unit` sends one
flight that binds only those handles (any other statement, or a parameter
count that differs, is refused as `Integrity` before anything is sent). The
first flight carries the unit's `BEGIN` with the lane row
(`write_begin(true)`). `open` keeps the transaction open after a flight, and
the last flight ends with the unit's own `COMMIT`. The flights are counted
as ordinary flights; the caller counts the unit's one transaction
(`count_unit`). One attempt: a lost reply quarantines the session, and
nothing is resent. A refused or unsent request is followed by `ROLLBACK`
and the leftover barrier release in one more round trip. The exception is a
first flight that sent nothing: it began no transaction and took no
barrier, so nothing more is sent. After a failed flight, a further
`send_in_unit` in the turn is refused as `Integrity` with nothing sent,
because it would run outside the closed transaction. A turn that ends
with the unit still open rolls it back the same way and counts it as rolled
back; it never commits. A panic between the unit's flights closes the
connection instead. While a unit is open, the turn's ordinary `send`, a
second `prepare_unit` and a call inside the thread's held lane are refused
as `Integrity`. `postgresql_session_unit.rs` covers a committed unit, a
refused unit, the guards (including a flight after a rollback and a first
flight that sent nothing), and drop and kill sweeps at every step of a
two-flight unit's replies: the rows are either the committed result or untouched. No
product path opens a unit yet.

`sslmode` is used exactly as given: the driver's default `prefer`
costs one extra round trip per connection on a server without TLS, so a
loopback or private route can give `sslmode=disable`; other routes give
`require`, which verifies the server's certificate chain and host name (the
`native-tls` connector built with its defaults). The client reads no
`verify-ca` or `verify-full` and no certificate or key file: a connection
string naming one is refused (`Malformed` here, `InvalidInput` at `store
connect`). The process's one TLS connector is built, and the system trust
roots loaded, at the first connection whose server accepts TLS
([`tls.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/tls.rs)):
a server that answers `prefer`'s request with no TLS, and `sslmode=disable`,
load none. Building it (60 to 120 ms for 148 roots) counts against that
connection's 5 s dial limit; a process whose TLS cannot start still reaches
a server without TLS, and is refused (`Integrity`) by one that accepts it.
A private CA is trusted the platform's way: on Linux `native-tls` is
OpenSSL, which trusts the system's roots and those `openssl-probe` reads
from `SSL_CERT_FILE` (and `SSL_CERT_DIR`) in the environment of the
process that dials, so the variable reaches only that process's calls: a
Sandbox's daemon is started with a cleared environment (`PATH` only) and
reads none, so a CA its Store needs is added to the machine's system
trust store; on macOS it is the Security framework, which reads no such
variable, so the CA must be trusted in the login or system keychain.
Transaction-local settings (`search_path`, `synchronous_commit`,
`lock_timeout`, `jit`, `plan_cache_mode`, `enable_seqscan`, and the lane
keepalive `SET LOCAL` twin) are `SET LOCAL` in the same round trip as
`BEGIN`, so a transaction-pooling proxy never carries them to another
session ([`profile.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/profile.rs)).
TCP keepalive GUCs otherwise use session `SET` piggybacked on the open check
(`Full` before its `COMMIT`, where a session `SET` survives commit; `Light`
after its `SELECT`) and on reopen's `read_backend` before its `SELECT`, on
read as well as writable connections
([`schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/schema.rs),
[`reopen.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/reopen.rs)).
On a writable open these session `SET`s run inside `schema::check` before
writable pooler detection (`probe_transaction_pooler`, or its deferred
mount-probe check), so a transaction pooler that reuses a backend without
reset may retain a session `SET` left by a connection; writable opens are
refused once pooler detection identifies a transaction pooler, and lane
`BEGIN` uses `SET LOCAL` so it leaves no session setting behind.

A quarantine closes the session's ordinary connection (finding #3), and
the server ends its backend: the client is dropped, its connection task
sends `Terminate` when no reply is outstanding, and the task is aborted
after at most 1 s, which closes the socket. Kept open, that backend stayed until the
process exited: a transaction the server aborted with an error has already
released its row locks, but the session's advisory keys (mount and
compaction presence) survive any abort, and an uncertain outcome that left
the transaction live (a lost reply, or a body error classed uncertain) kept
every row lock, a write's `store_lane` row included, so every other writer
failed `Busy` after its lock wait. Closing ends all of it. Nothing is replayed
and the outcome stays unknown. The closed connection's backend (pid and
start, read when the session opened) is recorded as lost until it is proven
gone. On a session that does not reopen (persistence and compaction
handles), every later call is refused before it reaches a connection, and
`PostgresStorage::usable` answers `false`, so the caller opens a new
session. The Store service's writer and readers reopen instead: the next
call opens one new connection and settles what the closed one left before
serving ([Writer reopen](#writer-reopen)). GC intent rows are
untouched: an intent's owner stays live by its recorded process, not by
this connection. A diagnostic driver
keeps its read-only connection, whose deadline and cancellation outcome are
still read ([`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/connection.rs)).

A mount, a compaction claim and their registrations keep session advisory
keys (Store, project and Branch) across statements
([`admission/advisory.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/advisory.rs)).
The lock and the unlock are each one autocommit `Bare` statement for all of
an intent's keys (since #768 steps B and C a Branch mount's lock is a
statement of its admission message and an owner release's unlock rides in
the release's message, [GC admission](#gc-admission)), outside the
generation fence (#776 P2): a fenced
statement would take or drop a key and then answer `Stale`, leaving it held
with no intent row behind it. The lock statement checks the generation
itself and tries no key when it moved. No key outlives a failed lock: a
refused or pooled lock gives back exactly the keys it was granted, and a
lock statement that fails, or whose reply cannot be read, quarantines the
session, whose closed connection gives back every key. An unlock attempts
every key it is given in its one statement; one that fails is handled the
same way ([GC admission](#gc-admission)). Transaction-pooling proxies
(such as PgBouncer in `transaction` or `statement` mode) are unsupported
for writers while session pooling works (#776 C1, #813): at writable open
(`PostgresHandles::validated`) and before schema DDL in
`PostgresHandles::create` (`probe_before_create`), the primary connection
writes a random token to the session-scoped setting `layerfs.session_probe`,
seeds `backend_pid` from the opened backend, and opens a short-lived probe
connection while the primary connection is idle (`Connector::one_row`: its
dial, login and statement all within the connect limit, so a paused or
full pooler is `Closed` rather than a wait); if the probe sees the same
`pg_backend_pid()` or the probe token, the call is refused as
`Unsupported("transaction-pooled PostgreSQL connection")` before writing
anything. A Sandbox daemon's writable open (`PostgresSelection::mounts`,
layerfs-project#274) opens no probe connection of its own: the probe's read
rides on the first query of its mount admission peer, the second connection
it opens at once (`prepare_mount_writes`), and a probe that peer did not
run (one opened earlier) runs on its own connection there, before any
mount. The probe is best effort: a pooler that hands it another idle
backend passes. The guards are what hold: every session lock and unlock
statement (`mount/lock.sql`, `gc/lock_session.sql`, `mount/unlock.sql`,
`gc/unlock_session.sql`) guards on the session's expected backend pid so a
foreign backend never acquires or releases another service's keys; a
backend mismatch, or a missing `layerfs.released` token after a successful
owner release `DELETE`, quarantines the session and answers
`Unsupported("transaction-pooled PostgreSQL connection")`. An unlock on
the session's own backend that answers `released = false` gave back a key
that was not held, which is neither. Behind such a pooler the quarantine
does not end the server backend, so keys it took there stay held until the
pooler recycles it. Mount, merge,
Init and the removals refuse it rather than run unadmitted.
Only a catalog with no GC admission at all (`HistoryError::no_admission`)
lets them proceed. A refused shared key reports its exclusive holder (a
compaction or removal row, or else the key's backend as `BusyOp`), never
peer mount rows.

### Writer reopen

The Store service's writer session reopens after a quarantine
([`reopen.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/reopen.rs),
enabled by `PostgresStorage::enable_reopen` in the service's
[`open.rs`](../../../../engine/crates/layerfs-store-service/src/store/open.rs)),
and so do its readers (the control reader and every Workspace reader).
Persistence and compaction handles do not: they keep the refusal above.
Before the reopen, one lost reply refused every later Commit, mount,
unmount release and kept-ordinal rewind of that service until it closed,
and a reader whose connection closed failed every later read of its
Workspace (a lost control-reader reply failed every later resolution of
the service, any Workspace's).

The next call that takes the session's turn outside a held lane opens
exactly one new connection before its own work: a new session for a new
operation, never a resend of the one whose outcome stays unknown. A
connection the server already closed (a terminated backend, a server
restart, a dropped route) is seen before anything is sent, with no round
trip, and is quarantined first: nothing of that call had gone out, so it
loses nothing and proceeds on the new connection. The reopen settles, in
order, before the new connection serves anything:

| Step | What it does | A failure |
| --- | --- | --- |
| 1. End the old backends | One message ends every recorded lost backend by pid and start (`pg_terminate_backend` bounded by `lock_timeout`, 30 s when unset), then reads the list of backends anew: one no longer listed is gone, also when it exited by itself before the signal. One whose start is unknown (the role could not read it) is never ended: the pid alone may name another client's backend | A backend not proven gone stays recorded and the reopen proceeds; a later `pass_lane` ends it before any resolution concludes "not committed". Only a lost reply fails the reopen |
| 2. Read the new backend | The Store's generation, `pg_backend_pid()` and the backend start in one statement | a moved generation `Stale` |
| 3. Keep labels without keys | Every intent the session still holds (`held_ops`: its live mounts) lost its keys with the old connection. The op stays in `held_ops` with its key list emptied and its label row untouched: a mount after reconnect is a label without a lock. Its live label row still refuses removals and compaction, and every publishing write checks its own label; `gc_release` finds the op by `holds_op`, sends no unlock for an empty key list, and deletes the row | No key is taken, so a key another session holds never refuses the reopen. A moved generation is caught at step 2 (`Stale`). A newly registered mount after the reconnect takes its own keys normally |
| 4. Release orphaned rows | Two kinds of intent row no caller will release: a mount whose admission reply was lost (it may have committed its row and never reached its caller), and an op whose release could not be sent because its turn found the session quarantined (its owner has given it up, so it left `held_ops` as an orphan). Each was recorded inside the turn that found it; its row is deleted by the owner release's generation-checked statement, by op id (token `reopen`). This step runs only when step 1 proved every closed connection's backend gone, so no admission `COMMIT` can land after the delete; otherwise every orphan waits for a later reopen | An orphan whose delete was answered is forgotten (a definite refusal leaves the row). One whose delete may not have run (a lost reply, its prepare's included) stays, with those not yet attempted, and the reopen fails. The delete names one op and is a no-op once the row is gone, so sending it at a later reopen never touches another op's row |
| 5. Prepare again | What the closed connection had prepared ahead of its use is prepared on the new one in one flight ([below](#statements-prepared-ahead)): on the writer a daemon's Commit statements (`prepare_mounts`) or those of a change of files (`prepare_sdk_writes`, #818 W4), on the mount admission peer, which reopens for itself, those of a mount and an owner release. A reader's are prepared at their next use | as any prepare |

**Custody never straddles a reopen.** Every change to `held_ops` and the
orphans happens inside a writer turn, together with the statement that
changes what the connection holds, and a reopen reads them inside its own
turn, so a reopen never sees an op half registered or half released. A
mount's one-message admission holds its op, or records it as an orphan,
before its turn ends. A release takes an op the session held from `held_ops`
after the turn is ready and puts it back before the turn ends whenever its
delete did not succeed (with its keys, or with its empty key list), so a
refused release of an unkeyed label keeps the op tracked for `orphans`
([`release.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/history/release.rs));
it only restores an op this session already held, never inserting one it
did not hold. A registration statement by
statement (removal, Init, merge, compaction and a mount's fallback) takes
its keys in one turn and writes its row in a second turn pinned to the
connection that holds them (`Session::ready_pinned`, by the connection's
epoch, `State::closed`): once that connection has closed, the pinned turn
is refused `Unknown` before anything is sent and the row is never written
keyless. Its op is held inside that second turn. Every unlock of keys that
are not in `held_ops` (a refused lock's grants, a failed registration's
keys, an earlier level of a registered op, a compaction claim) is pinned the
same way and sends nothing once that connection has closed, since the
current one holds other ops' levels of the same keys. Only that pin refusal
counts as unlocked; any other refusal before the unlock is sent (a closed
session, same-thread re-entry, a poisoned lock) is answered as it is.

Pooler detection, the generation fence and `lock_timeout` apply to the new
connection as to the first; it is opened with the same settings and
connector. **One reopen attempt per public call.** A Commit, a mount, an
unmount, a resolution and an SDK Store call each run inside
`layerfs_persistence::one_call` (the Store service's `BoundWorkspace` and
`methods::call` entry points, and each daemon control request as a whole,
so a Commit request's custody resolution and its own Commit share one
budget): each session attempts at most one reopen in it. Sessions are told
apart by a process-unique identity, never reused, so a session closed and
opened again within a call has a budget of its own. The scope is the
calling thread's: a thread spawned inside a call starts unscoped (one
attempt per turn) unless it scopes its own work; no product call hands a
session's work to such a thread (a Commit's construction thread takes no
session turn). A reopen that fails answers its error, the session stays quarantined,
and a later call may try once more; a connection that closes again later in
the same call is refused `Unknown`, not opened a second time. Outside a
call scope the budget is one per turn. There is no loop or backoff. Calls
queued for the writer's turn see the new connection in turn, so several
calls waiting when the connection died reopen it once. A call inside a held
lane never reopens: its lane transaction relies on the closed connection.

A reader holds no keys and writes nothing, so its reopen settles nothing
beyond steps 1 and 2. Its store-service session no longer latches an
uncertain read as a permanent failure (`StoreReader::reopening`). A read
refused with an unknown outcome on a connection this call did not open is
read once more in the same call, on a new connection (`read_statement`,
layerfs-project#283). Sending it again is safe: it is one read statement,
nothing changed on the server, and the caller saw only the refusal. That
reopen is the call's one; a second loss in the same call is refused
`Unknown`, and the next read reopens. The case it covers is a backend ended
while its reader was idle: the client may send the next statement before
the backend's FATAL and close reach it, and that statement's reply is lost.

Retained uncertain Commits are not resolved inside the reopen: the Store
service keeps no Workspace registry, and an owner job run from inside the
writer's turn could wait on that turn. A file call's private Workspace has
no next Commit: when its publication's reply is lost, the call runs
`Session::release_lost` once: on one new connection it ends the lost backends,
as the first step of `pass_lane` does, and once all are proven gone deletes the
mount intent's row. It takes no lane, so it holds no other writer up; it may
wait for the statement another thread runs on the same session. The dial, the
login and both steps share the connect limit (5 s, or the URL's
`connect_timeout`), of which the server waits at most half for the backends to
exit, and the rest of the call reopens neither session. Then the call closes the
Workspace, without reading the outcome; the answer stays `Unknown`. A file call
whose bind loses the reply gives up that intent the same way, and so does a
merge or a `branch.publish` that loses the reply to its own row's registration
or release (`gc_admission.rs`). Either row refuses every removal in the project.
`branch.remove` checks for holders and writes its marker in one transaction
under the publication lane, with no separate registration or release. It
still respects a live retirement row from an earlier client. A file call
that ends any other way, its change published or refused, does so only when the release
of its intent loses the reply; its own answer stands.

**A server that cannot be reached at that moment, falls silent, or refuses or
loses the one release, leaves the hold.** Nothing is tried again, and the Branch
counts as mounted (`MountsActive`). A merge or publish row keeps refusing
what it refused (`Busy`). Where another connection of the call
still answers, a lost release marks the row uncertain instead (`Unresolved`),
and only an operator ends that hold, as below. What ends any other hold
depends on where the owning process ran (for the CLI the host worker, which
ends 60 s after its last call; an SDK program itself); a lost bind's hold goes
earlier, at the same session's next file write or mount:

- Linux: once that process has ended, `branch remove` from the same boot and
  PID namespace finds it gone and settles the hold. From another container or
  computer it stays.
- macOS: it stays after the process has ended too, because no PID namespace is
  recorded there and nothing proves the owner gone.

Where it stays, an operator who knows that the process has ended runs `store
repair-mount-holders`: `preview`, `settle --op OP --force` (the holder still
looks `live`), then `release --op OP`. The cleanup above does not cover an
unmount's release, that of a file call whose bind was refused after it
registered, or a lost reply in `project.init` or `project.delete`.

A mounted Workspace whose publication is unknown breaks without replay.
The attempt index remains available to the caller. Backend settlement is
independent of mount admission and must still protect a late publisher.
`SqlWork.reopens` counts reopens that served and `last_reopen_ms` records
the last one; neither is in the observation wire format.

**Known limit: a lost backend that can never be ended.** A closed
connection's backend whose start the role could not read, or one a session
lock showed on another backend (a transaction-pooling proxy), cannot be
ended by pid and start, so it stays recorded for the session's life. Every
later `pass_lane` on that writer then answers `Unknown` without sending, so
step 4 never runs (orphaned rows stay until the daemon
exits and the owner is settled). Concluding "not committed" without proving
the backend gone could install a Commit twice, so the record is kept. A
role that can read its own backends' starts (the default) never meets it.

## Transactions

| `Mode` | `BEGIN` | Lane row | Used by |
| --- | --- | --- | --- |
| `Read` | `REPEATABLE READ READ ONLY` | no | history reads, policy |
| `Write` | `READ COMMITTED` + `synchronous_commit` + `lock_timeout` | Store advisory key (shared for per-Branch writes, exclusive for Store-wide mutations); nested in a held per-Branch lane: no `store_lane FOR UPDATE` (#389) | history writes, allocation, acquisition writes |
| `Stage` | `READ COMMITTED` + `synchronous_commit` | no | schema create |
| `Publish` | as `Write` + `jit` and `enable_seqscan` off + `plan_cache_mode` = `force_generic_plan` (one plan per statement, below) | lock-free (`UNIQUE (object_id)` + `ON CONFLICT DO NOTHING`, sharded `store_totals`; compaction is excluded by the Store GC key, #389) | one Save publication, up to 16 MiB − 1 |
| `Snapshot` | `REPEATABLE READ` + `synchronous_commit` + `jit` off | no | the garbage-collection mark: reads history, locators and packs from one snapshot and writes only `kept_node` |
| `Immutable` | none; autocommit statements (and `typed_flight` read-only flights) | no | locates, pack reads, inode values, combined `node_roots` |
| `Statement` | none; exactly one autocommit statement (`typed_flight` refused) | no | Init's acquisition reads (owner joined), the signature ring, `branch_snapshot`, a Branch by id or name, a Branch page (`branches_from`), a Commit or Layer by id, a LayerStack by id or name, a project's `project.remove_file` markers (alone or with a node's serial), a read call's context (`read_context_*`), `digest_roots` (up to `FILE_DIGEST_WINDOW` = 1,024 contents) |
| `Admit` | as `Publish`: `READ COMMITTED` + `synchronous_commit` + `lock_timeout` | never | a mount's GC registration ([GC admission](#gc-admission)), binding hints and file digests ([Commit round trips](#commit-round-trips)) |
| `Bare` | none; exactly one autocommit statement that may write, sent as written | no | the GC session keys and the owner's release; each carries its own generation check ([GC admission](#gc-admission)) |
| Alone | as `Publish`, or as `Write` with the lane row for the inode reservation; one statement, sent in one pipelined message with the generation fence, a per-attempt token and the `COMMIT` | as its `BEGIN` | a Save's block allocation, the return of ordinals it did not use when it publishes nothing else, an overflow binding batch, the inode reservation ([below](#a-transaction-of-one-statement)) |
| Fused | as `Publish`, sent in one pipelined message with the generation fence and a per-attempt token | Store advisory key shared + per-Branch advisory key (`pg_advisory_xact_lock_shared` / `pg_advisory_xact_lock`) after lock-free Packs/Hints and before Rows; never `store_lane FOR UPDATE` (#389) | a Workspace Commit over its bound head ([Fused Commit](#fused-commit)) |

Source: [`transaction.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/transaction.rs),
[`profile.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/profile.rs).
A single statement sees one snapshot, so `Statement` reads a Branch and the
rows it resolves to coherently. A read call's Branch-by-name and marker reads
are each one such statement (#818 R1): one round trip, where a `Read`
transaction costs three (its `BEGIN` and fence, the statement, `COMMIT`).
Each still sees a snapshot of its own, as the separate transactions did, and
the markers are still read after the head resolves, so a later read can only
hide more. A read call naming `main`, a Branch or a full node identity
reads all of that in one statement instead (#818 R5, `read_context_named` or
`read_context_node`): its stack, Branch, node record with its serial, the
Commit's recorded Branch and the project's markers come from one snapshot,
one context row then one row per marker (records carry no arrays). The
markers are those `path_removals` already loads; nothing caps them. A
history walk (`fs.blame`, `fs.revision`) reads its first-parent Commits in
windows of 16, 32, 64 then 128, each one such statement
(`lineage_chain_window`, #818 H4): it follows the Commits' run segments
through the `commit_runs` (run, depth) index, a run being one first-parent
path whose first Commit's parent lies in another run, and returns each
Commit's row and `history_serial` with its segment and depth, so the order
is checked in Rust. A row is that Commit's read: one that fails to decode
refuses only when the walk reaches it, and a gap ends the window so the walk
reads the next Commit itself. SQLite reads no window (the catalog's default,
one Commit and serial at a time, is not sent there). Statements outside a transaction name the
schema (`{s}` in [`postgresql/history`](../../../../engine/crates/layerfs-persistence/sql/postgresql/history)).
Writes are never `SERIALIZABLE` and never retried.

**One plan per statement.** The server plans a prepared statement for the
values it is given, at each execution, while it judges that cheaper than one
plan for any values. Planning a read of a few ids took several times as long
as the read, and a publish's rows statement took 6 to 8 ms to plan and under
1 ms to run. The reads by key sent outside a transaction (`locate`, the chain
statements, the pack ranges, the inode values) therefore take their arrays
from a sub-select (`hidden` in
[`prepare.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/prepare.rs)):
the planner sees no array, both plans cost the same, and from the sixth
execution on a connection the server keeps the one for any values. A publish,
a mount's registration and the fused Commit ask for that plan from the first
execution on, with sequential scans off. One plan suits every number of ids,
because each reaches its table by one probe of a key (`LATERAL ... OFFSET
0`). It suits every size of the Store too: a condition beside each key that
is true for every row, `(x.pack_id>0 OR to_tsvector('') IS NULL)`, prices a
scan by the row without ever running its second half, so that a plan made
while a table was small does not scan it once it has grown. The history's
reads of many rows by key (the name hints, a window of main's Layers, the
ids of a prefix), whose plan for any values the server may keep too, and the
one join a publish sends (the lists it clears) carry such a condition as
well. A read of one row by its id carries none.
[`kept_plans.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/kept_plans.rs)
checks the plans, that they are kept, their rows, and that a plan kept since
the tables had 51 rows still goes by the keys at 5,000.

**Statements sent ahead.** A history write often knows its next statements
before the first of them answers: a fork reads the stack, its epoch and head,
the base's line and the free name, then inserts the Branch and reads it back.
The code still asks them one after the other, but first names the run
(`Transaction::ahead` in
[`statement/transaction.rs`](../../../../engine/crates/layerfs-persistence/src/history/statement/transaction.rs)),
and a PostgreSQL transaction sends the run in one pipelined message
([`ahead.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/ahead.rs)):
one round trip instead of one each, plus one that prepares what the
connection has not prepared yet. It is the same transaction on the same
connection, behind the same advisory keys, with the same statements in the
same order. Each is a request of its own, so under `READ COMMITTED` it takes
its snapshot when the server comes to it, after the statement before it ended,
exactly as when the client sent it then: a row another writer committed in
between is seen, and a row lock is waited for, as before. The locks are held
for less time, because no network wait lies between the statements.

A reply is handed out only to the statement it belongs to: same text, same
parameters, next in the order. A caller that asks anything else drops the rest,
and one dropped write refuses the transaction (`Integrity`), which rolls back.
A refusal is the refusal of its own statement; what was sent behind it answers
`25P02` and no caller gets that, because the transaction ends at the refusal.
A lost reply is `Unknown` for the whole message and quarantines the session,
as it is for one statement. SQLite sends nothing ahead: there the list is not
even built (`HistoryStatements::sends_ahead`).

| Write | Runs | Round trips before → after |
| --- | --- | --- |
| fork from a Layer / a Commit | its reads; then the row, the snapshot and the epoch | 11 → 4 / 14 → 4 |
| publish (`add_layer`) of a Branch published before, no other merged into it since | its reads and checks; the Layer's rows with the first reads of what it absorbs; the head's move | 26 → 8 |
| merge to a new Branch / into a Branch | its reads; then the rows, the snapshot and the epoch | 17 → 6 / 15 → 6 |
| a Commit's row and its parents' lines | the two together | 2 → 1 |

[`sent_ahead.rs`](../../../../engine/crates/layerfs-persistence/tests/history/sent_ahead.rs)
pins these counts (a publish makes a few more for each Branch merged into its
own, which no test counts), plays one random history on both engines, refuses a
statement in the middle of a run, and cuts the connection at every message.

The mark runs with the server's JIT compiler off: the planner's estimate for
the history closure crosses the JIT threshold, and compiling it cost about
400 ms for a statement that runs in about 10 ms. Inside its snapshot the mark
also reads ahead, because each statement costs a round trip:

| Read | One statement covers | Bound | Source |
| --- | --- | --- | --- |
| Pack heads and record ranges of payload packs | 256 packs; 1,024 ranges or 512 KiB | `HEAD_PACKS`, `BATCH_RANGES`, `BATCH_BYTES` | [`edges.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/edges.rs) |
| Metadata packs the walk decodes | the announced packs of the wave not held yet, up to 256 packs or 8 MiB of pack heads (a head is at most `PACK_LIMIT`, 256 KiB); a pack row is fetched once and kept, at most 32 MiB in two generations | `AHEAD_PACKS`, `AHEAD_BYTES`, `HELD_PACK_BYTES` | [`objects.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/objects.rs), [`read.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/read.rs) |
| Inode values of a leaf | the blocks holding the ordinals the walk does not hold yet and up to 4,096 ordinals past the last of them, less the blocks this transaction already fetched; a block is fetched once and kept, at most 16 MiB in two generations | `AHEAD_VALUES`, `HELD_VALUES`, `HELD_BLOCK_BYTES` | [`values.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/values.rs), [`locations.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/metadata/locations.rs) |
| Locators of delta bases | the bases one level of a pack group's chains names outside the pack, up to 4,096 identities; a locator is kept until 16,384 newer ones were, in two generations | `LOCATE_IDS`, `HELD_LOCATIONS` | [`walk.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/walk.rs) (`expect_bases`), [`locations.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/metadata/locations.rs) |

The ranged read takes a pack's ranges sorted and disjoint and joins those at
most 8 KiB apart (`SPAN_FILL`) into spans. The server fetches each span from the pack body
once and cuts the ranges out of it in memory, so the TOAST chunks under a run
of record headers are read once per span and not once per range. The rows
that come back are exactly the ranges asked for: the bytes between two
ranges of a span never leave the server. A span of one range is sent as it
was fetched, not cut again. Each row names its range by an ordinal and is sent
as it is made, since a sort by that ordinal would hold every body of the reply
once more in the server. The client puts the rows in their places (`placed`);
an absent one is `Missing`, one that comes twice or that was not asked for
`Malformed`.

The inode value read (`values_sql`) joins each run of asked ordinals
`LATERAL`: one backward probe of `inode_value_block_pkey` finds the last
block starting at or before the run, and the key's range scan takes the
blocks from there to the run's end, each block once, in order. Every plan,
generic or custom, is a nested loop of index scans (#1304: the `IN` over the
runs it replaced was planned as a hash semi-join over a `Seq Scan` from a few
runs up, and for one run in the generic plan). A `LIMIT` of the run's width
bounds the planner's row estimate without cutting a row, since first
ordinals are distinct; without it 1,024 runs crossed `jit_above_cost` and
compiled for about 5 ms.
[`value_block_plans.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/value_block_plans.rs)
checks the plans and the rows.

A page stored as a delta is rebuilt from its base, and the reader asks for
the base's locator one identity at a time: the base sits in an earlier
Commit's pack, so the walk no longer has its locator at hand. One lookup is
one round trip, and a real Store asked for about 145,000 of them in one mark.
Before the walk rebuilds a record of a pack group it therefore reads the
base each metadata record of the group names, from the group it is about to
decode anyway, and sends the bases outside the pack to the server in one
statement. It then does the same for the bases those records name, and so
on down the chains, stopping at any element the reader's chain memo already
holds, because a rebuild stops there too. A group's lookups cost one
statement a level instead of one a record. This is a hint: a lookup that
was not announced, because the memo dropped an element in between, is still
made on its own (`Mechanics::expect_locations`, told only to an engine whose
`batches_locations` says a lookup costs a round trip).

The kept pack rows, value blocks and locators belong to the transaction and
go with it. They are filled only inside a transaction (one snapshot), and
pack rows only after the walk has announced packs, so an autocommit read
keeps nothing. A kept pack row is a copy of the descriptor and the body's
head: the driver cuts its rows out of the buffers it received them in, so
keeping the driver's row would keep a whole receive buffer for one small
pack, and the bound would not be the memory held. The sizes are chosen so a
whole mark stays near 200 MB on the client: on a real Store of 1.69 million
objects, 96 MiB of pack rows and 64 MiB of value blocks peaked at 290 MB
and sent 14,229 statements; 32 MiB and 16 MiB peaked at 206 and 215 MB in
two samples and send 15,558.

A SQLite Store ignores the pack hint and the locator hint and reads no
block ahead; it returns every value of the blocks it does read
([SQLite: the mark's reads](sqlite.md#the-marks-reads)). Rows read ahead are
the rows the single reads return, so the mark's result and its `mark_bytes`
do not change.

A compaction round's mark, its decision and a rebuild's visited ids are one
repeatable-read transaction
([`compact/op.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/op.rs)
`mark`). After the walk it sends the server the live pack ids
(`gc_live_pack`), read from the mark's own list in ascending order and sent
32,768 a statement, sums their bytes and decides between `none` and `rebuild`
over that same snapshot. Only a rebuild then fills the visited ids
(`gc_visited`): the mark keeps one bit an object over the Store's locator
order, never the identities, so the fill reads the locators again a block
at a time and sends back the reached ones, 8,192 a statement, in ascending
identity order. A locator's rank is its position in the snapshot the walk
read, which is why the fill stays in that transaction: a publication that
lands while the mark runs is in neither the walk nor the fill, and moves the
Store tuple that Phase B checks. A `none` round then writes the `gc_op` row
at phase `mark`, empties `gc_dead` and clears the op, as the specification
asks, without ever sending the ids or computing a dead set it would delete
in the same call; a rebuild fills `gc_dead` with its op row
([`compact/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/run.rs)).
Phase A's batches of about 1 GiB of pack bodies are cut by the server, which
returns the first and last pack id and the pack count of each: the client
holds one row a batch and no list of live packs
([`compact/build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/build.rs)).
The ranges are disjoint. One statement per batch copies packs and locators
into fresh scratch tables and returns both counts. The build reuses the
retained pack and metadata byte totals from the mark snapshot, adjusted for
repack savings. Repacking reads the same indexed `pg_temp.gc_copy` rows the
build copied into scratch. Each pack is visited once and only scratch rows
change. After an interruption at `G`, recovery discards the unfinished
schema and the next build creates a fresh copy set.
`verify_scratch` checks the finished tables once under the locks held
through the swap, before taking the publication lane. The swap installs
those same tables and their unique object key. Until cleanup releases the
Store key, no other compaction can swap tables. A Save can add locations or
update ancestor hints but cannot delete a locator or duplicate its identity.
When cleanup resumes at `G + 1`, it checks uniqueness and the minimum
retained count together in one snapshot before deleting any dead rows.

The mark's walk holds the same bounded memory as on SQLite
([SQLite: the mark's memory](sqlite.md#the-marks-memory)). Its locator
blocks are read in the order of the unique `object_location_object_id` key,
the identity's bytes as on SQLite, 512 identities a block and up to sixteen
blocks (8,192 identities) a statement, each after the last one of the
statement before; a rank is a position in that order. The mark's sort files
are unnamed files in the client's temporary directory, and so are the
block boundaries and the bits of the locator order beyond the pages the
mark holds of them (32 bytes for every 512 objects and two bits an object,
on disk). The compaction asks the mark for no list: the retained pack ids
are read as a stream from the mark's bounded list
([SQLite: the mark's memory](sqlite.md#the-marks-memory)) and counted from
it, and the swap reads the live heads for its digest with the mark's own
statements, 1,024 rows at a time
([`compact/op.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/op.rs),
[`compact/swap.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/swap.rs)).
The swap takes the publication lane (the `store_lane` row and the lane
barrier, under `lock_timeout`) before any base-table lock, and reads the
full mark tuple (with the history-row `COUNT` and `MAX(stamp)`), that
digest and the history `SUM(logical)` while it holds the lane alone:
readers are not blocked by these history- and Branch-sized reads, writers
wait for the lane as they do for any holder, and a lane wait that reaches
`lock_timeout` is `Busy` naming the lane holder. Only then does it lock
every base table except `store_lane` (`ACCESS EXCLUSIVE NOWAIT`; the
writers queued behind the lane row hold `RowShare` on it), re-read the
one-row tables, and swap by renames: the old `pack` and `object_location`
and their indexes become `gc_retired_*` and move into the scratch schema
the new tables left, which Phase C drops first, so no payload file is
unlinked under the lock (#776 P5).
So nothing the client holds through a compaction grows with the Store's
objects, packs, Commits or Branches. What it does hold per unit is small and
not of those: one row for each batch of about 1 GiB of kept pack bodies, and
one identity for each project that has a dead row while Phase C deletes them
a project at a time.

One method decides where the sort files go
([`seam.rs`](../../../../engine/crates/layerfs-persistence/src/backend/seam.rs),
`Mechanics::scratch_directory`): the client's temporary directory
(`std::env::temp_dir()`) for a PostgreSQL Store, which has no directory of
its own. Where that directory is a memory file system (`/tmp` on many Linux
hosts) a sort file is memory again, so the bound on the mark's memory holds
there only when `TMPDIR` names a directory on a disk. A name a killed mark
left in that directory is removed by the next mark of any Store that sorts
through files there. The history closure is one recursive statement here: its
working tables are the server's memory, which `work_mem` governs and spills
to the server's own temporary files, not the client's. The client reads
`kept_node` back a page of 1,024 rows at a time and holds no list of it in
a compaction's mark.

### A transaction of one statement

A Save takes its pack ids and ordinals with one `UPDATE` of the Store's one
`store_policy` row, and gives unused ordinals back with another. Each was a
`BEGIN`, a statement and a `COMMIT`: three round trips, for two of which the
row every other Save needs stayed locked. They go in one message now, as the
inode reservation did (#818 W4)
([`alone.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/alone.rs)):

```text
 1  BEGIN and its settings
 2  the generation fence; set_config('layerfs.attempt', nonce, true)
 3  the statement, which compares the token before it writes
 4  the token compared again; COMMIT
```

The row is locked for the server's work alone. The answers are the
transaction's: a moved generation is `StaleStore`, the lock timeout `Busy`, a
block past the last id `Capacity`, and none of them has written anything.
If `BEGIN` failed and the statement ran on its own it finds no token and
fails. A lost reply quarantines the session and answers unknown; nothing is
sent again, so ids may be lost and are never given twice. Inside a held lane
the statements run in that transaction as before.

### Generation fence

The session keeps the `catalog_incarnation` its open read
(`session.incarnation`), and `run_as` checks it against the Store on the
paths that can observe a compaction swap (spec §5.2, §10):

- **Transactions** (`Read`, `Write`, `Snapshot`, `Stage`, `Publish`) append
  the check to the `BEGIN` batch, so it costs no extra round trip and the
  `AccessShareLock` the transaction takes on `history_meta` holds until
  `COMMIT`: a swap that starts after this point meets `LOCK TABLE ...
  ACCESS EXCLUSIVE NOWAIT` and abandons, and one that already installed
  `G + 1` makes the transaction `StaleStore`. The REPEATABLE READ ones
  (`Read`, `Snapshot`) first take `LOCK TABLE <schema>.history_meta IN
  ACCESS SHARE MODE` in the same batch. PostgreSQL fixes a REPEATABLE READ
  snapshot when the first statement that needs one is analysed, before that
  statement waits for its `AccessShareLock`; a read that queued behind a
  swap's ACCESS EXCLUSIVE lock would otherwise pass the fence at `G` from a
  snapshot older than the swap's `G + 1` update and then resolve the
  installed tables, so a compacted-away object would read as absent instead
  of `StaleStore`. `LOCK TABLE` takes no snapshot and is allowed in a READ
  ONLY transaction, so the fence read's snapshot follows the swap (#776).
  The READ COMMITTED ones (`Write`, `Stage`, `Publish`) take a new snapshot
  per statement and need no lock first.
- **Autocommit reads** (`Statement`, `Immutable`) join
  `catalog_incarnation` as the trailing column of each read statement,
  under a schema-qualified `history_meta` one-row subquery; the trailing
  column is checked and removed before the row reaches the decoder. A read
  that finds no row needs no generation to answer: the swap retains exactly
  the live set (`live_heads_digest` is unchanged), so an absence at `G` is an
  absence at `G + 1`. Its snapshot is taken per statement; this
  relies on the server's default isolation being READ COMMITTED, as it is
  unless the database or role sets `default_transaction_isolation` higher
  (an autocommit statement under REPEATABLE READ would have the same
  snapshot-before-lock window).
- **Read-only autocommit flights** (`Transaction::typed_flight`, layerfs-project#290 R2)
  generalise `typed_pair` to N independent schema-qualified typed read
  statements in one round trip on `Mode::Immutable` (and inside `Mode::Read`),
  refused inside `Mode::Statement`/`Mode::Bare` and diagnostic sessions.
  Uncached statements prepare together in one prepare flight, parameter counts
  are validated before sending, every statement carries its own trailing
  generation fence column and check, unsent statements past an encoding error
  fail definitely without quarantining, a lost reply quarantines the session
  with zero retries. Before preparing, the flight checks its combined
  32 MiB request and raw-reply budget. Each caller charges a reply upper
  bound from the SQL's maximum rows and column widths, including row
  overhead. Mixed `node_roots` (`commit_roots` + `layer_roots`) uses the
  flight for bounded ID sets on ordinary drivers and selects separate
  statements for larger sets and diagnostic drivers before any request. The existing paired `inode_values_pair` read
  charges one bounded packed block per ordinal. Grouped pack-range reads
  consume one statement's replies before sending the next statement.
  Single-snapshot catalog reads `layer_stack`, `branch`, `branches_from`
  (`branch_from_page_checked` / `branch_next_page_checked`), `nodes_between`
  (a Commit by a prefix of its id) and `publications` (a window of main's
  Layers with their Branches' names and their Commits' messages) also run as
  fenced `Mode::Statement` autocommit reads on PostgreSQL instead of
  `Mode::Read` transactions. The fence's join may reorder rows, so the reader
  sorts the bounded Branch page by name and the window by height after
  decoding. These reads make one attempt and preserve an uncertain result.
  They do not take the existing single-statement replay exception.
- **`Bare` statements** are sent as written: each GC admission statement
  that needs the check reads `history_meta` itself and refuses before it
  takes a key or deletes a row ([GC admission](#gc-admission)).
- A session whose open has not set a generation yet (the open check's own
  `Statement` reads) is unfenced, and the Store diagnostic reads through
  `run_observed`: it must be able to read a Store whose authority changed and
  report that change as the `store.identity` failure, not refuse with
  `StaleStore`.

A mismatch is `StaleStore`: nothing was written and the caller reopens the
Store. A transaction whose check reads no generation (no `history_meta` row,
or a value that does not parse) is `Integrity`, and it is rolled back first
like a mismatch: leaving a `Write` open on a pooled connection would hold its
advisory keys and row locks across later writers (#776 P7). A
rollback that fails quarantines the connection and answers `Unknown`.

```text
 PostgresStorage::publish(batch)                 one Publish transaction
   validate(batch)                               shared bounds, no SQL
   BEGIN; SET LOCAL ...                          ids already reserved:
   COPY BINARY pack bodies                       no lane needed yet
   -- lock-free in schema 7 (#389): no store_lane FOR UPDATE;
   -- UNIQUE(object_id) + ON CONFLICT DO NOTHING serializes same-id rows
   -- and the Store GC key keeps compaction out of live mounts/merges.
   one statement: INSERT locations ... RETURNING, totals, inode value
     blocks, released ordinals (past a keeping handle's kept 128, #768),
     signatures
   COMMIT; nested: the lane check rides in it    lost -> ROLLBACK, Closed
   any failure rolls the whole publication back; ids are never reused
```

The first read of a pack returns its descriptor with the head of the body up
to `PACK_LIMIT` (256 KiB), which `whole_pack_bytes` takes whole, so such a
pack costs one statement; other ranges are one `substring` statement each
([`objects/read.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/read.rs),
[`objects/provider.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/provider.rs)).

The publication lane is one `READ COMMITTED` transaction on the lane
connection holding `store_lane` `FOR UPDATE` under `lock_timeout`. While it is
held, the thread's writes run on the session connection as nested
transactions. Dropping `LaneHold` rolls the lane transaction back (it wrote
nothing) and releases the turn
([`lane.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/lane.rs)).
Once the row is held, `hold_lane_unmoved` looks at the writer's connection
with no round trip
([`Driver::alive`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/driver.rs)):
a writer the server closed while the lane connection waited for the row (a
terminated backend, a dropped route) can serve no nested write, and a nested
write never reopens, so the session is quarantined, the hold is released and
`Unknown` is answered with nothing sent. A Commit then fails in phase
`Finish`, where nothing was published, and its next Commit reopens the writer
([Writer reopen](#writer-reopen)); on its first nested write it would fail in
`Publish` and leave the outcome unknown
([`lane_kill.rs`](../../../../engine/crates/layerfs-store-service/tests/commit_race/lane_kill.rs)).

After the lane connection acquires its locks, the same request checks
whether the writer backend still exists. It compares the PID and, when
available, the recorded backend start time. This catches a server-side
disconnect even when a proxy has yet to close the local socket. A writer
lost after that check can still leave an unknown publication outcome.

Nested writes set the configured lock timeout in their BEGIN batch. An
independent digest writer can hold a conflicting row while another caller
holds the lane. A timeout returns Busy without retrying.

### Lane barrier

A nested write commits on the session connection while the row lock lives
in the lane connection's transaction. That connection can die mid-lane (an
`idle_in_transaction_session_timeout`, a keepalive, a failover or an
administrator), freeing the row while a nested write is still running, and
the head check and the `object_location` existence probe rely on the row
(finding #10). Two rules keep them exact without a unique key or a second
database ([`profile.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/profile.rs)):

```text
 every writer, right after it locks store_lane (same round trip, same
 lock_timeout):  one statement:
   SELECT pg_advisory_unlock(class, key)
     FROM (SELECT pg_advisory_lock(class, key) OFFSET 0) AS barrier
 every nested Write/Publish: BEGIN ...; pg_advisory_xact_lock_shared(class, key)
   body
   lane check and COMMIT, one simple-query round trip on the writer (#768):
     SELECT 1/(pg_xact_status('<lane xid8>') IS NOT DISTINCT FROM
               'in progress')::int; COMMIT
     22012 (not in progress, or NULL) or 22023 (an id this server never
     issued) -> the server skipped the COMMIT; close the lane connection;
     ROLLBACK; Closed.  No lane id recorded -> ROLLBACK; Closed, nothing sent
```

The lane transaction holds `store_lane` until it ends, and its id stays
`in progress` exactly until then: the server takes a transaction out of the
running set before it releases its locks, so a check that sees it in
progress saw the row locked. A failing statement in a simple query skips the
rest of the string, so the `COMMIT` after a failed check never runs and the
transaction is left aborted for the `ROLLBACK`. Until #768 the check was its
own round trip on the lane connection
(`pg_current_xact_id_if_assigned()` against the recorded id). Two effects
follow: the lane connection now receives no statement between its `BEGIN`
and its `ROLLBACK`, so an `idle_in_transaction_session_timeout` shorter than
a whole lane hold ends it (a definite `Closed`, never a write without the
row); and the Store role needs `EXECUTE` on `pg_xact_status`, which
PostgreSQL grants to `PUBLIC`. Like the check it replaces, it assumes the
writer and the lane connection reach the same server.

The barrier key is a two-key advisory lock (a fixed class and a hash of the
schema name), a key space apart from the GC keys. A new lane holder takes it
exclusively and lets it go at once, so it cannot read anything until every
nested write of the previous holder that started before the row was freed
has ended; a nested write that starts after that point fails its lane
check, rolls back and answers `Closed` (`OwnershipUnavailable` in history
terms): nothing of it was kept. Its own holder never takes the key
exclusively while its lane is held, so its nested writes never wait for it.

The take and the release are one statement, so an error cannot fall between
them. A session-level advisory lock survives `ROLLBACK`, and before #776 P6
they were two statements: a failure after the first left the key held
exclusively on a pooled connection, and every later nested write's shared
key waited for it. A statement cancelled after its lock and before its
release can still leave it, so the `ROLLBACK` of every non-nested `Write` or
`Publish`, and of a failed `hold_lane`, also releases a granted exclusive
barrier of its own backend (no barrier is held past its statement, so such a
lock is always a leftover). A [fused Commit](#fused-commit) runs the same
release on its message's failure path only. `fused_commit.rs`
(`postgresql_cancelled_barrier_is_released`) injects that cancellation into
a fused message through a rewriting proxy; for the other transactions the
suites run the rollback statement on every definite failure.

| `SynchronousCommit` | Write acknowledged after |
| --- | --- |
| `Off` | the server accepts it, before the WAL flush |
| `Local` (default since 2026-11-17, `PostgresSelection::new`) | the local WAL flush |
| `RemoteWrite` | standbys receive the WAL |
| `On` | local and synchronous-standby flush |
| `RemoteApply` | synchronous standbys apply the WAL |

HA deployments that require zero acknowledged-Commit loss across primary
failover must set `synchronous_commit` to `On` or `RemoteApply` and
configure PostgreSQL `synchronous_standby_names` (for example `ANY 1 (s1, s2)`
with at least two synchronous standbys; with no synchronous standby answering,
Commits wait without bound while holding the lane).

Chosen per Store in `PostgresSelection` and applied with `SET LOCAL` to every
`Write`, `Stage` and `Publish` transaction
([`postgresql_options.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql_options.rs)).

PostgreSQL compaction checks standby availability in a read-only transaction
before claiming the exclusive key or writing its intent. Recovery that needs
to write uses the same preflight. The swap rechecks immediately before its
commit. Both checks match standby names case-insensitively, including quoted
names, and count each eligible streaming connection once. A missing quorum
returns `Busy` with the phase and operation ID. A refusal from the swap
check rolls the swap back and closes the owning connection without a WAL
write for cleanup. The next explicit compaction can recover those records
after the quorum returns.

A completed mark-only round or rebuild keeps its `gc_op` record in phase
`release` until the fenced release deletes that record and its exact intent
in one transaction. The advisory keys are relinquished after that commit.
Live status reports cleanup as busy while the recorded backend executes
the release, and unresolved when the release has returned with records left.
A refusal preserves the settled generation and the operation ID. A later
explicit compaction can claim the key and finish the release without
marking, swapping, or settling the totals again.

#### Dead imports and compactions

A killed import leaves its `gc_intent` label, and may leave rows in the three
`init_*` tables. A compaction removes both in one transaction, right after it
has claimed the Store key and read the generation
([`compact/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/run.rs)
`discard_dead_work`). It asks no boot id and no process id, so an import
killed on another host or in a container blocks nothing:

- An import takes the Store key shared before it writes its label and holds it
  on its one connection until it ends. That connection never reopens. A
  compaction that holds the key alone therefore finds dead imports only, and
  a live one, of any version, refuses the claim: as `BusyOp`, as `Unresolved`
  when its label is marked uncertain, as `MountsActive` beside a mount. The
  refusal names one import label, and that can be the label of an older import
  that is dead: the next compaction that gets the key removes it. The clean-up
  runs only on the connection that took the key, so a session that reopened
  meanwhile answers `UnknownOutcome` and removes nothing.
- An import of the compaction's own session does not refuse the claim, because
  a session's keys never exclude each other. Its label stays, and the
  registration then refuses `BusyOp`. While the session holds any operation of
  its own, every row stays too, also a dead import's: the next compaction
  removes those.
- What dead imports left goes also when their label is marked uncertain, since
  nothing can still commit for them, and also when the compaction is refused
  afterwards, for example by a mount.
- The computer that died is no exception after a reboot, nor one that lost only
  its connection: its home's marker of the dead call gives way to the key
  ([`compact.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/compact.rs)
  `recover`).
- A compaction holds the key alone from before its label until it ends, and its
  session never reopens either. One that died in its mark left no `gc_op`
  record, only its label, which goes the same way, also when it is marked
  uncertain. With a record, the label stays until the record is settled. Until
  the next compaction such a label still refuses imports, mounts and removals,
  unless it is not marked uncertain and the caller can tell that its owner is
  dead, as on the same computer before a reboot.
- Labels of mounts and merges stay: their sessions reopen and keep the labels in
  `gc_intent` without taking advisory keys again ([Writer reopen](#writer-reopen)).
  Labels of removals stay too, and `done` labels as the operator's audit.
- The rows go with one `TRUNCATE ... CONTINUE IDENTITY`, so no operation id is
  used twice. A reader that holds one of the tables longer than `lock_timeout`
  makes the call `Busy`, and neither labels nor rows have changed.

### GC admission

A mount registers a shared `gc_intent` row and holds advisory keys on the
writer session for the Workspace's life; its unmount releases both (GC spec
§5.2). Since #768 both run outside the publication lane, and the keys are
taken and given back in one statement each. Since #768 step B a Branch
mount's whole registration is one pipelined message
([Mount admission in one message](#mount-admission-in-one-message)); the
statement-by-statement registration below remains for every other intent
and decides each refusal that message cannot report exactly
([`intents.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/intents.rs) `register_separately`,
[`authority.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/authority.rs) `release`,
[`advisory.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/advisory.rs)):

When admission can prove a conflicting intent's owner dead, it locks that row
by `op_id` and re-reads it before a guarded delete. A changed row refuses
admission with `Busy` and stays recorded. The ordinary clean-mount flight has
no adoption step. If a transaction that reached admission refuses, a separate
bounded sweep can commit the deletion of proven-dead rows without changing the
original refusal. PostgreSQL locks those sweep candidates in `op_id` order.
Both deletes require the observed owner, evidence and timestamp to match and
keep uncertain or completed rows. See [sweep.rs](../../../../engine/crates/layerfs-persistence/src/gc/admission/sweep.rs).

```text
 register_separately (a mount's         round trips
   fallback; other intents on the lane)
   gc_lock_session: every key in one     1   Store, project, Branch; all tried,
     statement (Bare), after its own         none when the generation moved
     generation check
   Admit: BEGIN RC; SET LOCAL ...;       1   no store_lane row, no barrier
     lock_timeout; fence
   Branch probe, conflict scan,          3   register_in, shared with SQLite
     INSERT ... RETURNING
   COMMIT                                1
   keys kept with the op in the session (held_ops)

 release (the owner's), one pipelined message since #768 step C
   gc_intent_release_owner: DELETE ...   1   one fenced autocommit statement;
     RETURNING; records the attempt's        refused, deleting nothing, when
     token in `layerfs.released` when it     the generation moved
     ran at the session's generation
   mount/unlock.sql: the op's kept       (same  only when this session holds
     keys, one statement, given back      flight) the op; after the delete, in
     only when it finds that token               its own Sync; gives nothing
                                                 back after a refused or stale
                                                 delete
```

The release's two statements go in one flight
([`release.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/history/release.rs)).
Each has its own `Sync`, so the unlock runs whatever the delete answered.
The delete, when it completes at the session's generation, sets the session
setting `layerfs.released` to this attempt's token (rolled back with the
statement if it fails), and the unlock gives the keys back only when it
finds that token. So it gives them back exactly when the
statement-by-statement release answered success and sent its unlock: after
a delete that ran or found the row already gone (another session, a
reconcile, an operator's retained `done` row), even when the generation
moves between the delete and the unlock. (The first step-C text checked the
generation again in the unlock; a generation that moved in between then
left an `Ok` unmount's keys held with no later release to give them back,
a review finding, fixed by the token.) After a
stale or refused delete it gives nothing back and the session keeps the
keys with the op, so a later release still can. A lost delete reply is
`UnknownOutcome` and quarantines the session; a refused or lost unlock
quarantines it too, while the release answers its delete, as before. An op
with an empty key list sends no unlock; its release deletes its row, or on a
refused delete keeps the op in `held_ops` with no keys so a later failed
release can still hand it to `orphans` ([Writer reopen](#writer-reopen)). A release
whose turn finds the writer quarantined, and whose reopen fails or is
refused, sends nothing: its op leaves `held_ops` and its row becomes an
orphan the next reopen deletes. So does a release whose flight quarantined
the writer before its delete was sent (the reply to a prepare in that
flight lost, after a full statement cache cleared its statements): the op
left `held_ops` before the flight, so it is recorded as an orphan directly
(`writer_reopen_release.rs`). A release whose delete was sent and whose
outcome is unknown is not an orphan: no reopen deletes it a second time (the
documented limit below). The row of a merge or a publish is given
up once ([Writer reopen](#writer-reopen)); any other row stays, marked
uncertain by `release_or_mark`.

`postgresql_gc_sessions` pins the counts of one warm mount register and
release: register 1 round trip since step B (the one message; 6 before it,
statement by statement as above: 4 counted statements plus the `BEGIN` batch
and `COMMIT`), release 1 since step C (2 statements in one flight, no
transaction; 2 round trips before it). Before #768 each was
8 round trips: register took one fenced lock statement per key, then a lane
write; release was a lane write that read the row to rebuild its keys (and
the Branch's project, on every unmount, because a decoded row carries no
project id), then one unlock statement per key. SQLite's counts are
unchanged (register 5 statements, release 3, one `BEGIN IMMEDIATE` write
each).

Why the mount's register and release need no lane:

- A publication reads of `gc_intent` only the label of the call that makes
  it, by its key ([one label check](#one-label-check-layerfs-project471)).
  The lane barrier (finding #10) guards only the publication head check and
  the `object_location` existence probe, so a write that touches only
  `gc_intent` does not need it.
- Advisory keys exclude conflicting operations. Compaction takes the
  exclusive Store key. `project.delete` and `remove_file` take the exclusive
  project key. A mount holds its keys before its write begins, so its READ
  COMMITTED scan sees earlier committed registrations. A conflicting
  registration that starts later fails to acquire its key.
- `branch.remove` writes no registration. Between its two scans it takes
  the exclusive Branch key. A mount holding the shared key prevents the
  marker write. A mount blocked by the marker key answers `Busy` with
  the Branch name from its own snapshot. After removal commits a mount
  sees the marker. Mounts never refuse each other.
- An Init or merge takes only shared keys and refuses another Init or merge
  by its row alone; off the lane two of them on different daemons could both
  register. They stay on the lane, and so do the rare compaction and removal
  registrations. A mount racing an Init can miss the Init's uncommitted row;
  both then register, which is the outcome of the serial order mount, then
  Init (an Init's scan does not look at mounts).
- The generation fence stays. The `Admit` transaction checks it in its
  `BEGIN` batch and holds `history_meta`'s `AccessShareLock` until `COMMIT`,
  so a swap cannot start under it. The lock statement reads the generation
  in its own snapshot and tries no key when it moved; the release's `DELETE`
  deletes nothing when it moved. A session that holds a registered mount
  still meets the fence on every later call (`a_registered_mount_still_meets_the_generation_fence`).
- `lock_timeout` stays on the `Admit` transaction. The release's
  autocommit statements run without it: it can wait only for its own op's
  row (held by another short admission transaction) or for a swap's brief
  `ACCESS EXCLUSIVE` on `history_meta`. Known limit (accepted, predates
  #768's release changes): it also waits, without `lock_timeout`, for any
  lock an operator or another session holds on `gc_intent` (an independent
  check saw an unmount wait 2 s behind such a lock).
- An operator's `release_done` stays on the lane: its done stamp relies on
  retaining releases being serialized. The owner's delete never writes or
  deletes a `done` row.

Keys and their custody:

- The session keeps each registered op's keys (`held_ops`), so a release
  needs no read. Whether to unlock is decided by the session's own held ops,
  never by the rows the delete returns: an operator-retained `done` row
  returns nothing but its keys are still unlocked, and a row a reconcile or
  another session already deleted no longer leaks them. A failed delete
  unlocks nothing and keeps the op held. A second registration of a held op
  gives back the earlier keys, so the op keeps one level of each.
- The lock statement tries every key even after one fails and returns which
  were granted, so a refusal gives back exactly the granted ones (session
  locks survive a rollback); the refusal names the first refused key in
  Store, project, Branch order as before. A stale session takes none. A lock
  statement that fails, or whose reply cannot be read, leaves the held keys
  unknown: it is `Unknown`, which quarantines the session and closes its
  connection, so the server gives back every key.
  The same holds for the owner release's unlock statement. Its delete has
  committed, so the release still answers success (the unlock's `Unknown`
  is not returned) and the session's next call is refused `UnknownOutcome`.
  Every other mount of that session loses its keys with the connection,
  but its row stays, so a compaction or removal on another session is still
  refused `MountsActive` by the intent-row scan. `postgresql_gc_sessions`
  forces both a failed unlock statement and a lost reply
  (`a_failed_unlock_…`, `a_lost_unlock_reply_…`) and checks this.
- §5.2 item 34 is kept: the lock and unlock statements return
  `pg_backend_pid()`, compared with the session's recorded backend, and a
  transaction-pooled connection is `Unsupported`.
- An unmount releases the intent on the writer once the local close
  succeeded (`BoundWorkspace::close`): pooled readers belong to the daemon
  pool, so a quarantined pooled reader is retained on the pool
  (`Store::reader_failures`) rather than failing unmount and withholding
  intent release, and `CloseError::Reader` is reserved for a poisoned pool
  state. The release runs once; nothing with an unknown outcome is sent
  again. A reader whose backend was terminated no longer fails: its next
  read reopens it ([Writer reopen](#writer-reopen)), so its reads and the
  unmount succeed (`tester768_stale_reader`
  `a_mounted_workspace_reader_terminated`).

**Not done, and why.** #768 proposed two more cuts that the source does
not support:

- *Skipping the fence on a session that holds the shared Store key.* The
  fence costs no round trip: inside a transaction it is one more statement
  in a `BEGIN` batch that is sent anyway, and an autocommit read carries it
  as a joined column. The key cannot replace it either. A backend never
  conflicts with its own advisory locks, so on the same backend the key
  does not exclude a compaction (the intent-row scan does). Behind a
  transaction pooler the client cannot know which backend holds the key,
  and checking would cost what the fence costs. The fence's
  `AccessShareLock` is also what makes a swap that starts during a write
  fail its `LOCK … NOWAIT`. Exec reads run on Workspace readers, which hold
  no keys, so the rule could never apply to them. The fence stays on every
  call.
- *Dropping a per-mount schema probe.* None runs per mount. `schema::check`
  runs once when a connection opens; the 5-statement read in the measured
  mount was the path-removal marker read on the control reader, which
  [Mount reads](#mount-reads) now replaces. Skipping the open check would
  leave a reader at generation 0, which is unfenced.

The register body (Branch probe, conflict scan and insert) is one
PostgreSQL-only statement since step B, for a Branch mount only, and it
does not duplicate the rule: it composes the shipped `branch_branch_by_id`
and `gc_intent_ops_branch` texts that `register_in` runs
([Mount admission in one message](#mount-admission-in-one-message)).
Project- and Store-scoped intents keep `register_in`.

**Waits that remain.** Every Workspace a daemon mounts shares that daemon's
one writer session, whose in-process FIFO admission
([`admission.rs`](../../../../engine/crates/layerfs-persistence/src/backend/admission.rs))
a Commit's `hold_lane` keeps for its whole lane hold
([`lane.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/lane.rs)).
So a mount or unmount still waits behind another Workspace's Commit in the
same daemon; only another session's lane (another daemon or process) no
longer delays it. Removing that wait would need a separate admission
connection, a design decision #768 does not take. On SQLite, register and
release still run as `BEGIN IMMEDIATE` writes and wait behind a held lane:
the directory lock is a SQLite writer's only unbounded wait (its `BEGIN`
waits at most 1 s for SQLite's own lock), and
the same writer lock is the compaction fence
([SQLite: Lane](sqlite.md#lane)).

### Mount reads

Since #768 step B a PostgreSQL mount sends two messages, both on the
writer, and none on a reader; it never opens or uses the control reader
([`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/run.rs),
`Opened::with_mount_on_writer`, set by `bootstrap.rs` for PostgreSQL only):

```text
 writer  branch_snapshot or branch_snapshot_named            1 RT  one fenced autocommit
         (a bind by Branch id takes the project name for            statement
         the intent from the same row)
 writer  gc_register_mount: BEGIN batch, the session keys,    1 RT  one pipelined message
         the asserting insert, COMMIT, then paths_node_markers       (Mount admission in one
         (the bound node's serial and every path_removed             message)
         marker of its project)
```

Pooled readers serve the Workspace's demands borrowed per demand from the
daemon pool (or one prefilled after readiness for the first demand); a
first demand on a new reader pays its open, a repeated demand on a warm
pooled reader reuses its `KeptReads`.
SQLite keeps the earlier route: the snapshot and the markers on the
Workspace reader, the registration on the writer, as below:

```text
 Workspace reader  branch_snapshot or branch_snapshot_named     1 autocommit statement
 writer            gc_register: the mount intent                 admission (history/admission.rs)
 Workspace reader  paths_node_markers: the bound node's serial   1 autocommit statement
                   and every path_removed marker of its project
```

The snapshot moved to the writer, so it now also waits behind another
Workspace's Commit holding the same daemon's writer admission, as the
registration already did ([Waits that remain](#gc-admission)).

The markers are read after the intent commits, never with the snapshot. A
path removal takes the project key exclusively in its marker transaction and
scans the project's live intents, while the mount holds that key shared from
before its registration (on SQLite the single writer orders the two
transactions instead): a removal that committed before the intent is seen
by the marker read, and one after it is refused `MountsActive`. A marker read
before the registration would miss a removal that commits in between. Both
reads are fenced autocommit statements (`read_statement`); on PostgreSQL
the marker read is the message's last request, sent after its `COMMIT` on
the same connection, so it reads in a snapshot taken after the intent
committed.

The mount refuses when `gc_register` refuses, `Unsupported` included: on a
transaction-pooled connection the session key cannot mean presence, so the
mount is `Unsupported("transaction-pooled PostgreSQL connection")` (GC spec
§5.2, #776 C1). Only a catalog with no GC admission at all, whose refusal is
the trait default's (`HistoryError::no_admission`), mounts without an
intent. Merge, Init and project deletion follow the same rule
([Session](#session)).

| Test | Command | Checks |
| --- | --- | --- |
| [`round_trips.rs`](../../../../engine/crates/layerfs-store-service/tests/mount/round_trips.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-store-service --test mount round_trips` | Pinned connects, round trips, statements and transactions of a first and a repeated mount by Branch id and a mount by name, per session, on SQLite and PostgreSQL; the control reader is untouched. Also a mounted Workspace's first and second one-file Commit, an UpToDate Commit and the unmount: no Commit reads on the control or Workspace reader (whiteout facts kept from the mount, validation from the built objects). A merge Commit reads the merged root back through the Workspace reader, and the Commit after it reads nothing there |
| [`admission.rs`](../../../../engine/crates/layerfs-store-service/tests/removal/admission.rs) | `cargo +1.85.1 test --locked -p layerfs-store-service --test removal admission` | `a_pooled_registration_refuses_the_mount`: a pooled refusal reaches the caller of a mount; a catalog without admission still mounts. `a_pooled_connection_refuses_a_shared_intent`: the same for a merge |

### Statements prepared ahead

A statement is prepared once per connection, on its first use, at one round
trip each (`State::statement`). Since #768 step A what a mount, a Commit and
a change of files send is prepared before, in one flight or with the check
of a session's open
([`mount.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/history/mount.rs),
[`prepare.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/prepare.rs)):

- **A daemon's writer**, when the daemon opens its Store
  ([`open.rs`](../../../../engine/crates/layerfs-store-service/src/store/open.rs)
  `OpenedStore::prepare_mounts`, called by the daemon's owner after
  `open_store_observed`): what its Commits send (`mount::commit_texts`).
  Some of it names tables without the schema, as the transactions that run
  it resolve them through `SET LOCAL search_path`, so the flight is one read
  transaction: its `BEGIN` batch, the prepares and `COMMIT`, one round trip.
  The same call opens the mount admission peer (below). Step A ran it in
  every Store open; since the review only the daemon, which mounts, pays it:
  a Store opened for an SDK call, an install or a restore does not
  (`mount_round_trips` `store.open` [1, 1, 1, 1] and `store.prepare`
  [1, 2, 1, 2], the flight and then the peer's connection and its check; the
  open was [1, 9, 5, 1] until #776 deleted the four in-place migration
  probes, 2 round trips each).
- **The writer, for a change of files** (#818 W4,
  `OpenedStore::prepare_sdk_writes`): what a file call sends after it bound
  its private Workspace (`mount::change_texts`). The host worker's held
  writable service (#819 P-B writes) prepares them once, with its first
  file-changing call. The texts are:
  - the serial reservation's one message (`allocation_reserve`) and the
    Save's block allocation;
  - the statements of the fused Commit's message ([Fused Commit](#fused-commit));
  - the reads of the Save: the chain locates, the pack ranges (all or none,
    and each pack on its own), a pack's head, the pack directories, the
    inode value blocks and the signature ring, each in its fenced
    autocommit form;
  - the Commit or Layer the change follows, by id.

  They go in one flight, one read transaction like the daemon's; the daemon
  prepares them with the statements of a captured Commit
  (`mount::commit_texts`). A reopened writer prepares them again, in one
  flight (step 5 of the [reopen](#writer-reopen)).
- **The mount admission peer**, in the message of its own backend check
  ([below](#what-an-opens-check-brings-along)): the statements a mount and
  an owner release send (`mount::writer_texts`): the snapshot (by id and by
  name), the markers, the admission message's lock and insert statements
  and those of the separate path. A daemon opens it with its Store, any
  other service at its first mount, and no mount prepares anything itself.
- **A pooled reader**, when it opens (at its first demand borrowed from the
  pool, or after readiness for the prefilled idle reader,
  `Store::prefill_reader`): what a demand for objects sends (the chain
  locates, one of them with chunk groups, the pack ranges and directories,
  the inode value blocks, `mount::reader_texts`), each in its fenced
  autocommit form, in the message of the open's check. A read-only service
  (`StoreService::open_postgres_read_only`, #819 P-A/P-B reads) opens the
  same way when it is told the call it opens for, without the locate that
  brings chunk groups (`mount::call_texts`), since a call never takes any. A
  control reader that is not told prepares none.

A prepare changes nothing on the server: a refused one fails the open or the
call whose flight it is, as its one attempt (in the message of a check it
does not, see below), and one whose reply is lost quarantines the session.

#### What an open's check brings along

A new session's open runs one check: the Store's contract for a reader or a
writer, the backend and the generation for a mount admission peer
([`schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/schema.rs),
[`reopen.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/reopen.rs)).
What the session's owner sends next is known by then, so it goes in the same
message, on the one connection
([`first.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/first.rs),
`Ahead`):

```text
 1  the check, as it was sent alone
 2  BEGIN READ ONLY; SET LOCAL search_path        one read transaction for
 3  a prepare for each statement the owner uses   the prepares, as above
 4  COMMIT
 5  the call's first read, with the types of its values given, when the
    session opens for a call that has one
```

Each request ends in its own `Sync`. The check decides as before: when it
refuses the session, nothing of the rest is looked at and the connection is
closed. A statement the server does not prepare is no refusal of the open:
it is prepared again where it is first used, and refused there. The reply to
the first read waits on the connection, as the one a held session's check
brings ([Session](#session)); it is an autocommit read with the generation
joined, taken after the check on the same connection, so it sees at least
what a read sent after the check would have waited for. One statement is
open on the connection at a time, as before, and no transaction is held
longer: the prepares' read transaction begins and ends in the message.

```text
                                  before step A    after step A
 Store open (writer, daemon)      9 RT, 1 tx       10 RT, 2 tx
 idle reader (prefill)            1 RT             2 RT
 first mount, own reader          23 RT            15 RT   (writer 10 -> 6, reader 13 -> 9)
 first mount, prefilled reader    23 RT            14 RT   (writer 10 -> 6, reader 13 -> 8)
 repeated mount                   9 RT             9 RT
 unmount, first on the session    4 RT             2 RT
```

The counts are `mount_round_trips.rs`'s session counters (connects are not
round trips); `postgresql_open_cost.rs` sees the same +1 on the wire (a
daemon Store open 10 -> 11, which that test now makes with
`prepare_mounts` as the daemon does, a reader open 2 -> 3); its host open
pays no prepare.

### Mount admission in one message

Since #768 step B a PostgreSQL Branch mount's registration is one pipelined
writer message, one round trip, after the snapshot read
([`history/mount.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/history/mount.rs),
[`admission/mount.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/mount.rs),
`HistoryCatalog::gc_register_mount`):

```text
 1  BEGIN READ COMMITTED; SET LOCAL search_path, synchronous_commit,
    lock_timeout; set_config('layerfs.attempt', nonce, true); the
    generation fence                                 (simple text, as Fused)
 2  mount/lock.sql: every key tried; any refused, the granted ones given
    back in the same statement, which then fails (all or none)
 3  mount/insert.sql: INSERT ... SELECT ... WHERE the Branch exists
    (branch_branch_by_id) AND no live Init, removal or compaction
    conflicts (gc_intent_ops_branch; a merge or publish row is none)
    ON CONFLICT DO NOTHING; fails unless one row
 4  COMMIT
 5  paths_node_markers, fenced autocommit, only when the mount asks
```

Statements 2 and 3 check the attempt token, so if `BEGIN` failed and a
statement ran on its own it takes no key and writes no row. Each request
ends in its own `Sync`: after a refusal the rest of the transaction answers
`25P02` and its `COMMIT` rolls back. The first refusal decides; the keys
are session locks, so they outlive the rolled-back transaction:

| Refused at | SQLSTATE | Keys | Outcome |
| --- | --- | --- | --- |
| 1 | `22012` | none taken | `StaleStore` |
| 1 | `55P03` (the lock timeout, waiting on `history_meta`) | none taken | `Busy`, as before step B: the fallback's key statement runs without `lock_timeout` and would wait as long as the lock is held |
| 1 | another definite one | none taken | the statement-by-statement registration, once |
| 2 | `22012` (a key refused) | none held | the statement-by-statement registration, once |
| 2 | `22003` (another backend) | none taken | `Unsupported("transaction-pooled PostgreSQL connection")` |
| 3, 4 | a definite one (`rows::sqlstate`) | held | one unlock statement (+1 RT), then the statement-by-statement registration, once |
| 5 | a definite one | held with the op | admitted; the markers are read separately |
| any | none, `25P02` first, or a SQLSTATE without a definite rule | unknown | the session is quarantined (its connection closes, so the server holds none of its keys); `UnknownOutcome`, never sent again |
| none | — | held with the op | admitted (`held_ops`), with the markers |

The message admits only what the statement-by-statement registration admits
with nothing to settle: it refuses whenever any live operation row
conflicts, dead or not, and never revives or replaces a row of its own op
(a retained `done` row, or a live re-registration). Each such refusal is
decided by `register_separately`, which settles provably dead rows,
classifies the holders (`MountsActive`, `BusyOp`, `Unresolved`) or
registers. So for every state the message reads with all its replies
received, the fast path changes the cost of an admission, not its answer;
the exceptions are a lost reply (below) and the cases it reports itself
(`StaleStore` and a pooled connection, which that registration would also
report, and a lock timeout in the `BEGIN` batch, which answers `Busy`
within about the session's `lock_timeout`). Any other definite error of
the fast path, a statement that does not prepare included, falls back the
same way, once; an unknown outcome
still quarantines the session and is never sent again. A statement the
message needs and the connection has not cached (evicted from the
256-entry statement cache, or a service that did not prepare it at open)
is prepared in the message's own turn inside a read transaction with the
Store's `search_path` (`Session::decided_turn`), so its unqualified
names resolve and nothing can evict it before the flight.
`postgresql_mount_pipeline.rs` checks this over seeded random sets
of intents (every kind; Store, project and Branch scopes of the mount's
project and another; live, uncertain and done; with and without owners):
the message admits exactly when `validate_mount` and `conflicts_for`
refuse nothing, and the whole registration answers exactly as
`register_separately` alone, holders included; a missing and a retired
Branch and both same-op rows are checked the same way. No refusal leaves a
key held.

A refusal on a session that also lost a later reply is a definite
`Conflict`: the transaction aborted at the refusal, and the quarantined
session cannot run the fallback.

**A reply lost after the message's `COMMIT`.** If the connection is lost
after the `COMMIT` went out, the markers' reply included, the mount answers
`UnknownOutcome` and the writer is quarantined, but the intent may have
committed. The mount never reached its caller, so its op id is recorded,
inside the turn that lost the reply, and the writer's reopen deletes that
row with the owner release's generation-checked statement once the old
backend is proven gone ([Writer reopen](#writer-reopen), step 4;
`mount_fault_*` "unknown, row released at reopen"). Until then the row
refuses `branch.remove` and compaction (`MountsActive`). This stays within
the one-attempt rule: the mount is not resent, and the delete is a new
operation on a row no caller holds. Before step B the markers were
read on the Workspace reader, so a lost markers reply left a healthy writer
that could release the row.

**Known limit: an unmount's release whose reply is lost.** The release may
have deleted the row or not; the reopen does not delete it a second time
and takes none of its keys again (`mount_fault_*` "unknown, row kept").
A row left there stays until the daemon exits and the owner is settled
(`gc_mark_uncertain`, an owner reconcile, or an operator's release).

```text
                                  after step A    after step B
 Store open (writer, daemon)      10 RT, 2 tx     10 RT, 2 tx  (the message's texts join the open flight)
 first mount, own reader          15 RT           9 RT    (writer 6 -> 2, reader 9 -> 7: open and root reads)
 first mount, prefilled reader    14 RT           7 RT    (writer 6 -> 2, reader 8 -> 5: the root's reads)
 repeated mount                   9 RT            2 RT    (writer 6 -> 2, reader 3 -> 0)
 mount after a Commit             9 RT            2 RT    (as a repeated mount; no content chain)
 UpToDate Commit                  2 RT            1 RT    (its Branch read was prepared by the mount's
                                                           snapshot at open)
 gc_register (postgresql_gc_sessions)  6 RT       1 RT
```

Step C then made the owner release one message (the delete and the
conditional unlock, above): an unmount 2 RT -> 1 (`mount_round_trips`
`unmount`, `cycle.unmount`: writer [0, 2, 2, 0] -> [0, 1, 2, 0];
`postgresql_gc_sessions` release 2 -> 1). A per-tool-call cycle on a
prefilled reader is now: the daemon's Store open 10 RT (9 plus the
prepare), the idle reader's prefill 2, mount 7 (2 on the writer), unmount
1; a later mount, after a Commit or not, 2.

**The idle reader's check** (`PostgresStorage::usable` through
`ReadSession::usable`, called when a demand borrows a pooled reader from
idle outside the pool lock) is local first: two runtime turns, then whether
the client or its connection task has ended, which catches a connection
the server closed (a restart, a terminated backend, an idle timeout) with
no round trip. A reader whose connection has been silent at least
`READER_IDLE_CHECK_MS` (30 s, the selection's `reader_idle_check_ms`) must
also answer an empty query within `READER_CHECK_TIMEOUT` (5 s, one counted
round trip): a path that ends an idle connection without telling the
client (a load balancer or NAT that resets it at the next packet, a cloud
path that drops it silently, where a read would wait for the TCP
retransmission timeout) is found here, and the pool closes that reader and
lends a fresh one for the demand instead of a failed or stalled read. This
is a readiness check before the reader serves anything, not a retry.
Silence counts from the connection's last reply from the server (a result
or a server error, kept in the session, `Driver::silent`), not from the
reader's return to the pool: a reader idle between two demands across a
long pause is checked at its next checkout.
`postgresql_reader_idle.rs` checks a fresh reader (no check sent), an aged
one whose path resets (replaced), one that went silent past the threshold
before its next checkout (checked, replaced) and an aged one whose backend
was terminated behind a silent path (replaced after the 5 s bound).

**Daemon reader pool.** Readers belong to one daemon-wide pool
(`ReadSet` in [`bind/readers.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/readers.rs)),
lent per demand from `StorePorts` (on a per-mount closing token),
per snapshot lookup on SQLite and per `BoundWorkspace::published` lookup.
Mount registers only a closing token and opens no reader connection.
`POOL_MIN` is 2 and `POOL_CAP` is 8: nothing opens at Store open; one idle
reader opens after readiness via `Store::prefill_reader`; demand borrows
grow the pool lazily up to 8 live or reserved pool slots and idle returns
trim back to 2 once the last Workspace unmounts. A daemon's PostgreSQL
backends stay bounded at writer + admission/lane + control + at most
`POOL_CAP` pool readers, independent of mounted Workspace count.
Quarantine stays per connection and unknown-outcome pool openings
(including `prefill`) keep one pool slot each until daemon exit. Pooled
readers (sessions ≥ 1) serve both PostgreSQL (reopening on a lost reply) and
SQLite, and each keeps its bounded `KeptReads` while pooled. Each PostgreSQL
reader has its own locators, chains, directories and packs. Where whole files
lie they tell each other in one table of 256 KiB a Store (#412,
[Physical storage](../../core/physical-storage/README.md)), so the reader that
is lent for a file's bytes need not be the one that located the file.

| Test | Checks |
| --- | --- |
| [`mount_pipeline.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_session/mount_pipeline.rs) | the random equivalence and edge cases above; a mount racing a compaction or a project removal on another session is never both admitted; two sessions mounting one Branch are both admitted; a backend terminated while the insert waits on a table lock is an unknown outcome with no row and no key, and the session refuses further calls; an insert reaching the lock timeout gives its keys back and the fallback reports `Busy`; a release whose delete the server refuses keeps its row and keys, and the next release frees both in one round trip; a release whose generation moves after its delete gives its keys back; a `BEGIN` batch that meets the lock timeout answers `Busy` within about the lock timeout, with no row and no key; a `BEGIN` batch cancelled while it waits (`57014`) falls back once and the mount is admitted when the lock goes |
| [`reader_idle.rs`](../../../../engine/crates/layerfs-store-service/tests/postgresql/reader_idle.rs) | the pool reader's idle check at checkout: under the threshold no check query is sent; past it, a reset path and a silently dead backend both get the demand a fresh reader, the second within the 5 s bound; a reader silent past the threshold is checked at its next checkout |
| [`fault_drop.rs`](../../../../engine/crates/layerfs-store-service/tests/mount/fault_drop.rs), [`fault_kill.rs`](../../../../engine/crates/layerfs-store-service/tests/mount/fault_kill.rs) | a dropped connection, and a terminated backend, at every step of a repeated mount and of an unmount (`support/mount_sweep.rs`): an answered mount holds its row and three keys (unless the backend ended after every reply); an answered unmount left neither; a failed call whose service still works left nothing (a mount) or kept both (an unmount); an unknown one closed the writer's connection, so no key, at most its row, and the next call reopened the writer (at most once): a mount's row is released by the reopen, an unmount's row is kept, and the old backend has ended; a backend terminated after every reply of a mount loses its keys, which the reopen does not take again; a fresh service mounts; no backend is left in a transaction |
| [`reopen.rs`](../../../../engine/crates/layerfs-store-service/tests/writer_reopen/reopen.rs) | Writer sessions reopen independently of the mount that lost its reply. Its Commit stays terminal. An independent writer preserves the history chain. |
| [`races.rs`](../../../../engine/crates/layerfs-store-service/tests/writer_reopen/races.rs), [`orphan_release.rs`](../../../../engine/crates/layerfs-store-service/tests/writer_reopen/orphan_release.rs), [`writer_reopen_sweep.rs`](../../../../engine/crates/layerfs-store-service/tests/store_service_cases/writer_reopen_sweep.rs), [`control_reader.rs`](../../../../engine/crates/layerfs-store-service/tests/writer_reopen/control_reader.rs) | Racing calls keep live mount labels across a reopen without retaking keys. Faults across writer reopen keep live holders and never replay on a broken mount. A server restart leaves that mount terminal. |
| [`custody.rs`](../../../../engine/crates/layerfs-store-service/tests/writer_reopen/custody.rs), [`lost_backend.rs`](../../../../engine/crates/layerfs-store-service/tests/writer_reopen/lost_backend.rs), [`one_call.rs`](../../../../engine/crates/layerfs-store-service/tests/writer_reopen/one_call.rs) | Lost backend evidence and mount admission survive a second fault. Tests requiring server control need an isolated PostgreSQL container. |
| [`release.rs`](../../../../engine/crates/layerfs-store-service/tests/writer_reopen/release.rs) | A release whose flight prepares its statements and loses the prepare's reply quarantines the writer with nothing sent; its row is an orphan the next reopen deletes (keys gone, compaction admitted) |

### Commit round trips

A Workspace Commit ([`commit/run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs))
does everything that grows with the change before the lane: the capture,
the Save and its publication, the logical count, the binding hints and the
validation. In the lane it checks the head and publishes. Measured with
`log_statement=all` on a one-file change (`mount_round_trips.rs`, warm
statements), the second Commit of a mounted Workspace cost 46 round trips
before #768's Commit cuts, 36 after them, 24 after the stage-1 cuts
(column `stage 1`, notes (f) to (j); derived from the cuts
`mount_round_trips.rs` pins per session, not re-measured with
`log_statement`) and 2 after stage 2 (column `s2`, notes (k) to (m);
measured with `log_statement=all` on the private test server, and pinned):

```text
 before the lane                                         before after stage 1  s2
   pack reservation (Write: BEGIN+lane row, UPDATE, COMMIT)  3   3   0   0  (i)
   file digests, every row below the floor (empty Write)     2   0   0   0  (a)
   base pack and inode values (construct)                    2   2   0   0  (j)
   whiteout read (control reader)                            1   1   0   0  (h)
   head: branch_snapshot                                     1   1   1   0  (k)
   logical.known: the head Commit                            1   1   0   0  (g)
   finish: locate                                            1   1   1   1  (m)
   finish: the last wave's publication (values only)         4   0   0   0  (b)
   finish: sealed tail (BEGIN, COPY 2, lane, rows, COMMIT)   6   6   6   0  (k)
   logical.count reads                                       2   2   2   0  (l)
   binding hints (Write: BEGIN+lane row, INSERT, COMMIT)     3   3   3   0  (k)
   validate (Workspace reader)                               5   5   0   0  (f)
 in the lane
   hold_lane BEGIN batch                                     1   1   1   0  (k)
   head.lane: branch_snapshot                                1   0   0   0  (c)
   commit_branch BEGIN batch                                 1   1   1   0  (k)
   Branch probe, epoch read, Branch re-read                  3   1   1   0  (d)
   serial, Commit insert, parent line, lineage, advance      5   5   5   0  (k)
   epoch FOR SHARE                                           1   1   1   0  (k)
   lane check (lane connection), COMMIT                      2   1   1   0  (e)
   lane ROLLBACK                                             1   1   1   0  (k)
 the fused message, BEGIN to COMMIT                          -   -   -   1  (k)
 total                                                      46  36  24   2
```

- (a) `record_file_digests` returns before opening a transaction when every
  row is below the digest floor; it wrote nothing and took the lane row.
- (b) `Save::finish` prepares its last wave without publishing it
  (`State::prepare`), so one publication carries that wave's values, the
  sealed packs and the signatures, still split at the transaction row and
  byte limits. A batch holding only values now splits before it overflows,
  and the ordinal release counts as a row.
- (c) `HistoryCatalog::publish_lane_unmoved`: the lane's `BEGIN` batch ends
  with an `EXISTS` over the Branch, with the `branch_snapshot` retirement
  filters, at the head and base the Commit read before the lane. It runs
  after the row lock and the barrier, so it sees what the read it replaces
  would. `true` skips the in-lane read; `false` (moved, absent, SQLite)
  reads as before. It is not generation-fenced: `commit_branch`'s own
  transaction is, and refuses a moved head itself, so a wrong `true` could
  only turn an in-lane merge into `HeadMoved`, never a wrong publication.
  The lane transaction now holds `AccessShareLock` on the history tables it
  read until it ends; nothing runs DDL on them while a Store is open.
- (d) `commit_snapshot_epoch`: the Branch snapshot row plus the project's
  `project_epoch.epoch`, one statement and one snapshot (SQLite too). A
  removal marker bumps the epoch and writes its row in one transaction, so it
  is either wholly visible (the row is filtered: `Missing`) or wholly not
  (the `FOR SHARE` re-check sees the new epoch: `Conflict`). The probe and
  re-read existed only to close the gap between two snapshots. That marker's
  own transaction (`project.hide_path`) checks, after its bump, that each of
  the project's heads is one its caller validated the path against (main's
  head Layer and every live Branch head), and refuses `Conflict("project
  heads")` otherwise, with nothing written. It reads both after the bump, the
  stack row included, since each statement has its own snapshot: after the
  bump no writer can commit a new head before the transaction ends, so the
  heads it reads are the ones its marker is written for (SQLite too, under
  `BEGIN IMMEDIATE`).
- (e) [Lane barrier](#lane-barrier).
- (f) `validate_candidate` checks the candidate from the objects its
  construction built (`ConstructedObjects`, through `captured.rs` `Built` and
  a private cache allowance), not read back through the Workspace reader
  (owner decision, #768). An object construction did not build or did not
  keep (a merge's or whiteout step's, an inherited base object, one past the
  staging bound) is read through the ordinary Workspace client as before.
  Same checks: decode, `checked_base`, root inode identity,
  `prepare_base_install`; the prepared install gets the ordinary client
  back, and the built bytes reach the shared cache only after publication.
- (g) `logical.known`: the Workspace keeps one node's recorded logical size,
  the one it last read or published (`BoundWorkspace::known_logical`); a
  Commit over its own last Commit reads nothing. Its Store keeps one more,
  the size any of its Workspaces last read or published
  (`Store::last_logical`, #818 W3), so a Workspace bound to the Commit
  another one just published (sequential SDK file calls on one Branch)
  reads nothing either. The bind snapshot carries no size, so the first
  Commit after a mount over any other node still reads it.
- (h) The whiteout step reuses the bound node's serial and markers that the
  mount read (`KnownRemovals`), and a Commit this Workspace published hides
  nothing: its serial is above every marker's frontier, and while the mount
  admission is registered every marker write refuses `MountsActive`. Any
  other node, or a catalog with no admission, is read as before. The
  markers are kept only while they charge at most `KEPT_REMOVAL_BYTES`
  (256 KiB: each marker's path bytes plus its 40-byte record, about 2,600
  markers of 60-byte paths); a bound node with more keeps nothing, and each
  Commit reads them again on the control reader, as before (1 statement on
  PostgreSQL, 3 on SQLite, measured by `kept_removals_bound.rs`).
- (i) The Storage handle a Workspace keeps between Commits keeps the unused
  pack ids and the first 128 unused ordinals (`KEPT_ORDINALS`) of its last
  finished Save (`save/reservation.rs`, `IdBlock`; such a handle is made
  with `Storage::keeping_ordinals`); the next Save reserves only when a
  range runs out, so a steady Commit of a small change reserves nothing.
  Finish still releases the ordinal tail past the kept 128 in its last
  publication, as it released the whole tail before; a handle that does not
  keep ordinals (Project Init, a Branch merge) releases every unused one
  there, as before. The first Commit of a new handle still reserves. Before
  every orderly drop the kept handle returns its kept ordinals
  (`Storage::release_kept_ordinals`: one publication of the same
  conditional rewind, one attempt, never repeated): a Workspace close that
  finds the Store's idle slot taken (the handle whose kept ordinals end
  later is released, the other takes the slot) or whose overlay close
  fails, a Store
  close (`StoreService::close`, the daemon's `close_bound`) and a Commit
  that failed definitely; after an unknown outcome it is not sent, and a
  quarantined session that does not reopen refuses it (the Store service's
  writer reopens first, [Writer reopen](#writer-reopen)).
  Only a crash, an unknown outcome or a refused release loses them (at most
  128 per handle), and a dropped handle loses at most 4,096 pack ids (ids
  are never reused; gaps are allowed). A successful Commit never sends the
  release: measured by `mount_round_trips.rs`, the Store close costs [0, 5,
  2, 1] (cold) and a steady Commit stays [0, 3, 12, 1]; a handle keeping
  pack ids only would send nothing at close but make the second Commit [0,
  6, 13, 2] (it reserves ordinals again). A Commit that failed definitely
  sends it on its exit, before it settles; that write takes the lane row,
  bounded by the lock timeout. A Commit refused for a lane or lock wait
  (`Busy`, a lock timeout, another live operation) sends none and keeps its
  handle and block for the Workspace's next Commit (`failed_save_ids.rs`).
  A Save that fails definitely or does not finish (an in-lane step Save, a
  fallback's merge Save) leaves its unused rest on the handle, which that
  release returns; one whose write had an unknown outcome drops the block.
  Per-call Workspaces on one service, measured (`ordinal_burn` harness,
  both backends alike): two lose no ordinal in steady state in either
  unmount order (`slot_taken_ordinals.rs`; 128 per cycle when the closing
  handle was always the one released); three lose 44 per Commit
  sequentially and 5,460 per Commit when their Commits run at once (new
  handles' concurrent 16,384 reservations; 10,921 before #768). The `u32`
  ordinal space lasts about 97.6 million and 786,000 such Commits; see the
  physical-storage reservation row.
- (j) A Save reads the metadata pack bodies and inode values earlier Saves
  of its handle published (bounded: 2 MiB of bodies, 512 KiB of values,
  cleared when a Save does not finish), and the pool reader's chain walk
  fetches a chain's groups in one group read and locates its deeper bases
  with its first base (`encoding/pool/read.rs`, `Fetch::locate_ahead`).
  Before, construct read one pack per chain link, so its count grew with
  the base leaves' pooled delta chains (depth up to 8): a diagnostic
  harness of 20 mount, one-file Commit, UpToDate and unmount cycles on one
  Workspace measured 36 37 39 40 … 47 41 round trips per Commit; with this
  cut alone (before (f) to (h)) it measured 31 to 33 throughout.
  `mount_round_trips.rs` pins the second Commit's writer at 25 round trips
  (30 before).
- (k) Stage 2: the sealed tail's publication, the binding hints and
  `commit_branch` are one transaction sent as one pipelined message
  ([Fused Commit](#fused-commit)). No head is read before it: the message
  asserts the bound head. A race sends the Commit on the path above, once.
- (l) A Storage handle keeps the inode values its Saves read beside those
  they published (`Fetch::inode_values`, the same 512 KiB bound): a stored
  value never changes, so the logical count reads none of the values
  construction read.
- (m) Kept: `finish`'s membership locate. The publication's objects are
  inserted if absent; a lost identity must be compared with its winner, and
  in the message one already stored refuses the whole transaction as a race.
  Without the locate every Commit that reuses an object stored since the
  handle last looked would fall back. A cold connection adds one round trip
  that prepares every message statement not yet cached:
  `mount_round_trips.rs` pins the second Commit at 3 (the lineage statement
  for a Commit with a parent is first used there), the first Commit at 23
  (its new handle reserves ids, reads its base and prepares the message;
  54 before) and an UpToDate Commit at 2 (its head read, now that
  statement's first use on the session; 1 before).

File digests and binding hints written outside the Commit's one transaction
(`record_file_digests`, `record_bindings`, an overflow batch's flight) take
no lane row: each is an `Admit` transaction, or a nested write when the
calling thread holds the lane. None needs the lane: a hint block takes its
number from `binding_hint_seq`, and a digest row is replaced by
`ON CONFLICT DO UPDATE`. Writers meet on rows instead, so all of them take
those rows in one order: a digest call is ordered by `(digest, length)` over
all of its rows before it is cut into statements, its statement orders its
rows the same way, and a compaction's digest delete batches lock their rows
in that order too. A moved generation still refuses each of them
`StaleStore`. Hint writers that run at once commit in no order of their
`binding_hint_seq` numbers, as the fused Commit's have since #389: a hint
is a lead, and its reader checks it against the tree it asks about.

Checked and not done:

- *Reservation off the lane.* Allocation serializes on the `store_policy`
  row, and a compaction's swap locks that table `NOWAIT`, so it needs no lane
  row; but a bare autocommit statement would lose `lock_timeout` and the
  Store's `synchronous_commit`. As one simple-query batch (`BEGIN`, settings,
  a fenced `UPDATE … RETURNING`, `COMMIT`) it would save 2 round trips; left
  for a separate change.
- *Merging the barrier lock and unlock.* They are already in one batch: no
  round trip to save.
- *The serial with the Commit insert, the parent line with the lineage
  insert, the `FOR SHARE` re-check with `COMMIT`.* Each needs a
  PostgreSQL-only statement form or a server-side assert with its own error
  mapping; about 1 round trip each, not done.

Construction's base directory reads are grouped (#810 F3,
[Construction](../commit/construction.md#base-directory-reads-810-f3)): the
base root pages a Commit rewrites are read 256 to a demand, the Save locates
a demand's delta chains one level at a time for all its objects, and the
remembered directories' new roots are one demand. A change that touches
many directories therefore costs a few round trips per 256 directories
rather than one or two per directory: on the campaign's shape kit the
"add 10,000 files into 3,942 directories" cell (C4s4) fell from 8,514 to
2,021 construct round trips and "delete `node_modules`" (B2) from 1,681 to
281, with the same roots and stored bytes; what remains there is mostly
inode value-block reads and the base-read batches (32) of the inode lookups.

| Test | Command | Checks |
| --- | --- | --- |
| [`commit_round_trips.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/commit_round_trips.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql commit_round_trips` | The lane with a head read and `commit_branch` is 12 round trips (15 before), with the head check in the lane's `BEGIN` 11; a moved head and an absent Branch are never answered unmoved |
| [`round_trips.rs`](../../../../engine/crates/layerfs-store-service/tests/mount/round_trips.rs) | see [Mount reads](#mount-reads) | A real Commit's writer: first 17 round trips (54 before stage 2; 18 before #1409 carried the Save's pages to the logical count), second 2 (25), UpToDate 1 (1); SQLite 34/5 and 16/1 statements/transactions (46/9, 28/5). A merge Commit is exactly one race refusal and one fallback (`Store::fused_counts`); the Commits around it are fused |
| [`batched_base_files.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/batched_base_files.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-store-service --test commit batched_base_files` | #810 F5: a Commit's Workspace reader asks the lengths of one captured inode page's changed base files in one demand and fetches their roots in one bounded batch, and reads nothing for a file whose bytes the capture left ([Construction](../commit/construction.md#base-files-of-one-inode-page-810-f5)). 1,100 `chmod`+`touch` files: 0 reader round trips and 0 object or length demands (72–76 round trips and 1,100 + 1,100 demands before); 1,100 in-place edits over two pages: 3 reader round trips, 2 + 2 demands (72–73, 1,100 + 1,100 before); writer unchanged; roots equal to the base's on both backends. `hidden_changes_are_committed`: same size with other bytes, truncate-and-extend and a shrink, each with the mtime set back, are committed; mode- and mtime-only files kept |
| [`replaced_files.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/replaced_files.rs) | `… --test commit replaced_files` | #414: files unlinked and written again have their earlier versions resolved a captured page at a time ([Construction](../commit/construction.md#earlier-versions-of-one-inode-page-414)). 60 small and 4 chunked files: 2 reader round trips, 2 + 1 object and length demands (8, and 68 + 64 one file at a time); 1,100 small and 40 chunked files: 6 round trips, 3 + 2 demands (121, and 1,180 + 1,140). 1,100 files with the bytes they had: one batch a page. Roots, records and stored bytes equal to SQLite's, also where a path changes kind, a rename lands on it or its inode has several names. A damaged earlier version refuses the Commit, whether the new bytes are the same or not, and so does a catalogue length its body does not have, also where the same open stored that version; a lost one refuses it, or is stored anew by the same bytes and reads |
| [`base_files_drop.rs`](../../../../engine/crates/layerfs-store-service/tests/commit_fault/base_files_drop.rs), [`base_files_kill.rs`](../../../../engine/crates/layerfs-store-service/tests/commit_fault/base_files_kill.rs) | `… --test commit_fault base_files_drop`, `… --test commit_fault base_files_kill` | A dropped connection and a terminated backend at every step (without `--all-steps` a fixed list of them; 88 messages) of a Commit that edits six base files and changes four files' mode only (`support/base_file_sweep.rs`): its Workspace reader's one message is the batched prefetch. A second sweep (98 messages) has another Workspace state the files first, so the lengths are remembered in the shared cache and the changes' stats demand nothing on this reader: its Commit sends the batched length demand (one locate) and the prefetch, both swept. A third sweep (171 messages) replaces the six files instead, one of them stored in chunks, one that grows past the threshold and one with the bytes it had: the reader sends the roots of all six, then the mapping of the one in chunks. The Branch is at its old head or one Commit past it with the intended tree; a reader lost mid-window refuses the Commit and its follow-up; audit, locators and transactions clean |
| [`fused_commit.rs`](../../../../engine/crates/layerfs-persistence/tests/history/fused_commit.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test history fused_commit` | The message is 1 round trip and 1 transaction warm (2 with its prepares); a moved head, an object stored meanwhile and an existing Commit identity are `Fused::Race`; a generation change `StaleStore`; a lane wait past `lock_timeout` `Busy`; a missing epoch row and a removal committed while the message waits `Conflict`; a lost reply `UnknownOutcome` with the session quarantined; a barrier cancelled between its lock and unlock a definite refusal whose failure path releases the leftover (one more round trip; no advisory lock left on the backend, another writer commits). Each refusal wrote nothing (head, locators, packs and hints checked with admin SQL). SQLite: one transaction per Commit, the race and epoch cases |
| [`aborted_commit.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/aborted_commit.rs) | `… --test postgresql aborted_commit` | A body that ignores a refused statement is answered with that refusal, writes nothing and leaves the session usable. Before the `SELECT 1; COMMIT` guard it answered `Ok(())` |
| [`lane_liveness.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_session/lane_liveness.rs) | `… --test postgresql_session lane_liveness` | A nested write after its lane connection was terminated fails `Closed` and writes nothing: now through `pg_xact_status` |

### Similar files publish once per wave

A Save used to publish a similar whole file's ring proposal before trying
it, when the proposal was an object the same Save had not published yet: one
write transaction, a reservation and a pack per similar file, about 6 round
trips each, plus a pack body read for every later trial against those packs
(#810). The Save now decides first and publishes such a base only with its
preparation wave
([encoding](../../core/physical-storage/encoding.md)). Measured at
e11d8c8d0f with the #810 shape kit, one sample per cell on this Mac's
Docker loopback (`log_statement` off; host load 10 to 43, so times are
indicative): the Commit's PostgreSQL round trips and packs, with records,
roots and depth histograms unchanged:

| Cell | Change | Round trips before → after | Packs before → after | Stored bytes before → after | Time before → after |
| --- | --- | --- | --- | --- | --- |
| B1 | npm install, 10,002 files | 5,309 → 1,405 | 663 → 141 | 18,651,828 → 18,635,820 | 16.7 s → 3.4 s |
| B6e | overwrite 1,000 ~60 B near-identical files | 4,508 → 891 | 605 → 3 | 106,581 → 87,317 | 13.6 s → 1.8 s |
| B6n | add 1,000 ~60 B similar files | 3,863 → 21 | 552 → 4 | 80,512 → 62,976 | 4.2 s → 0.36 s |
| B4 | add 1,843 build-output files | 222 → 157 | 243 → 241 | 29,264,275 → 29,264,219 | 13.7 s → 1.7 s |
| B6 | add 1,000 similar 0.1–4 KB files | 28 → 28 | 6 → 6 | 239,281 → 239,281 | 0.45 s → 0.43 s |
| A2 | add ten 50 MB files | 395 → 395 | 2,200 → 2,200 | 525,798,458 → 525,798,458 | 7.7 s → 13.3 s (load) |

The round trips left in B1 and B6e are other per-file reads (#810 F1, F3–F5).
[`similar_tiny_files.rs`](../../../../engine/crates/layerfs-store-service/tests/commit_model/similar_tiny_files.rs)
pins three small shapes' round trips, publications, records and payload
bytes on both backends;
[`similar_drop.rs`](../../../../engine/crates/layerfs-store-service/tests/commit_fault/similar_drop.rs)
and [`similar_kill.rs`](../../../../engine/crates/layerfs-store-service/tests/commit_fault/similar_kill.rs)
drop the connection or kill the backend at each of the 100 server messages of
a warm Commit whose Save holds similar files for that publication.

### Captured Save registration

Captured construction on an admitted Workspace can carry positive inode leaf
and branch locators, compact ancestor coordinates, and validated directories
from its Workspace reader to its Save. One capture owns at most 196 KiB of
retained metadata. The Save uses that metadata only for a complete bounded
group at the same catalog incarnation, after its own pending and held objects
are considered. Every decoded object passes the ordinary authentication.
An incomplete group uses the ordinary locator path. The same Workspace reader
can also pair two ready bounded ordinal requests on its existing connection.
Terminal close disables retained locators before releasing the mount admission.
The retention and pairing end when the captured construction ends.

During captured construction, an eligible Save batch sends one fenced
transaction on the existing writer connection. It binds up to 4 MiB of pack
bodies, with catalog arrays subject to the existing publication row limit.
The flight checks generation, inserts packs, acquires the Store lane, registers
rows, checks the transaction token, and commits. The Commit command is a
separate request in the same flight, so it also closes an aborted transaction.

The row statement checks value and signature integrity on the server and
returns inserted identities. The Save compares any lost identity with the
first writer's bytes before dependent work continues. A lost acknowledgement
keeps the outcome uncertain and quarantines the session. Large batches and
nested lane calls use ordinary publication, selected before sending.
A captured Commit whose binding blocks overflow one transaction may also
publish its held Save tail through this flight before recording the
bindings. That tail settles through the ordinary Save path. Untrusted
completion or rollback and lane cleanup withhold unused allocations. Save
finish and final fused history publication use their respective existing
registration paths.

**Publication peers (#342, #345).** A captured Save publishes its waves on
publication peers while it prepares the next ([physical storage](../../core/physical-storage/README.md#saves)).
A peer is a connection of its own that shares the writer session's
generation fence and takes the Store lane for each publication itself. The
Save owns it through a `PublicationLease`: no other Save uses or closes it,
and dropping the lease closes it. At most `PUBLICATION_PEERS` (4) are open
on one writer session for every Save together; past that,
`publication_lease` answers `None` at once and the Save publishes on the
writer. On a peer, `run_ordered` sends `BEGIN`, the fence and the pack
bodies (statements of at most `STATEMENT_PACK_BYTES`) at once and leaves the
transaction open; the lane, the rows and `COMMIT` go out only once the
previous wave's publication answers that it committed, so waves upload
together and commit in the order they were sent. A previous wave that did
not commit, or whose outcome is unknown, rolls the next back before its rows
are sent. Registration begins as every publish does
([Transactions](#transactions)); `jit` is off in it because a connection's
first executions of the rows statement were planned above `jit_above_cost`
and spent ~200 ms compiling a statement that runs in a few.

A peer has its own admission: its publication does not queue in the writer
session's FIFO turn, which waits with no time limit. It waits for the lane
row under `lock_timeout`, as a writer in another process does, so another
Save's lane hold on the same daemon that outlasts the timeout makes the
wave `Busy` and its Save fails. A peer holds the lane row only from its lane
statement to `COMMIT`, never while it waits for the previous wave.

[Publication peers](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/publication.rs)

**Namespace Init's Saves (#818 I3c), a merge's and a publication's.** Init's
three Saves (prerequisite, files, tree) and the one Save of a `branch.merge` or
`branch.publish` are built with `Save::publishing_in_flights`, a flag of their
own apart from captured output: every publication, finish included, goes
through the same flight where eligible (`publish_captured_tail`: an
untrusted completion is uncertain, the ordinary publication's custody) and
through ordinary publication otherwise. No payload is kept, as for any
non-captured Save. A publication then costs one round trip instead of
`BEGIN`, the pack `COPY` (two), the lane and the rows and `COMMIT` (Init
10k: 8 publications, 36 round trips fewer).

After the tail acknowledges, each eligible overflow binding batch can send
its existing sorted block append in one fenced write flight that takes no
lane row. The continuation waits for each batch's outcome before advancing
and sends final history publication separately. The ordinary binding encoder
and sequence allocation serve both paths.

[Captured Save flight](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/publish_flight.rs)

### Commit reads before the lane (#810)

A wide change used to pay one round trip per changed directory, file or
inode page it read before the lane. The reads are now collected first and
sent a window at a time (campaign #810; Lane A fixes). Each demand runs once.
A failed construction window read ends the Commit before history publication
and returns the provider's original error. Rows from earlier acknowledged Save batches
remain in the Store. Each batch takes the lane in its own transaction
before history publication. See
[construction read failures](../commit/construction.md#base-directory-reads-810-f3).
The drop and kill sweeps of a wide Commit
(`commit_fault_wide/{drop,kill}.rs`, `Flight::Wide`) fault the steps of its
flight, every one with `--all-steps` (each reply's distinct messages, `fault_proxy::steps`):

- **Binding hints (F1).** The inode difference walk notes the directories
  whose listing changed (`ChangedDirectories`); their difference then runs
  128 directories at a time, both root pages of each window read in one
  demand (`directory_bindings`, at most 256 pages or 2 MiB), so a window is one
  locate, its delta chains' levels and one pack read instead of one locate
  per page and chain level. A directory the left root lacks is diffed
  against the empty listing, with the same bindings in the same order.
  Logical counting retains up to 4,096 changed directories. Larger changes
  stream another inode difference in bounded directory windows. If hints
  exceed one transaction, the retained prefix is recorded after the Save
  publishes, and the next read starts at the first remaining directory.
  C4s4 (10,000 new files over 3,942 directories): `bindings` 11,403 -> 2,056
  round trips, the same root and stored bytes.

- **One walk, read ahead past the other side (F4).** The logical count and
  the binding hints walked the same two inode tables apart, and the walk's
  read-ahead gave up whenever the other side still held a page above the
  level it opened: every changed leaf was then a point read and a value
  lookup, twice (C4: 1,190 and 1,326 round trips). Now `logical.count`
  walks once (`logical_size_and_directories`) and notes the changed
  directories for `bindings`; and each frontier page carries the largest
  key its parent records, so the walk reads ahead every following page at
  the level whose largest key is at most the key before the other side's
  first unopened higher page (no page of the other side can share its
  identity), both sides in one demand when both expand. It still reads no
  page it would skip, and holds at most 128 pages (1 MiB).
- **The Save's leaf reads (F4).** A Save read of several pooled inode
  leaves (construction's base pages) rebuilt and looked up their values one
  leaf at a time; selection then read each new leaf's stored base again,
  one value lookup each (`pooled_bases`). The Save now rebuilds the leaves
  of a demand ahead, their chains located a level at a time for all of them
  (`read/prefetch.rs`), and looks up their values in one lookup per window
  (`PoolReader::prepare_leaves`: at most 128 leaves, 1 MiB of bodies and the
  unchanged 512 KiB `POOLED_VALUE_CACHE_BYTES` of values); and before a
  wave page's inode leaves are admitted, their stored bases the same way.
  Only leaves already sealed or located are prepared, so preparing asks the
  Store nothing the demand would not.

Measured with the shape kit (PostgreSQL round trips, base `e11d8c8d0f` ->
F1+F4; every root, `stored`, `inserted`, `reused` and `packs` identical on
both backends): C4 4,848 -> 950 (writer 4,122 -> 224; its 726 Workspace
reader round trips are #810 F5's), C4s4 26,734 -> 7,585 (`construct`'s
7,246 are mostly the directory rewrites, #810 F3), B1 5,309 -> 4,621
(publication waves, #810 F2), C1 454 -> 56, C3 823 -> 417 and B5e 897 ->
467 (their remaining are mostly Workspace reader reads, F5); B3 37 -> 13;
A3 18, A5 15, C2 8 and D2 3 unchanged.

The pins are in
[`batched_reads.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/batched_reads.rs):
each scenario's writer round trips and statements for `construct`,
`finish`, `logical.count` and `bindings`, and its Save's `inserted`,
`reused` and `packs`.

### Fused Commit

A Workspace Commit over its bound head is one write transaction
(`layerfs_persistence::Committer`,
[`graph/fused.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/fused.rs)):
the Save's last publication, held by `Save::finish_prepared`
(`PreparedTail`), the new tree's binding hints and the Commit. On
PostgreSQL its requests go in one pipelined message, one round trip
([`backend/postgresql/history/fused.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/history/fused.rs),
statements in [`sql/postgresql/fused`](../../../../engine/crates/layerfs-persistence/sql/postgresql/fused)):

```text
 1  BEGIN READ COMMITTED; SET LOCAL search_path, synchronous_commit,
    lock_timeout; set_config('layerfs.attempt', <nonce>, true);
    generation fence 1/(catalog_incarnation = G)             simple text
 2  pack bodies, INSERT ... FROM unnest                      only with packs
 3  the binding hint blocks via binding_hint_seq             only with hints
 4  attempt check; Store key shared + per-Branch advisory key simple text
 5  the Branch at the expected head and base (branch_snapshot filters), its
    root as expected, project_epoch.epoch kept in layerfs.epoch
 6  the publication's rows (publish_rows, checked)           only with rows
 7  the next serial and the Commit insert with its attempt, one statement
 8  the lineage, the parent's line read in SQL
 9  the Branch advance, exactly one row
10  project_epoch FOR SHARE, equal to layerfs.epoch
11  COMMIT                                                   simple text
```

Every statement checks the attempt token, a transaction-local setting only
this transaction holds (a blake3 hash of the process, a counter and the
clock): if `BEGIN` failed, a statement that ran on its own in an implicit
transaction fails that check and writes nothing. Each request ends in its
own `Sync`, so after a refusal the rest answer `25P02` and the `COMMIT`
rolls back. Asserts raise from values the planner cannot fold
(`1/(x.n-x.n)` is `22012`, `(32768+x.n)::smallint` is `22003`), and the
first refusal decides:

| Request | Refusal | Outcome |
| --- | --- | --- |
| 1 | `22012` (generation moved) | `StaleStore` |
| 4, 6 | `55P03`, `40P01` (lock wait) | `Busy` |
| 5 | `22P02` (the Workspace's own label is not live) | `Conflict("holder label is gone")` |
| 5 | `22012` (Branch moved, absent or retired; root differs) | race |
| 5 | `22003` (no `project_epoch` row) | `Conflict("project epoch")` |
| 6 | `22012` (an object already stored: a lost identity) | race |
| 6 | `22003` (a value block or signature refused) | `Integrity` |
| 7 | `22012` (the Commit identity exists) | race |
| 8, 9 | `22012` (no parent line; the Branch moved) | race |
| 10 | `22012` (the epoch moved or its row went) | `Conflict("project epoch")` |
| any | another SQLSTATE with a definite rule (`rows::sqlstate`) | that refusal |
| any | a request the client never sent (unencodable, or after one that was), the pipeline's `ROLLBACK` of what it sent acknowledged | that client refusal, definite |
| 5, 6, 7, 8, 9 | `22012`, then a later reply of the message lost (the session quarantined) | `Conflict("fused race refusal on a lost session")`, definite, no fallback |
| any | a SQLSTATE without one, `25P02` first, no reply, or an unsent request whose `ROLLBACK` failed | `UnknownOutcome`, session quarantined |

The outcome is decided while the session's turn and lock are still held
(`Session::pipeline_judged`), and an unknown one quarantines the session
before the lock is released: no other caller can use the untrusted
connection in between. A race refusal is the server's reply to a statement
after an acknowledged `BEGIN`, so its transaction aborted there and neither
its `COMMIT` nor the end of the connection can apply anything; when a later
reply of the message was lost, the separate path would start on a
quarantined writer (a reopen is a new session, never this call's
continuation), so the race is answered as the definite refusal it is
instead.

A message refused or cancelled after its barrier lock and before the unlock
(step 3) leaves the key held at session level, which the message's `COMMIT`
(a rollback after a refusal) does not end. So when any reply is a refusal or
a request was not sent, and no reply was lost, the session runs the
[barrier leftover release](#lane-barrier) before the verdict and before the
session is used again, also before a race's fallback: one more round trip on
the failure path only (appended to the pipeline's `ROLLBACK` when the
message was partly sent), never a `pg_locks` scan on an accepted Commit. A
failed release quarantines the session, so the verdict sees it untrusted. A
lost reply needs none: the quarantine closes the connection, which ends
every session-level lock.

A reply lost before step 3 leaves a backend that may still be inserting the
packs, outside the lane: a later lane pass would not wait for it, and the
`COMMIT` could follow the resolution's read. The open's check reads the
session's backend pid and start with the other meta columns (no extra round
trip), and `Session::pass_lane` first runs
`pg_terminate_backend(pid, lock_timeout)` on every closed connection's
backend still recorded as lost (the session quarantined, or reopened while
one was not yet proven gone), if it is still listed, which returns once the
process has exited, and then reads the list anew; a backend no longer listed
is proven gone and no longer recorded, and one not proven gone is `Busy`, and a pid a session lock showed on another backend (a
transaction-pooling proxy) is `Unknown`. A start the check could not read
(hidden from a role set with `-c role=`, or not decoded) is also `Unknown`,
with nothing sent: the pid alone may since name another client's backend
(`fused_commit.rs`, `postgresql_lost_backend_without_start_is_not_terminated`).
A `COMMIT` the backend made is then found by the attempt
(`commit_by_attempt`); one it had not made is aborted
(`commit_lost_before_lane.rs`).

The fence statement holds `AccessShareLock` on `history_meta` until
`COMMIT`; the Store advisory key (shared) and per-Branch advisory key are taken by the transaction itself,
on the writer connection (the held-lane connection is not used); the epoch
is read under the lane at step 5 and re-checked `FOR SHARE` last. A race
(`Fused::Race`) wrote nothing: the Store service publishes the held tail
and the hints on their own and continues on the separate path in the same
call, once, from its head read. The tail and hints are written in phase
`Finish` with no Commit intent outstanding, as the separate path's `finish`
and binding hints are: a lost reply there is an unknown Storage or hint
outcome before any publication, folds the capture back like a failed
`finish`, and never leaves the Workspace refusing later Commits `InFlight`
with nothing to resolve (`commit_fault/race_{drop,kill}.rs`; the writer
session is quarantined all the same, and that service's next writer call
reopens it, [Writer reopen](#writer-reopen)). The same holds for an overflow's tail and hints and
for a held tail with no change against the bound root. The separate path
then runs from its head read (`reread_after_fused`: a moved head is merged
with before the lane, in a Save of its own), then `publish_lane_unmoved`
and the rest of that path. The message is never sent again, an epoch
`Conflict` has no fallback, and an unknown outcome never continues: custody
is kept. The pack ids the attempt carried are published unchanged; the
rolled-back transaction wrote nothing and they stay reserved to the handle.
A definite refusal with no fallback (`Conflict`, `Busy`, `Integrity`,
`StaleStore`, a race on a lost session, an unsent request) rolled the whole
message back, the held publication's ordinal release included: the Save
does not finish, but `PreparedTail::refused` puts its unused pack ids and
ordinals (from the first ones it did not assign to its reserved ends) on
the handle, and the failed Commit returns the ordinals
(`release_kept_ordinals`, the conditional rewind; refused by a quarantined
session that does not reopen), except after a `Busy`, when the handle keeps them for the
Workspace's next Commit. The ids the refused publication assigned stay below them and are
never reused. After an unknown outcome the tail is dropped and the Save's
whole remaining block is lost (`fused_refusal_ids.rs`).

While the tail is held, the Commit's own reads (the logical count's file
lengths, the binding hints) must see what the Store does not have yet. The
Storage handle serves the held publication whole, from the batch itself
([`source/held.rs`](../../../../core/crates/layerfs-storage/src/read/source/held.rs)):
its locations, pack bodies of either domain and inode values are consulted
before the bounded read caches and the Store, and a held location found is
kept in the locator cache as a Store answer would be. A held row may name a
pack an earlier batch of the same finish published (the last publication
split at a transaction bound inside that pack, as happens with files that
compress well): its descriptor comes from the finish's sealed packs and
only its location is served, its body being the Store's already. The batch
is in memory already and bounded by the publication's row and byte bounds. It is released
when it is published (fused or on its own: a lost location's winner is then
read from the Store) or dropped. Before this, the held entries lived only in
the bounded caches (4,096 locators, 2 MiB of metadata bodies, about 7,000
values) and an evicted one was looked up in the Store and missed: one new
directory of 4,000 or more small files, or 400 rewrites over a 20,000-file
tree, could never Commit unforced (`commit_fused_held.rs`), and a first
index of the held batch refused one whose rows named an earlier batch's
pack (`Integrity("held pack missing")`: 40 compressible files of 120 KiB
beside 300 small ones, or 200 of them).

Behaviour that differs from the separate path:

- The epoch re-check (step 10, `FOR SHARE`) runs under the publication's
  `lock_timeout`: a removal marker holding `project_epoch` makes the fused
  Commit `Busy`, where the separate path's `commit_branch` waited for it
  under its own transaction's settings.
- An existing Commit identity (the same request at the same millisecond) is
  a race here, and the separate path then makes the Commit at a new time;
  SQLite's fused transaction runs `commit_branch`, which reuses the verified
  row.
- A retired or missing bound Branch is a race here (step 5), after which the
  separate path's head read answers `Context("bound Branch is absent")`;
  SQLite answers `Missing(Branch)` from `commit_branch`. Neither is reachable
  while the Workspace's mount registration holds the Branch.
- Step 5 does not check the LayerStack's profile and scope as
  `commit_branch` does: the request's profile and scope come from a real
  Branch snapshot, so a mismatch is not reachable from a Workspace Commit.
- `Store::fused_counts` counts as a fallback every `Fused::Race`, including
  those decided before anything is sent: a request the committer does not
  fuse (a second parent, an unchanged root, another required head) and a
  session whose generation fence is not yet set (`incarnation` 0).

Only a Commit whose construction kept its whole built set is fused
(`ConstructedObjects::covers`): its validation reads its own objects from
those bytes, since the Store does not hold the held publication until the
message commits. A Commit without a built set (an SDK `fs.apply`, a
construction a test drives), one whose set dropped an object past its bound,
or one whose removals rebuilt the root goes on the separate path without an
attempt. So does a forced Commit (it reads the head it displaces in the
lane), a Commit that `--expected` names another head for, and a
request too large for one message (`Fused::Overflow`: more hint blocks than
one array, more rows than the transaction row limit, or a publication past
16 MiB − 1): the tail and the hints are published first, then the Commit
alone is attempted fused. So is a Commit whose new tree adds more name
bindings than one hint transaction carries (4,096 rows): the walk that
collects them stops there with nothing written, the held tail is published
on its own, every binding is then recorded in bounded transactions, and
the Commit alone is attempted fused. A hint row is never written before the
objects of the tree it describes (`commit_fused_hint_spill.rs`). A dangling
hint could not have made a reader fail: a hint names inode serials, and
every reader checks it against the tree it reads (`tree.lookup(parent,
name) == child`) before using it, reading only that tree's objects; it
would only have cost a lookup.

A fused Commit's new objects are never read back from the Store before the
Commit becomes visible: validation checks the candidate from the bytes the
Commit built (`ConstructedObjects`), and the Commit's own reads before the
transaction come from the held batch. This is the owner's decision; it
gives up a defence in depth (a Store read-back that would catch a
publication that stored other bytes than were built), not a known defect.
A fused Commit known published whose Save then fails to settle its held
batch locally (`PreparedTail::acknowledged`) fails before install and breaks
the binding; it does not fold back, and no later Commit or unmount reads an old
request or installs its root (`workspace/commit/fused.rs`, [Commit: terminal disposition](../commit/README.md#terminal-disposition)).

The fused transaction and a held lane assume one writable server, as the
lane barrier does. Writable sessions and `store.connect` refuse multi-host
URLs and `load_balance_hosts` (#812); HA deployments put failover behind
one address (a VIP or a session-mode proxy) with a single writable primary.

## Distributed verification

\#811 verified the metadata protocol (lane, optimistic heads, exactly-once
Commit attempts, generation fence, lane liveness, GC admission, ids and
writer reopen) for many daemons on many hosts sharing one Store. The V1
TLA+ model (`formal/metadata-protocol/`), V2 multi-host chaos harness
(`tools/chaos811.py`, `chaos811.rs`) and V3 gap experiments
(`tools/gap811_v3.py`, `gap811_v3.rs`) live on branch `claude/811-verify`;
everything here is verification evidence and not a CI gate.

### Summary of findings and resolutions

| Area | Verification result | Resolution on `layerfs_v2_0_0` |
| --- | --- | --- |
| V1: TLA+ model (TLC 2.19, up to 1.9 M states) | Base protocol passes all safety and liveness properties; mutations break their corresponding invariants. Found 4 custody/orphan races in initial writer-reopen (`1a7338ffa2`) | All 4 writer-reopen findings fixed and merged in PR #817 (`Session::ready_pinned`, custody updates inside `decided_turn`, `release_orphans` gated on `state.lost.is_empty()`), verified clean turn-by-turn in `AdmissionImpl.tla` |
| V2: Multi-host chaos (3 containers vs `postgres:17`) | 20 seeded runs (seeds 2 and 4–22, 47.7–67.3 s each) pass all 7 invariant checks; 569 uncertain Commits resolved to 567 absent + 2 installed | Found #814 (refused GC registration rolls back dead-row adoption; open design decision). V2 ran before #817 merged |
| V3: Failover (`synchronous_commit = local`) | Measured acknowledged Commit loss after promoting an async standby; `on` / `remote_apply` with a synchronous standby prevents loss | Default in `SynchronousCommit` table corrected from `Off` to `Local` and HA synchronous-standby configuration documented above |
| V3: Multi-host URLs | Safe with `target_session_attrs=read-write` and one writable server; broken with two writable servers (split brain + aligned xids let a forced Commit publish on A while its lane lock sat on B) | Fixed (#812): `Connector::new(..., true)` and `store.connect` (`address::refuse_multihost`) refuse multi-host / multi-`hostaddr` / multi-`port` URLs and `load_balance_hosts` |
| V3: Transaction poolers (PgBouncer 1.26.1) | Reused single backend bypassed heuristic (`tx-plain`); cross-backend unlock released another service's live mount keys (`tx-steal`) while leaking its own (`tx-pin-after-mount`); `gc_intent` rows still prevented unsafe compaction/removal; session mode passed | Fixed (#813): writable open runs a two-connection session-affinity probe (`layerfs.session_probe` + `pg_backend_pid()`) and seeds `backend_pid`; lock/unlock SQL guards on expected pid so foreign backends never release another service's keys; `release.rs`/`advisory.rs`/`reopen.rs` verify the pid (and the release token), quarantining with `Unsupported("transaction-pooled PostgreSQL connection")` |
| V3: Lane contention | 8 writers for 60 s: 11,336 Commits, 0 `Busy`, p50/p99 40.7/83.4 ms, lock waits p99 44.6 ms; 16 writers with 50 ms `lock_timeout`: `Busy` only after timeout, no starvation or deadlock | Holds as designed |
| V3: Lost unmount reply | Dropped reply ends writer backend, leaves 0 advisory keys; kept row blocks compaction/removal until operator release | Holds as documented, no worse |

## Delta chains

\#758. A read of a delta record used to locate each base level by level,
one round trip per level. A PostgreSQL Store records each row's chain when
it publishes the row, so a cold read locates a whole chain in one wave and
reads the groups it needs in one ranged statement per 2 MiB. A chain a read
does not bind to its members (program pages, pooled leaves) costs one more
wave for all its levels: core locates them together from the base ids the
cached records at the members' positions name, each located as an ordinary
authoritative row ([physical storage](../../core/physical-storage/README.md)).

| Piece | What it does | Source |
| --- | --- | --- |
| `object_location.ancestors` | The record's chain, nearest base first, ending at a FULL record: per base `varint(zigzag(pack - previous)) \|\| u8 group \|\| varint(record) \|\| varint(canonical_length - 1)`, `previous` starting at the row's own pack, so a child's list is its base's entry followed by the base's list verbatim. A FULL row stores `''`; `NULL` means unrecorded (never read as a chain). At most 850 bytes (50 entries of at most 17) | [`store.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/schema/store.sql) |
| `ancestor_varint`, `ancestor_entry`, `ancestor_entries` | SQL functions: the first two build an entry (inlinable SQL, not `STRICT`, operands passed as columns of `OFFSET 0` subqueries so they stay inlined); `ancestor_entries` decodes a list, answering one row with a NULL pack for a malformed list. They serve publication, compaction verification and the doctor; the read path decodes lists in Rust | same |
| Publication | The rows statement ([`publish_rows.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/metadata/publish_rows.sql)) derives each new row's list from `ObjectLocation.base`: a base stored earlier gives its stored list (one more probe of the unique id key); a base in the same batch is resolved by a recursive CTE over the batch, children after their base, at most 64 levels. A row whose base has no recorded list gets `NULL`, and so does one whose list would have more entries than the role's depth cap in `store_policy` or more than 850 bytes: a list is no proof of a chain's depth, so none refuses a row (#1439). A row whose base is stored nowhere refuses the whole publication (`2201G`, `delta base is no longer stored; nothing was stored`): its row was removed from outside while a Save remembered it; only rows with a `NULL` list are asked, one probe of the unique id key each. A lost row keeps the winner's list. The whole publication is refused when the depth the Save counted for a record is past that cap (`2201F`, `delta chain past its depth cap; nothing was stored`), or when a record's direct base is not stored where the Save found it when it packed the record (`2201E`, `delta base stored elsewhere than the Save read it; nothing was stored`). The statement does not count the chain again: a count that is itself too small passes. The pack COPY writes `directory` with the body; rows and packs are only inserted, never updated | [`objects/publish.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/publish.rs) |
| `locate_chains` | Two autocommit statements. Statement 1 ([`roots.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/metadata/chain/roots.sql), `$1` ids `bytea[]`) probes each root through `object_location_object_id` as `locate` does and returns the rows with their raw lists, plus the roots' own pack rows with directories by `pack_pkey`. The lists are decoded in Rust ([`metadata/chains.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/metadata/chains.rs)): `NULL`, `''`, malformed lists and lists deeper than the role's depth cap are dropped (the root still locates). Statement 2 ([`packs.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/metadata/chain/packs.sql), `$1` member pack ids `bigint[]`) reads, by `pack_pkey`, only the member packs statement 1 did not return; it is skipped when there are none. The session keeps the pack rows both statements returned (`ChainPacks`: rows of immutable packs, per catalog incarnation, within 2 MiB of directories, cleared whole at the bound), so statement 2 reads only member packs the session has not seen; every pack a retained row's list names stays stored. A chain whose member pack is absent is dropped; a located row whose own pack row is absent refuses the call `Integrity`. `locate_chains_each` (#818 H5) sends the same statements and lists such a row as unpacked instead, answering the others | [`objects/provider.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/provider.rs) |
| Captured Commit joined metadata read (#815 Stage 1 experiment) | The Save canonical-object read can append [a whole-pack selection](../../../../engine/crates/layerfs-persistence/sql/postgresql/metadata/chain/whole_packs.sql) to a root locate for two or more uncached object IDs. A candidate pack has only requested FULL inode/directory metadata rows, uses ordinary sized or pages framing, and has no resident groups or body. PostgreSQL returns at most 256 KiB of deduplicated whole bodies per root statement. The client verifies each descriptor and whole-pack digest, validates the requested group framing, and checks decoded canonical identities as in the original body path. Pack formats outside the selection, remaining bodies and pooled inode values use their ordinary reads. A failed joined statement ends the attempt. The same Save read barrier and existing connection are used. | [Storage admission](../../../../core/crates/layerfs-storage/src/read/source/joined.rs) |
| Chunks with the locate (#412) | A mount's own demand for at most 32 objects appends [`carried_packs.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/metadata/chain/carried_packs.sql) to statement 1 (`$2` the packs the reader holds, `$3` 256 KiB, `$4` 2 MiB, `$5` the chunk groups the reader holds, `(pack_id << 16) + group_number`). Of each pack whose located rows are all FULL it returns, after every row of kinds 0 and 1, either the whole body of a metadata pack (kind 2) or, of a chunk pack, exactly the groups from the first to the last its rows name, when they name every group between (kind 3; a row of a group the reader holds counts as not located), with their offset, computed from the `directory` copy. Each pack is probed as every read statement probes (one plan, `pack_pkey`); the one sort sees each body as its TOAST pointer (41 packs: 27 kB), and the groups are cut from the TOAST value as their row is sent. The client takes the reply row by row ([`session/driver.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/driver.rs), `query_each`) and copies the groups, so that they are not held in the connection's buffers as well; the reader rebuilds and hashes their chunks when the statement is over. The 32 roots keep the statement short: about what their locate and one group read took. A step of 8 MiB of a file read in order, about 400 roots, carries none: with its groups it took one statement instead of a locate and a range statement per 2 MiB and half the time, but the statement was open for three times as long. The generation fence is checked on every row. A record with a base, a pack whose rows leave a group out and what passes the budgets are read by `read_groups`. 400 random reads of 4 KiB from a cold 256 MiB file took 907 statements before and take 510. A longer step, and any other ordinary read, takes no groups and appends the shorter [`whole_packs_all.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/metadata/chain/whole_packs_all.sql) (`$2` and `$3` the same), which returns the whole metadata packs alone: a connection plans a statement at each of its first five executions, and planning the longer text takes longer than running either | [`metadata/chains.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/metadata/chains.rs), [`session/arriving.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/session/arriving.rs) |
| Group reads | `read_groups` answers every read in one statement per 2 MiB of returned bytes through the multi-range `substring` reader (`objects::read::ranges`; ranges under 8 KiB apart are fetched as one span and cut in the statement): a ranged read's ranges, and a whole read's body as one range, authenticated against the descriptor it named; answers in request order, an absent pack `Missing`; a range past the end of a body that was cut is `Malformed`, but comes back as far as it goes to a read that says it takes that (`GroupRead::short`, for groups read on that nobody asked for). `batched_chain_reads` is true, so core pages every demand (reads and Save slices) into such calls, with a handle's own published chains in the same pages. A Save slice's pages come two at a time (#433), in one `read_groups_classified` statement of at most `GROUP_READ_BYTES` (4 MiB, two pages; more is `Malformed`), where each pack answers or fails for itself | same |
| Locate | the plain locate statement is [`locate.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/metadata/locate.sql); the bench's `b8_locate.sql` is the same text | [`metadata/locations.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/metadata/locations.rs) |
| Compaction | The rebuild copies `ancestors` and `directory` with their rows; kept-pack repacking (#389 stage G) may rewrite retained pack bodies and locator coordinates inside the offline scratch schema swapped under a generation fence, so every list stays valid. Before the swap, `verify_ancestors` counts scratch rows whose list is malformed or names a pack or group the scratch Store lacks, and a non-zero count fails the round with `Integrity("compaction ancestor lists")`. A future repack that moves records must rewrite the lists. The table fingerprint includes TOAST reloptions | [`compact/build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/build.rs), [`compact/op.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/op.rs) |
| Freezing | `pack`, its TOAST relation and `object_location` are insert-only, so they set `autovacuum_freeze_min_age = 0` and `autovacuum_vacuum_insert_scale_factor = 0.05`: inserted pages freeze early instead of in one wraparound pass | [`store.sql`](../../../../engine/crates/layerfs-persistence/sql/postgresql/schema/store.sql) |
| Doctor | `store.catalog.chain_lists` (unrecorded lists), and in a full audit `store.catalog.chain_entries` (malformed lists or entries naming no stored pack or group) and `store.catalog.chain_hints` (a first entry naming no matching row, or a list whose rest is not that row's list) | [`check/catalog.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/catalog.rs), [`check/store.rs`](../../../../engine/crates/layerfs-persistence/src/diagnostic/check/store.rs) |

| Test | Command | Checks |
| --- | --- | --- |
| [`ancestor_lists.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_metadata/ancestor_lists.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_metadata ancestor_lists` | Lists equal the record-header chain in and out of a batch, for a lost base and under eight concurrent writers; a cold read of a chain costs one wave and three statements on a fresh session, two on a session that holds its member packs' rows; a corrupted entry is a counted stale hint, an error under strict hints; a schema-2 Store is refused |
| [`group_directory.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_metadata/group_directory.rs) | same, `--test postgresql_metadata group_directory` | `directory` is the body prefix, the CHECK refuses anything else, and the chain locate returns the root and member packs' directories; a demand past 2 MiB reads its groups in ranged pages within the amended A8 (≤ 3 round trips per wave with chains + 1 per 2 MiB); a pack that was cut answers a read that takes what is there, and fails every other |
| [`chain_property.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_metadata/chain_property.rs) | same, `--test postgresql_metadata chain_property` | 40 random histories past the depth caps: exact lists, strict reads equal the default port's with no stale hint, one wave per cold file read |
| [`carried_groups.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_metadata/carried_groups.rs) | same, `--test postgresql_metadata carried_groups` | A step of a large file is one statement whose groups are exactly the runs its rows name; a pack with a group left out or a delta record is not sent; the reply to a locate of 33 chunks carries none, and a step of 8 MiB takes the statements it took before; small reads of one group's chunks get its bytes once; a connection that ends inside the groups fails the read as any lost reply does; a pack cut short fails the files of its last group alone, in the one statement that met it, and a statement refused for any reason or a lost reply is the demand's failure, not repeated |
| [`history_scaling.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/history_scaling.rs) | same, `--test postgresql history_scaling` runs stage 1; stages 2–5 by name in the order the file states | The bench workload grown to 800 versions in five staged processes over a kept schema, probed at 50, 200 and 800: equal counted read, chain locate and fresh-session Save costs, bytes per read, catalog bytes per Commit and list bytes per delta row; no row updated; locate, chain and publish statements indexed with no `Seq Scan` |
| [`compact_fixtures.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_gc/compact_fixtures.rs) | same, `--test postgresql_gc compact_fixtures` | A live chain keeps its lists across two compactions and reads strictly with no stale hint |

## Acquisition

`PostgresAcquisition` implements SQLite's acquisition port with the same row
encodings, charges, refusal order and failures. Each write unit is one
lane-ordered transaction that matches the owner first. Each read unit is one
fenced autocommit statement (`Statement` mode, #818 I3a): its index range
scan is joined `LATERAL` to the owner's live row, so a released or foreign
operation reads no row and is `Stale`, the owner columns every row carries decode as the owner select did (an unknown phase or a negative count is `Integrity`), and an empty window answers one row
with a NULL marker; a path window (jobs, directories) sums its rows' sizes
over the rows it read and keeps the leading rows that fit in the same
statement, where a sizing read and a second read did before. One round trip
per read instead of four or five. Each read's text (and the owner row's) is a `qualified` statement key naming the schema (`sql/postgresql/queries/history/acquisition_*.sql`), pinned by the one-statement schema guard (`postgresql_statement_schema`). A schema without the acquisition tables
refuses every unit ([`acquisition/`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/acquisition)). The session's epoch is the
same lock-free value as on SQLite ([Acquisition](sqlite.md#acquisition)): a
`begin` waiting for the lane blocks no live owner's unit.

**Write units with no wait (#818 I3b, part C).** `complete_files`,
`set_directory_roots`, `advance`, `discard` and `dispose` send their
transaction as one pipelined flight: the `BEGIN` text (the lane row and
barrier as before) with the generation fence and an attempt token, the owner
check, the unit's statements, the token check and `COMMIT` as a request of
its own. Every check the unit made between statements is a server assertion
before `COMMIT`: a division by zero for `Stale` (a missing owner or charge
row) and for a root window that missed an input position (the client reads
`Changed`, the first input position missing from that window's returned
positions); a `smallint` overflow where the unit read `Integrity` (an unknown
phase, a negative count). A removal job is one statement (data-modifying
CTEs: the entry key, the entry delete, the host-file key, the host-file
delete and the credit); both keys are `MATERIALIZED`, so a job finds each
once even on statistics that know only an earlier Init (one autovacuum
analyzed on its way; the `TRUNCATE` below keeps them), where the planner
expects no row of this one and would find the host-file key again for every
host file left (layerfs-project#448); `dispose` adds the release, which deletes the record
only at zero held rows and flags the last record, and the compaction below as
a `DO` block that swallows its own refusal. The first refusal decides; a lost
reply, or a committed reply that does not validate, is `Uncertain` and
quarantines the session; nothing is resent. A session without a generation,
a write nested in the held lane, or a position that does not convert to
signed runs the ordinary transaction instead
([`flights.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/acquisition/flights.rs)).
A warm unit is one round trip instead of five to thirteen.

**Write units that wait (#818 I3b, part A).** `put_entries` and
`place_children` read a reply before they know what to send next: the D17
dependency check of each window, and a dependent row's `BIND_HOST_FILE`
(its canonical position is the entry's parameter). Each is one transaction
over several flights of one writer turn (`DecidedTurn::prepare_unit`,
`send_in_unit`): the unit's statements are prepared before `BEGIN` in one
flight (the first unit prepares every acquisition write text, so later unit
kinds find theirs cached); each wait ends a flight; every other statement is
queued and sent, in order, at the head of the next flight. A queued
placement (`PLACE_CHILDREN`, `PLACE_ENTRY`) is decoded when its flight
returns, in request order before any later reply, so its `Changed` comes
where the per-statement loop found it. The first flight opens as a flight
above does (lane row, barrier, fence, attempt token, owner assertion); the
last sends what is queued, `CHARGED`, the token check and `COMMIT`
(`place_children` first reads its placements back, since its charge depends
on them). A refusal from the client (`Bounds`, a malformed reply) first sends
what is queued, so an earlier server refusal still wins; a refusal or lost
reply in a flight rolls back (or quarantines) as the session's unit rules
say, and a unit left open is rolled back by the turn's end. Same refusal
order, rows and charges as the ordinary transaction, which still runs when
the session is not eligible
([`unit.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/acquisition/unit.rs)).
An independent window is two round trips (dependency check; inserts, charge
and `COMMIT`) instead of six; a placement unit of one set window is three.

**Wide-directory placement (#818 I2a).** A `place_children` unit (one write
window: at most 4,096 children or 1 MiB) binds and places its children in
set windows instead of two statements per child. The window rule is shared
with SQLite (`sqlite/acquisition/placement.rs`, I2b) and mirrors `put_entries`'
`independent`: a window ends before a repeated name, position or
(device, inode), and before a child a statement could refuse alone (a
position that does not convert to signed, a host path out of bounds, a bound
child at position 0). A one-child window runs the per-row `BIND_HOST_FILE`
and `PLACE_ENTRY`. A longer window first runs one indexed check for its first
child a stored row could refuse (a stored identity at its canonical position,
a stored directory at its position; D17), which then runs per row after the
children before it; the rest go in one statement (`PLACE_CHILDREN`: the
upsert and the update as data-modifying CTEs over `unnest` arrays, answering
each slot's binding and kind). The update looks each child up alone, by its
whole key, so a window costs its own children and not its directory's, with
no, old or fresh statistics. The first slot with no binding, no placed row or a
kind that disagrees is the loop's `Changed`, and the unit rolls back as
before. A flat directory of 10,000 files places in 3 units of 3 round trips
(part A) instead of 20,000 ([`placement.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/acquisition/placement.rs)).

```text
 release of the last operation                    one Write transaction
                                                  (a flight: `dispose`)
   SELECT pg_advisory_xact_lock(store_key)       (Store-wide lane for compaction/swap)
   DELETE the record; no other record left?
     SAVEPOINT; SET LOCAL lock_timeout 2 s
     LOCK init_operation, init_entry, init_host_file
     TRUNCATE ... CONTINUE IDENTITY; RELEASE SAVEPOINT
     a definite refusal -> ROLLBACK TO SAVEPOINT; dead rows stay
   COMMIT
```

Emptying the tables leaves no dead tuples or emptied B-tree pages after an
Init. A live operation's record is committed before its first row and is
read under the lane row, so compaction never touches it; a refusal keeps the
release's outcome unchanged and is not retried; `CONTINUE IDENTITY` never
reuses an operation id
([`cleanup.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/acquisition/cleanup.rs)).

| Test | Command | Shows |
| --- | --- | --- |
| [`open_check.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_session/open_check.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_session open_check` | `Full` and `Light` refusals |
| [`acquisition_compaction.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_gc/acquisition_compaction.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_gc acquisition_compaction` | Compaction after the last release, never touching a live operation |
| [`dead_imports.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_gc/dead_imports.rs) | same, `--test postgresql_gc dead_imports` | [Dead imports and compactions](#dead-imports-and-compactions): a label and rows of a killed import on another host go, and the label of a compaction killed in its mark; a live import (also one marked uncertain, or registered by the same session meanwhile), a mount, a merge and a slow reader refuse |
| [`placement.rs`](../../../../engine/crates/layerfs-persistence/tests/acquisition/placement.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test acquisition placement` | Set-window placement gives the per-row loop's first refusal, rows and charges (repeated names and positions, unsigned positions, stored-row dependencies, all-hardlink and large mixed directories), both backends |
| [`placement_fault.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_acquisition/placement_fault.rs) | same, `--test postgresql_acquisition placement_fault` | Drop and kill at every step of a placement unit's replies (`fault_proxy::steps`): the unit is atomic, never replayed |
| [`placement_reads.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_acquisition/placement_reads.rs) | same, `--test postgresql_acquisition placement_reads` | One directory placed in many small windows reads each child a few times, with no statistics and with those of an earlier operation (counted, not timed) |
| [`save_flight_fault.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/save_flight_fault.rs) | same, `--test postgresql save_flight_fault` | A Save publishing in flights stores the ordinary Save's rows in fewer round trips; drop and kill at every step of the replies during its finish: atomic, a dropped reply never a success, never replayed |
| [`unsettled_bases.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/unsettled_bases.rs) | same, `--test postgresql unsettled_bases` | Another session stores a delta base, or the object a base's chain passes through, while the wave of a captured Save that carries it is in flight, at the depth cap: every object of the Save reads back (#1439). Below the cap is the control. The same with selection's checks off: an object on a base in flight is stored whole where a reader would refuse it; one whose base's chain passes through an object in flight refuses the Save, what is stored reads back, and the Save made again succeeds, also with no ancestor list recorded. A Save told a higher cap than the Store's: the publication statement refuses by the depth the Save counted, whatever the base's list is, also below a base that lost, and takes a record within the cap on a base with no list |
| [`own_reads.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/own_reads.rs) | same, `--test postgresql own_reads` | A captured Save reads an object it made and has not sent, whose base it sent and lost to another session's chain at the cap or just below it (layerfs-project#432) |
| [`stale_lists.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/stale_lists.rs) | same, `--test postgresql stale_lists` | A list that is not the chain (#1439): the statement makes one when a base sent with its child loses to another writer during the `INSERT`; no Save was seen to send both together, so the test sends them by hand. For files, chunks and a page of each kind (a branch goes the way of its leaf), on a new and on a kept handle: with a list shorter or longer than the chain, none, or that of a whole record, the next versions keep within the cap and read back; a chain past the cap already starts a new one; the check before the send alone stores the object whole. A count past the cap, or a base stored elsewhere than the Save read it, is refused with nothing stored. Its parts: `too_long.rs`, chains past 50 deltas or over the byte budgets are no base and no failure; `damage.rs`, a ring, another role, a gap or an unreadable record in the same places refuses; a gap below a file, a chunk or a lone leaf, and a wrong role past the limit of one, are passed over and the object is stored whole; `base_lost.rs`, a base in flight that loses to a chain of each length |
| [`unsettled_not_sent.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/unsettled_not_sent.rs) | same, `--test postgresql unsettled_not_sent` | The same with nothing in flight, on SQLite and PostgreSQL: the object waits in the open pack while another writer stores it first (#1439) |
| [`leaf_ordinals.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/leaf_ordinals.rs) | same, `--test postgresql leaf_ordinals` | Another session stores an inode leaf first, with other ordinals, while this Save's leaf waits in its pack or its wave is in flight: the leaves made on it read back (#1439). On SQLite the same order is a control: it passes without the wait too |
| [`random_races.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/random_races.rs) | same, `--test postgresql random_races` | Seeded races of two writers over files, chunks, pages and leaves, on SQLite and PostgreSQL: every object reads back, also with a landing between choice and check on PostgreSQL, and with selection's checks off the Save is refused or every object reads back (#1439). A run in which no race is lost fails |
| [`vanished_bases.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql/vanished_bases.rs) | same, `--test postgresql vanished_bases` | A delta base whose location row was removed while the handle remembers it, on SQLite and PostgreSQL, for files, chunks, pages and inode leaves, through plain and captured Saves: the Save is refused, nothing is stored, and the Save made again stores the object whole |
| [`vanished_base.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/vanished_base.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-store-service --test commit vanished_base` | The same for a Workspace Commit on both backends: a file renamed away and written again, a small file replaced, a large file replaced, and nine bytes written into a large file |
| [`base_race.rs`](../../../../engine/crates/layerfs-store-service/tests/postgresql/base_race.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-store-service --test postgresql base_race` | A large Commit and one-file Commits that store the same new files at once, through one service and through two: files are lost to the other Commit each time, and every file of both reads back (#1439). The first two tests are smoke tests: that a file was lost does not show that a delta was chosen on it in flight. With selection's checks off, a file a reader would refuse is stored whole and the Commit succeeds. A Commit the statement refuses keeps the Workspace's changes and succeeds when made again |
| [`flights.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_acquisition/flights.rs) | same, `--test postgresql_acquisition flights` | The no-wait write units give SQLite's answers and charges (recorded, repeated, missing, filled and unconvertible root positions, every phase, removal budgets, disposal with another operation live and of the last one, stale owners); a warm unit is one round trip and one transaction; drop and kill at the steps of each unit kind's replies, every one with `--all-steps`: atomic, a dropped reply never a success, never replayed |
| [`removal.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_acquisition/removal.rs) | same, `--test postgresql_acquisition removal` | On statistics that know only an earlier operation, an operation and its removal read at most fifty index entries for each working row (counted by the server, no time measured); a window takes entries first, then the host files that fit: entries that fill it exactly, both kinds, host files only, with and without those statistics, equal to SQLite |
| [`units.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_acquisition/units.rs) | same, `--test postgresql_acquisition units` | `put_entries` over flights gives SQLite's answers, charges and rows (independent windows, aliases in and across units, the first refusal of every tail order: `Changed`, `Bounds`, a stored key, a repeated position; stale owners); a warm independent window is two round trips and one transaction; drop and kill at every step of three unit kinds' replies: atomic, never replayed |
| [`reads.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_acquisition/reads.rs) | same, `--test postgresql_acquisition reads` | Every read window, paged under row and byte limits, equals SQLite's; empty, released, missing and foreign owners stay distinct; drop and kill at the steps of each read kind's replies, every one with `--all-steps`: never a wrong answer, no row changed, never replayed |

Without `LAYERFS_TEST_POSTGRES_URL` these tests print `NOT_RUN` and check
nothing.

## Related

- [Store](README.md): the seam, admission, history calls and errors.
- [SQLite](sqlite.md): the tables these mirror.
- [Diagnostics](diagnostics.md): the PostgreSQL audit and its physical checks.
- [Control: Stores and projects](../../control/stores-and-projects/sqlite-and-postgresql.md): how a home connects, updates and checks a PostgreSQL Store.

## Format upgrade

`upgrade_postgresql` (#804 §5.2, #389, #1417) brings a schema-6 or schema-7
Store to schema 8 in place, through step 6 → 7 (#389: the unique
`object_location_object_id` key, the `history_serial_seq` and
`binding_hint_seq` sequences started from the rows, 64 `store_totals` shards;
variants `6`, a fresh schema-6 Store, and `6-upgraded`, one an earlier build
brought to schema 6) and step 7 → 8 (#1417: `DROP INDEX IF EXISTS
object_location_prefix`, the 8-byte-prefix index the unique key made
redundant; variants `7` and `7-upgraded`). Each step moves the version CHECKs
and rows and records its frozen source and definition. Schemas 3 to 5 were
written before LayerFS 2.0.0: the run refuses them with the words their open
is refused with, which name [an earlier release that upgrades
them](README.md#a-store-written-before-layerfs-200).
The run is ([`backend/postgresql/upgrade/`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/upgrade)).
It uses one raw client from the connector's `connect_raw` (not a Session,
whose open refuses an older version) and simple-protocol text only: one connect
and two messages, so no prepared statement and no lock across a round trip.

| Message | Phase | What runs |
| --- | --- | --- |
| 1 | `check` | one `SELECT`, no transaction, no locks, every `history_meta` and `store_policy` cell read through the row's JSON form (so a version 1 to 5 Store missing a column is still refused by its version name): `server_version_num`, both version cells, the recorded source's sha256, the recorded and live column definitions, `catalog_id`, the binding, `catalog_incarnation` G, the `gc_op` row count, whether `commit_attempt` exists and the two version CHECKs. Rust matches them against the frozen list: version 8 answers `current` (no second message), anything but 6 and 7 is `Unsupported` by name, an unsettled `gc_op` is `Busy` |
| 2 | `convert` | one text: `BEGIN`; `search_path`, `lock_timeout` (2 s) and `synchronous_commit=on` for the transaction; `pg_try_advisory_xact_lock` of the Store-wide GC key (compaction's and mounts' key) or 55P03; `LOCK TABLE "commit", history_meta, store_policy IN ACCESS EXCLUSIVE MODE NOWAIT`; `store_lane FOR UPDATE NOWAIT` in a `DO` that refuses a missing lane row (`LFU02`); a `DO` assert that nothing message 1 read changed (`LFU01`), which also stores the heads, Commit count and totals in `layerfs.before`; step 6 → 7 when the Store is below 7, then step 7 → 8, each with the version CHECKs dropped, their rows updated and the CHECKs re-added, `catalog_incarnation + 1` (so a session opened before fails `Stale`) and its frozen source and target definition recorded, all in the same transaction; a `DO` verify (`LFU02`: before values, live columns equal the frozen target, the schema-8 record, `pg_index` and `pg_constraint` for `commit_attempt`, `object_location_object_id` and the CHECKs, both sequences, the 64 `store_totals` shards, and no `object_location_prefix`; only when the chain ran step 6 → 7, i.e. it started below 7, that `history_serial_seq` starts at `next_history_serial`: from schema 7 on the sequence is the serial's authority and the column no longer advances); `COMMIT` |

An `Ok` reply is `upgraded`, even if a cancel request was sent meanwhile
(the answer follows the server). A reply with a SQLSTATE means the server
stopped the text and rolled back, and the client closes instead of sending
`ROLLBACK`: 55P03, 40P01 and `LFU01` are `Busy`, 57014 is `Cancelled`,
`LFU02` and any other refusal `Failed`; a connection-class or shutdown
SQLSTATE, or no reply, is `Unknown`. Before message 2 goes out two threads
are admitted: a watcher that reads the cancel flag, and a cancel thread that
waits on a one-shot channel and, once signalled, sends the
client's cancel token (nobody joins it; its dial is not waited for). A thread
the OS refused to start is `Failed` naming it ("…; the conversion was not
sent"): the client is closed and nothing was sent. A `Drop` guard sets
`done` if message 2 panics, so the watcher always stops. Before message 2 the flag
refuses it. The run keeps its own counters: 1 connect, 2 round trips and 1
write transaction when upgraded; 1, 1, 0 when current.

## Mount admission peer and bounded release (#862)

- **Dedicated lazy admission connection (Option C).** A writable `Session` opens a dedicated `admission_peer` connection lazily on `prepare_mount_writes` (daemon open) or first mount admission (`Session::mount_session`). Workspace mount snapshots (`branch_snapshot_with_stack_name`, `branch_snapshot_named`), mount registration (`gc_register_mount`, `gc_register(Mount)`), and mount owner release (`gc_release`) run on that peer, so mounting or unmounting a Workspace never queues behind an unrelated publication write in the main writer's in-process `Admission` FIFO. Short-lived CLI/SDK opens that never mount open zero extra connections (`store.open` stays `[1, 1, 1, 1]`). Non-mount intents (`init`, `merge`, `removal`, `compaction`) stay on the main publication writer.
- **What stays on the writer.** A Commit's head read (`branch_snapshot`) runs on the writer, never the peer: it does not queue behind a mount, and a quarantined writer reopens (ending its lost backends) before it reads. `prepare_mount_writes` prepares it on the writer first, so a daemon's `store.prepare` is `[1, 2, 1, 2]` (the writer's prepare flight, then the peer's connect and its backend read with the mount prepares) and every Commit pin is unchanged.
- **The peer is a session of its own.** The writer's reopen reopens only the writer. A quarantined peer reopens in its own next turn (a mount, an unmount or a mount snapshot), within its own one-call budget: its orphans are deleted then, and its held mounts stay labels without locks (no keys taken again). A reconnecting peer never waits on a key held elsewhere, and a peer that cannot reconnect (a refused or failed connection) fails only mount calls; healthy Commits go on and never wait for the peer's dial. Until reconnect the mount rows keep refusing removals and compaction. The peer's connection is opened with no lock held, so a slow connect never stalls the writer's calls that look for the peer.
- **Bounded `lock_timeout` on owner release.** `history/release.rs` wraps `gc_intent_release_owner` in a single-flight pipelined `READ COMMITTED` transaction with `SET LOCAL synchronous_commit`, `SET LOCAL lock_timeout`, and `layerfs.attempt`, followed by `COMMIT` and `mount/unlock.sql` (still 1 round trip). An operator lock on `gc_intent` or `history_meta` returns `HistoryError::Busy` (`55P03`) within `lock_timeout_ms` without quarantining the session; `set_config('layerfs.released', ..., false)` rolls back on abort so session advisory keys remain held. Reopen orphan cleanup (`session/reopen.rs::release_orphans`) uses the same bounded transaction. On a new connection the delete is first prepared under `lock_timeout` too, since parsing it locks `gc_intent`. A `Busy` keeps that orphan and the ones after it for a later reopen, and the reopen goes on rather than failing, so an operator lock never holds the session quarantined. The reopen's re-prepare (`prepare_again`) is bounded the same way; a statement it could not prepare is prepared at its first use.
- **Publication contract.** `Storage::publish`, and a separate history write without a label, never read `gc_intent`: verified at runtime by holding `ACCESS EXCLUSIVE` on it and checking `pg_stat_user_tables` scan deltas. A fused Commit names the table even without a label, so that lock refuses it `Busy` within `lock_timeout`, also on a session that has not prepared it yet. A compaction takes it only for its short swap, with every other table a fused Commit names; an operator's `VACUUM FULL` may hold it for long. Preparing ahead (`Session::prepare`) gives up after the same limit and leaves each statement to its first use. A held write reads one row of it, its own label's, by its key, and waits for no ordinary lock on the table or the row: verified beside a session that has updated every row and not committed.

## One label check (layerfs-project#471)

A call that registers a `gc_intent` row (its label) and then publishes does so
through a held catalog, `HistoryCatalog::held(op_id)`: a Workspace Commit, the
file calls, a merge, a publication, an Init and an import. Before it writes
anything to the history, each publishing write of that catalog asks
`gc/intent/live.sql`, on both engines. No row (the label is released, uncertain or `done`) refuses
`Conflict("holder label is gone")`, and the transaction leaves nothing.

- **No round trip.** The question goes in one message with the statements the
  write asks first (`Transaction::ahead`). A fused Commit asks it inside
  `fused/head.sql`, whose parameter `$7` is the label, `NULL` for none.
- **No lock.** It is a plain read. A label that ends between this read and
  `COMMIT` does not refuse the write. A removal or a compaction cannot use that
  gap: each registers under the lane's exclusive key, which waits for the
  publication that holds it shared.
- **What the caller sees.** `Conflict` from a file call, a merge or a
  publication, which can be made again. A Workspace Commit answers `Failed`,
  and so does each later one of that mount that has something to publish: copy
  the uncommitted files out, then mount the Branch again
  ([errors](../../api/calls/errors-and-events.md)).
- **Not held.** `branch.remove` and `project.delete` check and mark in the one
  transaction that admits them, so they have no label to lose in between.
  `branch.fork`, and publishing a Commit that is published already, register
  no label.
