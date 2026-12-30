# Windows Shell directory view

**Experimental, opt-in, x64 Windows.** A controller holding a writable
[Windows UNC attachment](../../../docs/architecture/api/sdk/windows-nfs.md)
can present one directory in a foreground window. Windows handles the
name editor in both views. Select a file or folder and finish editing
its label to request a same-directory rename. The controller receives
the original name and the proposed new name, including any extension.

The [desktop entry](#open-in-desktop-file-explorer) can request a LayerFS
folder in File Explorer when the same user's registered component and
desktop support it. The [ordinary writable UNC path](../../../docs/architecture/api/sdk/windows-nfs.md#renaming-through-windows)
uses the Windows filesystem handler directly. The same opener can receive
[that root](#open-the-unc-root-in-file-explorer) through its input pipe.
This package installs no class, drive, service or menu. The CLI and SDK call table
have no new command. See the [architecture](../../../docs/architecture/api/front-ends/README.md#windows-shell-view).

## Build the Windows components

Use a trusted x64 Visual Studio 2022 developer shell with a Windows SDK,
Python 3.11 or newer and the repository's Rust toolchain. Start at the
workspace root. Supply a new path under a private directory on a local
fixed drive. Keep the files in `bin` together in a trusted directory.
The C++ build uses the Windows SDK and the static MSVC runtime.
Only the independent view uses a private COM activation manifest.
There is no registration or installation step.

```powershell
$out = Join-Path $env:TEMP ("lf-view-" + [guid]::NewGuid().ToString("N"))
python -B api/crates/layerfs-shell/build_windows.py --out $out --tests
cargo +1.85.1 build --locked --release -p layerfs-shell
```

Omit `--tests` for the three runtime files alone. `layerfs-shell.exe`
hosts the owner connection and the independent views. `LayerFSView.dll`
implements the Shell folder. The desktop entry also needs
`layerfs-explorer.exe`. The controller links the Rust library. Neither
executable selects an attachment when double-clicked.

## Connect a controller

Use a non-elevated process in the same trusted, medium-integrity logon.
Choose the parent inside the original attachment, keep that parent and
mapping stable, exclude other writers and hold the original token and mount
until the call returns. The parent comes from the controller's verified
attachment. Never accept a path, mount ID or credentials from the view.

The following Windows Rust function belongs in an existing controller with
`layerfs-protocol`, `layerfs-sandbox` and `layerfs-shell` available. It
enumerates one level. The [existing native operation](../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/windows.rs)
checks the live binding and submits a single sibling rename.

```rust
use layerfs_protocol::daemon::WorkspaceToken;
use layerfs_sandbox::WorkspaceApi;
use layerfs_shell::{Decision, Directory};
use std::{fs, io, path::Path};

pub fn rename_window(
    api: &mut WorkspaceApi<'_>,
    token: WorkspaceToken,
    mount: u64,
    parent: &Path,
    binaries: &Path,
    scratch: &Path,
) -> io::Result<()> {
    let rows = fs::read_dir(parent)
        .map_err(|e| io::Error::new(e.kind(), "directory unavailable"))?;
    let view = Directory::from_listing(binaries, scratch, rows)?.with_windows_view();
    view.show(|old, new| {
        let from = parent.join(old);
        let to = parent.join(new);
        match api.rename_unc_paths(token, mount, &from, &to) {
            Ok(()) => Decision::Renamed,
            Err(e) if e.code == "Exists" => Decision::Occupied,
            Err(_) => Decision::Unconfirmed,
        }
    })
}
```

- With `with_windows_view()`, the host uses the Windows default folder
  view (DefView). It waits for the empty marker's initial enumeration
  and fills the view with the controller's snapshot once. The folder
  validates the window, selection and item identifier in `SetNameOf`.
  Without this option the component uses a standard Windows list control
  and accepts a completed label change only after confirmation. Both
  views start with nothing selected. A canceled edit sends no request.
  An unavailable view or an uncertain result never switches modes.
- `Directory::open` also accepts a complete snapshot of ordinary files and
  directories from the controller. `show_while` lets the controller withdraw
  the view, for example when it loses the daemon. Its first callback must be
  a fast local lifetime check. The rename callback still checks the binding.
- Only printable ASCII names of 1 to 255 bytes are admitted. The Windows
  NFS client encoding is unknown. A reparse point, unsupported entry,
  ambiguous spelling or incomplete enumeration stops the entire view.
  A new name must be a free sibling, distinct beyond case. No overwrite,
  copy, deletion or move to another directory is offered.
- The controller may instead run its existing
  [CLI rename](../../../docs/architecture/api/sdk/windows-nfs.md#renaming-through-windows)
  once per accepted edit. Pass the private controller object via stdin. Keep
  it, the UNC root and the marker path out of arguments and logs. Do not
  pass inheritable credentials to children. The view sees names and types.
- The marker consists of two fresh empty directories under `scratch`.
  Keep that path private and short. Its full spelling must fit in fewer
  than 260 UTF-16 units. The caller retains those directories after exit.
  Neither the companion nor the Rust owner deletes them.
- A stale or unconfirmed result requires inspection of the original
  attachment. Never resend, copy or delete as compensation. A normal close
  says only that the view and its broker closed. Verify client closure and
  delivery, drain the export and request Commit separately using the
  [controller sequence](../../../docs/architecture/api/sdk/windows-nfs.md#one-write-and-commit).

## Open the UNC root in File Explorer

Use the existing `layerfs-explorer.exe --open` only when the controller can
share the exact root with this user's desktop. The path is private. Explorer
can display it and may remember it in history. Keep the root out of process
arguments and logs. Keep credentials out of the opener's environment and
inherited handles.

In the same ordinary desktop logon, write the complete root from the live
[UNC offer](../../../docs/architecture/api/sdk/windows-nfs.md) as one UTF-8
line to the opener's stdin pipe. End the line with LF, close the pipe and
wait for the request result. This Python example assumes a verified
absolute `opener` path and a `root` held in memory.

```python
import os
import subprocess

allowed = {
    "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "USERPROFILE", "APPDATA", "LOCALAPPDATA",
    "PROGRAMDATA", "TEMP", "TMP", "PROCESSOR_ARCHITECTURE",
}
request = subprocess.run(
    [opener, "--open"],
    env={key: value for key, value in os.environ.items() if key.upper() in allowed},
    input=(root + "\n").encode("utf-8"),
    close_fds=True,
    timeout=8,
    check=True,
)
```

Use the mount's unmodified root, including the private final component.
Do not append a separator or a subdirectory. The controller must verify
ownership and keep the attachment live. A successful request (exit 0)
means Windows accepted the folder identifier. Check that the right folder
opened. On timeout or failure inspect the original mount and desktop before
taking further action. Never send an automatic second request.

This opens the ordinary filesystem folder. Windows handles edits according
to the mount's permissions. No LayerFS folder registration or drive letter
is needed. The separate `--check` switch verifies marker registration
and applies only to the registered workflow. The opener does not wait
for a tab to close. Close all clients,
verify release and follow the [Commit sequence](../../../docs/architecture/api/sdk/windows-nfs.md#one-write-and-commit)
separately. This entry does not change how the address bar parses pasted
text. It cannot run in session 0.

## Open in desktop File Explorer

The registered marker entry needs a running **interactive Windows desktop** in
the same ordinary user logon. The test host must already have the exact x64
per-user folder registration for this build. No component writes registration
or installs an Explorer command. Keep the files and the private directory
under the controller's exclusive control throughout the call. Use a short
empty scratch directory. Windows can remember the marker in folder history.

Choose this route **before** any rename. In the example above replace the
line that constructs `view` and the opening `view.show` line with

```rust
    Directory::explore_listing(binaries, scratch, rows, || true, |old, new| {
```

Use a fast local lifetime check in place of `|| true` if the controller can
lose the attachment. The rename callback still verifies the actual mount.
The command opens just the new local LayerFS folder through the Windows
Shell. Only that folder uses this view. Closing the view ends its lease.
To withdraw, return false from the lifetime check. The controller does
not own the Explorer process and never closes a user's tab. A stale
window can remain until dismissed.

| Check | Required result |
| --- | --- |
| Registration | The current user and effective class registrations for `{18DDADF6-D342-4938-A941-D171F7915D3B}` identify the adjacent `LayerFSView.dll`, the Apartment threading model and Shell folder attributes `0xA8000000`. |
| Folder | Windows [binds the empty marker](https://learn.microsoft.com/en-us/windows/win32/shell/nse-junction) to that class with its original item identifier. An ordinary filesystem folder fails this check. |
| Desktop | The existing desktop Shell process in this session connects. Its Windows `explorer.exe` activates the component view in a File Explorer window. A separate folder process, a private host and session 0 are unsupported. |
| Completion | The owner observes activation followed by an orderly close. A rename requires its own confirmed controller reply. Keep a count of accepted changes if it matters whether an edit occurred. |

A missing desktop, mismatched registration or unsuccessful binding stops
this route. The controller never changes to a different view on failure.
If activation or shutdown is unconfirmed, preserve the local marker and
inspect the attachment. The [architecture](../../../docs/architecture/api/front-ends/README.md#windows-shell-view)
distinguishes a desktop activation from an explicit COM test.

## Check the build

Build the tests before running them. Run each selection with a wall limit
of at most 120 seconds. Keep the runtime binaries separate from
the copies and test programs in `checks`.

```powershell
cargo +1.85.1 test --locked --no-run -p layerfs-shell --tests
cargo +1.85.1 test --locked -p layerfs-shell --tests
python -B api/crates/layerfs-shell/tests/check_windows.py --checks "$out/checks" --work "$out/probe"
```

The last command requires an isolated, non-administrator Windows **session
0** test fixture. In its own windows, it opens the list control's editor,
checks cancellation and delivers a completion notification directly.
It checks the return value and reads back the item through the folder.
For DefView the test supplies the selected identifier to `SetNameOf`
and verifies the resulting row. Neither check proves a desktop gesture.

The tests check file and directory changes, invalid names, occupied
targets, stale items, wrong selections, lost answers, controller closure
and the loss of rename permission after an uncertain result. They also
open an empty directory and a 50,000-item snapshot. These checks use
neither a live mount nor a desktop Explorer process.
The [NFS controller checks](../../../docs/architecture/api/sdk/windows-nfs.md)
cover separate host and Store prerequisites.

An additional isolated check is available when the test user already
has the temporary registration for the DLL in `checks`. Use a fresh work
directory. This check verifies explicit activation of the registered class
without a private mapping. The private suite holds COM references across
window destruction and checks that a private host cannot complete the
desktop handshake.

```powershell
python -B api/crates/layerfs-shell/tests/check_windows.py --registered --checks "$out/checks" --work "$out/registered"
```

Desktop qualification requires a separate interactive run. Verify the
newly opened LayerFS directory in File Explorer, cancellation without a
callback, a collision without replacement, then one confirmed rename
each for a file and a folder. After closing, follow the controller's
normal drain and Commit sequence. Restart the daemon, reattach and read
both new names and the original bytes. A successful Shell open request,
a private view or an explicit class activation proves none of these
desktop steps on its own.
