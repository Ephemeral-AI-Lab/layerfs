# Front ends

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

On native Windows, the experimental CLI uses the
[controller calls](../sdk/windows-nfs.md#separate-cli-processes).
Separate calls can open a local controller using their Workspace id.
Before local mount the standalone CLI [isolates its standard streams](../../engine/bridge/README.md#windows-attachment-records)
from the service and its private exit owner. Failure to isolate them
refuses the launch. The Windows executable alone enables that internal
role. It retains one waiting `layerfs.exe` per standalone mount, with no
console, timers, Store session or client work while waiting. The owner
starts its sibling service and observes the original process handle.
[Loss handling](../sdk/windows-nfs.md#if-the-foreground-daemon-dies) can
release an abandoned registration even if no more commands run.
If that owner is lost too, a later local mount on the same Branch or an
unavailable local unmount can hand off a [late unmount](../../engine/kernel-routes/nfs.md#after-loss-of-a-windows-unc-daemon)
after a proven release. Only the unmount that released its own lost
registration and obtained a grant isolates its streams before launch.
A short-lived process receives the sealed grant on a private pipe.
The hidden process roles add no public call or command-line credentials.
The alternative `--controller-stdin` and the live local Commit option
`--flush-files-stdin` each consume the only private stdin. Inline and
file forms are refused. Keep the detailed UNC mount answer private.
The six [Windows call families](../../../../api/crates/layerfs-api/src/families/windows/mod.rs)
run in the caller. None starts a Unix host worker or handles a cooperative
stop token. Empty-directory Init checks its own deadline. The Unix
catalog keeps its per-call route and cancellation rules.

The [CLI parser](../../../../api/crates/layerfs-cli/src/parse.rs) counts a
text option and its file form as the same argument. For `workspace commit`,
choose one of `-m`, `--message` and `--message-from`. A duplicate is
refused before reading the controller pipe. An optional positional text
argument supplied from a file cannot also be supplied positionally.
Repeatable options keep their declared behavior. Options with dedicated
stdin flags have no file form.

The `layerfs` command, the Node binding and the MCP server: each turns its own input into one call of the table, makes it once, and shows the answer, refusal and events in its own form.

| | |
| --- | --- |
| Layer | [API](../README.md) |
| Crates | `layerfs-cli`, `layerfs-node`, `layerfs-shell` and packages `@layerfs/cli`, `@layerfs/node`, `@layerfs/mcp` |
| Source | [`api/crates/layerfs-shell/src`](../../../../api/crates/layerfs-shell/src), [`api/crates/layerfs-cli/src`](../../../../api/crates/layerfs-cli/src), [`api/cli`](../../../../api/cli), [`api/scripts`](../../../../api/scripts); bindings and MCP on their pages |
| Uses | [Calls](../calls/README.md) |
| Used by | shells, programs, MCP clients |
| Flows | [A call, end to end](../../flows/call.md) |

## Picture

```text
  shell words           JS function call
       |                      |
  layerfs-cli          api/node index.js
  parse.rs, run.rs     bind(): split args
       |               layerfs-node (napi)
       | SdkValue             | JSON text
       v                      v
  call_cli_with_stop   call_json_cancellable   (layerfs-api)
       |                      |
  text or --json       value | LayerFSError
  --progress           on_progress function
  --detail --with

  MCP server (api/mcp) ---> Node binding, one tool per call
```

Every front end builds its functions or sub-commands from the same table
([`layerfs_api::families`](../../../../api/crates/layerfs-api/src/lib.rs), or
its JSON form `table_json`) and makes exactly one library call per function
call. Functions given as options stay in the front end, which feeds them the
call's events.

## What it does

| Front end | Turns its input into | Library entry | Answer | Source |
| --- | --- | --- | --- | --- |
| `layerfs` command | positionals in table order, then `--options`; content and JSON positionals from stdin or `--from` | `call_cli_with_stop` | readable text or `--json` on stdout. Refusals go to stderr with exit 125 or 130 for `Stopped`. See [stop requests](../calls/errors-and-events.md#stop-requests) for a second signal | [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs), [`parse.rs`](../../../../api/crates/layerfs-cli/src/parse.rs) |
| Node | positionals, then an options object | `call_json_cancellable` | a promise that resolves with the answer or rejects with `LayerFSError` | [bindings](bindings.md#layerfs-node) |
| MCP | one tool per call in a launch profile | the Node binding | a JSON text block, or `isError` | [MCP](mcp.md) |

Entries outside the table: `close` in Node
(`layerfs_api::close()`: close this process's idle Stores and drop their
leases, then end its idle Sandbox daemon sessions inside 250 ms; the CLI
calls it after every call); in the CLI only, `worker`, `help` and
`--version`. The seven doctors are table calls of their families
([Doctors](../../control/doctor/README.md)); the 1.x `doctor` entry outside
the table, in every front end, was removed with no alias.

### Windows Shell view

```text
  Independent host                    Interactive desktop
  layerfs-shell.exe                   layerfs-explorer.exe
  DefView or component view           request a folder in File Explorer
             |                              |
             +------------------------------+
             |     one selected item and a proposed name
             |
             v
  LayerFSView.dll  one confirmed edit
             |     IFileOperation -> ITransferSource -> SetNameOf
             |
             |  one named pipe for this logon
             v
  layerfs-shell.exe broker    <-->   Directory in the controller
                                            |
                                            v
                            existing Windows sibling rename call
```

| Stage | Behaviour | Source |
| --- | --- | --- |
| Open | The controller supplies a quiescent list of direct children or one Windows directory enumeration. The Rust owner creates a fresh private marker and starts the two foreground processes. Only the controller holds attachment authority. | [directory.rs](../../../../api/crates/layerfs-shell/src/directory.rs), [process.rs](../../../../api/crates/layerfs-shell/src/process.rs) |
| Activate | The companion manifest selects its adjacent folder DLL. The host creates an Explorer Browser site, verifies the folder and asks it for its own Shell view. Opening a filesystem path in Explorer is a separate operation that can bind to the ordinary filesystem folder. | [component.xml](../../../../api/crates/layerfs-shell/component.xml), [host.h](../../../../api/crates/layerfs-shell/src/native/host.h) |
| Windows view | The controller can request [DefView](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shcreateshellfolderview). The host waits for [initial enumeration](https://learn.microsoft.com/en-us/windows/win32/shell/sfvm-backgroundenumdone) of the empty marker before inserting any rows. A missing signal fails opening. The host checks that no row is initially selected. Windows supplies the label editor. | [host.h](../../../../api/crates/layerfs-shell/src/native/host.h), [folder.cpp](../../../../api/crates/layerfs-shell/src/native/folder.cpp) |
| Windows callback | The folder receives the proposed name in `SetNameOf`. It checks the exact view parent, UI thread and focused selection. The transfer consumes the selected child identifier once. The inner callback has no window. Verify the replacement identifier in the updated view before allowing another edit. | [defview.h](../../../../api/crates/layerfs-shell/src/native/defview.h), [test](../../../../api/crates/layerfs-shell/tests/default_view.h) |
| Component view | The standard Windows list control owns the editor. `LVN_BEGINLABELEDITW` checks the selected item and rename permission. `LVN_ENDLABELEDITW` supplies a name or cancels the edit. Only a confirmed rename returns acceptance to the control. | [view.h](../../../../api/crates/layerfs-shell/src/native/view.h) |
| Confirm | The Shell transfer callback consumes one armed request. Success needs the exact replacement identifier and parent, a successful completion and no cancellation. The view updates the row only after confirmation. | [operation.h](../../../../api/crates/layerfs-shell/src/native/operation.h), [medium.h](../../../../api/crates/layerfs-shell/src/native/medium.h), [folder.cpp](../../../../api/crates/layerfs-shell/src/native/folder.cpp) |
| Close | The owner can withdraw the view. Closing releases this client of the controller. Draining the NFS export, checking delivery, Commit and unmount remain independent steps. | [directory.rs](../../../../api/crates/layerfs-shell/src/directory.rs), [Windows UNC controller](../sdk/windows-nfs.md#one-write-and-commit) |

See [building and using the view](../../../../api/crates/layerfs-shell/README.md).
The selected mode stays fixed for the lifetime of the foreground view.
The host installs no class and leaves the Windows filesystem rename path
unchanged.

#### Desktop File Explorer

The [optional opener](../../../../api/crates/layerfs-shell/src/native/explorer.cpp)
has no private class mapping. It checks the [registration and folder
identity](../../../../api/crates/layerfs-shell/src/native/explorer.h) for the
same user and the effective class. The [local marker](../../../../api/crates/layerfs-shell/src/native/marker.h)
must be empty and bind to that class, its exact item identifier and the
adjacent folder DLL. Windows receives one [open request by item
identifier](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/ns-shellapi-shellexecuteinfow).
Opening a plain filesystem folder cannot satisfy that contract.

The [desktop broker](../../../../api/crates/layerfs-shell/src/native/server.cpp)
checks the client against the [desktop Shell](../../../../api/crates/layerfs-shell/src/native/desktop.h)
in the caller's interactive session before sending names, on activation
and for each request. The [component](../../../../api/crates/layerfs-shell/src/native/client.h)
checks the Explorer image and its containing File Explorer window. The
first [view activation](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ishellview-uiactivate)
confirms the connection. The broker waits up to six seconds after sending
the snapshot. Before reading entries or creating a marker the owner
checks for a suitable desktop and an existing registration. It allows
eight seconds each for that check and the open request and up to ten
more to observe activation. Both must succeed before a callback.

Window destruction ends the lease even when the host retains a
folder reference. A close during edit confirmation is unconfirmed.
Withdrawal never closes a user's Explorer process or tab. A separate
folder process and a noninteractive session are unsupported. The
[component checks](../../../../api/crates/layerfs-shell/tests/check_windows.py)
cover explicit activation, label notifications, folder callbacks, retained
references, a nested close and private host refusal. Desktop acceptance
requires an interactive run.

#### Direct UNC root

A trusted controller can give the [existing opener](../../../../api/crates/layerfs-shell/src/native/explorer.cpp)
the exact root of its live Windows UNC attachment through a private pipe.
The [root check](../../../../api/crates/layerfs-shell/src/native/unc.h)
matches the two spellings in [the offer](../../../../engine/crates/layerfs-protocol/src/daemon/windows_nfs.rs).
It checks syntax only. The controller owns the receipt and must verify the
binding and allow this desktop to see the path. The opener checks the
ordinary desktop session before accessing the root.

The NFS redirector may accept a path while the Shell returns `0x80070057`
when parsing that text. The opener reads the directory attributes and supplies
[filesystem bind data](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-ifilesystembinddata)
on the first parse. It rejects reparse points, compares the resulting
absolute item identifier to the exact path, then binds that identifier
without the context. Only the system filesystem folder reporting the same
path can reach the open request. The desktop must still match.

This path uses ordinary Windows I/O and no marker or broker. The registered
marker workflow above keeps its existing activation and edit checks.
A successful Shell request proves neither desktop navigation nor client
closure. The [caller instructions](../../../../api/crates/layerfs-shell/README.md#open-the-unc-root-in-file-explorer)
cover visibility, ownership and release.

### The layerfs command

```text
layerfs <family> <call> <positionals...> [--options] [switches]
  none | help | -h | --help  -> help::print                 (exit 0 or 2)
  --version [--json]         -> version / capabilities      (no home)
  help --json                -> {calls, commands, switches} (no home)
  worker                     -> worker::main                (outside table)
  <family> <call>            -> find -> parse -> Scope::parse
                                -> call_cli_with_stop once
                                -> layerfs_api::close()
                                -> print result or refusal
```

Every word must be UTF-8 ([`main.rs`](../../../../api/crates/layerfs-cli/src/main.rs));
one that is not is exit 2 before anything runs.
[`parse.rs`](../../../../api/crates/layerfs-cli/src/parse.rs) reads one call's
words against its entry:

| Word | Becomes |
| --- | --- |
| a word not starting with `-` (or `-` itself) | the next positional, in table order; the count must lie between the required and the total, else exit 2 |
| `--` | every later word is positional, except in file calls where it quotes the next word and options can follow |
| `--<name> <value>`, `--<name>=<value>` | option `<name>` with `-` read as `_`, parsed by its kind (`Int`, `Json`, `Size` such as `8G`, else text); a `Bool` takes its value only after `=` |
| `--<bool-option>` alone, `--<bool-option>=<value>` | `true` alone; with `=`, `true` or `false` (`--force=false` gives false). `--force false` is `--force` followed by the positional `false` |
| `--<text-argument>-from <file>` | that optional `Text` option read from the file |
| `-m <text>` | the `message` option (nine calls); exit 2 when the call has none |
| `--detail` | the long form (every call) |
| `--with <a,b>` | the named sections (the ten calls that list some); a name the call does not list is exit 2 |
| a secret option | read from stdin with its own flag only: `store connect --password-stdin`, `backup connect --key-stdin` |
| content or JSON positional (`file.write`, `file.apply`) | read from stdin, or `--from <file>`; text when UTF-8, else bytes (JSON must be UTF-8); not counted on the line |
| any other `--x` | exit 2, listing the call's options |

Values are only shaped here; the library checks them again
([`arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs)). An
unknown call suggests the closest one in its family
([`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs)).

| Switch | Calls | Effect |
| --- | --- | --- |
| default text | all | numbered reads, grep records, aligned tables or `key  value` lines; an answer with `next_cursor`, `next_line` or `next_byte_offset` (a `sandbox files` or `machine files` window) adds, on stderr, `more: <command line>` that reads the next page or window ([`view.rs`](../../../../api/crates/layerfs-cli/src/view.rs) `show`). `--text` is accepted for compatibility ([`output.rs`](../../../../api/crates/layerfs-cli/src/output.rs)) |
| `--json` | all | explicitly requests one line of JSON regardless of stdout |
| `--progress` | calls declaring [`on_progress`](../calls/errors-and-events.md#progress-events) | a status line on a terminal stderr (`phase: send  120 MiB/512 MiB  23%  (40 MiB/s, ~10s left)`: the share done and, once the phase has run 1 s, the time left, for a byte phase with a known total; the rate is the phase's own, measured from its first event, so each phase of `store.move` or `backup.create` starts it again), else one JSON line per event on stderr, unchanged; `LAYERFS_PROGRESS_JSON` forces JSON lines |
| `--scope <folder>`, `--scope-project`, `--scope-branch` | all | a folder scope; `--scope` needs `--scope-project`; a bad scope is a refusal (125), the flags alone are exit 2 |

`layerfs help [<family> [<call>]]` and `layerfs <family> <call> -h` print
usage lines built from the entry ([`help.rs`](../../../../api/crates/layerfs-cli/src/help.rs)):
`<name>` required, `[name]` optional (as the rows write it), `[--name <name>]` per option (`[--name]`
for a `Bool`, `[--progress]` for `on_progress`). The banner
([`style.rs`](../../../../api/crates/layerfs-cli/src/style.rs)) prints only
when stdout is a terminal; `NO_COLOR` turns colour off. `--version --json`
gives `{ version, commit, dirty, features }` (`features`: `postgresql`, always
on because the engine is built into every artifact; the Cargo features
`machine` and `tls` when built in; and `sandbox-runtime` when namespaces
Sandboxes run on the bundle's runtime layer, R5) and `help --json` gives
`{ calls, commands, switches }` with `calls` exactly `table_json`
([`discovery.rs`](../../../../api/crates/layerfs-cli/src/discovery.rs)).

`layerfs worker` serves a machine's worker
([`worker.rs`](../../../../api/crates/layerfs-cli/src/worker.rs)): it reads
`LAYERFS_WORKER_LISTEN`, `LAYERFS_WORKER_SECRET` (a file holding the secret)
and, for tests, `LAYERFS_WORKER_ROOT` (default `/layerfs/data`); a missing
setting exits 125. The protocol is in
[workers and reach](../../control/machines/workers-and-reach.md).

Each table call appends one call-log line with `client: "cli"`;
`LAYERFS_LOGS_TAG` sets its tag and `LAYERFS_LOGS=0` turns the log off
([`call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs)).
A wrong command line, `help`, `--version`, `worker` and the
nine `quiet` calls write none.

## Invariants

| Rule | Enforced by |
| --- | --- |
| The Shell transport accepts a single local client. Both components check medium integrity and effective non-administrator status. The per-logon pipe rejects remote and different-session clients. Its messages carry sequence numbers and leaves, with no Workspace token or UNC root. | [channel.h](../../../../api/crates/layerfs-shell/src/native/channel.h), [server.cpp](../../../../api/crates/layerfs-shell/src/native/server.cpp) |
| A different view or a reused name cannot select an old item. A rename consumes one callback and never falls back to copy or delete. | [folder.cpp](../../../../api/crates/layerfs-shell/src/native/folder.cpp), [operation.h](../../../../api/crates/layerfs-shell/src/native/operation.h) |
| Front ends add no behaviour beyond argument and output shape: each function is built from the table and calls the library once | [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs), [`index.js`](../../../../api/node/src/index.js) `bind`; the [coverage matrix](../calls/coverage.md) |
| No call, argument or result name is written in a front end | [api guide](../../../../api/AGENTS.md); generated types and stubs |
| Nothing is retried in a front end | [`run/call_json.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call_json.rs), [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs) |
| A wrong call is refused the same way everywhere: the checks are the library's | [`guard/arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs); compared by `shell.mjs` and `test_calls.py` |
| Functions (`on_progress`) never cross into the library | [`guard/arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs) |
| LayerFS reads `LAYERFS_*` settings only and names no plugin | [`call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) `home`, [`worker.rs`](../../../../api/crates/layerfs-cli/src/worker.rs) |
| The CLI closes the Stores a call opened before it exits, so a sqlite Store leaves no write-ahead log | `layerfs_api::close()` in [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs), which runs `close_idle(Duration::ZERO)` ([`lib.rs`](../../../../api/crates/layerfs-api/src/lib.rs)) |
| A one-shot process ends its idle Sandbox daemon sessions before it exits, so its exit is not a dropped connection in the daemon's log (layerfs-project#181). Best effort inside 250 ms in all (`SESSION_END`), sent once, after the call's result is ready; a lent or failed connection, or a daemon that does not answer in time, is dropped as before. The daemon's side is in [the daemon channel](../../control/sandboxes/daemon-channel-and-exec.md) | `end_idle_sessions` in [`registry.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/registry.rs), `Controls::end_idle` in [`channel/pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Shell directory | One snapshot of direct children in memory. Local marker under 260 UTF-16 code units. ASCII leaves up to 255 bytes. Reject device names, client bookkeeping names, duplicates and case collisions. No move, overwrite or automatic refresh. | [shared.h](../../../../api/crates/layerfs-shell/src/native/shared.h), [directory.rs](../../../../api/crates/layerfs-shell/src/directory.rs) |
| Shell wait | Five seconds for the initial view snapshot and six seconds for a rename exchange. An occupied target permits another user edit. An uncertain answer freezes editing. Inspect the live directory without replay. | [client.h](../../../../api/crates/layerfs-shell/src/native/client.h), [view.h](../../../../api/crates/layerfs-shell/src/native/view.h) |
| Ordinary Windows paths | Ordinary renames use the writable UNC path directly. A working filesystem call alone does not qualify the Explorer view. | [Windows UNC controller](../sdk/windows-nfs.md#renaming-through-windows) |
| CLI exit codes | 0 result (`workspace exec`: the command's code); 1 when a doctor reaches its `--fail-on` threshold or `backup test-write` answered `ok: false`; 2 wrong command line (`layerfs: <message>` on stderr), nothing called; 125 refusal (stderr, JSON with `--json`, including `detail` with `--detail`); 130 stopped (a `Stopped` refusal after a [stop request](../calls/errors-and-events.md#stop-requests)); 3 outcome unknown: a second `SIGINT`/`SIGTERM` before the answer is written in full (the call running, `layerfs_api::close`, or the answer's write blocked or partial) exits at once with 3, never 130; once the answer is written (marked right after its last write returns) a second signal changes neither the code nor the output (owner decision I2). A signal wait that fails is not retried: `layerfs: waiting for SIGINT and SIGTERM failed (…)` goes to stderr first, then both signals are unblocked (so one already pending cannot end the process unreported), and either then ends the process at once with 3, outcome unknown, until the answer is written, and changes nothing after (a handler, not the signal's default action, which a shell shows as 130 for `SIGINT`; layerfs-project#373 review 7) | [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs) `USAGE`, `REFUSED`, `STOPPED`, `UNKNOWN`, [`signals.rs`](../../../../api/crates/layerfs-cli/src/signals.rs), [`output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) |
| stdout cannot be written after the call | 125; the call was made and its effects stay; nothing is repeated | [`output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) |
| stderr cannot be written | the line is lost; the exit stays the outcome's | [`output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) `diagnostic` |
| `workspace exec`: a command exiting 2 or 125 | same exit as a usage error or refusal; stderr tells them apart | [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs) |
| Cargo features | Node: `machine` always, `tls` opt-in; CLI: `machine` by default; without `tls` an `https://` remote is `Unsupported`. PostgreSQL is always built | the two crates' `Cargo.toml` |
| Durable Stores | `NOT_RUN — disabled by owner until explicit reauthorization`; a sqlite Store runs WAL with `synchronous=NORMAL` (record label `normal`) | [store family](../sdk/store.md) |

## Packaging and release

| Artifact | Built by | Contents | Platform |
| --- | --- | --- | --- |
| `@layerfs/cli` 2.0.0-rc.1 ([`api/cli`](../../../../api/cli/package.json)) | `cargo +1.85.1 build --release --locked -p layerfs-cli`, copy to `api/cli/bin/layerfs`, `npm pack` (`prepack` refuses without the binary) | `bin/layerfs`, `LICENSE`, `README.md`, `package.json` | `os` linux, `cpu` x64, `libc` glibc; Node 22 or later |
| CLI tarball | [`cli-dist.mjs`](../../../../api/scripts/cli-dist.mjs) `<output-dir>`: release build with paths remapped, then `layerfs-<version>-x86_64-unknown-linux-gnu.tar.gz` and `SHA256SUMS` | `layerfs`, `LICENSE`, `README.md` | runs on linux x64 only; the Cargo target must stay in the worktree |
| `@layerfs/node` 2.0.0-rc.1 ([`api/node`](../../../../api/node/package.json)) | [`native-addon.mjs`](../../../../api/scripts/native-addon.mjs) (release by default), `npm pack` in `api/node` (`prepack` refuses without `layerfs.node`) | `src/` (with `index.d.ts`), `layerfs.node`, `LICENSE`, `README.md`, `package.json` | linux, x64, glibc; Node 22 or later |
| `@layerfs/mcp` 2.0.0 | not packed | | private |

Both npm packages publish under the `rc` tag with public access
(`npm publish --tag rc --access public`); npm also sets `latest` on a
package's first publish. npm checks the libc family, not its version: a glibc
older than the one the binary was built against installs and then fails to
load. Publishing, logging in and rollback are the owner's steps; no token or
`.npmrc` belongs in the repository, a command line or a log. A published
version is never reused: roll back by `npm deprecate`, by moving a dist-tag,
or by `npm unpublish` within npm's policy.

## Demonstration

Build first (`--no-run`), then each under a 120 s wall limit.

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [Windows Shell owner](../../../../api/crates/layerfs-shell/tests/windows_shell.rs) | `cargo +1.85.1 test --locked -p layerfs-shell --test windows_shell` | Windows | local path admission and leaf conversion |
| [Windows Shell checks](../../../../api/crates/layerfs-shell/tests/check_windows.py) | `python -B api/crates/layerfs-shell/tests/check_windows.py --checks "$out/checks" --work "$out/probe"` | x64 Windows, [build the test hosts first](../../../../api/crates/layerfs-shell/README.md#check-the-build), restricted session 0 | label notifications, folder callbacks, cancellation, collisions, stale selection, unconfirmed replies, owner withdrawal and directory admission |
| [`exit_codes.rs`](../../../../api/crates/layerfs-cli/tests/command_line/exit_codes.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --test command_line exit_codes` | Unix | 0, 1, 2, 125 and 130 (`Stopped`) as above |
| [`answer_stages.rs`](../../../../api/crates/layerfs-cli/tests/stage_stop/answer_stages.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --features store-fault --test stage_stop answer_stages` | Linux | a second signal after the answer is written keeps its code and output; a failed signal wait is reported and a signal still ends the process (3 itself: `store_process` `upgrade_signals`) |
| [`exit_code.rs`](../../../../api/crates/layerfs-cli/tests/exec/exit_code.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --test exec exit_code` | Unix; a stand-in worker | `workspace exec` exits with the command's code in the text and JSON forms; the text form writes the command's output; `--stream` is a wrong command line |
| [`report.rs`](../../../../api/crates/layerfs-cli/tests/doctor_output/report.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --test doctor_output report` | Unix | `layerfs home doctor` prints one report and changes nothing; `home leftovers` and `home prune` exit 2 |
| [`progress.rs`](../../../../api/crates/layerfs-cli/tests/command_line/progress.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --test command_line progress` | Unix | progress lines on stderr; refusal before any event; closed stderr |
| [`discovery.rs`](../../../../api/crates/layerfs-cli/tests/help/discovery.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --test help discovery` | Unix | `--version --json`, `help --json` without a home |
| [`package.test.mjs`](../../../../api/cli/test/package.test.mjs) | `node --test api/cli/test/package.test.mjs` | any | the CLI package's licence, platform fields and file list |

## Pages

| Page | What it covers |
| --- | --- |
| [bindings](bindings.md) | `layerfs-node` with `api/node`: loading, values, events, types, tests |
| [mcp](mcp.md) | the private stdio MCP server: launch, export allowlist, profiles, schemas |
