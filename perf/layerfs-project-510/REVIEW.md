# Issue 510 implementation and supplemental review

Reviewed source in dev/layerfs, branch finish510-dec29
`120266abfe0b06b03e046088b38fc3f294fd0728abfe704eea8174c8226586c103`.
Base main `32c0d2e0c96cc2d1e5cf1b73e0172f13987921c75978d78a0cb51071207f0c0d2b`.
The evidence branch adds only perf files. Production lines 298506 to
298566 (engine +20 and control +40).

## Local integration review

Local publication was requested by the owner. The supplemental reviews
include review-510-dec29-3 on the product head named above, with 139 tests
passed and one ignored. The project requires a separate user-opened agent
session before a formal upstream PR. No GitHub submission is part of the
local merge. Compression workspace reuse (#519) stays deferred.

The compared open PRs are independent of the current local build. For
layerfs#1693 (abf5b384), adapt the new verify_payloads caller of
run_observed before integration. The new signature takes cancellation and
release state and the closure returns BackendError. Preserve the blob
selection in the PostgreSQL route and check snapshot reader cancellation
with the hybrid backend. For #1464 (0580f8ed), retain the glob-only boolean
omitHiddenCount handling when reconciling allowlist tests. For #1661
(73a42ffe), retain the repair suggestions and their original guards. These
are hunk and caller reviews, not builds of those PRs together.

Additional blocked-query cancellation evidence is in the sibling
layerfs-project-510-pg directory. All 120 local PostgreSQL 17.12 probes
passed. Median cancellation latency was 24.14 ms on main and 24.09 ms on
the candidate, within the baseline spread. The active verification relay
was observed on both builds and ended before return. Voluntary context
switches proxy for wake-ups. No claim about remote servers, compaction or
actual network trip counts. Upgrade and worker cancellation redesigns
remain separate from the diagnostic path.

See memory.json and memory.py for the longer runs. The tests below were
performed before adding these evidence files. The program sources are
unchanged from the tested product head.

## Worker memory

Run python3 -B memory.py /absolute/path/to/layerfs next to calls.py in
a disposable Linux sandbox with a release CLI. Add --long for fixed-path
writes. Each run starts a fresh loopback worker and SQLite store, then
checks exported content hashes. memory.json stores pairs in baseline,
candidate order for run and fixed, and baseline twice for noise and ref.
For 160 distinct 1 MiB writes use serial pairs (AB, BA, AB after three
AA pairs). For 600 writes alternating two 1 MiB payloads on one path use
six concurrent workers per group. The initial concurrent pair is kept
separately and excluded from the medians.

Across three pairs, median peak RSS fell from 60.11 to 53.00 MiB on
distinct paths and 10 s idle RSS from 47.98 to 42.39 MiB. Both stores
grew throughout. On one path median peak fell from 50.27 to 47.00 MiB
(6.5%, compared with up to 5.6% variation within baseline pairs).
Idle RSS at 60 s was essentially unchanged at 38.68 vs 38.83 MiB.
These bounded runs measure memory only and cannot establish a leak-free
steady state.

## Findings and fixes

- S2 on intermediate 12ca69e497fb61. An independent PostgreSQL 17 proxy
  delayed a CancelRequest until a new audit waited for a lock, cancelling
  the new operation. ROLLBACK acknowledgement on the original socket
  cannot establish delivery of cancellation on the second socket.
  12fdeb35567dc4 quarantines sessions after wire cancellation. No replay
  or automatic redial. 12c306ed742fe6 checks a pre-set stop before BEGIN
  and corrects two successful release messages to claim only rollback.
  Both delayed-packet checks passed on the revised build, including a
  delayed original cancellation while a fresh reader was blocked. The
  reviewer used the author's scratch Sandbox after Store contention.
- The caller's borrowed PostgreSQL flag cannot be stored in returned
  diagnostic handles or shared as owned state by snapshot readers. The
  relay remains scoped to the admitted operation. Prior preflight
  borrowing remains. A pre-set stop issued no SQL, and a fresh or absent
  flag succeeded on the same healthy handle. Test server PostgreSQL 17.12.
- Owned worker decode takes the first args field. An explicit op retains
  precedence. The streamed writer still owns its header. Unknown file
  methods are refused after target and blocked checks but before lease
  acquisition. Engine dispatch and worker read permission stay independent.
- The host preflight counts JSON bytes with existing decoded-budget rules.
  The encoder supplies canonical errors on rejection. No generation patch
  or extra credential buffer. An independent probe on review-510-dec29-2
  at 12488fc92cc37f matched the encoder in 456 cases, including control
  characters, integer limits, base64, depth and field counts. The
  follow-up removes temporary decimal strings. Host and guest feature
  checks passed on Linux.

## Verification

- Release builds in separate target directories. One initial attempt
  reused the baseline executable and was discarded before comparison.
  CLI help and invalid-input output matched. Public table_json() matched
  in all 73368 bytes (SHA-256
  758fdff0cf329b2e4bbd48e12d2ee4074ebf8cdcc19bc25d82d55e89c4d2e0f8).
  Both mixed-version worker directions exported identical input data.
- Formatting, workspace Clippy with warnings denied and retired-name scan
  passed. The scan enumerated mounted files because the Store has no Git
  index. Five programs ran 20 times each (machine worker, service families,
  Store route, persistence diagnostic and PostgreSQL diagnostic). The
  route repeat needed the helper's ext4 TMPDIR since tmpfs is refused.
  Live PostgreSQL was separate from these repeats. Eight live cancellation
  checks passed. No full live PostgreSQL suite, remote cancellation latency,
  native macOS, or long-run idle memory qualification.
- Final full run, 291 programs, 5919 passed, 269 reported failures, 59
  ignored. Three repeated failure lines came from nested daemon tests.
  Of 266 distinct failures, 265 names matched the saved baseline. The
  additional storage/save unsettled_restore damage check passed alone.
  The program rerun failed two other checks. Running on baseline main
  failed three different unsettled_bases checks. The identical Save test
  binary had SHA-256
  60bdb628bf1fa577f1450a3702dc9c69c6d2de1b45d9aed09b08fc9129225bec
  on both trees. No core sources changed. The suite remains red.
