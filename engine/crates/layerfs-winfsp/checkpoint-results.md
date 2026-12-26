# Recovery across a guest restart

Local functional checks for [#1217](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217)
on 2026-12-26. The [original trials](guest-results.md) measured the
process-crash route. These checks add a separate explicit export.

## Result

Three acknowledged exports restored the exact pending view. One matched
trial with no export reproduced the failure of process-only salvage.
The original lease was empty in **all four** guests. The new route
consumed the retained file directly. It needed no usable old lease or
database. The committed control remained readable in every case.

| Independent guest disk | Interruption | Guest evidence | Original Branch | Pending recovery |
| --- | --- | --- | --- | --- |
| power-save | Virtual power cut immediately after the receipt | Kernel-Power 41, EventLog 6008 | unchanged | restored, committed and remounted |
| idle-save | Virtual power cut after 20 seconds idle | 41, 6008 | unchanged | restored, committed and remounted |
| nmi-save | NMI bugcheck, virtual reset after dump reached 100% | 41 with code 128, WER 1001 with `0x00000080`, 6008, 193376-byte minidump | unchanged | restored, committed and remounted |
| power-bare | Virtual power cut with no export | 41, 6008 | unchanged | `--pending` refused the empty record, no Commit |

The guest did not restart on its own after the bugcheck. The test
controller reset that VM after the dump completed. No host fault,
host reset, hardware power interruption or loss of the host page cache
is simulated. In particular, an abrupt hypervisor exit tests loss of
guest RAM. It does not model a torn sector, a failed device flush or a
lost Store. These results cannot qualify generic power-loss durability.

## Fixture and procedure

* Windows Server 2022 Standard Evaluation x64, build 20348, WinFsp
  2.2.26323 and x64 MSVC runtime. QEMU 8.2.2 KVM under WSL2,
  4 vCPUs, 2560 MiB for each trial, IDE qcow2 with `cache=none`,
  no network, physical drive or host filesystem share. Each trial used
  a private writable child of the closed, prepared guest disk, with no
  restored RAM. The read-only tools ISO was checked against the same
  executable digest on both boots.
* LayerFS source `128ce4f860dcebca5fb2ca131b2e4745a36e35c94be9e15ed2456290e86873450d`.
  CLI SHA-256 `e00303b085ec9cbb3765da06be28bcf1d54125a1c33bab1b4cf17da7f9b8c1f3`.
  The offline preparation used an earlier release build
  `201d3a205548e76bb4f609468e7c2f341db681b8427fe8f81085a686e183b934`
  to create an ordinary native Store. The normal WAL settings were
  checked on restart. Each trial used the same prepared Branch root
  `419a5e50ad1519f9b245d3e93c11d8051d1ad27b320eb189e3eabf2ac641894b`.
* Follow [guest setup](guest-results.md#reproduction) and invoke
  [guest-lab.ps1](tests/guest-lab.ps1) with `-Phase Prepare` once.
  Shut the guest down before cloning. The [fixture](tests/faults.ps1)
  checks the guest name and QEMU disk. The scripts issue no faults.
  Keep the controller and event record outside the guest.
* In each clone run `-Phase Protect` or `-Phase Dirty`. Require the
  pre-fault match, zero opens, revision 14, five dirty inodes, six
  dirty entries and the armed marker. For Protect, retain the ID
  received on the serial console. Interrupt just that guest at the
  selected point. After the new boot, run `-Phase Inspect` to check
  the original Branch independently on T:. Then use `-Phase Restore`
  or `-Phase Recover`, respectively. Each phase has an external wall
  under 110 seconds. Boot readiness is separate.
* For every success the original receipt ID equalled the restored ID,
  the exact base, revision and dirty counts survived, and
  `fresh/binary` and `alias` retained the same file ID. Each held
  1,048,751 bytes with SHA-256
  `91c9c06fad442d691692f3c24bbae96ac2b498d765633d746770b0eea3fba5b4`.
  Also checked a changed base file, a rename with the old name absent,
  a deletion and the protected current-user-only read DACL, before and
  after the explicit Commit. Both mounts detached with zero opens
  and lookups.

| Disk | Recovery Commit | Serial transcript SHA-256 |
| --- | --- | --- |
| power-save | `12323f1cee9ac8c094e7d623850a2e64a615fcba4141c38e2f16c4e5676120d866` | `738337a5056e083dca49ad695277118012ffadc4bbd6439bcc297ec1e84ff074` |
| idle-save | `12c798c4f01861a70be54adfd591f29d4a18d0d8eed5968c7efcdd6c730b9ad0c5` | `3550911c7e1d8f9e5b141bd4a101ad1e9220509474f2f3d293db2a75ea31231b` |
| nmi-save | `120b7703508eef54713bf43b822168641ea10478b0c860813d2708e58d47a9a674` | `afda04613e107dbdcfb580fc7018cf5ceb80baaa752734a72b1eccaaf2e7f1a8` |
| power-bare | none | `062b378c6f5bebe852e379e9a115f490c15b51065b53321bab0b367b8467d32c` |

[Host tests](verify-checkpoint.ps1) exercise the disk and network
presentations, open-handle refusal, cross-batch files and entries,
truncate and extend, mode preservation, authority mismatch, extra hard
links, truncation, tampering, stale bases and the absence of later edits.
For use and limits see [saving pending edits](cli.md#save-pending-edits-before-an-interruption).

## Candidate C and an interrupted second checkpoint

The [candidate C](measurement-append.md#source-and-controls) CLI contains
the fix for writes that span several windows. Its SHA-256 was
`c24e9986b784c65e9306461b2de720e9d357c1895522b05a567ea3964ee4b383`
on both boots of each affected guest. A fresh Windows Server 2022
Standard Evaluation image used the same CPU, memory, OS build, disk
cache settings, WinFsp version and isolation described above. The
controlled guest was configured to create a small memory dump and
restart automatically after a bugcheck.

Each trial starts with an independent writable child of the closed
`Prepare` guest disk, SHA-256
`1af9b3b09cdf0ded1f3b60340a0341177127f6f1f76af68bcffe99dc3c9995ab`.
Original Branch root
`2297c7659e8b3b256234c6427ab2f97e2fdeabfcd36390528f5f7c7c15dcc392`.
The [guest entry](tests/guest-lab.ps1) and [fixture](tests/faults.ps1)
use the same commands, checks and limits as above.

| Guest disk | Interruption and evidence | Result |
| --- | --- | --- |
| power-now | Virtual power cut immediately after `Protect`, events 41 and 6008 | Acknowledged export restored |
| power-window | Virtual power cut during a second export, events 41 and 6008 | Partial file refused, first export restored |
| nmi-latest | Guest NMI, automatic restart, event 41 code 128, event 1001 code `0x00000080`, 189,280 B dump | Acknowledged export restored |
| power-plain | Power cut after `Dirty`, events 41 and 6008 | No receipt, `--pending` refused the empty record |

The controller saved each original receipt outside the guest. On each
restart `Inspect` verified the unchanged Branch, including the original
name and deleted file, using an independent mount. The old lease was empty in all four cases. All three
successful recoveries matched revision 14, five dirty inodes, six dirty
entries and the base above. The payload matched the same 1,048,751-byte
SHA-256, alias identity, DACL, rename and deletion before and after the
explicit Commit and remount. Opens and lookups drained at unmount.

### Interruption procedure

After `Protect`, keep the owner live and retain the first ID outside
the guest. In the same guest run `-Phase Interrupt`. This adds 32 MiB
of independent random bytes under the name `later`, closes it, checks
the open count and requests a second checkpoint. A shared read handle
observes its live length. The external controller checks the guest
identity, the first receipt, the open count, the new ID and a length
strictly between zero and 32 MiB. It powers off just that guest on
the `INFLIGHT` message.

The observed length was 24,944,814 B. The post-restart length was
29,933,454 B. These are different observations because the writer ran
until power was removed. The new attempt had no receipt. After
`Inspect`, run `-Phase RestorePrior -Prior <first-id>`. Opening the
incomplete artifact failed with status 125, `invalid Windows checkpoint`,
no R: drive and no registration. The first receipt restored independently.
Both the restored and the published view lacked `later`.

An earlier controller trial (`power-next`) watched the directory listing
and missed the write window. Both exports completed. The fixture failed,
no fault was issued and the guest was shut down. The new read-handle
observation used a separate clone. No product code changed between these
two trials. The experiment demonstrates a recovery point for these
specific restarts. It cannot extend coverage to writes after the receipt
or to physical media that lose acknowledged data.

| Guest | Recovery Commit | Serial transcript SHA-256 |
| --- | --- | --- |
| power-now | `124b44012e100833b6008cc43252550850f32f3073902bd5714472188a29ec51e8` | `83b5f3da3d30c1146ca8feda07b9d2edf4b461a85ea19577f1fbf8b3e1a4f2c8` |
| power-next | none | `9a6dc990d71720a4096f897aecf9870702cfd197160765450f3a5051dc20aebc` |
| power-window | `12d79a47a63cccd52ff978b870307162cf01fc45f929058173b788ed022ecb7519` | `3fa0f6e7b36f604cd6ca3d89936d0193fb10c1561281e7fcbbb7da70c2aec5fc` |
| nmi-latest | `1208c3d2b76c3c6d5a039627090915de0905c2b8d662d68f9561cdd8641a6fa910` | `473c2d019890acdbf089787596d99f044d85c3c6e8c5709db453bf9dcf199927` |
| power-plain | none | `cec6d935595f0748647d37f7343b0971547f1633d5ee898b73418e9bfe6ad6ae` |

## Candidate D on fresh copies

On 2026-12-26 we tested [D](measurement-access.md#seals) in the same
isolated Server 2022 guest, using one writable child per fault from
the shut-down C control. Each boot checked the D executable hash
against `a8399d0a4e8fcdcf172bab4603913423f626e8e1d09808811d8a973ea343c6cf`.
The controller retained the first ID outside the guest. Controlling
the virtual power supply and injecting an NMI took place only on the
named QEMU instance. No guest network or host volume was connected.
Boot was separate. Interrupt, Protect, Inspect, Restore and verification
each had an external limit under 110 s.

| Copy | Action after the first receipt | Evidence after boot |
| --- | --- | --- |
| power-direct | Cut virtual power immediately | Event 41 code 0 and event 6008. Restored the recorded ID. |
| power-dirty | Requested a second export. Observer missed it. | No power cut, second export completed. Failed observation, excluded from fault counts. |
| power-observed | Cut during the second export, observed at 7,615,854 bytes | Event 41 code 0 and event 6008. The in-flight file was absent. Restored only the first ID. |
| nmi-current | Injected NMI after the receipt | Blue screen with NMI HARDWARE FAILURE, automatic reboot, event 41 code 128, event 6008 and a 193,360-byte minidump. |

In power-dirty, launching a PowerShell pipeline per directory scan was
too slow to observe the interval. [The revised test](tests/faults.ps1)
prepares the observer on the first completed file before starting
the second export. It checks the length through a read handle. The
controller checks the fresh identifier and the reported length against
the 32 MiB additional input before disconnecting power. The test still
fails if the export completes first. The second file can disappear
entirely, as in power-observed, or survive in part, as in power-window
on C. No incomplete file was available to reject on D in this run.
The separate [mounted test](verify-checkpoint.ps1) exercises malformed
exports independently.

All three actual interruptions left the original committed Branch
unchanged. The first receipt restored revision 14 on base
`2297c7659e8b3b256234c6427ab2f97e2fdeabfcd36390528f5f7c7c15dcc392`
with five dirty inodes and six dirty entries. Each run matched the new
file and its alias at 1,048,751 bytes and SHA-256
`91c9c06fad442d691692f3c24bbae96ac2b498d765633d746770b0eea3fba5b4`.
The tests compared file IDs, protected ACL, edit, rename and deletion
before interruption, after recovery and after explicit Commit on a new
mount. The later file was absent in the recovered view. All detached
test views drained. Event 1001 was not observed in the D query window.
The blue screen, code and minidump distinguish the NMI from the two
power cuts. Evidence covers these virtual disk runs only.

| Copy | Recovery Commit | Serial transcript SHA-256 |
| --- | --- | --- |
| power-direct | `124ef385b1e692f6a8c3c32cd3ba0e2bf287c7b24db69840eeecb5fc4770ec800a` | `d51e00dda445fe8af4ff85096d5818aa6aa2fe038a17f4beaf727f86a2618342` |
| power-dirty | none | `1b935a402317bf0d775fa3984fa12429e3bd3dce268f7c6523062865475b1d4c` |
| power-observed | `12e4a415c6d3c10c973e0f385d60a19961b66af9bf63b94245a2559ea9c2540add` | `a2a5e79e9709dfa28def731f8a856cc739179dd6b6a5b20f8bab69d227ffc144` |
| nmi-current | `127a3c445377203651fb85a866e684758ebd12c6b306b3786178bca06776b206e1` | `868d5e537a5971b438c8e1ea18908cce03b9e7379ccc122554d5647ff5d2c5c0` |
