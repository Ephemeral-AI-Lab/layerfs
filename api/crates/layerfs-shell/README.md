# Windows Shell directory view

**Experimental, opt-in, x64 Windows.** A controller holding a writable
[Windows UNC attachment](../../../docs/architecture/api/sdk/windows-nfs.md)
can present one directory in a foreground window. Select an item, press
**F2**, edit and press **Enter**. **Esc** cancels. The example below
asks Windows for its default folder view and label editor (DefView).
The controller can also keep the component's own view, which initially
selects a file's base name or the entire name of a directory.

Opening the ordinary NFS path in File Explorer still uses the Windows
filesystem handler and may report error 17. This package does not install a
class, intercept keys, assign a drive, start a service or change Explorer.
The product window hosts a LayerFS Shell view. The CLI and the SDK call table
have no new command. See the [architecture](../../../docs/architecture/api/front-ends/README.md#windows-shell-view).

## Build the pair

Use a trusted x64 Visual Studio 2022 developer shell with a Windows SDK,
Python 3.11 or newer and the repository's Rust toolchain. Start at the
workspace root. Supply a new path under a private directory on a local
fixed drive. Keep both files in `bin` together in a trusted directory.
The C++ build uses the Windows SDK, the static MSVC runtime and a private
COM activation manifest. There is no registration or installation step.

```powershell
$out = Join-Path $env:TEMP ("lf-view-" + [guid]::NewGuid().ToString("N"))
python -B api/crates/layerfs-shell/build_windows.py --out $out --tests
cargo +1.85.1 build --locked --release -p layerfs-shell
```

Omit `--tests` for the two companion files alone.
`layerfs-shell.exe` and `LayerFSView.dll` belong to the controller.
The controller links the Rust library. The executable accepts a private pipe,
so double-clicking it cannot select an attachment.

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

- With `with_windows_view()`, Windows provides F2 and the editor.
  The host waits for the empty marker's initial enumeration. It fills
  the view with the controller's snapshot once. A nonempty list starts
  with focus on the first row and nothing selected. Press **Space** to
  select the first item, then **F2** to edit. Only Enter on a focused
  editor with a single matching selection can submit. An unavailable
  view or an uncertain update ends the operation without switching
  modes. Omitting this method selects the component's own editor.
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

## Check the build

Build the tests before running them. Run each selection with a wall limit
of at most 120 seconds. Keep the default pair separate from the copies
and two test programs in `checks`.

```powershell
cargo +1.85.1 test --locked --no-run -p layerfs-shell --tests
cargo +1.85.1 test --locked -p layerfs-shell --tests
python -B api/crates/layerfs-shell/tests/check_windows.py --checks "$out/checks" --work "$out/probe"
```

The last command requires an isolated, non-administrator Windows **session
0** test fixture. Its test host accepts simulated input only inside its
own focused child windows. It checks both views, the Windows rename
command, file and folder edits, invalid input,
initial keyboard selection, an empty directory, cancellation, occupied
targets, stale items, lost answers and
controller closure and the withdrawal of rename permission after an
uncertain outcome. Each view also opens and closes a generated 50,000-item
snapshot. These are
component checks without a live mount or a desktop Explorer process.
The [NFS controller checks](../../../docs/architecture/api/sdk/windows-nfs.md)
cover separate host and Store prerequisites.
