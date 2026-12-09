# The doctors and the trees

> **Status:** Current general guide for the LayerFS 2.0 call surface. Part of
> the `layerfs-js-sdk` skill. There is no `doctor` family and no
> `layerfs.doctor()` function: each thing that can be checked has a `doctor`
> call in its own family. Written from the S1 contract
> (Ephemeral-AI-Lab/layerfs#896) and the manual's
> [doctors section](../../../../../docs/versioned/2.0.0/calls.md#the-doctors);
> outputs below are shapes, not runs.

```js
home.doctor({ full, detail, on_progress })                 // the home and its machines, Stores, buckets
machine.doctor(machine, { full, detail, on_progress })     // a machine, its worker, Sandboxes, Store reaches
store.doctor(store, { machine, full, detail, on_progress }) // a Store and its projects; machine: one more reach
sandbox.doctor(sandbox, { full, detail, on_progress })     // a Sandbox, its daemons and Workspaces
workspace.doctor(workspace, { detail })                    // one Workspace, "<sandbox>:<name>"
project.doctor(project, { detail, on_progress })           // one project (no children; no full)
backup.doctor(bucket, { detail })                          // one signed request to the bucket

machine.tree(machine, { full })                            // list, no probes
sandbox.tree(sandbox, { full })
store.tree(store, { full })
home.get({ with: ["tree"] })                               // the home's tree
backup.test_write(bucket)                                  // writes, reads and deletes one object: changes the bucket
```

A doctor asks, per node, whether it can be reached and is usable: one probe
per node in bounded time, never a data scan. It changes nothing. Without
`full` it checks the node and its direct children; with `full`, every level
below. A tree lists the same nodes without probing them. Data audits
are `store.verify(store, { on_progress, signal })` and
`project.verify(project, { on_progress, signal })`.
`project.doctor` and `backup.doctor` take no `full`.

## Nodes

Ten kinds, each node keyed by its kind word and carrying `id`
(`"<kind>:<name>"`): `home`, `machine: m`, `worker: m`, `sandbox: s`,
`daemon: "s/store"`, `workspace: "s:w"`, `store: s`,
`store_reach: "store@m"`, `project: "store/p"`, `bucket: b`. Children are
lists named by kind: `machines`, `workers`, `sandboxes`, `daemons`,
`workspaces`, `stores`, `store_reaches`, `projects`, `buckets`. A daemon
whose worker was busy shows `workspaces_not_listed: true`. In a tree, a
child with children of its own carries `more: true`, and a list longer than
20 is cut with `<kind>_count`.

## Statuses

| Status | Meaning |
| --- | --- |
| `ok` | reached and usable |
| `notice` | worth knowing; blocks nothing |
| `warning` | usable, and something is wrong |
| `error` | not usable until fixed; nodes that depend on it are `not_checked` |
| `not_checked` | not probed: `blocked_by: { <kind>: <name>, status }`, or `reason`: `timeout`, `busy`, `lost`, `incomplete`, `cancelled` |

Worst first: `error`, `warning`, `not_checked`, `notice`, `ok`. A node with
children has `rollup: { status, <status>: count, … }` in the long form,
the worst status below it and itself.

## Answers

```js
const short = await layerfs.sandbox.doctor("dev");
// {"ok":true}, or the path to each node that is not ok or notice:
// { sandbox: "dev", id: "sandbox:dev",
//   daemons: [ { daemon: "dev/lab", id: "daemon:dev/lab", status: "error",
//                check: "daemon.store_session", message: "…", fix: null } ] }

const long = await layerfs.sandbox.doctor("dev", { full: true, detail: true });
// every node: status, rollup (with children), check, message, evidence,
// remedy or no_fix_reason, blocked_by or reason; observed_at, took_ms at the root
```

Walk the long form recursively: every key in the kind-list words above is
an array of nodes.

```js
const LISTS = ["machines", "workers", "sandboxes", "daemons", "workspaces",
               "stores", "store_reaches", "projects", "buckets"];
function* nodes(n) { yield n; for (const k of LISTS) for (const c of n[k] ?? []) yield* nodes(c); }
for (const n of nodes(long)) if (n.status !== "ok") console.log(n.id, n.status, n.check ?? n.reason, n.message ?? "");
```

`on_progress` receives `{ phase, done, total, node }` per finished node
(`phase` is the kind's list word). Aborting the call gives the partial tree,
unfinished nodes `not_checked` with `reason: "cancelled"`. The shell exits 0
once the report is made, 1 with `--fail-on error|warning|not_checked` when
the rollup reaches it (CLI only), 2 for a wrong command line (`--full` on
`project doctor` or `backup doctor` included), 125 with `NotFound` when the
node is not in the home.

## Remedies

A finding's fix is a remedy, never free text, and only when a test proves
it clears the finding; otherwise `remedy` is `null` and `no_fix_reason` says
why.

```js
// remedy: { id, steps: [ { call, args, argv, safety } ], impact, proven_by }
for (const n of nodes(long)) {
  if (!n.remedy) continue;
  const safeties = n.remedy.steps.map(s => s.safety);       // read | safe | disruptive | destructive
  console.log(n.id, n.remedy.impact, safeties);
  // call it yourself after reading impact, e.g. step.call "store.repair-mount-holders"
  // with step.args; the doctor never runs it
}
```

`args` hold only names the doctor observed. `argv` is the shell form; the
short form's `fix` joins it into one line. A `destructive` step loses data
(uncommitted changes, a Store's content); `disruptive` interrupts something
(an admission, a Sandbox). Known findings with no proven remedy today:
`workspace.activity` (no call gives up custody),
`project.manifest` (no call restores it), `daemon.store_session`
(removing the Sandbox leaves its mount holder).

## Check codes

One row per code, in the order the probes run them; a node with several
findings answers the first.

| Code | Kind | Statuses | Meaning |
| --- | --- | --- | --- |
| `home.layout` | home | error | the home's folder layout is not current |
| `home.record` | home | error | a record cannot be read |
| `home.disk` | home | warning | under 2 GiB free at the home |
| `machine.provider` | machine | error, notice | the provider is silent, the VM missing or broken (error), or stopped (notice) |
| `machine.daemon` | machine | error, warning | the daemon beside this CLI cannot be located (error), is missing or cannot run, or is of another build (warning) |
| `machine.bundle` | machine | error | the sealed bundle for this version is missing |
| `machine.disk` | machine | warning | under 2 GiB free on the data disk |
| `worker.answer` | worker | error | the worker does not answer an authenticated hello |
| `worker.build` | worker | error | the worker is of another build |
| `worker.retained` | worker | notice | the worker retains write records |
| `sandbox.runtime` | sandbox | error | the runtime is not the recorded one (pid, start time, boot) |
| `sandbox.network` | sandbox | error | a namespaces Sandbox's network is not there |
| `daemon.ended` | daemon | notice | recorded nowhere or, on the host, its endpoint says it is gone (not merely slow): ended: its Workspaces are closed and it is replaced at the next mount |
| `daemon.answer` | daemon | error | the daemon does not connect, authenticate or answer Hello |
| `daemon.phase` | daemon | warning, error | installing or starting (warning), or a retained startup failure (error) |
| `daemon.store_session` | daemon | error | the daemon's Store session is quarantined, uncertain or stale |
| `workspace.listed` | workspace | error | recorded but not listed by its daemon, or listed but not recorded |
| `workspace.root` | workspace | error | the Workspace's root does not answer |
| `workspace.activity` | workspace | error | an uncertain outcome or retained custody |
| `store.connection` | store | error | the Store cannot be connected to or logged in to |
| `store.identity` | store | error | the Store's id does not match its record |
| `store.format` | store | error | the Store's format is not this build's |
| `store.mount_holders` | store | error, notice, not_checked | a holder this home owns is not live (error), another home's holders (notice), more than 64 rows (not_checked) |
| `store.backup` | store | notice | a linked bucket's backup is behind |
| `store.leftovers` | store | warning | a dead owner's operation or a leftover of an ended one waits for a maintenance call (`store compact`); the doctor deletes nothing |
| `store_reach.connection` | store_reach | error | the machine cannot reach the PostgreSQL Store |
| `project.record` | project | error | the project's record cannot be read |
| `project.listed` | project | notice | the Store lists a project the home does not record |
| `project.manifest` | project | error | the project's manifest is missing or incomplete |
| `bucket.reach` | bucket | error | the bucket does not answer a signed request |
| `bucket.credentials` | bucket | error | the bucket refuses the credentials |

Not in any doctor: data audits (`verify`, planned), the bucket write test
(`backup.test_write`), leftover network links and Docker volume labels
(`machine.get(m, { with: ["live"] })` → `network`, `volumes`), a SQLite
Store's operator-audit rows (`store.get(s, { with: ["live"] })` →
`gc_audit`). Leftovers of interrupted operations are removed by LayerFS
itself.
