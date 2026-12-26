# Encrypted SMB and per-file ACLs on #1217

For the separate two-name rewrite and truncation case see the
[rewrite registration](measurement-rewrite.md). Historical hashes on
this page refer to the drivers before that extension.

## Registration

This is a paired, local Windows client experiment on an existing file.
Run **S (share)** then **F (per-file ACLs)**, one sample per arm, no
replacement. Both use one local Windows owner, an encrypted SMB3 mapping,
the same Ubuntu WSL2 user and kernel, one identical local Samba image,
the same Windows and Linux binaries and an independent copy of one closed
Store. Only F selects `--file-acls`. The intent is to include the work
of enabling the ACL route. There is no claim about access isolation,
remote clients or multiple users from this timing.

* Pin the current C [Windows release](../../engine/crates/layerfs-winfsp/measurement-append.md#source-and-controls).
  Linux source `12e40210852cd225666bc700fd6dc977bea9c7946ba5eae6d7ec5e5d4444e88f83`,
  tree `a3f810b7b458e57deb2cee6d584807168b252674`. From a fresh private Linux
  checkout with a measurement lock and its own target run
  `cargo +1.85.1 build --locked --release -p layerfs-daemon --bin layerfs-daemon --features smb-acl -p layerfs-cli --bin layerfs`.
  Use the offline dependency sources, six jobs, x86_64 GNU and toolchain
  LLD. LayerFS artifact Commit
  `1265b66eede46d1442b224b7e0c64266c1881ed83a1df58d7713c14efcdd881981`.
  CLI SHA-256 `1bcf9021de6ad0ce7f798c51c476e5fccb62055f6cdc11c767d99c60581db7a3`,
  daemon `c847755dab96165ff5c458d1f58226c1567d5250ce08b846a400bac015ad9895`.
* In three private test homes run `store create smb --backend smb --cli-dir <bin> --image lfs-smb-acl:trial`,
  adding `--file-acls` on F. Require image ID
  `sha256:83e4a43d94b4d67be2cefe7ce9f068863a1f1492cac68a2a4ebe083cf9857457`
  on all three. No test invites or policy changes. Provision the master
  once using the Linux CLI and the same unmodified 16,384-file input as
  [the PostgreSQL fixture](../../engine/crates/layerfs-winfsp/fixture.sh).
  Use the test route's Linux home, `project init smb/trial <source>`,
  `branch fork smb/trial work main` and `machine stop linux-host`.
  Normal, WAL, synchronous NORMAL. Store root Commit
  `32e09b58a3f69af700e049d939caae0daf887f5b2dc89aa2bbec4a99414e68fddb`.
* Use only new, unmounted, never-served test destinations. Preserve
  their empty Linux homes separately. Keep the route, mode and image of
  each destination. Copy the closed master Linux home to each one with
  `cp --archive --reflink=never --sparse=always`. Check the SHA-256
  over each sorted relative filename, NUL and its raw file digest.
  Expect `a4fe692822a980440b55cec04c3cf6e232bb540fcdcfd1721b951f778c06c6e9`,
  database `aff6614223300840f3b6fb28667c5c3f09fa57fc16e4b5a43a6afd14030a04a9`.
  No shared writable directory, worker, daemon or mount. Pin the SHA-256
  of the driver, observer, link probe and append helper before launch.

## Command and proof

Hold the private release locks. Wait until other builds and VM work
are stopped. Keep tool, container-image and shared OS cache state
uncontrolled in both arms. Claim cold input only for the Store's SQLite
file in the WSL kernel. No target daemon, pager, WAL or mapping may
exist at admission. Invoke `python3 -I -B observe.py cold <key>` under
the WSL user on the assigned test route. The [observer](observe.py)
applies POSIX_FADV_DONTNEED to that one file and demands zero resident
pages by mincore. Use the route's own fifth record line as the key. Keep
records private. No global purge or retry.

Set the Windows test home, reserve R: and run PowerShell 7.4+ twice in
new processes, with `$mode` set to `share` for S or `nt` for F and
`$phase` set first to `Perf` and then `Verify`.

~~~powershell
pwsh -NoProfile -NonInteractive -File .\tools\windows-smb\measure.ps1 -Phase $phase -AclMode $mode -Exe $absoluteCli -Observer $absoluteWslObserver
~~~

* For [Perf](measure.ps1), time a fresh mount, two exact Win32 writes
  as in [Q](../../engine/crates/layerfs-winfsp/measurement-append.md#frozen-cases),
  CreateHardLinkW in the edited directory and explicit publication.
  One continuous timer from before mount to the Commit reply. Include
  teardown in the 15 s process wall. Exclude the separate independent
  proof. Use the default single Commit producer.
* Before unmount record Windows owner working set and lifetime peak
  and Linux daemon VmRSS and VmHWM, in bytes. Verify Linux PID and
  start ticks. Report them separately. No Samba, worker, bridge, client
  or whole-system memory claim. Report st_blocks × 512 for the actual
  overlay and template separately and the Store with its sidecars.
  Record Store allocation again after teardown with the observer's
  `after` mode. Keep the images and transport outside this storage scope.
* The separate proof (9.5 s wall) opens a new mapping. Check 64 directory
  entries, all 257 names in the edited directory, 64 unchanged 4 KiB
  probes, the complete 790,535-byte edited file, the alias digest, file
  identity and Linux link count. Report the Windows link count as an
  observation. Require successful publication, mapping teardown and
  clean owner exit. Never use the proof as another performance sample.
* Compare F minus S and 100 times that difference divided by S. Flag
  total growth above 20% and 5 ms, memory or storage growth above
  20% and 1 MiB. Keep any failure, missing measurement, unverified
  cache state or timeout visible. This compares the two modes on
  this host, with no precision, repeatability or release claim.

## First result and setup mistake

S failed at mount after 1,231,726,300 ns of process wall. No product
interval, measurement or verifier completed. The input was cold (0/813
pages). A normal machine stop had also persisted the stopped state.
The CLI refused with exit 125, `Unavailable`, host machine linux-host is
stopped. There were no Linux Workspaces. The Windows owner retained
the uncertain registration. The untouched F copy reported the same
stopped state and was NOT_RUN. No replacement, speed or ACL delta for
this pair. The precondition was incomplete. The SHA-256 of the original
driver was `9b619e74e908e9dd8d9c8e14964eb3f1e089644f41a87d7377132c6b278fdd0d`.
The observer was `993ec19a1ccee43783aa68a6d9f6d46b2b6cf0a44ed817ffa8dc30116009f28f`.

## Separate compiler workload

A different question concerns the cost of using a native hard link for
a Visual Studio 2022 C++ input, including a full and incremental build.
Measure **BS** (share mode) then **BF** (per-file ACLs) once each.
Reuse the same closed input database and release artifacts, no state
from S or F. Two new private destinations have home seal
`f0aad16ef34023bf2007b81355af8a5d3d6cb7e728aa422b3b65749b0bc5cadc`
after the setup diagnosis added trace records on the master. The
database seal and initial Commit are identical. On each copy explicitly
start `linux-host` before the experiment. Require the ready worker and
no target daemon or mounted Workspace. Use `observe.py ready <key>`
to enforce the same Store cache boundary. A prior worker start is setup,
never credited as a measured launch. Require privacy and the selected
access mode on the new mapping. Use the same commands with `-Build`.
Record worker readiness, toolchain, binary and driver seals, host load,
image identity and the full observation for each arm. Compiler, image
and machine caches outside the declared database scope are uncontrolled.
No claim of cold compiler caches or attribution solely to ACLs.

Start at mount, copy the [project](../../engine/crates/layerfs-winfsp/tests/msbuild/Workspace.vcxproj)
and [input](../../engine/crates/layerfs-winfsp/tests/msbuild/Workspace.cpp),
create the native source alias, run Release x64 Build through it and
archive both products. Edit the original name, run Build again without
cleaning, then Commit. Keep the same timer, resource boundaries and
limits. Include the actual MSBuild invocations. A separate new mapping
checks both generations of the object and library for the corresponding
marker and unequal contents, the source, alias digest, file ID and Linux
link count. Report BF minus BS and the same flags. There are no large
file timing results from this compiler workload.

## Compiler results

Both mappings used the Ubuntu user `layerfs-dev`, with an explicit
`machine start linux-host` before each arm to ensure a live worker even
after the previous idle interval. No daemon was running for that copy.
Tooling used Windows x64 with MSBuild 17.14.60.43110 and the v143
toolset. The host reported Defender antivirus and real-time scanning
off. No scanner settings were changed. Other security software, shared
OS caches and the container image cache were uncontrolled. QEMU was
stopped. No concurrent build was scheduled. These fixed-order samples
are insufficient to establish that enabling ACLs improves speed.

| Case | Input pages resident | Product ns | Complete wall ns / limit | Independent proof ns / limit | Content and cleanup | Verdict |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| S | 0 / 813 | unavailable | 1231726300 / 15 s | NOT_RUN | stopped machine, no mapping | FAIL |
| F | NOT_RUN | NOT_RUN | NOT_RUN | NOT_RUN | same stopped machine precondition | NOT_RUN |
| BS | 0 / 813 | 6447069700 | 8424219800 / 15 s | 4462958500 / 9.5 s | both builds verified, detached | PASS |
| BF | 0 / 813 | 6012166500 | 7977508500 / 15 s | 4564299100 / 9.5 s | both builds verified, detached | PASS |

| Measure | BS | BF | BF − BS | Change |
| --- | ---: | ---: | ---: | ---: |
| Mount ns | 2872940700 | 2615027100 | -257913600 | -8.98% |
| Builds and edits ns | 3041575900 | 2834761400 | -206814500 | -6.80% |
| Commit ns | 532553100 | 562378000 | +29824900 | +5.60% |
| Product ns | 6447069700 | 6012166500 | -434903200 | -6.75% |
| Command wall ns | 8424219800 | 7977508500 | -446711300 | -5.30% |
| Independent proof ns | 4462958500 | 4564299100 | +101340600 | +2.27% |
| Windows owner working set B | 7823360 | 7815168 | -8192 | -0.10% |
| Windows owner peak B | 7872512 | 7864320 | -8192 | -0.10% |
| Daemon RSS B | 33832960 | 35868672 | +2035712 | +6.02% |
| Daemon peak B | 35262464 | 36155392 | +892928 | +2.53% |
| Overlay B | 176128 | 176128 | 0 | 0.00% |
| Template B | 81920 | 81920 | 0 | 0.00% |
| Store before B | 3330048 | 3330048 | 0 | 0.00% |
| Store mounted B | 3624960 | 4145152 | +520192 | +14.35% |
| Store detached B | 3379200 | 3379200 | 0 | 0.00% |

The mounted Store difference was 520,192 B, all in the WAL at the
observation point. The two post-detach values were equal. Neither
snapshot is a peak or an estimate of total disk writes. Publication
grew by 29.8 ms. Mount and build times were lower in BF. No registered
threshold fired. Working sets belong to different processes and must
not be added. Both modes preserved one file ID and a Linux link count
of two. The Windows redirector returned a count of one in both.

### Pins and observations

Driver registration at LayerFS Commit
`127c859a1c1e89a189a0b377df3aa4f1cce2f4a1c9ffb3274a1eb32a48193fba5d`. SHA-256 in both arms

| File | Digest |
| --- | --- |
| MSBuild.exe | `9fb50c5bfd8ea1de1c66151b25e60b7d4f4f56873618da98abb54090fb21aa75` |
| measure.ps1 | `6d04ee84d26811127ee4fa1e1c4aafa4c38ff443ff02636d6bab19c90fe8b436` |
| observe.py | `0f61fa440d1406b4712dd65ae50d9cf3cbe1c86dd11040d100a6bc59d699acbb` |
| ProbeFile.cs | `6196a22b56014371b3200eaf5190c3a44801fc3d112a20f255b9b81d9844f36d` |
| AppendWorkload.cs | `49752412bc99c8ff4cfb231522c077350dc2b948768899b2a00bd631930a9c80` |
| Workspace.cpp | `59ef9843080257e28b663e17163f5a0677b19464285a0799eaa169f25cd68bfe` |
| Workspace.vcxproj | `84d3c754f8685fda510be7869441f86e36fd55777217675b39f0a203316d8cae` |

The initial Windows setup refused a Linux source path with OS error 3.
The Linux initializer ran on that source directly before sealing the
master. A separate one-file, untimed observation fixture established
the daemon PID and template layout. The built-in host refused removal
after unmount and the daemon retired on idle. It was never used as a
sample. The first pair's failure is retained above and in the local
ledger. No arm was repeated.

[Compiler receipts](compiler-observations.txt) include the published
Commits and the hashes read on remount. The original BS and BF files
contain both CRLF and LF from the Windows and Linux processes. Their
SHA-256 values are
`3146a222387ffa004188d87e7fad1f1afb32cb6d483c9f6f678b475807933b75`
and `58bb487fe98a70924e21cc3d38614cfe647e52c3dc53da0eec53b0d654e5f5a1`.
The checked-in copies normalize only line endings.
The LF-normalized BS and BF SHA-256 values are
`daa8b8668727c0fd8a8df0d76e39df480877a9e1439411617e0895356972542a`
and `c47dcd0286e112761d9cde51e7ca1aa5a747c7afb8a0151cfd37df3e038f5117`
for each body, including its final newline and excluding the bracketed
case label.
