# Windows native interface review

**Status**  Proposed x64 boundary for [#1217](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217).
The owner authorized a PostgreSQL prototype. The extended interface
below still needs an explicit owner decision on the draft. Record that
decision against the reviewed revision in the [engine guide](../../../../engine/AGENTS.md).
A green build or an agent review cannot grant it.

## Review the whole boundary

The [review policy](../../../policy/code-review.md#path-sets) treats
changes to the native adapter as kernel and security work. Changes to
its hot path also need performance review. Review the Windows control
code and overlay reader as part of the trust boundary even when a diff
contains only safe Rust.

Treat [the checkpoint codec](../../../../engine/crates/layerfs-overlay/src/backing/windows/checkpoint.rs)
as a retained format under `risk:format` (P0). Review version rejection,
key and ID binding, length and count checks, typed values, the final
authentication check and publication ordering. Verify the first and
last rows across batches. On any decode failure the partly loaded
overlay must never become a mount. Require the [cross-build checks](../../../../engine/crates/layerfs-winfsp/tests/format.ps1)
and a rejection test for unknown versions before changing the writer.
Changes to the accepted inputs need an explicit compatibility decision.

Both Rust libraries deny unsafe code by default. The narrow exceptions
below are the entire proposed list. The C sources, build inputs and SDK
must be read alongside them. Follow the [route](winfsp.md) across the
caller and callee. Check error paths and unwinding as well as success.

| Source under engine/crates | Invariant to check on every change |
| --- | --- |
| [layerfs-win32/src/ntfs.rs](../../../../engine/crates/layerfs-win32/src/ntfs.rs) | Check the local fixed volume, borrowed handle lifetime, initialized SDK output sizes, reparse handling, single link and equality of the held and named file IDs. Only Project Init admits supported source links. |
| [layerfs-win32/src/private.rs](../../../../engine/crates/layerfs-win32/src/private.rs) | Keep the token and aligned token storage alive while using the SID. Keep the descriptor alive while walking ACEs. Check protected ownership and grants. For DPAPI check input lifetimes, Store-specific entropy, user scope, UI suppression, length checks and exactly one LocalFree per successful output. |
| [layerfs-win32/src/writer.rs](../../../../engine/crates/layerfs-win32/src/writer.rs) | Acquire and release the identical one-byte range on the same synchronous handle. Preserve the handle on failed unlock. Check writer admission before SQLite writes. |
| [layerfs-win32/src/child.rs](../../../../engine/crates/layerfs-win32/src/child.rs) | Use only the sibling daemon for WinFsp and the current executable for SMB. Check quoted arguments and the explicit list of inherited child handles. Parent pipe ends must be non-inheritable. Check handle ownership on every return, including failed attribute-list setup and process creation. |
| [layerfs-winfsp/src/native.rs](../../../../engine/crates/layerfs-winfsp/src/native.rs) | Check all raw accesses under `deny(unsafe_op_in_unsafe_fn)`, the boxed kernel lifetime, aligned buffers, returned counts, panic fence and drop order. |
| [layerfs-winfsp/src/native.c](../../../../engine/crates/layerfs-winfsp/src/native.c) | Check DLL resolution, each callback and operation number, context linkage, name termination, size arithmetic, lock release and the dispatcher join on teardown. |
| [layerfs-winfsp/src/security.h](../../../../engine/crates/layerfs-winfsp/src/security.h) | Trace descriptor origin and length, access checks on the actual caller, inheritance, protected children, refused ACEs, ACL round trips and all frees. |

## ABI and ownership checks

1. Build with x64 MSVC, the installed [WinFsp SDK](../../../../engine/crates/layerfs-winfsp/build.rs)
   and a matching driver. Review SDK changes before changing the target.
   The C and Rust compile-time checks pin every field offset, size and
   alignment of `Node` (56 bytes) and `Call` (120 bytes). Review meaning
   and signedness separately. SDK structures stay on the C side.
2. Reconcile every operation in `dispatch` with each C caller. Data and
   SDDL lengths are bytes. Reparse target lengths are UTF-16 units.
   Normalized name capacity is bytes. Require non-null pointers before
   dereferencing, checked size before copying and no escaping SDK borrow.
   Review both zero-length and too-small buffers. A panic must never
   unwind through C. A failed unreportable cleanup fences the mount.
   For Overwrite (22), check the attribute mask and replacement Boolean,
   the writable handle check, and one publication for truncation and
   metadata. Compare both dispositions and a refusal with NTFS using
   [the native test](../../../../engine/crates/layerfs-winfsp/tests/attributes.ps1).
3. Inspect failed startup, partial registration, Cleanup versus Close,
   cancellation, mapped writers, forced detach and shutdown. Do not call
   back into the volume while holding its operation guard. The host joins
   the dispatcher before releasing callback state. Tests must distinguish
   an uncertain reply from a known failure. For writes spanning multiple
   windows verify [byte counts on partial completion](../../../../control/crates/layerfs-windows/tests/winfsp_capacity.rs)
   at the Win32 handle, including append and a first-window failure.
   Withhold a receipt after a real publication. Require I/O failure and
   a fenced mount. Only an explicit refusal may end a confirmed prefix
   as a successful short write.
4. Check the native Store, overlay and recovery artifact as separate
   objects. Review single-link identity, lease exclusion, user-only
   access, authority binding and stale-base refusal. A caller-provided
   checkpoint ID can never select a filesystem path. Recovered contents
   must stay unpublished until an explicit Commit. Review the
   [timer](../../../../engine/crates/layerfs-daemon/src/windows/automatic.rs)
   against the manual guard. Require an exact version across process
   handoff, a distinct staging file, one slot per mount, no resubmission
   after failure and no timer on recovery. Check a concurrent importer
   denying delete sharing, stale identities, an interrupted replacement,
   a changed Branch base and the unchanged manual format. The timer must
   never turn a busy or fenced observation into a checkpoint receipt.
   Review the [write-through move](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw)
   in `ntfs.rs`. Check sibling names, terminated UTF-16, no copy or
   delayed move, no overwrite on first installation, and final identity
   plus flush before acknowledgement. Exercise a power cut immediately
   after a receipt as well as one during replacement. Preserve uncertainty
   if confirmation fails. Neither a successful API call nor a virtual
   reset proves physical storage durability.
5. Run the [scanner](../../../../tools/check_product_boundary.py) and its
   [Windows tests](../../../../tools/test_windows_boundary.py). Inspect every
   change to the allowlist, module attributes and build script manually.
   The scanner cannot validate C or the semantics of a Rust safety argument.
   Run [CLI and mounted checks](../../../../engine/crates/layerfs-winfsp/cli.md)
   on both devices, including refusal, identity, permissions and recovery.
   Report any untested SDK, driver, architecture and physical failure modes.

## Native bootstrap and login checks

Review both delay-load link directives and the registered DLL probe. Trace
the launcher through [the handle list](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute)
to the daemon's [version check and single setup](../../../../engine/crates/layerfs-daemon/src/windows/entry.rs).
Require an administrator or the signed-in user to control the installation
directory. A matching version is a compatibility check only. Try a missing
or mismatched sibling, a closed reply pipe, incomplete setup and a failed
Store open before a recovery. Confirm the old registration survives.

Trace [PostgreSQL login resolution](../../../../control/crates/layerfs-windows/src/postgres/login.rs)
through address validation, [protection](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata),
[unprotection](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptunprotectdata)
and private setup. Verify that the driver reads the same server, database,
role and password after encoding. Refuse credential reuse on endpoint or
role change. Test two different Store contexts, rejected credentials,
duplicate bindings, mixed records and altered login blobs. Check process
arguments, registration files, JSON and errors for clear or URL-encoded
passwords. DPAPI does not protect against other code running as the
same Windows user. No claim is made about erasing all copies in memory.
Run [the native daemon tests](../../../../engine/crates/layerfs-winfsp/verify-daemon.ps1)
on both providers. No secret belongs in a command line, fixture transcript
or test report.

## Security descriptor regression checks

Trace the [original request](https://github.com/winfsp/winfsp/blob/v2.2/src/sys/create.c#L649-L662)
and the descriptor derived by the SDK separately. Require a complete
self-relative header contained in the request, copied without assuming
alignment or following embedded offsets. Check SACL flags and the SACL
offset even if the derived descriptor no longer contains an audit list.
On update, inspect the [requested fields](https://learn.microsoft.com/en-us/windows/win32/secauthz/security-information)
before calling into the VFS. Never apply just the DACL portion of a mixed
request. Exercise [NTFS controls and mounted refusals](../../../../engine/crates/layerfs-winfsp/verify-audit.ps1)
on disk and network volumes. Check the exact DACL after each refusal,
after a permitted update, and after Commit and remount. Include an
explicit NULL SACL at create. A failed create must leave no name.

The overlay, CLI and Windows control crate retain `forbid(unsafe_code)`.
No additional module inherits an exception by sharing a filename.
