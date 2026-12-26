# Windows guest checks for #1217

These integration tests target an isolated, disposable Windows Server
2022 evaluation guest with WinFsp 2.2 and a local NTFS disk. They use the
same release CLI as the host checks. The guest has no network adapter, host
filesystems or physical disks. The scripts do not create accounts, change
logon policy or trigger faults. Run each phase separately under a 100 s
external deadline. Boot and provisioning are separate from each phase.

## Reproduction

1. Use an authorized evaluation image, QEMU, guest name `LFS1217LAB`,
   a QEMU IDE system disk, free R: and T: drives, and administrator
   PowerShell. Install WinFsp and the x64 MSVC runtime. Place the release
   binary in `C:\LFS1217\tool\layerfs.exe`. Put the four guest scripts
   together on a read-only volume with a path without spaces.
2. In the guest, provision two local standard users `Lfsreader` and
   `Lfswriter`. Allow the former to log on interactively and the latter
   to [log on as a batch job](https://learn.microsoft.com/en-us/windows/security/threat-protection/security-policy-settings/log-on-as-a-batch-job).
   Never include credentials on test media accessible to the probes.
3. Run `guest-lab.ps1 -Phase Prepare`. It creates a private SQLite Store,
   initializes a project, mounts it and commits a known control file.
   Shut down cleanly and make a separate writable copy of the disk per
   scenario. Keep the base read-only. Use a fresh guest copy for each run.
4. On the account copy supply both in-memory SecureStrings to
   `guest-lab.ps1 -Phase Accounts -ReaderPassword $reader -WriterPassword $writer`.
   [Accounts](tests/accounts.ps1) commits and remounts the ACLs before
   [each client](tests/client.ps1) runs. The reader uses Secondary Logon and
   the writer runs a limited scheduled task. Check SIDs, logon SIDs,
   process session IDs and event 4624. This exercises two logon types,
   with one interactive desktop.
5. On each fault copy run [the guest harness](tests/guest-lab.ps1) with
   `-Phase Dirty`. Wait for `MATCH`, `opens=0`, nonzero dirty counts
   and `ARMED`. The test phase ends without committing or unmounting.
   Outside the guest, verify the QEMU instance name and its private disk
   before disconnecting virtual power or injecting a virtual NMI. Do not
   issue a guest shutdown. Use a new copy per fault. The idle variant
   waits 20 seconds after the same confirmation before losing power.
6. Boot the same writable disk. Run `-Phase Inspect` to check events and the
   committed Branch on T: without taking over the abandoned mount. Run
   `-Phase Recover` once. [The recovery assertions](tests/faults.ps1)
   check pending edits before Commit and on a fresh mount afterward.
   A refusal, missing file or mismatch means that trial did not recover the
   edits. Never substitute a mount of the committed head for this check.

## Local results

Windows Server 2022 Standard Evaluation x64 (20348), WinFsp 2.2,
QEMU with KVM, IDE qcow2, `cache=none`, SQLite Normal WAL.
Release CLI SHA-256
`583435a7cd24ab2e61d9fdd283f766afec109f64cf99f6eca1c6a96b03b17f44`.

| Principal | Windows session / logon type | Shared read | Overwrite / create | Owner file, endpoint and Store |
| --- | --- | --- | --- | --- |
| Lfsreader | 1 / 2 | allowed | both denied | all denied |
| Lfswriter | 0 / 4 | allowed | both allowed | all denied |

Both identities were non-administrators with distinct account and logon
SIDs. The new file belonged to the writer and inherited the reader's deny
entry. During setup a missing console process exit code and a refused batch
logon blocked initial checks. The completed case used a fresh Store, a
process handle and the guest writer's batch logon right.

Each fault started at revision 13 with five dirty inodes, six dirty
directory entries and zero open handles. The 1,048,751-byte binary and
its hard link had identical file IDs and SHA-256
`91c9c06fad442d691692f3c24bbae96ac2b498d765633d746770b0eea3fba5b4`.
Other checks covered an overwrite, rename, deletion and protected read ACL.

| Guest event | Windows evidence | Pending recovery |
| --- | --- | --- |
| Virtual power removed immediately | 41 with code 0 and 6008 | Failed. The lease was empty and the overlay was only 86,016 bytes. The host refused an interrupted boundary. |
| Virtual NMI immediately | Blue screen at 100%, 41 with code 128, 1001 with bugcheck 0x80, 6008 and a 191,984-byte minidump | Failed. All 219 registration bytes were zero, the lease was empty and the overlay was 86,016 bytes. The CLI rejected the registration. |
| Virtual power removed after 20 s idle | 41 with code 0 and 6008 | Failed. All 219 registration bytes were zero, the lease was empty and the overlay was 86,016 bytes. The CLI rejected the registration. |

The NMI guest remained at the completed blue screen and was reset through
its private QEMU monitor. Each boot used the affected disk. In all three
cases the original committed files were intact on a separate mount.
The Store reported WAL, synchronous 1, busy timeout 0 and auto-checkpoint
0. The overlay uses MEMORY/OFF. This experiment interrupted only guest
RAM and guest caching. Physical controller and host power loss were not
tested. Neither the recovery record nor the revision check forces a write
to storage. Waiting is not a durability protocol. Commit work that must
enter history and keep independent backups. Durable execution was not run because it is disabled by the owner.

## Candidate D account isolation

On 2026-12-26 [D](measurement-access.md#seals) passed the two-account
case after an explicit Commit and remount. The reader used an interactive
logon (event 4624 type 2, session 1), the writer a batch logon (type 4,
session 0). Both accounts had distinct SIDs and logon SIDs and were
non-administrators. Both read the shared file. Only the writer wrote
and created files. Neither could read the private owner file, control
endpoint or Store. The new file belonged to the writer and inherited
the reader's deny entry. These are two different sessions with one
interactive desktop.

A first attempt timed out waiting for the writer's result. Guest
event 4625, type 4, status 0xC000015B identified the missing batch right.
No filesystem verdict was inferred for that writer. A setup script
syntax error and a controller that expected a SID where the guest
exported a local name were both caught before the next probe. The
controller resolved the test name to its SID. On a new private guest
copy only the temporary writer received the additional logon right.
The guest restored the prior batch list and verified removal of both
users and the one-shot task before shutdown. The host account and logon
configuration were unchanged. The complete successful serial transcript
has SHA-256 `7357502f964d226214fd6af80536e133c8fbc3bacfdc9fc3d0d280becaaba820`.
