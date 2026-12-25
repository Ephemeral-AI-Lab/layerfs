# Findings

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

What a [doctor](README.md) answers: one verdict per node, the short and long
forms, `--text`, exit codes and `--fail-on`, and remedies with the rule that
only a proven one is emitted (D6). The codes a finding names are in
[checks](checks.md#check-codes).

| | |
| --- | --- |
| Source | [`doctor/verdict.rs`](../../../../control/crates/layerfs-inspect/src/doctor/verdict.rs), [`doctor/answer.rs`](../../../../control/crates/layerfs-inspect/src/doctor/answer.rs), [`doctor/remedy.rs`](../../../../control/crates/layerfs-inspect/src/doctor/remedy.rs), [`dispatch/answer/doctor.rs`](../../../../api/crates/layerfs-api/src/dispatch/answer/doctor.rs), [`layerfs-cli/src/output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) |

## The finding

A probe returns a `Verdict`. An `ok` verdict has no code, message, evidence
or fix. A finding (`notice`, `warning`, `error`) names its code, a one-line
message and its evidence; an `error` or `warning` carries a proven remedy or
`no_fix_reason`. A `not_checked` verdict has `blocked_by` or `reason`,
never both.

| Field | Present | Meaning |
| --- | --- | --- |
| `status` | every probed or blocked node | its own verdict: `ok`, `notice`, `warning`, `error`, `not_checked` |
| `rollup` | every node with children (long form) | worst status in its subtree, itself included, and counts per status |
| `check` | not `ok` | the stable code ([checks](checks.md#check-codes)); on a `not_checked` only when one check was tried |
| `message` | not `ok` | one line |
| `evidence` | not `ok` | the values the verdict rests on: names, state words, numbers; never a secret or a URL with a password |
| `blocked_by` | `not_checked` by a dependency | `{ <kind>: <name>, status }` of the dependency |
| `reason` | `not_checked` without `blocked_by` | `timeout`, `busy`, `lost`, `incomplete`, `cancelled` |
| `fix` | `error`/`warning` with a remedy (short form, `--text`) | one shell line: the steps' `argv` joined |
| `remedy` | long form | the remedy below, or `null` |
| `no_fix_reason` | `remedy` null on `error`/`warning` | why there is none |
| `observed_at`, `took_ms` | root (long form) | when, how long |

| `reason` | When |
| --- | --- |
| `timeout` | its budget or the worker request's deadline ran out |
| `busy` | an operation holds it, admission refused the read, or the OS refused the thread that would have checked it (a machine's walk, a daemon's subtree in a worker) |
| `lost` | the probe's or the worker's reply did not arrive or could not be read; in a worker, a daemon's probe thread ended by a panic; a daemon probe whose own socket deadline thread the OS refused to start, with nothing sent to it |
| `incomplete` | a bounded read stopped before the end (mount holders past 64 rows) |
| `cancelled` | Ctrl-C or an SDK abort ended the walk first |

## Short and long forms

Short form (default): `{"ok":true}` when every node is `ok` or `notice`;
otherwise the nested path to each node that is not, each with `status`,
`check`, `message` and `fix`.

Long form (`--detail`): every walked node with its own `status`, `rollup`
on each node with children, `evidence`, `remedy` or `no_fix_reason`,
`blocked_by` or `reason`, and `observed_at` and `took_ms` at the root.

```json
{ "sandbox": "dev", "id": "sandbox:dev", "status": "ok",
  "rollup": { "status": "error", "ok": 1, "error": 1 },
  "observed_at": "2026-12-03T10:15:02Z", "took_ms": 96,
  "daemons": [
    { "daemon": "dev/lab", "id": "daemon:dev/lab", "status": "error",
      "check": "daemon.store_session",
      "message": "its Store session is stale (StaleStore)",
      "evidence": { "store": "lab", "session": "stale" },
      "remedy": null,
      "no_fix_reason": "removing the Sandbox leaves its mount holder" } ] }
```

`--text` prints one line per node that is not `ok`, with its fix, then the
counts. `answer::short` and `answer::long` make the two forms; the shell
line comes from the call table in `layerfs-api` (`Argv`), above inspect.

## Exit codes and `--fail-on`

| Exit | When |
| --- | --- |
| 0 | the report was made, whatever it found (unless `--fail-on` applies) |
| 1 | `--fail-on` is not `never` and the root's rollup reaches that status |
| 2 | wrong command line (`project doctor --full`, `backup doctor --full` included) |
| 125 | refused or failed (`NotFound` for a node not in the home) |
| 130 or 143 | a second SIGINT or SIGTERM, respectively, stopped the call |

| `--fail-on` | Exits 1 when the rollup is |
| --- | --- |
| `never` (default) | never |
| `error` | `error` |
| `warning` | `warning` or `error` |
| `not_checked` | `not_checked`, `warning` or `error` |

`not_checked` ranks between `notice` and `warning`, so `--fail-on warning`
does not fail on an unchecked node and `--fail-on not_checked` does
(`FailOn::fails`, [`answer.rs`](../../../../control/crates/layerfs-inspect/src/doctor/answer.rs)).

## Remedies

A remedy is a declared entry, never free text.

```text
 Remedy { id, steps: [ Step { call, args, argv, safety } ], safety, impact, proven_by }
```

| Field | Meaning |
| --- | --- |
| `id` | the remedy's key in the proof table `PROOFS` |
| `steps[].call`, `steps[].args` | the call, `<family>.<verb>` as `calls.json` names it, and its arguments keyed as the call table declares them; primary for SDKs |
| `steps[].argv` | the shell words, derived from the call table; the short form's `fix` joins them |
| `steps[].safety` | `read`, `safe`, `disruptive` or `destructive` |
| `safety` | the highest safety class of the remedy's steps |
| `impact` | what is lost or interrupted, filled from the evidence (`removes Sandbox dev and the uncommitted changes of 2 Workspaces`) |
| `proven_by` | the test that proves it, `<path>::<function>` |

- `args` are filled only from names the doctor observed. A name it cannot
  know is not filled, and the remedy is not emitted.
- **Proof rule (D6).** `Remedy::proven` returns a remedy only when `PROOFS`
  names its test; the probe otherwise answers `no_fix_reason`. A proof test
  reaches the finding, runs the steps and sees the node `ok`; the
  remedy-table test fails when a named test is absent or `#[ignore]`d, and
  the proofs run in the doctor's standalone lane.
- The doctor never runs a remedy.

### Safety

| Safety | Meaning |
| --- | --- |
| `read` | reads only |
| `safe` | changes nothing anyone is using |
| `disruptive` | interrupts something: ends an admission, stops a Sandbox or machine |
| `destructive` | loses data: uncommitted changes, a Store's content |

### Known findings with no proven remedy

| Finding | `no_fix_reason` because |
| --- | --- |
| `workspace.activity`: an uncertain outcome, a mount that a failed request stopped, or retained custody (Ephemeral-AI-Lab/layerfs#747) | no call gives up custody |
| `project.manifest`: a missing manifest in the home's record (Ephemeral-AI-Lab/layerfs#749) | no call restores it |
| `project.manifest`: a missing or incomplete entry on the machine a sqlite Store is on (a Store moved there before `store move` wrote the entries) | no proof test yet; the reason names `layerfs store move <store> <machine>` to the machine the Store is already on, which rebuilds the entries from the Store file there (a Workspace mount of the project there writes its entry too) |
| `daemon.store_session` | `sandbox remove` of that Sandbox leaves its mount holder, which the `store.mount_holders` remedy then settles |
| `daemon.login`: the daemon may still dial its Store's earlier address or login (Ephemeral-AI-Lab/layerfs#1277) | the next mount of that Store in the Sandbox settles it: a daemon that dials the present address and login (one changed back, say) is kept, any other is replaced once it holds no Workspace; the doctor neither ends one nor closes a Workspace |
| `store.mount_holders`: a holder on a shared Store that only this home's records say ended (Ephemeral-AI-Lab/layerfs#1297) | another copy of the home may still run its Sandbox, so nothing proves it dead; the message names the operator's `store repair-mount-holders … settle`, then `release`, without `--expect-dead` |
| `store.leftovers`: a dead owner's `op` or a leftover of an ended operation | no proof test yet; the reason names `layerfs store compact <store>`, which settles the operation and deletes every leftover (the doctor does neither) |

The `store.mount_holders` remedy runs `store repair-mount-holders
<store>/<project> <branch> settle --op <op> --expect-dead`, then `release`
with the same option. Each step uses the current admission evidence and
refuses `Conflict` if the holder can no longer be proved dead. Its safety
is `disruptive` because it ends the admission. `PROOFS` names the privileged
test that runs the remedy and exercises loss of evidence between steps.

The `daemon.answer.reclaim_workspaces` remedy applies to a local daemon on
`ConnectionRefused` whose recorded process is confirmed dead
(`dead_daemon::daemon_dead`) and whose Sandbox records one or more named
Workspaces for that Store. It emits one `workspace.unmount` step per
recorded Workspace with `discard: true` and `force: true` (`destructive`,
stating that uncommitted changes were lost when the daemon stopped). It is
not emitted inside worker `doctor.sandbox` responses or when process death
is unconfirmed. `PROOFS` names `daemon_answer_reclaim_workspaces`.

## Invariants

| Rule | Enforced by |
| --- | --- |
| A finding has a code of `CHECKS`, a message and evidence; an `ok` has none | [`verdict.rs`](../../../../control/crates/layerfs-inspect/src/doctor/verdict.rs) `Verdict::ok`, `found` |
| An `error` or `warning` carries a remedy or `no_fix_reason` | `Verdict::remedy` |
| No unproven remedy is emitted | [`remedy.rs`](../../../../control/crates/layerfs-inspect/src/doctor/remedy.rs) `Remedy::proven` |
| `blocked_by` and `reason` never both | `Verdict::blocked`, `Verdict::unchecked` |
| `{"ok":true}` only when every node is `ok` or `notice` | [`answer.rs`](../../../../control/crates/layerfs-inspect/src/doctor/answer.rs) `short` |

## Related

- [Doctor](README.md): the node model, the walk and statuses
- [Checks](checks.md): every code and the invariant catalogue
- [Stores and projects](../stores-and-projects/README.md): mount holders and `store repair-mount-holders`
- [Errors and events](../../api/calls/errors-and-events.md): refusals and progress events
