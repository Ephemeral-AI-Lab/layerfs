# Windows mount verification on 2026-12-26

[Draft PR #1552](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1552)
tracks the changes for [#1217](https://github.com/Ephemeral-AI-Lab/layerfs/issues/1217).
Here `HEAD` means [the tested code](https://github.com/Alyosha28/layerfs/commit/527ed3a2c9210726050c3ef921cc63ad8d742dda)
at `527ed3a2c9210726050c3ef921cc63ad8d742dda` (E). D and E are different builds.
The subsequent documentation and GitHub evidence update changes no
source, build input or executable. This is a record of the draft.
It does not expand the approved PostgreSQL spike or establish a supported
Windows route.

For work after E, see the [follow-up checks](optimization-verification.md),
[automatic recovery tests](automatic-results.md) and
[Commit and ACL measurements](measurement-optimization.md).

## Development and checks

Tagged development used LayerFS at `5e282a3e67`. [Version pins](measurement-access.md#seals) distinguish draft A, checkpoints B, short writes C and audit/uncertainty D. E adds pending registration handoff and cleanup to D. No test was removed.

The first seven final Sandbox calls on E inspected the build environment, index and tools. `git -c core.filemode=true -c core.autocrlf=false add -f -A -- .` and `git write-tree` in a private index matched `e2c8289edc8c36b0653e53dbbe8ced7d52eb9ffa` (4,646 paths). `python3 -B tools/check_product_boundary.py` and `--retired-names` passed (2,096 product files, 110 s group). Then fmt (35 s), both Clippy configurations (110 s each) and Linux test build (115 s). The Docker Store refused host mounting. `layerfs project export` matched that tree. `python3 -B -` checked 899 documentation targets and local anchors, zero missing (35 s). A duplicate header failed verification. We restored the original without resampling.

## Linux compilation, execution and checks

Linux mount and unit tests used tree `4397b299a7fa00f423e8f16d9dd5fb6662506716`. Later product changes are Windows-only callbacks and registration. Cargo.lock adds an existing workspace dependency to Windows tests. Rust 1.85.1, repository profile, private ext4 target, offline dependencies, toolchain LLD. Test builds ran first, 115 s each.

~~~sh
cargo +1.85.1 test --locked --workspace --test custody --test payload --test operation_record --test kernel_memory --test cache_tables --test namespace --test kernel --test request --no-run --message-format json
cargo +1.85.1 test --locked --workspace --test file --test captured_file --test captured_namespace --test mounted --test mounted_commit --test mounted_commit_concurrency --test mounted_commit_cycles --no-run --message-format json
~~~

- Direct Cargo JSON test executables for Overlay, VFS, FUSE and Content with `--test-threads=3`, separate temporary homes, 85 s per binary and 115 s group. **517 passed, 2 ignored** across 12 binaries.
- `python3 -B tools/ci_tests.py executables` on the combined build JSON selected 38 mount groups. Each ran once with `<exe> [<module>::] --test-threads=1`, fresh isolated `rust:1.85.1-bookworm` containers, network none, /dev/fuse, SYS_ADMIN, private ext4 scratch, 100 s per selection. **102 passed, 2 ignored**, all groups exited 0. Coverage includes kernel coherence and custody, stale handles, links, Git index, Commit failure and concurrency.
- `cargo +1.85.1 clippy --locked --workspace --all-targets -- -D warnings`, also with `--features layerfs-daemon/smb-acl` before `--`, and `cargo +1.85.1 fmt --all -- --check` passed. Repeated on C, D and HEAD. Linux also built `cargo +1.85.1 test --locked --workspace --test ntfs --test smb --test winfsp_capacity --no-run`.
- `python3 -B -m unittest discover -s tools -p 'test_*.py'` on the indexed E export passed 222/222 under 112 s. The counter regression failed with the previous counter and passed with the staged one. Ruff 0.17.2 format check and lint passed on the seven changed Python tools within 26 s. Git whitespace, retired names and author checks passed.
- `cargo +1.85.1 build --profile test --locked -p layerfs-daemon --bin layerfs-daemon --features smb-acl -p layerfs-cli --bin layerfs` produced the matching Linux CLI and daemon. Their SHA-256 values survived the artifact export unchanged.

## Windows x64

PowerShell 7, VS 2022 and WinFsp 2.2.26323. Release build has unused-code warnings. D and HEAD used private targets and `cargo +1.85.1 build --locked --release -p layerfs-cli --bin layerfs -p layerfs-daemon --example winfsp_spike`.

- `cargo +1.85.1 test --locked --workspace --release --test winfsp_capacity --test smb --test ntfs --no-run`, then the same selection with `-- --test-threads=1`, each under 116 s. D and HEAD passed 7/7. Real WinFsp writes, offset and append. B returned 112 after 256 KiB were visible. C corrected the definite refusal but could report a short success after a lost applied reply. D preserves confirmed counts only on definite refusal. Capacity failure on the first window returned 112. Withheld first and later receipts returned 1117 and fenced access.
- `tests/format.ps1 -Writer <B> -Reader <D> -BeforeFeature <A> -Drive R:` and its inverse, each under 85 s. Passed both directions including Commit and remount. A returned usage 2 with the artifact intact and no mount.
- Under `engine/crates/layerfs-winfsp`, with and without `-NetworkVolume`, `verify-audit.ps1 -Exe <D> -Drive R:` (110 s), `verify-checkpoint.ps1 -Child -Drive R:` (112 s) and `verify-host-error.ps1 -Drive R:` (115 s) passed. C accepted an empty SACL with a DACL. An intermediate fix still accepted a NULL SACL at create. D refused both. An initial NTFS assertion assumed SDDL ordering. Tests now require exact masks and identities. Elevated Set-Acl requested audit changes. Access-only tests use the DACL setter. Also checked quiescence, multi-batch exports, truncation, aliases, authority swap, stale base, corruption and attached-host failure.
- `verify-cli.ps1 -Child -Drive R:` and `verify-msbuild.ps1 -Child -Drive R:` passed on D and HEAD, each under 115 s. HEAD also passed all three dual-volume scripts above with the release CLI. The earlier candidate lost pending access after a denied directory attachment. The new test denies endpoint replacement, checks the untouched registration and overlay, denies directory creation on disk, then checks pending recovery, publication and cleanup. Also tested a writable mapping across an unrelated equal-length directory rename.
- SMB B with `-CliDirectory <paired-linux-bin>`. Initial parent fixture lacked a helper. Previous CLI failed the new help assertion. With the complete harness, `verify-cli.ps1 -Child` passed with and without `-FileAcls`, `verify-recovery.ps1` passed with and without `-ServerCrash`, each under 115 s. `verify-users.ps1 -TemporaryAccounts -CheckWinFspCheckpoint` passed under 116 s. Two standard users confirmed per-inode ACLs and could neither read nor write the retained file before or after remount. Users removed.
- `verify-jsoncpp.ps1 -Child -Drive R: -Source <checkout> -Fixture <fresh> -Stage <step>` on WinFsp D and HEAD, plus SMB B and HEAD with `-Smb -FileAcls -CliDirectory <paired-linux-bin>`. JsonCpp 1.9.6 at `89e2973c754a9c02a49974d839779b151e95afd6`. Setup, Configure, Full, TestFull, Incremental, TestIncremental and Publish, each under 115 s. SMB also split out CheckFull and CheckIncremental. Each rebuilt only `json_writer.obj` of seven, CTest passed twice 3/3, hashes matched after Commit and remount.
- Installed D and HEAD plus paired Linux build (112 s). WinFsp symlink and checkpoint round trip, both SMB refusals with no side effects, alias bytes across Commit and remount passed.

## Upstream integration check

`git merge-tree --write-tree ede452c2677a743e7c34996558bcca9ba0a51922 HEAD` produced `0ab44c96e0f5af342c9138f27d48f0d78fca0212` with nine overlapping paths and no conflicts. On this isolated export the release build, seven NTFS/SMB/capacity tests (same test build first, 116 s per command) and the five default-disk scripts above (112 s each) passed. The measurements target the pinned draft releases. Upstream #1570 changes performance paths and is outside those samples.

## Faults and measurements

[Isolated guest](checkpoint-results.md) with a fresh child per fault. `tests/guest-lab.ps1 -Phase <phase>`, each under 110 s, boot separate. B and C recovered acknowledged exports. C refused a 29,933,454-byte fragment. D and HEAD passed direct power removal, interrupted second export and virtual NMI with reboot. All restored the acknowledged revision with matching bytes, deletion, ACL and alias before and after Commit and remount. On HEAD (CLI SHA-256 `62401c1873ab3d0cda8cbb38405211bd3f146961ac8cd4b593e00812778063e0`), NMI produced code 128 and a 189,272-byte minidump. Power cut after 5,252,814 bytes of a second export left no second file. Only the earlier ID restored. Without any export, the control left a zero-byte lease, rejected recovery and kept the committed Branch. Earlier observation misses retained. [Accounts](guest-results.md) on D confirmed distinct ordinary interactive and batch logons. Missing batch permission, controller quoting and local-name parsing were corrected on isolated copies. Guest policy restored, accounts and probe removed.

[A to B](measurement-results.md) 15/15 within budgets. Original NTFS size metric is incomplete for allocation. The separate two-version test measured 257 clusters per export. [B to C](measurement-append-results.md) 6/6 with cluster accounting. PostgreSQL and SQLite Commit totals changed −6.27% and +2.58%, SQLite checkpoint +0.08%.

[D measurements and raw links](measurement-comparison.md) 8/8. All used separate cold inputs, locked releases, 15 s commands and 9.5 s independent proofs. A to D, scan 16,384 files, replace 64 and Commit. PG −10.14%, SQLite +3.01% product, +0.44% peak and +12 KiB detached SQLite. C to D, protected write, 16 DACL changes and Commit. PG +10.24%, SQLite −6.72%. PG Commit alone flagged +20.99 ms (+39.07%). One sample per arm cannot establish cause.

[SMB C](../../../tools/windows-smb/measurement.md#compiler-results) S failed at mount on a stopped machine. F was NOT_RUN. Separate live-worker builds took 6.45 and 6.01 s. [D](../../../tools/windows-smb/measurement-rewrite.md#results-on-2026-12-26) 2/2 on a distinct rewrite via native alias, then patch, truncate and rename. Per-file versus share ACL edit interval flagged +87.44 ms (+43.40%), product −1.91%, equal detached allocation. Linux links 2, Windows 1.

The [recovery comparison](measurement-recovery.md) measures D and E after a stopped process. Its four observations and proofs fit the registered budgets. Including those rows, the WinFsp and SMB comparisons account for 39 selected observations, with 37 completed, one failed and one unrun. This counts execution only. The missing early allocation measurement and both flagged timings remain open.

## Limits

No all-platform test pass, broader database suite, physical power-loss guarantee or production qualification. Three prior test builds reached 116 s compiling, retained in the historical record. No D or E test reached 120 s. SQLite Store profile is Normal, WAL, synchronous=NORMAL. Durable remains NOT_RUN — disabled by owner until explicit reauthorization.
