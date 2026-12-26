# Windows automatic checkpoint fault tests

On 2026-12-26 the opt-in WinFsp timer recovered the last confirmed version in four controlled guest faults. This is an experimental recovery path. A timer period sets no upper bound on data loss. A user can hold files open, or an export can take longer than the period. There is no physical power-loss guarantee.

## A failure that changed the implementation

The first candidate flushed the new file before an ordinary rename. After the timer had reported revision 14, a guest power cut left a different ID in the final name and a 1,051,863-byte temporary file. Recovery by exact ID failed with `checkpoint id mismatch`, as required. The observed namespace is consistent with loss of rename metadata. We could not distinguish every cache and journal layer. A successful pre-rename flush alone proved insufficient on this configuration.

The corrected path requests a same-directory [write-through move](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw), checks the installed identity, then flushes the installed file. There is no cross-volume copy. A failure after the move can leave installation uncertain. A failed timer stops and reports its error. There is no automatic retry, selection of a temporary file, background Commit or change to the SQLite profile. See [the review guide](../../../docs/architecture/engine/kernel-routes/winfsp-audit.md) and [operator instructions](cli.md#save-changed-work-automatically).

## Observations

Each row starts from a separate child of the powered-off NTFS fixture. The external controller kept the full ID outside the guest before the fault. The byte column is an observation of the next temporary file when requesting the fault. Fault delivery is asynchronous. These sizes do not describe bytes persisted on disk.

| Guest | Fault | Bytes observed during replacement | Event 41 bugcheck code | Exact version and remount |
| --- | --- | ---: | ---: | --- |
| power-auto | power cut after receipt, first implementation | — | 0 | Failed, wrong version refused |
| power-autoone | power cut after receipt | — | 0 | Passed |
| nmi-autoh | NMI after receipt | — | 128 | Passed, Event 1001 also recorded 0x00000080 |
| power-rotateh | power cut during replacement | 3,677,492 | 0 | Passed |
| nmi-rotateh | NMI during replacement | 1,041 | 128 | Passed |

One extra child (`power-autoh`) was interrupted by a host restart while rebooting from a virtual power cut. Boot readiness timed out in Windows Recovery. After selecting Continue in the guest, the same disk recovered the exact saved version, committed and remounted successfully. This observation is outside the four controlled rows.

## Reproduction and oracles

- Use only a disposable, network-isolated Windows Server 2022 evaluation guest with WinFsp. This run used QEMU with KVM under WSL2, four virtual CPUs, 2,560 MiB, a private qcow2 system disk with `cache=none`, and a read-only test ISO. The Microsoft evaluation installer ISO had SHA-256 `3e4fa6d8507b554856fc9ca6079cc402df11a8b79344871669f0251535255325`. The corrected test ISO had SHA-256 `3d15fffda99a6178e17966018273708e085067ab48c9f213a386dd17f1de2c0a`. The [manual recovery report](checkpoint-results.md) covers the no-export control.
- Use [guest-lab.ps1](tests/guest-lab.ps1) and [faults.ps1](tests/faults.ps1). Run `Prepare` once, shut down and seal the base. On a new child run `Automatic` with a one-second interval. Require matching data and permission checks, zero open handles, a dirty view, the current revision and its complete receipt. For a replacement run `Rotate` to add 32 MiB and wait for `INFLIGHT` with a positive size below 32 MiB. Bound each test phase to 111 seconds or less, with guest startup separate.
- From a controller that verifies the guest process, its disk and absence of a network interface, stop that guest without OS shutdown or inject a virtual NMI. After boot, inspect events and run `Inspect` against a separately mounted committed Branch. Then run `RestoreAuto -Prior <full-ID>`. Require the saved version, absence of the later file and preservation of the original committed view. The four corrected rows had no temporary file after reboot.
- Check the rewrite, rename, deletion, the protected one-entry read DACL, the alias and file ID, and 1,048,751 binary bytes with SHA-256 `91c9c06fad442d691692f3c24bbae96ac2b498d765633d746770b0eea3fba5b4`. Repeat those checks after Commit and remount. Only a retained, authenticated artifact with the expected authority and unchanged base qualifies.

## Pins

| Candidate | Git tree | Release CLI SHA-256 |
| --- | --- | --- |
| First | `103fd01e8063e2e93235a7c1d1133e49a5368fc2` | `4985e97a89ec9690d6cdd9798f7d5214e77d498bdbf34abd62f0ec46fbfca452` |
| Corrected | `45a0056b6fd95b08f40a8b6f8dcc4f4d5b0b68e4` | `d6afebdacdadc9ec196d6bea286460329dce1ba64d7cbd7050bcc3e82d9d0ea9` |

Hashes of the original guest serial logs, with LF endings.

| Guest | SHA-256 |
| --- | --- |
| power-auto | `393aea7ae24d2701de3304c21c5ddfb7833caadfbc683871b6ff94770d0b210b` |
| power-autoh | `60480e55401b8f350baad2fb5735cb7d4603aad1e1257c81a52167a6e57b3fac` |
| power-autoone | `6e8c9b24cb9d786872dadeae8a5d2943b08ca25182fd1f251cad9657d51b6e6b` |
| nmi-autoh | `3b061b0496bcda1ba20e19560c0cf5cc1eed62e400f206b509d8316ac512b79f` |
| power-rotateh | `772b4ae88f2e8d44e41bb9ea1b49647a93c20e710ae13be21b959430dd8ab876` |
| nmi-rotateh | `9a32535be1983a8351ca8aa3aa0858a3eb77b423758e903d8644a19dd5326b56` |
