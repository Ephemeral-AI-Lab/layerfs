# API

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The [experimental Windows CLI](../engine/kernel-routes/winfsp.md#route-and-ownership) exposes a subset through `layerfs_api::windows`. The default WinFsp route accepts `--ignore-case` and the drive-letter option `--network-volume`. Explicit `workspace recover --pending` validates and restores its uncommitted overlay. The CLI also accepts [manual checkpoints and optional timed exports](../../../engine/crates/layerfs-winfsp/cli.md#save-changed-work-automatically) on this route. The separate [SMB CLI](../../../tools/windows-smb/cli.md) requires `--backend smb` at Store creation and mount. It adds SID-based join and leave, optional per-file DACLs with `store create --file-acls`, server-side link queries, Windows-only visible-name enumeration and an owner execute-bit command. On SMB, `workspace recover --pending` reconnects only to the original live Linux Workspace. The call table below describes the released clients.

The public surface: the `layerfs-api` call table with its one dispatcher, and the front ends (the `layerfs` command, Node and a local MCP server) that expose its 92 calls in ten families with the same names and arguments (the MCP server lists 17 of them in its `work` profile and all 92 in `admin`).

| | |
| --- | --- |
| Layer | API (above [Control](../control/README.md), [Engine](../engine/README.md) and [Core](../core/README.md)) |
| Crates | `layerfs-api`, `layerfs-cli`, `layerfs-node`; JavaScript packages under `api/` |
| Source | [`api/crates`](../../../api/crates), [`api/node`](../../../api/node), [`api/cli`](../../../api/cli), [`api/mcp`](../../../api/mcp), [`api/scripts`](../../../api/scripts) |
| Uses | [Control](../control/README.md) (home, machines, Stores, Sandboxes, backups), [Store calls](../engine/store-calls/README.md) |
| Used by | programs, shells and agents |
| Flows | [A call, end to end](../flows/call.md) |

## Picture

```text
 import layerfs from "@layerfs/node"        layerfs <family> <call>
 await layerfs.<family>.<call>(             <positionals> --options
   positionals..., { options })
          |                                         |
   layerfs-node (napi)                          layerfs-cli
          |                                         |
   call_json_cancellable (text)          call_cli_with_stop (SdkValue)
          v                                         v
           layerfs-api: table -> check -> scope -> home -> run once -> log
                             |
                             v
           control crates: in process | machine's worker | Sandbox daemon
```

## The layerfs-api crate

| Part | What it holds | Source |
| --- | --- | --- |
| `families()` | the ten families in help order: `home`, `project`, `branch`, `commit`, `file`, `sandbox`, `workspace`, `machine`, `store`, `backup` | [`families/mod.rs`](../../../api/crates/layerfs-api/src/families/mod.rs) |
| `dispatch/` | the table types, argument checks, folder scope, dispatcher, argv rendering, key casing, the short and long answer forms, refusals, text form, platform policy and call context. The seven doctors share an [answer form](../../../api/crates/layerfs-api/src/dispatch/answer/doctor.rs) | [`dispatch/`](../../../api/crates/layerfs-api/src/dispatch), [Calls](calls/README.md) |
| `families/<family>/` | Each call has one `<call>.rs` file in its family or a subfolder. The family's `mod.rs` lists the calls in help order. Each `run` builds a typed request for control | [`families/`](../../../api/crates/layerfs-api/src/families), [SDK](sdk/README.md) |
| Entry points | `calls()`, `find` and `table_json` expose the table. Rust callers use `call`, `call_scoped`, `call_json` or their stop variants. The CLI uses `call_cli_with_stop` and Node uses `call_json_cancellable` | [`lib.rs`](../../../api/crates/layerfs-api/src/lib.rs), [`run/entry.rs`](../../../api/crates/layerfs-api/src/dispatch/run/entry.rs) |
| Re-exports | the control-crate paths the front ends need (`home`, `worker`, `daemon`, `ProjectApi`, `WorkspaceApi`), so front ends reach control through this crate | [`lib.rs`](../../../api/crates/layerfs-api/src/lib.rs) |
| Features | `machine` (machine calls; host builds only, not the guest worker), `tls` (`https://` remotes; on in the host's `layerfs`, `--features layerfs-cli/tls`; the guest worker is built without it and needs none, as the caller sends every bucket request); PostgreSQL Stores are always built, no feature | [`Cargo.toml`](../../../api/crates/layerfs-api/Cargo.toml) |

## Calling conventions

These hold for every call in every front end; the [SDK](sdk/README.md) pages
give each call's own arguments, answer and errors.

| Convention | Rule | Source |
| --- | --- | --- |
| Names | `family.call`, snake_case in every front end (`machine.load_image`, `project.hide_path`); the CLI writes `layerfs machine load-image` and options as `--synchronous-commit` | [`dispatch/table.rs`](../../../api/crates/layerfs-api/src/dispatch/table.rs), [`layerfs-cli/src/parse.rs`](../../../api/crates/layerfs-cli/src/parse.rs) |
| Positionals | required, in table order, from the outside in: owner, Branch, path or new name, other inputs, an optional Commit last | [`dispatch/table.rs`](../../../api/crates/layerfs-api/src/dispatch/table.rs) |
| Options | named and optional: a trailing object (JS), `--flags` (CLI); an unknown or misspelled one is `InvalidInput` before any effect | [`guard/arguments.rs`](../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs) |
| Kinds | `Name`, `Project` (`<store>/<project>`), `Text`, `Int`, `Bool`, `Json`, `Content` (text or bytes), `Size` (bytes, or `64K`, `512M`, `8G` in powers of 1024), `Function` (stays in the front end) | [Calls](calls/README.md) |
| Answers | a map with snake_case keys. The short form has the call's `always` keys and, when set, its `sometimes` keys; `--detail` (`detail: true`) answers the long form, every key with nulls. `--with <section>` (`with: [...]`) adds a named section the call lists. Bytes that are not UTF-8 are `{ base64 }` (Node `Buffer`) | [`answer/form.rs`](../../../api/crates/layerfs-api/src/dispatch/answer/form.rs), [`answer/shape.rs`](../../../api/crates/layerfs-api/src/dispatch/answer/shape.rs), [`answer/keys.rs`](../../../api/crates/layerfs-api/src/dispatch/answer/keys.rs), [`run/call_json.rs`](../../../api/crates/layerfs-api/src/dispatch/run/call_json.rs) |
| Refusals | `{ error, message, fix }` plus the fields the next call needs, `error` one of fourteen public codes; `detail` (the library's own code and structured detail) only in the long form. Node throws `LayerFSError`, the CLI prints it on stderr and exits 125 (`130` for `Stopped`, `2` for a wrong command line; `3`, the outcome unknown, when a second signal ends it before its answer is written in full) | [Errors and events](calls/errors-and-events.md) |
| Uncertainty | `Unknown`, and a refusal with `attempted: true` (a field beside `error`, also in the long form's `detail`), mean the outcome is not known; `Unresolved` blocks later calls on that entity. Read state with `get`, `list` or `status` before acting again | [Uncertain outcomes](calls/errors-and-events.md#uncertain-outcomes) |
| One attempt | a call runs once; nothing retries, refreshes or replays it | [`run/call.rs`](../../../api/crates/layerfs-api/src/dispatch/run/call.rs) |
| Paging | every list (15 calls) takes `--limit N --cursor C` and answers `{ items, next_cursor }`; pass `next_cursor` back as `cursor`, and a null `next_cursor` is the last page. `limit` is at most 1000 (default 100, 200 for a log). `file.read` and `file.blame` page by a line window (`line`, `limit`) | [`dispatch/table.rs`](../../../api/crates/layerfs-api/src/dispatch/table.rs) `CURSOR`, [`cursor.rs`](../../../control/crates/layerfs-home/src/reply/cursor.rs) |
| Events | Calls with `form.progress` in the table accept `on_progress` (`--progress` in the CLI). Events include `phase`, `done` and `total`. The answer confirms completion and carries `workspace.exec` output (#1274) | [Errors and events](calls/errors-and-events.md) |
| Home | found in the LayerFS root: the root explicitly named, else `LAYERFS_ROOT`, else `$HOME/.layerfs` (absolute); the home is `<root>/home`, or the root while it holds `layerfs.json` | [`run/call.rs`](../../../api/crates/layerfs-api/src/dispatch/run/call.rs) `home` |
| Scope | a client may be bound to one project, folder and Branch namespace: out-of-scope calls are `InvalidInput`, paths are relative to the folder and Branch names to the namespace | [`guard/scope.rs`](../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs), [folder scope](calls/README.md#folder-scope) |
| Call log | every call whose entry is not `quiet` (nine: `home.get`, `home.log`, `home.clear_log`, `home.move`, and the polled `sandbox.files`, `sandbox.log`, `machine.stats`, `machine.files`, `machine.log`) writes one line to `<home>/trace/calls.jsonl` when it ends (not with `LAYERFS_LOGS=0`) | [the call log](calls/README.md#the-call-log) |

## Invariants

| Rule | Enforced by |
| --- | --- |
| Every front end exposes exactly the table's calls and arguments | [`coverage.test.mjs`](../../../api/node/test/drift/coverage.test.mjs) over the generated [coverage matrix](calls/coverage.md) |
| A call is changed in one place, `layerfs-api/src/<family>/<call>.rs`; front-end functions and types follow the table | [`table.rs`](../../../api/crates/layerfs-api/tests/calls/table.rs), [`node-types.mjs`](../../../api/scripts/node-types.mjs) |
| Arguments are checked, scoped and platform-checked before the home is opened or anything happens | [`run/call.rs`](../../../api/crates/layerfs-api/src/dispatch/run/call.rs) |
| Dependencies point down: `core < engine < control < api`, test code included | [api guide](../../../api/AGENTS.md) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Unknown call or argument, wrong kind, out of scope | `InvalidInput`, before any effect | [`guard/arguments.rs`](../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs) |
| New work on a removed platform | `Unsupported`, before the home is opened | [`guard/platform_policy.rs`](../../../api/crates/layerfs-api/src/dispatch/guard/platform_policy.rs) |
| Where a Store call runs | the caller's process, or the Store machine's worker; no daemon serves a Store call | [Control](../control/README.md) |
| Persistence | a sqlite Store opens with WAL and `synchronous=NORMAL`, the only SQLite profile (record label `normal`); a PostgreSQL Store writes with `synchronous_commit` (default `local`). Durable execution is `NOT_RUN — disabled by owner until explicit reauthorization` | [store family](sdk/store.md) |

## Demonstration

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`table.rs`](../../../api/crates/layerfs-api/tests/calls/table.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test calls table` | any Unix host | 92 calls in ten families; one source file per call; refusals before any effect |
| [`coverage.test.mjs`](../../../api/node/test/drift/coverage.test.mjs) | `node --test api/node/test/drift/coverage.test.mjs` | macOS or Linux, with the built addon and CLI | every front end matches the table |
| [`file-history.mjs`](../../../api/node/examples/file-history.mjs) | `node api/node/examples/file-history.mjs` | macOS or Linux, with the built addon | a Store, Init, file writes and history reads |

## Topics

| Topic | What it covers |
| --- | --- |
| [Calls](calls/README.md) | the table, checks, folder scope, dispatcher and call log; [errors and events](calls/errors-and-events.md); the [coverage matrix](calls/coverage.md) |
| [SDK](sdk/README.md) | every call, one page per family, with JavaScript and CLI forms |
| [Front ends](front-ends/README.md) | the `layerfs` command and packaging; the Node [binding](front-ends/bindings.md); the [MCP server](front-ends/mcp.md) |

The [api guide](../../../api/AGENTS.md) holds the binding rules for code in
this layer; these pages explain the design.

## Windows command reference

This table covers the [experimental Windows x64 front end](../../../api/crates/layerfs-cli/src/windows.rs)
and its [Rust entry points](../../../api/crates/layerfs-api/src/lib.rs).
On Windows `layerfs_api::windows` re-exports
[`layerfs-windows`](../../../control/crates/layerfs-windows/src/lib.rs).
See [mount options](../../../engine/crates/layerfs-daemon/src/windows/options.rs)
and [SMB](../../../control/crates/layerfs-windows/src/smb/mod.rs).
Upstream has no equivalent native Windows CLI. It keeps its Unix call
table. Node and MCP continue using that table. They cannot request a
Windows mount. The new surface is subject to owner approval.

`layerfs help` or `--help` prints text. `--version` identifies the
experimental build. The Windows subset does not produce the Unix
`help --json` catalog. It refuses that request with exit 2. Pass
`--caller NAME` or set `LAYERFS_CALLER` for operations. `LAYERFS_ROOT`
selects an existing absolute local NTFS directory. Its default is
`LOCALAPPDATA`. The home is its private `LayerFS-native` child.
Success prints a JSON `result` string and exits 0. The CLI accepts
`--json` and `--detail` without changing that envelope. Errors use
a JSON `error` string on stderr, with exit 2 for usage or 125 for an
operation failure. No option selects a different SQLite profile.

| New on Windows | Default and answer | Important refusals |
| --- | --- | --- |
| `home doctor`, `machine doctor native` | Local home, WinFsp version, sibling daemon and native Store kinds | Invalid home, unavailable driver or mismatched daemon |
| `store create STORE [--machine native] [--backend winfsp]`, `store list`, `store doctor STORE` | Native SQLite, names, or a local or WSL check | Unknown machine, duplicate name, unsuitable storage |
| `store connect STORE URL [--user ROLE] [--password-stdin] [--synchronous-commit SETTING] [--dry-run]` | [Single PostgreSQL server](../../../engine/crates/layerfs-winfsp/cli.md#connect-postgresql), default `local`. Reports created or existing schema and setting. Dry run probes only | New login without role or piped password, embedded login, missing privileges, different or duplicate binding |
| `store create STORE --backend smb [--file-acls] [--distro DISTRO] [--linux-user USER] [--cli-dir DIR] [--image IMAGE]` | Ubuntu, layerfs-dev, share ACL. [Image and binary defaults](../../../tools/windows-smb/cli.md#setup) depend on the ACL mode | Missing WSL tools or Linux bundle, invalid route |
| `project init STORE/PROJECT SOURCE [--branch BRANCH]` and `branch fork STORE/PROJECT NEW [FROM]` | Init creates `work` by default and reports its root (SMB reports the Commit). Fork starts at `main` and identifies the forked Commit | Invalid input, missing base or duplicate name |
| `workspace mount STORE/PROJECT BRANCH --host --path PATH [--name NAME] [--ignore-case] [--backend winfsp]` | Exact lookup and local disk by default. Returns Workspace, path and owner. Without a name use the project and Branch for status, checkpoint, Commit and unmount | Reserved names, occupied drive or wrong backend |
| `--network-volume` and `--auto-checkpoint SECONDS` on that mount | WinFsp drive-letter network presentation and timer (1 to 4,294,967,295 seconds) are independently optional. [Status and receipt fields](../../../engine/crates/layerfs-winfsp/cli.md#save-changed-work-automatically) | SMB, zero, overflow or invalid interval |
| `--backend smb [--reader SID] [--writer SID]` on mount | Private encrypted share, optional per-role invitation. Name and case options still apply | Nonmatching Store, unavailable server or missing file ACL capability |
| `workspace join INVITE --path DRIVE` and `workspace leave INVITE --path DRIVE` | Map the assigned guest role or remove its mapping | Wrong account or invitation |
| `workspace hardlink host:NAME EXISTING NEW`, `symlink host:NAME RELATIVE_TARGET NEW` | Create another name, or a relative WinFsp symlink | SMB refuses symlinks. No WinFsp native hard-link creation |
| `workspace link-info host:NAME PATH`, `links host:NAME PATH`, `links --visible DRIVE PATH`, `chmod host:NAME u+x\|u-x PATH` | SMB server identity and count, names or owner execute bit. The visible scan only reports readable aliases | Owner commands refuse guests. The Windows redirector may undercount or omit names |
| `workspace checkpoint host:NAME` and `workspace recover host:NEW --checkpoint ID --path PATH` | WinFsp manual receipt or restored mount, timer off | Busy export, invalid identity, changed base or SMB |
| `workspace recover host:NAME [--pending] [--path PATH]` | Explicit [local recovery](../../../engine/crates/layerfs-winfsp/cli.md#recover-after-a-host-process-exits) or [SMB reconnect](../../../tools/windows-smb/cli.md#recover-a-stopped-export) | Live owner, untrusted backing, missing pending option on SMB, lost Linux state |
| `workspace status host:NAME`, `commit host:NAME [-m MESSAGE]`, `unmount host:NAME [--discard [--force]]` | Read the current state, explicitly publish, or detach. No implicit Commit | Busy state, unconfirmed result, pending edits on normal unmount or unauthorized caller |

The native CLI and sibling Windows daemon must be installed together.
Both Store kinds use one mount grammar. WinFsp status includes
`store=sqlite` or `store=postgresql` and `daemon_pid` before any timer fields. For SMB install the Linux CLI and daemon
together. The Windows owner probes the private FUSE capability before
serving file ACLs. Keep the ACL mode off with a daemon that lacks it.
Do not pass an invitation to anyone except its intended account. Treat
`--discard` and `--force` as destructive operations.
