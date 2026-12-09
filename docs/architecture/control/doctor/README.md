# Doctor

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

`tree` and `doctor` walk one tree of nodes built from the home's records.
`tree` lists the nodes; `doctor` asks, per node, whether it can be reached
and is usable, with one probe or one small read in bounded time and never a
data scan, and reports each finding with a proven remedy or the reason
there is none. Neither changes anything: a doctor settles no operation,
deletes no leftover and writes no record (owner decision I1,
2026-12-07); what an ended Store operation left is a finding
(`store.leftovers`) that names the maintenance call that settles and
deletes it. The user-facing contract is
[calls.md: The doctors](../../../versioned/2.0.0/calls.md#the-doctors).

| | |
| --- | --- |
| Layer | [Control](../README.md) |
| Crates | `layerfs-inspect` (`node/`, `tree/`, `doctor/`), `layerfs-api` (each family's `doctor.rs` and `tree.rs`, `dispatch/answer/doctor.rs`, the worker ops), `layerfs-cli` (`output.rs` for `--text`) |
| Source | [`layerfs-inspect/src/node`](../../../../control/crates/layerfs-inspect/src/node), [`layerfs-inspect/src/tree`](../../../../control/crates/layerfs-inspect/src/tree), [`layerfs-inspect/src/doctor`](../../../../control/crates/layerfs-inspect/src/doctor), [`layerfs-api/src/dispatch/answer`](../../../../api/crates/layerfs-api/src/dispatch/answer), [`layerfs-cli/src/output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) |
| Uses | [Home](../home/README.md), [Machines](../machines/README.md) and [workers](../machines/workers-and-reach.md), [Stores and projects](../stores-and-projects/README.md), [Sandboxes](../sandboxes/README.md), [Backups](../backups/README.md), [Daemon control calls](../../engine/daemon/control-calls.md), [Bridge](../../engine/bridge/README.md) |
| Used by | [SDK](../../api/sdk/README.md): [`home.doctor`](../../api/sdk/home.md#homedoctor), [`machine.doctor`](../../api/sdk/machine.md#machinedoctor), [`store.doctor`](../../api/sdk/store.md#storedoctor), [`project.doctor`](../../api/sdk/project.md#projectdoctor), [`sandbox.doctor`](../../api/sdk/sandbox.md#sandboxdoctor), [`backup.doctor`](../../api/sdk/backup.md#backupdoctor), `workspace.doctor`, `machine.tree`, `sandbox.tree`, `store.tree`, `home.get --with tree` |
| Flows | each is a table call of its family, dispatched like any other; every doctor and tree call is `unopened` (it never creates the home) |

## Picture

```text
 layerfs <family> doctor <node> [--full]   layerfs <family> tree <node> [--full]
          |                                          |
          v                                          v
 doctor::walk::run(home, &Id, Options)     tree::build::tree(home, &Id, full)
          \                                          /
           +---- node::locate(id) ---- NotFound ----+
           |     node::children::children(node)  (one enumerator)
           v
   walk: probe(node) within budget(kind)       -> Verdict
         full: every node below, in dependency order
               a dependency error/not_checked -> not_checked, blocked_by
               worker machine: one doctor.sandbox per Sandbox
               machines in parallel (at most 4), in order inside one
         rollup on every node with children
          v
 Report { root: Walked, observed_at_ms, took_ms }
          v
 answer::short / answer::long (argv from the call table), --fail-on
```

## What it does

### The ten kinds

| Kind | Key and `id` | Listed under | Records from | Source |
| --- | --- | --- | --- | --- |
| home | `home` (the root, no name) | — | the home | [`kind.rs`](../../../../control/crates/layerfs-inspect/src/node/kind.rs) |
| machine | `machine: <m>`, `id: "machine:<m>"` | home | the home; built-in `native` and `docker` without a record; a machine a Store or Sandbox names but no record holds (`state: broken, reason: missing`) | [`children.rs`](../../../../control/crates/layerfs-inspect/src/node/children.rs) |
| worker | `worker: <m>` | its machine, as the list `workers` (0 or 1 entry; none on `host`/`native`, whose calls run in the caller) | the machine's `worker.json` | same |
| sandbox | `sandbox: <s>` | its machine | the home | same |
| daemon | `daemon: <s>/<store>` | its Sandbox | the Sandbox record's Store list | same |
| workspace | `workspace: <s>:<w>` | its daemon | the home for `native` and direct Sandboxes; the machine's worker otherwise | same, [`workspaces.rs`](../../../../control/crates/layerfs-inspect/src/tree/workspaces.rs) |
| store | `store: <store>` | home | the home | same |
| store_reach | `store_reach: <store>@<m>` | the machine | PostgreSQL only: one per attached machine other than the caller's own | same |
| project | `project: <store>/<p>` | its Store | the home | same |
| bucket | `bucket: <b>` | home | the home | same |

A node is keyed by its own kind word (`{ "machine": "docker", … }`) and
carries `id`, `<kind>:<name>`, the stable key for front ends. Names cannot
contain `:`, `/` or `@`, so an id parses at its first `:` and a compound
name at its kind's separator (`Id::parse`). Host Workspaces are Workspaces
of the host machine's Sandbox `host`; a sqlite Store has no `store_reach`.
Lists are ordered by kind as in the table, then by name, and the results of
parallel probes are put back in this order. Each list is named by its kind
(`machines`, `workers`, `sandboxes`, `daemons`, `workspaces`, `stores`,
`store_reaches`, `projects`, `buckets`; `Kind::list`).

### Dependencies and blocking

The tree is for listing; blocking follows dependencies (`Node.depends`),
which are not always the parent.

| Node | Depends on |
| --- | --- |
| worker | its machine |
| sandbox | its machine; the worker, on a worker machine |
| daemon | its Sandbox; its Store as seen from the Sandbox's machine (`store_reach`, the Store itself when the machine is the caller's, or the sqlite Store) |
| workspace | its daemon |
| store (sqlite) | its machine and worker |
| store (PostgreSQL) | — |
| store_reach | its machine and worker |
| project | its Store |
| bucket | — |

A node whose dependency is `error` or `not_checked` is `not_checked` with
`blocked_by` naming the first such dependency, and is not probed; its own
children are not listed. A `warning` or `notice` blocks nothing
(`Status::blocks`, [`verdict.rs`](../../../../control/crates/layerfs-inspect/src/doctor/verdict.rs)).
Store mount-holder findings leave dependent reads available. A daemon that
answered Hello with a failed Store session still serves its in-memory
Workspace registry, so its Workspaces can report retained custody.

### Tree and doctor

| | `tree` | `doctor` |
| --- | --- | --- |
| Reads | the home's records, and for a worker machine one inspect `workspaces` read per Sandbox | the same nodes, then one probe per node |
| Without `--full` | the node and its direct children; a child with children of its own carries `"more": true` | the node and its direct children, each probed |
| With `--full` | every level below | every level below, each node with its own default check |
| Long lists | the first 20 and `<kind>_count`; a narrower `tree` call shows the rest | none cut |
| Answer | each node's key, `id`, link fields, `state` and its companions (`reason`, `blocked_by`, `fix`); an unreadable record is `state: broken, reason: failed` | [findings](findings.md) |
| Source | [`tree/build.rs`](../../../../control/crates/layerfs-inspect/src/tree/build.rs) | [`doctor/walk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/walk.rs) |

`tree` never imports `doctor/`; both walk with
[`node/`](../../../../control/crates/layerfs-inspect/src/node), so both list the same recorded nodes. A full doctor also reports a
Workspace found in its daemon's live registry whose record is missing.
`home get --with tree` is `tree` of the home.

### The walk

| Step | Detail | Source |
| --- | --- | --- |
| Locate | `node::locate(id)` from the home's records; `NotFound` when absent | [`node/mod.rs`](../../../../control/crates/layerfs-inspect/src/node/mod.rs) |
| Probe | the kind's probe (`probe::of(kind)`) with a deadline `budget(kind)` from its start; it returns a `Verdict`, nothing writes into a shared collector | [`probe/request.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/request.rs) |
| Below | with `full`, each node below in dependency order; without it, the direct children only | [`walk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/walk.rs) |
| Parallel | machines are walked in parallel, at most 4; inside a machine, in order. A walk thread the OS refuses to start is not replaced: the machines no thread took are `not_checked, reason: busy`, each still a node of the walk with its progress event | same |
| Worker machine | one `doctor.sandbox` request per Sandbox probes the Sandbox, its daemons and Workspaces inside the worker, with a deadline, and answers node verdicts in the same form. Its daemons are the Stores the home records for the Sandbox (sent as `stores`: a worker's own record names no daemon) and those whose `daemon/<store>/` folder the worker holds; one the worker has no folder of is `daemon.ended`, so no daemon of the home's tree is missing from the answer (which reads `lost`); timed-out nodes come back `not_checked, reason: timeout`; an answer that cannot be read leaves that Sandbox `not_checked, reason: lost`; inside the worker each daemon's subtree is probed on a thread of its own, and one the OS refuses to start leaves that daemon `not_checked, reason: busy` | [`probe/remote.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/remote.rs) |
| PostgreSQL reads | The reach and catalog reads use the probe deadline for handshake and queries. A worker reach carries its remaining budget to the worker. | [Store diagnostics](../../engine/store/diagnostics.md) |
| Workspace records on a worker | inspect kind `workspaces` `{ sandbox }`, served by a `serve.rs` arm under the inspect admission (2 permits, 6 s hard limit, 8 s caller wait): no lock, no Store opened, no daemon call. `Busy` or `Unavailable` marks the list incomplete unless the daemon's `doctor.sandbox` reply supplied the complete list | [`tree/workspaces.rs`](../../../../control/crates/layerfs-inspect/src/tree/workspaces.rs), [`serve.rs`](../../../../control/crates/layerfs-inspect/src/serve.rs) |
| Worker build | a worker that answers hello but is of another build is `worker: error, check: worker.build`, and its Sandboxes are `not_checked`, blocked by it | [`probe/worker.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/worker.rs) |
| Rollup | every node with children: the worst status below it and itself, with counts | [`verdict.rs`](../../../../control/crates/layerfs-inspect/src/doctor/verdict.rs) `Rollup` |
| Progress | `{ phase, done, total, node }` per finished node, in completion order; `phase` is the kind's list word | [`walk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/walk.rs) |
| Cancel | Ctrl-C, SIGTERM, a Node `AbortSignal` or an MCP request cancellation (`Options.cancel`): the partial tree, unfinished nodes `not_checked, reason: cancelled`; a node probed before the cancel lists nothing more and names each kind below it as `<kind>_not_listed`, one `not_checked` each in its rollup, so a cancelled doctor never answers `ok` | same |

`walk::Seam` is the fake-kind seam: tests hand `run_with` made-up nodes,
children and verdicts; `Real` is the product's.

### Budgets

| Kind | Budget | Inner caps |
| --- | --- | --- |
| sandbox, project | 2 s | — |
| home, machine, worker, daemon, workspace, store, store_reach, bucket | 5 s | provider 5 s, worker hello 5 s, daemon Hello 5 s, the Workspace list 5 s, Store connect and login 5 s, one signed bucket request 5 s |

A probe still running when its budget ends gives `not_checked, reason:
timeout` (`budget`, [`probe/request.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/request.rs)).

### Statuses and rollup

| Status | Meaning | Blocks dependents |
| --- | --- | --- |
| `ok` | reached and usable | no |
| `notice` | a normal state worth saying | no |
| `warning` | usable, and something is wrong | no |
| `error` | not usable until fixed | yes |
| `not_checked` | not probed: blocked (`blocked_by`) or tried with no verdict (`reason`: `timeout`, `busy`, `lost`, `incomplete`, `cancelled`) | yes |

Worst first: `error`, `warning`, `not_checked`, `notice`, `ok`
(`Status::WORST_FIRST`). A node with several findings answers the first in
its kind's `CHECKS` order ([checks](checks.md#check-codes)). A rollup
counts each status in a subtree, the node included, and its status is the
worst counted: an unchecked Workspace makes its Sandbox's rollup
`not_checked` (Ephemeral-AI-Lab/layerfs#747).

### The calls

| Call | Node | Options |
| --- | --- | --- |
| `home.doctor`, `home.get --with tree` | home | `--full`; `--progress` (doctor) |
| `machine.doctor`, `machine.tree` | `machine:<m>` | `--full`; `--progress` (doctor) |
| `store.doctor`, `store.tree` | `store:<s>` | `--full`, `--machine M` (doctor, a PostgreSQL Store: one `store_reach`); `--progress` (doctor) |
| `sandbox.doctor`, `sandbox.tree` | `sandbox:<s>` | `--full`; `--progress` (doctor) |
| `workspace.doctor` | `workspace:<s>:<w>` | `--progress` |
| `project.doctor` | `project:<store>/<p>` | `--progress`; a project has no children |
| `backup.doctor` | `bucket:<b>` | — |

Worker, daemon and `store_reach` nodes are reached through their parent's
`--full` (and `store doctor --machine` for one reach). The bucket write test
is `backup test-write <bucket>`. Data audits use [`store verify` and
`project verify`](../../../versioned/2.0.0/calls.md#data-verification).

## Source layout

```text
 control/crates/layerfs-inspect/src/
   serve.rs                 the inspect arm for `workspaces`
   node/
     mod.rs                 Node { id, fields, depends }, Children, locate
     kind.rs                Kind (10), Id parse and print, link fields
     children.rs            the one children enumerator
   tree/
     mod.rs
     build.rs               one level or full, `more`, the 20-entry rule
     workspaces.rs          inspect kind `workspaces`, both sides
   doctor/
     mod.rs
     walk.rs                dependency order, blocking, parallel machines,
                            deadlines, cancel; the fake-kind seam
     verdict.rs             Status, Reason, Blocked, Verdict, Rollup
     answer.rs              short and long forms, Argv, --fail-on
     remedy.rs              Remedy, Step, Safety, the proof table
     probe/
       request.rs           kind to probe and budgets
       checks.rs            CHECKS
       home/                mod, layout, records, scan, host_identity, disk
       machine/             mod, provider, install, disk
       worker.rs            hello, build, retained records
       sandbox.rs           runtime, network
       daemon.rs            channel, Hello `store_session`
       workspace.rs         listed, root, activity
       store/               run (connect, identity, format), schema,
                            mount_holders, worker (`store.diagnose`),
                            leftovers (a dead `op`, the record's leftovers)
       store_reach.rs       worker op `store.reach`
       project.rs           record, listed, manifest
       bucket.rs            over layerfs_store::backup::bucket::probe
       remote.rs            `doctor.sandbox`, both sides
```

## Invariants

| Rule | Enforced by |
| --- | --- |
| A doctor and a tree wait for no lock and start no machine. Store reach records its observation for `store get`. An absent home stays absent (`unopened`). A doctor settles no `op`, deletes no leftover and writes no `sweep.jsonl` line: `store.leftovers` reports them (stopfix J3) | [`walk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/walk.rs), [`dispatch/answer/mod.rs`](../../../../api/crates/layerfs-api/src/dispatch/answer/mod.rs), [`store/leftovers.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/store/leftovers.rs); test [`doctor_read_only.rs`](../../../../api/crates/layerfs-api/tests/store/doctor_read_only.rs) |
| One probe or one small read per node, within its budget; never a data scan (D1) | [`probe/request.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/request.rs) `budget` |
| `tree` and `doctor` list the same nodes: one enumerator (D2) | [`children.rs`](../../../../control/crates/layerfs-inspect/src/node/children.rs) |
| A node whose dependency blocks it is `not_checked` with `blocked_by`; `blocked_by` and `reason` never both | [`verdict.rs`](../../../../control/crates/layerfs-inspect/src/doctor/verdict.rs), [`walk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/walk.rs) |
| Every code a probe gives is in `CHECKS`, the one source; the docs and `calls.json` are tested against it | [`probe/request.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/checks.rs) `CHECKS`, [`check_codes.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/check_codes.rs) |
| A remedy is emitted only when a test proves it (D6) | [`remedy.rs`](../../../../control/crates/layerfs-inspect/src/doctor/remedy.rs) `Remedy::proven`, `PROOFS` |
| One attempt: a lost worker, daemon or bucket reply is `not_checked, reason: lost`; nothing is resent. A daemon probe whose socket deadline thread the OS refused to start is `not_checked, reason: lost` with nothing sent to it | [`remote.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/remote.rs), [`daemon.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/daemon.rs) |
| Evidence holds names, state words and numbers; never a secret or a URL with a password | [`verdict.rs`](../../../../control/crates/layerfs-inspect/src/doctor/verdict.rs) `Verdict.evidence` |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| A node not in the home | `NotFound`, exit 125 | [`node/mod.rs`](../../../../control/crates/layerfs-inspect/src/node/mod.rs) `locate` |
| `store doctor --machine` on a sqlite Store | `InvalidInput` | [`status/doctor.rs`](../../../../api/crates/layerfs-api/src/families/store/status/doctor.rs) |
| `project doctor --full`, `backup doctor --full` | exit 2: removed with no alias | [`project/doctor.rs`](../../../../api/crates/layerfs-api/src/families/project/doctor.rs), [`backup/doctor.rs`](../../../../api/crates/layerfs-api/src/families/backup/doctor.rs) |
| Parallel machines | 4 | [`walk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/walk.rs) |
| Workspace list page | 32 rows | [`workspace.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/workspace.rs) |
| Mount holders read | 64 rows; more is `not_checked, reason: incomplete` | [`mount_holders.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/store/mount_holders.rs) |
| Inspect `workspaces` | 2 permits, 6 s hard limit, 8 s caller wait; `Busy`/`Unavailable` gives `workspaces_not_listed: true` | [`tree/workspaces.rs`](../../../../control/crates/layerfs-inspect/src/tree/workspaces.rs) |
| `tree` list | 20 entries and `<kind>_count` | [`tree/build.rs`](../../../../control/crates/layerfs-inspect/src/tree/build.rs) |
| Low disk | under 2 GiB free: `home.disk`, `machine.disk` warnings (D10) | [`home/disk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/disk.rs), [`machine/disk.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/machine/disk.rs) |

## Demonstration

Commands are written from source and were not run while writing this page.
Give each a wall limit of at most 120 s.

| Test | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`tree.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/tree.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor tree` | any | one level and full; `more`; the 20-entry rule; `workspaces_not_listed`; an unreadable record |
| [`walk.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/walk.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor walk` | any | dependencies and `blocked_by`, rollup, order of parallel results, cancel, through the fake-kind seam |
| [`walk.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/walk.rs) `thread_limit` | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor thread_limit` | Linux, non-root (`prlimit`; `NOT_RUN` elsewhere) | the walk under a real kernel refusal of its machine threads: three machines are `not_checked, reason: busy`, none of their workers is walked, and all are `ok` once threads are admitted |
| [`answer.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/answer.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor answer` | any | short and long forms, `--fail-on` |
| `probe_*.rs` in [`tests/doctor`](../../../../control/crates/layerfs-inspect/tests/doctor) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor probe_` | any | each check code with its status, message, evidence and remedy, with fakes |
| [`check_codes.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/check_codes.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor check_codes` | any | the codes of [checks](checks.md), the JS SDK skill and `calls.json` are `CHECKS` |
| [`remedy_table.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/remedy_table.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor remedy_table` | any | every `proven_by` names a test that exists and is not `#[ignore]`d |
| [`doctor_747.rs`](../../../../control/crates/layerfs-inspect/tests/standalone/doctor_747.rs), [`doctor_748.rs`](../../../../control/crates/layerfs-inspect/tests/standalone/doctor_748.rs), [`doctor_749.rs`](../../../../control/crates/layerfs-inspect/tests/standalone/doctor_749.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor_747` (and `_748`, `_749`) | privileged Linux container | the issues' reproductions give `workspace.activity`, `store.mount_holders`, `project.manifest` |
| [`doctor_store_session.rs`](../../../../control/crates/layerfs-inspect/tests/standalone/doctor_store_session.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor_store_session` | privileged Linux container | stale SQLite history gives `daemon.store_session`; PostgreSQL stays Open after an idle connection reopens |
| [`doctor_remedy_proofs.rs`](../../../../control/crates/layerfs-inspect/tests/standalone/doctor_remedy_proofs.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor_remedy_proofs` | privileged Linux container | each remedy reaches its finding, runs its steps and sees the node `ok` |

## Pages

| Page | What it covers |
| --- | --- |
| [Checks](checks.md) | Every check code, what each probe reads, the invariant catalogue, what is not a doctor check, leftovers |
| [Findings](findings.md) | The finding contract: fields, short and long forms, `--text`, exit codes and `--fail-on`, remedies and their proof, safety |
