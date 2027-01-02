# Commit

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Capturing a Workspace's published frontier, constructing it, publishing a Commit (merging with a moved head) and installing the new base.

| | |
| --- | --- |
| Layer | [Engine](../README.md) |
| Crates | `layerfs-vfs`, `layerfs-store-service`, `layerfs-overlay` |
| Source | [`layerfs-vfs/src/construction`](../../../../engine/crates/layerfs-vfs/src/construction), [`layerfs-vfs/src/binding/install.rs`](../../../../engine/crates/layerfs-vfs/src/binding/install.rs), [`layerfs-store-service/src/store`](../../../../engine/crates/layerfs-store-service/src/store) (`commit*.rs`, `captured.rs`, `pipeline.rs`, `producer.rs`, `settle.rs`, `bind.rs`), [`layerfs-overlay/src/generation/capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| Uses | [Workspace](../workspace/README.md), [Overlay](../overlay/README.md), [Store](../store/README.md), [Core: Compare and merge](../../core/compare-and-merge/README.md), [Core: Physical storage](../../core/physical-storage/README.md), [Core: History](../../core/history/README.md) |
| Used by | [Daemon](../daemon/README.md), [Store calls](../store-calls/README.md) (SDK `file.*` writes) |
| Flows | [A Commit](../../flows/commit.md), [Fork and merge](../../flows/merge.md) |

## Picture

```text
 any process          Workspace overlay file          global Store
 (no Exec needed)     (one per Workspace)             (one writer)
    | write, rename   +---------------------+
    +---------------->| active gen G        |
                      +----------+----------+
 1 capture: seal G, open G+1     |
                      +----------v----------+
                      | captured gen G      |--CapturedReader--+
                      +---------------------+                  |
 2 construct: Store construct pool (up to 4)   +---------------v--+
   CapturedNamespace --- queue, 32 msgs ------>| Save (Commit     |
                                               | thread)          |
 3 head read, merge if moved, Save::finish     +--------+---------+
 4 lane: head re-read, in-lane merge,                   |
   commit_branch (one history transaction) ------------>| history row
 5 install: base := new root; G retired;                |
   rows of G+1 stay on top  <---------------------------+
```

`BoundWorkspace::commit_admitted` runs every phase on the Commit thread; each
phase is a telemetry child (`uptodate.state`, `capture`, `producer`, `begin`,
`construct`, `head`, `merge`, `finish`, `validate`, `lane`, `head.lane`,
`live`, `publish`, `install`; a merge adds `merge.changed`, an in-lane
step `merge.lane.changed`, and a fused Commit `publish.fused`).

After the first Save, the Commit thread advances the same candidate through
the remaining head checks. A definite fused miss checks once before the lane.
The lane checks once for any intervening change. Each move gets a separate
Save, counts from the preceding result to the untimed merge root, records
directory bindings and checks changed serials against the stored result.
An early validation can be reused only for the same head, base, effective
root, scope, profile and candidate. A conflict skips publication.

A Commit over its bound head is fused (#768 stage 2,
[`fused.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/fused.rs)):
step 3 reads no head and `Save::finish_prepared` holds the Save's last
publication (the Commit's own reads until then, the logical count and the
binding hints, see it whole: the Save's Storage handle serves it from the
batch itself, `read/held.rs`); after validation, that publication, the binding hints and
`commit_branch` are one write transaction (`layerfs_persistence::Committer`:
one `BEGIN IMMEDIATE` on SQLite, one pipelined message on PostgreSQL, see
[Fused Commit](../store/postgresql.md#fused-commit)), which asserts the
bound head. A definite race refusal (the head moved, another writer stored
one of the publication's objects, the Commit identity exists) wrote
nothing: the held publication and the hints are published on their own
(phase `Finish`, no intent: a lost reply there folds back as a failed
`finish` does) and the Commit continues from step 3 in the same call, once:
the head read and, if it moved, the merge before the lane in a Save of its
own, then step 4. The fused transaction and that fallback carry the
Commit's one attempt (`CommitMeta::attempt`, #776 R1): the fused insert
writes it with the Commit, and the fallback publishes under the same one,
since the race wrote nothing. Look up a lost reply by attempt ID.
A miss leaves the outcome unknown. An unknown outcome never continues, and neither does a
race refusal whose session lost a later reply (a definite `Conflict`). A
Commit whose new bindings pass one hint transaction (4,096 rows) publishes
its tail, then its hints, then attempts the Commit alone fused. A bounded
PostgreSQL captured tail can use the existing generation-fenced writer
flight. It compares first winners and settles the held Save before the
first binding write. Only a Commit that is not forced, names
no other `--expected` head, and whose construction kept its whole built set
(`ConstructedObjects::covers`) is fused; every other Commit takes steps 3
and 4 as drawn.

| Phase (`CommitPhase`) | Lock held | Source |
| --- | --- | --- |
| `Admission` | `committing` flag, whole Commit | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs) |
| `Capture`: UpToDate check, capture | Workspace lock, one short job each | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs) |
| `Begin`: take the producer `Storage`, carry its resolved pages until the Commit ends (`Storage::carrying_pages`, #1409), `begin_save` | none | [`producer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/producer.rs) |
| `Construct`: captured namespace, head read, merge | Workspace lock per job only | [Construction](construction.md), [`merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs) |
| `Finish`: `Save::finish`, logical size and the changed directories in one walk, binding hints (those directories read a window at a time, #810), then the lane | none, then the publication lane | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs), [`hints.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/hints.rs) |
| `Validate`: `checked_base`, `prepare_base_install`, from the objects construction built, else through the Workspace reader; the install gets the ordinary client | none (before the lane); again in the lane only after an in-lane merge changed the candidate | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/run.rs), [`install.rs`](../../../../engine/crates/layerfs-vfs/src/binding/install.rs) |
| `Publish`: `commit_branch` | lane; one history write transaction | [`graph/commit.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/commit.rs) |
| `Publish`, fused: held publication, hints and Commit | one write transaction that takes the Store shared + per-Branch advisory keys (PostgreSQL) or the writer lock (SQLite) itself | [`fused.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/fused.rs), [`graph/fused.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/fused.rs) |
| `Install` | Workspace lock and base write lock, one job | [`install.rs`](../../../../engine/crates/layerfs-vfs/src/binding/install.rs) |

## What it does

| Behaviour | Detail | Source |
| --- | --- | --- |
| What is captured | Every change a filesystem request already published to the overlay, from any process, whatever launched it and whether it still runs. No Exec, command or process identity enters capture; stdout and stderr are not captured unless written to a file in the Workspace | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |
| Writeback mount: drain first | For a Workspace mounted with the kernel writeback cache, the daemon drains before the Commit runs (after admission and the NFS flush): every linked file the mount holds open for writing is opened read-only through the mount, its inode checked, `fsync`ed and closed, so the kernel's dirty pages are published WRITEs before the capture. A path that is gone or names another inode refuses `Busy` at `commit:drain`; then a write-out WRITE the daemon refused since the last Commit, or a failed `fsync` of this drain (not tried again; the other files are still drained), refuses it `Failed` at `commit:writeback` (up to 16 paths and the count), publishes nothing and clears that record ([FUSE](../kernel-routes/fuse.md#writeback-mounts)). The drain is a `drain` timing report. `CommitOptions::writeback` is set for that Workspace | [`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs); see [FUSE](../kernel-routes/fuse.md#writeback-mounts) |
| Capture | `Overlay::capture` copies no rows: `active` G becomes `captured`, G+1 becomes active, `captured_revision` is frozen, dirty counts restart; `base_root` is unchanged until install | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| Capture readiness | Waits (lock released) while earlier reply attempts are unrecorded or a failed capture is still folding back; mutations arriving meanwhile queue behind the capture (`behind_frontier`), so the frontier is finite. A wait is readiness, not a retry. If a [maintenance step has failed](../overlay/lifetimes.md#maintenance), no step runs after it, so a capture behind a fold-back is refused, waiting or new, with the retained cause (`OwnerError::MaintenanceStopped`); only a step refused for lack of space is tried again, once by each new capture, so a Commit works again once there is room. When it is refused: nothing is captured, the Commit fails with no custody and the fold stays unfinished (never `UpToDate`). Unmount still ends the Workspace | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs), [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs), [`state.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/state.rs) |
| Captured reads | `OverlayCapturedNamespace` and `OverlayCapturedRuns` over the `CapturedReader`: pages of at most `PAGE_ROWS` rows in key order, run windows of at most `READ_WINDOW`; later active writes cannot change them | [`captured_namespace.rs`](../../../../engine/crates/layerfs-vfs/src/ports/captured_namespace.rs), [`captured_namespace.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/ports/captured_namespace.rs), [`captured_runs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/ports/captured_runs.rs) |
| No change, head unchanged | `UpToDate` with no capture, Save, lane or install: no dirty rows, no capture or consolidation, base root equals the bound root, no pending conflict, head and base Layer unchanged; with `expected`, another head is `HeadMoved` here too | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs) |
| Candidate equals the head's root | `commit_branch` answers `CommitOutcome::UpToDate`; capture, construction and Save ran and the base is still installed. No Commit record is created | [`graph/commit.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/commit.rs) |
| Head unchanged | `Committed` against the head the Workspace bound | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs) |
| Head moved, `force` false | `merge_candidate`: `merge_roots(base, ours, theirs)` in the Commit's own Save, before the lane; published against the head it merged with (`MergeReport`). Files whose content it changed from what the Workspace showed get the merge's time ([merge times](../../core/compare-and-merge/merge.md#workspace-commit-merge-times)), so a clean Workspace that takes in new content publishes a Commit, and one that takes in none answers `UpToDate` | [`merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs) |
| Head moved again before the lane | `merge_in_lane`: only what landed in between, with its own Save, at most `LANE_MERGE_PATHS` serials (files whose inline mode or time alone changed: 8 times as many); the `.lww` rules are the pre-lane merge's when every rule file's kind and content root are unchanged at the head, loaded again otherwise. What it brings in gets its own merge time. When the head it merged with predates a `project.hide_path`, the hidden entries are first taken out of that head's tree, in the lane, which `LANE_MERGE_PATHS` does not bound ([merge records](../../core/compare-and-merge/merge.md)) | [`merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs) |
| Merge conflict | Nothing published; the merge with marker blocks becomes the local base, `PendingMerge` is kept and the history binding moves to the head. A conflict found before the lane never takes it; one found by the in-lane step releases it before validation and install. Only a publication holds the lane. The daemon's conflict report carries each conflict's kind as one value of `KINDS` (layerfs-protocol `daemon/commit.rs`); `attribute` (#1395) is the tenth, and a reader older than it refuses a report holding it with `conflict kind`, as one older than `too_large` (#1265) does | [`merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs), [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs) |
| `force` with a moved head | Skip the merge. Keep the captured parent and pin the head read before taking the lane as `required_head`, even without `--expected`. The transaction checks it before publication. If it still matches, `displaced` names that head. Another advance causes `HeadMoved` and leaves local changes intact | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs), [`graph/commit.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/commit.rs) |
| `expected` (`--expected`) | `CommitOptions::expected`, the node the Branch must answer as its head, is checked when the head is read (another head: `HeadMoved` before any merge) and travels in the publish intent as `CommitRequest::required_head`, checked again inside `commit_branch`'s transaction. A head that moves again before the lane is not merged with; the publication refuses it. With `force`, only that head is displaced | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs), [`graph/commit.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/commit.rs) |
| Relink (unlink and re-create with equal bytes) | A fresh chunked file whose overlay digest names an already saved root reuses it (`files_reused`); others are built and `record_file_digests` stores their digest. Files below the Store's `small_file_threshold_bytes` are rebuilt to the same object id | [`digests.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/digests.rs), [`digest.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/digest.rs) |
| Install | `prepare_base_install` rebinds the base to the new root without a tree walk; after publish, `install_prepared_base` waits for `base_readers == 0`, then `Overlay::install` sets `base_root`, `installed := G`, `captured := None` and queues `RETIRE` of G, in one SQL transaction | [`install.rs`](../../../../engine/crates/layerfs-vfs/src/binding/install.rs), [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| Rows written after the capture | Untouched by the install of the Workspace's own root; still the top of the effective view. A Commit saves every captured change, a time-only one included (layerfs-project#387), so no captured row is carried past install | [`generation/install.rs`](../../../../engine/crates/layerfs-overlay/src/generation/install.rs), [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| Rows written after the capture, merged install | A G+1 row holds absolute facts (size, inherited cutoff, link and entry counts, inherited bits) computed against the old base, so a merge must not change what it covers. Before publishing a merge (or installing a conflicted one) the Commit takes a `MutationHold` (the Workspace's mutations wait; reads and other jobs run), lists the serials whose value differs between its candidate and the merged root (`merged_changes`, the in-lane step's added), and probes the active rows for each changed serial (`active_overlap`: two index seeks per serial, in owner jobs of 512 serials, so the work follows the merge, not the rows written since the capture): an inode row of a changed serial, a name binding under a changed directory, or an [orphan](../overlay/lifetimes.md) held under a serial the merge would restore, refuses the Commit `LiveConflict { paths }` (code `Busy`). The same probe runs first before the lane, unheld, over the first merge's serials (for a fused attempt that raced, over its fallback's merge), so an overlap already present refuses without taking the lane (#776 R3). Nothing is published, the capture folds back and the next Commit takes those rows too. Without overlap the hold lasts through publication and install. It ends before the daemon's kernel invalidation: a held FUSE mutation keeps its directory's inode lock (create, unlink, rename) or locked pages (write) in the kernel while it waits, and `inval_entry` and `inval_inode` wait for those, so a hold kept through invalidation would deadlock. A hold could not fix an `O_APPEND` offset either: the kernel takes it from the size it caches, which invalidation does not change; the FUSE adapter places those writes at the Workspace's end instead (#776 R4, see the next row). For a writeback Workspace (`CommitOptions::writeback`) both checks also refuse when the kernel references (a lookup with a count, or an open file of the mount) a changed serial that is a regular file in our root or the merged one (`kernel_referenced`, one owner job per 512 serials; only the referenced serials are read from the two roots, inside the lane for the held check): its cached pages and size could not be corrected by the install. Before the unheld check refuses for such files alone, the daemon's notifications (`KernelNotices`, `BoundWorkspace::with_kernel_notices`) invalidate every name the kernel gave all of them (untruncated, in owner jobs of 512 serials; only the refusal names at most 16), when none is open, and waits at most 100 ms for their references to go. The hold does not stop a first LOOKUP, so the install's owner job checks the references again (`PreparedBase::kernel_checked`: the changed serials the kernel references that are regular files, known by their recorded kernel names, other than those the held check allowed); a reference found there refuses the install `LiveConflict` with nothing installed: the Commit stays published. The same call folds the capture back onto the old local base and reports the known publication and refusal. If the fold and releases succeeded, the next ordinary merge uses the capture's own candidate root (`PendingMerge::merge_base`, kept with the local base like a conflicted merge's root, not derived through markers: a candidate is above the frontier), so the publication is not counted twice and another Workspace's later delete or revert of the capture's change is kept (a content `Conflict` keeps both sides; no late byte is dropped). That Commit's metadata still records `merged_from` as the head the Workspace was bound to before the fold-back (the original Commit's expected head), not the base the merge used: the candidate root is no Commit, so it has no identity to record there. Paths an earlier conflicted merge left stay in the pending record and are still checked for markers. A later Commit drains its own dirty pages before capture. The fused attempt is skipped while a fold-back merge base is pending. Rows of unchanged serials stay valid: the merged root holds the same value for them | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs), [`inodes.rs`](../../../../engine/crates/layerfs-vfs/src/construction/namespace/inodes.rs) |
| Kernel caches before a merged install | The names of the files the merged root no longer has leave the kernel before the lane (`announce_removed`, phase `live.removed`), so that it looks their paths up at every open from then on ([fuse.md](../kernel-routes/fuse.md#files-a-merge-removes)). Those that the in-lane step removes beyond them go with the lane released, which is then taken again at the same head (`live.removed.lane`); a head that moved refuses the Commit `LiveConflict`. Without a merge nothing is sent | [`live.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/live.rs) |
| Kernel caches after install | Own root installed: nothing sent, the visible tree is unchanged. A merge root: the visible tree changes where the merge changed it (no row written after the capture covers that); the daemon invalidates the entries that differ (`stale_after_install`, including both serials of a replacement for Workspace status), except inodes the kernel does not reference, before it answers, and first waits for the LOOKUP answers on their way ([fuse.md](../kernel-routes/fuse.md#late-lookup-answers)), after the `MutationHold` ended (a hold kept through invalidation would deadlock). Invalidation expires attributes but leaves the kernel's cached size, from which it resolves `O_APPEND`; the FUSE adapter therefore writes every `O_APPEND` WRITE at the Workspace's end and drops the inode's pages after the reply when the kernel's end differed, so a descriptor opened before the install, or an appending open after it, no longer overwrites merged bytes (#776 R4, [fuse.md](../kernel-routes/fuse.md#writes-and-o_append)). A read-modify-write whose read preceded the install can still write pre-merge content back: that writer is concurrent with the merge | [`invalidate.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/invalidate.rs) |
| Cache admission | Objects the construction staged enter the shared object cache only in the `published` callback; every other path drops them | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |
| SDK `file.*` writes | Same route through a private Workspace, `CommitVia::Files` | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/change/run.rs) |
| Where a control Commit runs | On the daemon's control thread, which keeps the Save and accepts what the producer builds; the producer runs on a thread of the Store's construct pool (up to 4 long-lived threads, started lazily as concurrent Commits need them) | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs) |

A merge reserves fresh inode serials `MERGE_SERIALS` (64) at a time. Merge
rules and markers are in [Core: Compare and merge](../../core/compare-and-merge/README.md).
On a default mount, dirty shared-mapping pages the kernel has not yet sent as
WRITE are not published, so they are outside the capture; a command's exit is
not a flush fence for mappings or descriptors it handed on. On a writeback
mount the drain before the Commit writes the pages of every file open for
writing out, mapped stores included.

[`src/store/install.rs`](../../../../engine/crates/layerfs-store-service/src/store/install.rs)
is a different install, placing a sealed Store file into a project volume; see
[Project Init](../project-init/README.md).

### Custody and settle

```text
 capture --> acquire_captured_reader(capture, request = generation)
         --> acquire_operation(request) --> construct ... outcome known
         --> release reader, then operation owner --> answer --> reclaim

 failure --> unsafe local state or unknown publication? --yes--> Broken
         --> publication known and no safe writeback fold? --yes--> Broken
               | no      (before Publish only local uncertainty counts)
             capture taken? --no--> locally_settled
               | yes
             resolve_failed(capture) --ok--> locally_settled
                                     --err-> local_error kept
```

| Owner | Released when | Source |
| --- | --- | --- |
| Admission flag | Success, or a `locally_settled` failure with no retained owner | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |
| `CapturedReader`, then `OperationOwner` | After the outcome is known, in that order; nothing is released on `Drop` | [`reader.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/reader.rs), [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |
| Captured generation | Install, or `resolve_failed` after a definite nonpublication or safe writeback refusal: it becomes the consolidating generation and maintenance folds its rows back under the active one; an active row for the same name or inode wins | [`failed.rs`](../../../../engine/crates/layerfs-overlay/src/generation/failed.rs) |
| Readied maintenance | Not run by the releases; the daemon calls `BoundWorkspace::reclaim` after it sent the answer, else the Workspace's next job that is no observation hands it over. Either way the [reclaim thread](../overlay/lifetimes.md#maintenance) runs it and no call waits for it | [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |

`CapturedConstruction` is the receipt: the reader or owner not known released,
the work counted and the release error that stopped the sequence
([`outcome.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/outcome.rs)).
`CommitFailure` carries `phase`, `intent`, `capture`, `prepared`, `saved`,
`published`, `locally_settled` and any local settlement error.

| Failure kind | Daemon activity | Next Commit | Source |
| --- | --- | --- | --- |
| Definite, settled, owners released | `Idle` | Admitted | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| Published writeback merge, installation definitely refused and capture folded back | `Idle` after releases | Admitted with the second merge base | [settle.rs](../../../../engine/crates/layerfs-store-service/src/workspace/commit/settle.rs) |
| Publication known but local settlement unsafe | Broken | Refused | Same |
| Unknown publication | Broken | Refused | Same |
| Control reply lost: the daemon expired or reclaimed the request, or the socket closed, before the reply was delivered ([Daemon](../daemon/README.md#connections)) | `Committing` while running; the Commit route settles the entry per the rows above before building and attempting to deliver the reply | Another Commit is refused `Busy`. Unmount can revoke publication authority while an authorized transaction may still publish. | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs), [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs), [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |

`CommitFailure::uncertain()` depends on the phase. `commit_branch` is the
only write that publishes, so before the `Publish` phase nothing in history
can have changed: a Store, Content or History failure there (a merge-stage
Save read, a logical count, binding hints, removals, an unknown Storage
error from `Save::finish`) is a definite nonpublication, folded back with
`resolve_failed`, and the reply's code is `Failed`, not `Unknown`. Only local
uncertainty keeps custody there (`CommitError::locally_uncertain()`: an
uncertain or quarantined overlay, an uncertain owner job, a poisoned binding
or port). From the `Publish` phase until the answer is known,
`CommitError::uncertain()` decides. A merge-stage failure reports the Save's
own failure (`Save::take_failure`) as its first cause when there is one.

### Terminal disposition

The original Commit alone owns its local result. No later Commit or writeback
unmount reads an old request or installs its root. Unknown publication,
uncertain local state and incomplete owner release close the bound overlay
connection. The Workspace is Broken. Kernel pages and uncommitted edits can
be lost. Check the attempt ID in project history before discarding. A missing
row does not establish nonpublication. PostgreSQL writer quarantine and
backend settlement remain Store responsibilities.

A confirmed writeback publication whose installation definitely failed
before changing local state can fold the capture back in that same call.
Its original reply keeps the known publication and the local failure.
The old local root remains, with marker tracking and verdicts. The captured
candidate becomes the next merge base so a subsequent edit or deletion on
the Branch is respected. Fold or release failure breaks the Workspace.

## Invariants

| Rule | Enforced by |
| --- | --- |
| One Commit at a time per Workspace; a second never queues an implicit capture | `committing` compare-exchange in `admit_commit`, else `CommitError::InFlight`: [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs) |
| One construction producer per Commit, on a thread of the Store's construct pool (at most 4 threads); one `Storage` handle and one Save on the Commit thread | [`producer.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/producer.rs), [`pipeline.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs); see [Construction](construction.md) |
| Construction reads only the capture, never later active rows | `CapturedNamespace` binds the reader's root: [`driver.rs`](../../../../engine/crates/layerfs-vfs/src/construction/driver.rs) |
| No Workspace lock across construction or Store I/O | Every overlay call is one short owner job: [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| Short holds: work that grows with the Commit (Save finish, logical count, binding hints, first merge, validation) runs before the lane. A fused Commit writes its last publication (within the publication bounds) and its hint rows inside its one transaction; they were built before it | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs) |
| A fused attempt is made once; a race refusal continues on the separate path once, never resending the message; an unknown outcome or an epoch `Conflict` has no fallback; after a definite refusal the Save's unused ids go back to its handle and the ordinals to the Store with the failed Commit (`PreparedTail::refused`), after an unknown one they are lost | [`fused.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/fused.rs) |
| Content, Storage and Persistence are shared with Init; no Commit-only encoder | Objects go to `Save::sink`: [`captured.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/captured.rs) |
| Install keeps later mutations and changes only base root, floor and captured state; a merged install is refused while any later row overlaps what it changed | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| A Commit that holds a SQLite Store's lane opens no connection: opening one takes that same lane, so it would wait for itself. What it reads under the lane comes from the writer's own connection or the control reader, open since the Store opened | `ports_in_lane`: [`ports.rs`](../../../../engine/crates/layerfs-store-service/src/store/ports.rs); [`lane_reads.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/lane_reads.rs) |
| Root inode identity never changes at install | `validate_candidate` refuses "candidate changes root inode identity": [`validate.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/validate.rs) |
| A lost reply does not remove a published Commit | Publication is one history transaction; `published` is kept and blocks the next Commit: [`outcome.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/outcome.rs) |
| No retry, replay or guessed outcome | `settle_failure` folds only a definite nonpublication or a known writeback publication after a definite local refusal: [`settle.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/settle.rs) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Second Commit on the same Workspace, including while an earlier admitted Commit is still `Committing` after its caller lost its reply | Control code `Busy`: `CommitError::InFlight`, or admission `Workspace control operation active` | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs), [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs), [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs) |
| A capture already held | `OverlayError::CaptureInFlight` | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| Captured page | `PAGE_ROWS` = 1,024 rows | [`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs) |
| Head moved again after the merge | Up to `LANE_MERGE_PATHS` = 1,024 serials merged in the lane, and as many inodes of new content stamped (files whose inline mode or time alone changed, and files and names the stamp compares: 8 times as many), else `CommitError::LaneMerge { paths, limit }`; nothing published. A file both sides changed is merged line by line in the lane only within `MAXIMUM_TEXT_BYTES`; past it but within `MAXIMUM_MERGE_TEXT_BYTES`, `CommitError::LaneText { bytes, limit }` (`Busy`, nothing published; the next Commit decides it before the lane, #1265) | [`merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs) |
| Paths listed for a conflict | `written` includes paths whose own metadata the conflicted merge changed, including directories. A conflict found in the publication lane finishes saving the merged root and releases the lane before comparing it with the Workspace's candidate for this list. `WRITTEN_PATHS` = 4,096 (`written_truncated` when cut). | [`merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs), [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs), [`root_changes`](../../core/compare-and-merge/README.md) |
| Marker blocks still present | Before entering the publication lane, Commit checks the candidate at the pending conflict paths and for the files the merge marked (`PendingMerge::marked`), which it follows by inode and by name in their folder, so a rename or another hard link does not hide a block; a refusal names the path a file has now, when it is found in the folders listed, and is remembered for the next check. The check reads oversized files in bounded windows. A complete marker block refuses the Commit with `CommitError::Markers` and publishes nothing. `PendingMerge::verdicts` remembers both verdicts by content root (#272): seeded by the merge from the bytes it wrote (`MergeReport::verdicts`), then replaced by each check's for the same conflicted paths, so a retry whose conflicted files are untouched is decided by path lookups alone. A marked file at no known path is named by listing up to 4,096 folders, on a refusal only. The check copies the paths, files and verdicts under the pending lock and scans after releasing it; no Store read holds the lock. A fold-back keeps them with the paths. | [`merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs), [Compare and merge](../../core/compare-and-merge/merge.md) |
| Writeback mount: a file open for writing that the drain cannot reach at its live path | `Busy` at `commit:drain` naming the path; nothing captured | [`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs) |
| Writeback mount: a file open for writing renamed or linked after the drain listed the writable files | `OverlayError::RenamedWhileOpen` at capture; nothing captured or published; code `Busy` ([FUSE](../kernel-routes/fuse.md#writeback-mounts)) | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs), [`writeback.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/writeback.rs) |
| Writeback mount: write-out WRITEs refused since the last Commit, or a drain `fsync` that failed | `Failed` at `commit:writeback`, up to 16 paths and the count; nothing captured; the record is cleared. Unmount discards the record ([FUSE](../kernel-routes/fuse.md#writeback-mounts)) | [`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs) |
| Rows written after the capture overlap a merge (or, writeback, a changed regular file is kernel-referenced) | `CommitError::LiveConflict { paths }`, at most `LIVE_CONFLICT_PATHS` = 16 named; code `Busy` (nothing published when caught before publication; a writeback install refusal after publication folds back in the same call or breaks the Workspace) | [`live.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/live.rs), [`merge.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs) |
| Moved head without merge | `HeadMoved` from `commit_branch` unless force names the exact head being displaced | [`graph/commit.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/commit.rs) |
| Base sources still open at install | Install waits; `OverlayError::BaseSourcesPending` if called unready | [`capture.rs`](../../../../engine/crates/layerfs-overlay/src/generation/capture.rs) |
| Install failed after publish | `OwnerError::Install` with the `PreparedBase`, never replayed; `CommitFailure.published` is `Some`; activity `LocalFailure` | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| Uncertain outcome | `CommitFailure::uncertain()` true, code `Unknown`; custody kept | [`outcome.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/outcome.rs) |
| Concurrent Commits on other Workspaces | Correct: up to 4 Workspaces construct in parallel on the Store's construct pool (further concurrent Commits wait in FIFO order), and their publications are serialized by the publication lane; not the optimized case | [Construction](construction.md), [Store](../store/README.md) |
| A fused request too large for one message | `Fused::Overflow`, nothing sent: the tail and the hints are published first, then the Commit alone is attempted fused | [`fused.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/fused.rs) |
| New bindings past one hint transaction (4,096 rows) | The tail is published, then every binding recorded, then the Commit alone is attempted fused; no hint row precedes its objects | [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/run.rs), [`hints.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/commit/hints.rs) |

Captured input is paged. Private namespace and current file records grow
on demand. There is no fixed per-Commit byte ceiling. Many simultaneous
changes can exhaust memory even though each page is small. A reported index
allocation failure returns `Capacity` before publication. The OS can also
terminate a process under memory pressure. Post-Commit [heap reclamation](../daemon/README.md#giving-memory-back)
reduces idle resident memory. It cannot reduce peak demand during Commit.

## Demonstration

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`commit.rs`](../../../../engine/crates/layerfs-daemon/tests/mounted_commit/commit.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test mounted_commit` | Linux, `/dev/fuse` and mount privilege | Ordinary processes change every entry kind through a FUSE mount; the Commit read back from a fresh mount equals the tree the mount showed; `UpToDate`, five incremental Commits, shared-mapping writes |
| [`conflict_markers.rs`](../../../../engine/crates/layerfs-daemon/tests/mounted_commit/conflict_markers.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test mounted_commit conflict_markers` | Linux, `/dev/fuse` and mount privilege | An oversized conflict file keeps the Branch head fixed until its markers are resolved. A subsequent Commit publishes the exact resolved bytes. |
| [`concurrent_commits.rs`](../../../../engine/crates/layerfs-daemon/tests/store/concurrent_commits.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test store concurrent_commits` | any (no kernel mount) | Stale Workspaces merge with the current head; one shared path gives one conflict |
| [`lane_merge.rs`](../../../../engine/crates/layerfs-daemon/tests/store/lane_merge.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test store lane_merge` | any | A Commit landing while another waits for the lane is merged in the lane; over the bound is `LaneMerge`; a text past 1 MiB is `LaneText`, then merged by the next Commit, and past 8 MiB is `too_large` |
| [`namespace.rs`](../../../../engine/crates/layerfs-vfs/tests/captured_namespace/namespace.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test captured_namespace namespace` | any | One captured reader becomes one complete root; mutations after the capture land only in the next |
| [`install.rs`](../../../../engine/crates/layerfs-daemon/tests/mounted_commit/install.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test mounted_commit install` | Linux, `/dev/fuse` | Installing the Workspace's own root sends no notification; the mount reads the same through open descriptors, caches and `O_DIRECT` |
| [`settle.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/settle.rs) | `cargo +1.85.1 test --locked -p layerfs-store-service --test commit settle` | any | A failure before publication folds back; local uncertainty keeps custody; a conflicted merge takes no lane |
| [`expected.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/expected.rs) | `cargo +1.85.1 test --locked -p layerfs-store-service --test commit expected` | any | `--expected` is checked inside the publication and by a clean Workspace's `UpToDate`; `--force` refuses a race after the head read and displaces only the observed head |
| [`merge_times.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/merge_times.rs) | `cargo +1.85.1 test --locked -p layerfs-store-service --test commit merge_times` | any | A file whose content a merge changed is newer than anything built before the Commit, live and in the Commit; other files keep their time; Workspaces that take each other's heads settle |
| [`live_merge.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/live_merge.rs) | `cargo +1.85.1 test --locked -p layerfs-store-service --test commit live_merge` | any | A merged install that overlaps rows written after the capture is refused `LiveConflict`, before the lane when the overlap is already there; one with no overlap publishes |
| [`fused_commit.rs`](../../../../engine/crates/layerfs-persistence/tests/history/fused_commit.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-persistence --test history fused_commit` | any; PostgreSQL cases need the URL | One transaction per fused Commit (one round trip warm on PostgreSQL); races, `StaleStore`, `Busy`, `Conflict`, a lost reply and a barrier cancelled between its lock and unlock (the leftover released, another writer proceeds), each writing nothing |
| [`round_trips.rs`](../../../../engine/crates/layerfs-store-service/tests/mount/round_trips.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-store-service --test mount round_trips` | any | Pinned per-session work of fused Commits; a merge Commit is one race refusal and one fallback |
| [`lost_before_lane.rs`](../../../../engine/crates/layerfs-store-service/tests/commit_race/lost_before_lane.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-store-service --test commit_race lost_before_lane` | PostgreSQL (SQLite has no such window: its publication runs in process) | A fused Commit's connection cut while its pack insert waits (before the lane row): a second Commit refuses without touching the remote backend, then explicit Store settlement ends the blocked insert |
| [`similar_tiny_files.rs`](../../../../engine/crates/layerfs-store-service/tests/commit_model/similar_tiny_files.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-store-service --test commit_model similar_tiny_files` | any; PostgreSQL half needs the URL | A Commit of many similar small files publishes once per preparation wave, not once per file (#810): pinned round trips, publications, records, depths and payload bytes |
| [`batched_directories.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/batched_directories.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-store-service --test commit batched_directories` | any; PostgreSQL half needs the URL | The base directory reads of [construction](construction.md#base-directory-reads-810-f3) are grouped: adding a file to each of 96 directories, again on the same Branch, and removing the 109-directory tree cost (construct, Commit) 11/26, 16/31 and 11/23 PostgreSQL round trips (110/125, 116/132, 123/135 before) and 8/41, 10/46, 8/35 SQLite statements (107/140, 111/147, 120/147); roots and stored bytes, inserted, reused and packs equal the ungrouped reads' on both backends |
| [`directories.rs`](../../../../engine/crates/layerfs-store-service/tests/commit_fault/directories.rs) | `LAYERFS_TEST_POSTGRES_URL=… cargo +1.85.1 test --locked -p layerfs-store-service --test commit_fault directories` | PostgreSQL | A dropped connection and a killed backend at every step (without `--all-steps` a fixed list of them) of a warm Commit touching two unread base directories, whose root pages are one locate (90 messages; 94 before): the `commit_fault_*` invariants hold |
| [`commit.rs`](../../../../engine/crates/layerfs-daemon/tests/store/commit.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test store commit` | any | Custody and settle by phase; unknown outcomes break only the submitting mount, and independent lookups find published attempts even under a later or forced head |
| [Retained write-out refusal](../../../../engine/crates/layerfs-daemon/tests/writeback_faults/nospace.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test writeback_faults nospace::nospace_kept_file_after_report -- --exact` | Linux, `/dev/fuse` and mount privilege | A kept file retains its accepted prefix. After the failed write-out has settled, one Commit reports it and the next publishes the prefix |
| [Fold-back of a published capture](../../../../engine/crates/layerfs-daemon/tests/writeback_faults3/foldback.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test writeback_faults3 foldback::foldback_own_published_files -- --exact` | Linux, `/dev/fuse` and mount privilege | An open at the install phase defers installation after publication. Fold-back preserves the later delete, rename and rewrite of the capture’s own files |

Run each under a wall timeout of at most 120 s.

## Pages

| Page | What it covers |
| --- | --- |
| [Construction](construction.md) | The captured namespace constructor, its operation records and outcome, and the one-producer pipeline into the Save. |
