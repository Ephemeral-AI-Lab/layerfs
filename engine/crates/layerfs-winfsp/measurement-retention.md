# Native retention experiment D for #1217

Separate storage case registered after the [v1 matrix](measurement.md).
The v1 driver sums GetCompressedFileSizeW. For ordinary NTFS files the
API [can return the file length](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-getcompressedfilesizew).
Keep every original row and its scope. D asks how much NTFS data space
two distinct recovery points occupy together, and whether each one can
recover its own contents after the owner has discarded the live edits.

Run a single SQL-Db case with the [same pinned B CLI, client helper,
NTFS master, boot master, VM, clone, lock, cold-input checks, timers,
and security settings](measurement-run.md). Require the dedicated
offline guest and 4096-byte clusters at preflight. Check the master
digests and the B CLI inside the guest. No reused RAM. Use
[retention.ps1](tests/retention.ps1), SHA-256
`8f6080291d3df7e442ad7be1cd9c027befa8a388a6beead4856080d17d829b45`.
The guest launcher digest is
`cbc32cf9c40dd2831227ae26a6fa3994768fcfa2a1fe9a4fe6fe5ec79e70d983`
and the controller digest is
`24c2412d3adb25299f07d8018dbc10deb1285b08bf2dacc875b7d4aebb9c6468`.

~~~powershell
$env:LAYERFS_ROOT='S:\trial'
powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File D:\retention.ps1 -Action PerfD -Exe C:\LFS1217\tool\layerfs.exe
powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File D:\retention.ps1 -Action VerifyD -Exe C:\LFS1217\tool\layerfs.exe
~~~

The measured command includes the first cold mount, a 1,048,765-byte
write, rename, explicit save, full overwrite with the first byte
changed from zero to 255 and a second explicit save. Stop the product
clock after receipt two. Record process working set and lifetime peak,
detach with discard, require owner exit, enumerate both retained files
and sum their contiguous VCN runs from `fsutil file queryextents`.
Report length and allocated clusters separately. Exclude directory,
MFT and journal costs. The 15 s complete command includes extent
collection. Report no separate cold time for an inner operation.

The independent 9.5 s verifier must find an unchanged original Branch,
then restore both named receipts under different Workspace names,
compare every changed byte against the respective oracle, check the
temporary path is absent and detach all views. Require no opens or
lookups at detach. Fail on unexpected layout, equal IDs, absent
exports, stale data, unclean detach or a deadline miss. Require zero
observed Store reads before launch and nonzero during the measurement.
Keep the sole row under `samples/logs/SQL-Db` even on failure. No other
arm, regression threshold or new v1 result is inferred.
