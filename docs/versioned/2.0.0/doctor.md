# The doctors

> **Status:** Released for LayerFS 2.0.0 (GitHub release
> [`v2.0.0`](https://github.com/Ephemeral-AI-Lab/layerfs/releases/tag/v2.0.0), source-only).

Part of the [2.0.0 manual](README.md). Sources: [the calls](calls.md#the-doctors),
the `doctor` key of `core/docs/issues/call-surface-2-0/calls.json`, and the
[check catalogue](../../architecture/control/doctor/checks.md) and
[finding contract](../../architecture/control/doctor/findings.md).

A doctor asks, for each thing it reaches, two questions: can it be reached,
and is it usable. It makes one small probe per thing, in a few seconds,
and never reads your data. It never fixes anything: it takes no lock,
removes no lease, starts no machine and writes no state you own. When a
test has proven that a command clears what it found, it prints that
command as `fix`, and you decide whether to run it.

## The doctors

| Call | Checks |
| --- | --- |
| `layerfs home doctor [--full]` | The home, then each machine, Store and bucket |
| `layerfs machine doctor <machine> [--full]` | The machine, then its worker, its Sandboxes and its reach of each PostgreSQL Store |
| `layerfs store doctor <store> [--machine M] [--full]` | The Store (connection, identity, format, mount holders, backups, and what an ended operation left, which it reports and never deletes), then each of its projects |
| `layerfs sandbox doctor <sandbox> [--full]` | The Sandbox's runtime, then each of its daemons (one per Store) |
| `layerfs workspace doctor <sandbox>:<workspace>` | One Workspace: listed by its daemon, its root answers, no uncertain outcome |
| `layerfs project doctor <project>` | The project's record, its Store's own list and its manifest |
| `layerfs backup doctor <bucket>` | One signed request to the bucket with its saved key |

Without `--full` a doctor checks its thing and what is directly on it. With
`--full` it checks every level below: a machine's Sandboxes, their daemons
and their Workspaces, for example. To see what is there without checking
it, `layerfs machine tree <machine>`, `sandbox tree <sandbox>`, `store tree
<store>` and `home get --with tree` list the same things from the home's
records.

Each thing has an `id`, such as `machine:docker`, `sandbox:dev`,
`daemon:dev/lab` (Sandbox `dev`'s daemon of Store `lab`),
`workspace:dev:agent` or `store_reach:lab@docker` (Store `lab` as machine
`docker` reaches it).

## Read the answer

On a terminal you get a readable report; in a pipe, a file or a program,
one JSON line. `--text` forces the readable form and `--json` the JSON
line; giving both is a wrong command line (exit 2, nothing runs).

When everything is fine, or only worth a notice:

```json
{"ok":true}
```

Otherwise the answer is the path down to each thing that is not, with its
`status`, the `check` that found it, a one-line `message`, and `fix` when
there is one:

```json
{"store":"shop","id":"store:shop",
 "projects":[{"project":"shop/api","id":"project:shop/api","status":"error",
   "check":"project.manifest","message":"its manifest is missing"}]}
```

| Status | Meaning |
| --- | --- |
| `ok` | Reached and usable. |
| `notice` | Worth knowing; nothing is broken. |
| `warning` | Usable, and something is off. |
| `error` | Not usable until fixed. Things that depend on it are not checked. |
| `not_checked` | Not checked: something it depends on failed (`blocked_by`), or there was no answer (`reason`: `timeout`, `busy`, `lost`, `incomplete`, `cancelled`). It is not a pass. |

A thing with several problems shows the first; run the doctor again after
fixing it to see the next. The codes are listed in the
[check catalogue](../../architecture/control/doctor/checks.md#check-codes).

Add `--detail` for the long form: every thing checked, with its own
`status`; on a thing with things below it, a `rollup` with the worst status
below it and how many of each; on a finding its `evidence` (names, state
words, numbers; never a secret) and its `remedy` or `no_fix_reason`; and at
the top `observed_at` and `took_ms`. `--progress` sends one event per
finished thing. Ctrl-C answers what was checked so far; the rest is
`not_checked` with `cancelled`.

## The fix

`fix` is one runnable shell line, given only when a test proves it clears
the finding. In the long form the `remedy` says more: its `steps` (each a
call with its arguments and its shell form), each step's `safety`, and its
`impact`, what it loses or interrupts.

| Safety | Meaning |
| --- | --- |
| `read` | Reads only. |
| `safe` | Changes nothing anyone is using. |
| `disruptive` | Interrupts something: ends an admission, stops a Sandbox or machine. |
| `destructive` | Loses data: uncommitted changes, a Store's content. |

Read `impact` before you run a `disruptive` or `destructive` fix.

A finding with no proven fix says why in `no_fix_reason`. Three to know:

- A Workspace with an uncertain outcome, or whose mount a failed request
  stopped (`workspace.activity`): no call gives up its custody yet.
- A project whose manifest is missing (`project.manifest`): no call
  restores it yet.
- A daemon whose Store session failed (`daemon.store_session`): removing
  its Sandbox would leave a mount holder on the Store, which
  `store.mount_holders` then reports.

## Exit codes

A doctor exits 0 once it has made its report, whatever it found. Exit 125
means the call was refused (for example, a name that is not a machine), and
the refusal says why; 2 is a wrong command line.

To make a script fail on a finding, add `--fail-on`: `error` exits 1 when
anything is an error, `warning` when anything is a warning or an error, and
`not_checked` also when anything could not be checked. `never` is the
default.

## Checks that are not doctors

- `layerfs backup test-write <bucket>` writes, reads and deletes one test
  object; it needs a bucket with versioning on and changes the bucket.
- Reading a Store's or a project's data for damage is `store verify` and
  `project verify`, planned (Ephemeral-AI-Lab/layerfs#897). A doctor never
  reads your data, and `project doctor --full` and `backup doctor --full`
  are gone (exit 2).
- Leftover network links and Docker volume labels are in `layerfs machine
  get <machine> --with live` (`network`, `volumes`); a SQLite Store's
  operator-audit rows in `layerfs store get <store> --with live`
  (`gc_audit`).
- What interrupted operations left on disk, LayerFS removes itself
  ([the home: layout](home.md#layout)).
