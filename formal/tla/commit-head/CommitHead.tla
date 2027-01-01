---- MODULE CommitHead ----
EXTENDS Naturals, FiniteSets, Sequences, TLC

\* Models concurrent writers publishing Commits to a single LayerFS Branch:
\* - `file` calls (`filesystem/change/run.rs` + `guard.rs`):
\*     * `file_expected`: checks `--expected H` at bind only; commits with expected: None
\*     * `file_since`: checks `--unchanged-since C` at bind (on target region); later head moves merge
\*     * `file_create`: checks target path absent at bind; later same-bytes add merges, conflict refuses
\*       (conservative in this spec: sameRegionMoved rejects same-bytes concurrent add too)
\*     * `file_unguarded`: models an LWW/no-merge path that replaces target without 3-way merge
\*       (note: ordinary unguarded `file` calls on `main` still 3-way merge via commit_captured_identified,
\*        returning Conflict on overlapping edits; run.rs:153-168, 208-235)
\* - `workspace commit` (`workspace/commit/run.rs` + `history/graph/commit.rs`):
\*     * `ws_expected`: sets `required_head`, enforced inside `commit_branch`
\* - Publication serialization (`history/graph/commit.rs`):
\*     * `UseLane`: lane barrier serializes commit_branch read-check-advance
\*     * `UseAdvancePred`: `commit_advance_branch` SQL CAS predicate checks expected head

CONSTANTS
    Writers,
    Regions,
    NONE,
    MaxCommits,
    UseLane,
    UseAdvancePred,
    EnforceCreate,
    EnforceWsExpected,
    AllowFileExpected,
    AllowFileSince,
    AllowFileUnguarded,
    AllowWsExpected,
    CanonicalIdle

VARIABLES
    head,            \* Current Branch head commit id (0..MaxCommits)
    commitRegion,    \* commitRegion[c] = function [Regions -> 0..MaxCommits] (writer version at commit c)
    commitBase,      \* commitBase[c] = base head that commit c merged on
    filePresent,     \* filePresent[r] \in BOOLEAN (for --create)
    laneOwner,       \* Writers \cup {NONE}
    pc,              \* [Writers -> {"idle", "bound", "in_lane", "done"}]
    mode,            \* [Writers -> {"none", "ws_expected", "file_expected", "file_since", "file_create", "file_unguarded"}]
    target,          \* [Writers -> Regions \cup {NONE}]
    boundHead,       \* [Writers -> 0..MaxCommits]
    readHead,        \* [Writers -> 0..MaxCommits] (head read inside commit_branch)
    sinceVer,        \* [Writers -> 0..MaxCommits] (version of target at since commit)
    expectedHead,    \* [Writers -> 0..MaxCommits]
    \* Observable safety / finding flags
    lostUpdate,
    wsExpectedViolated,
    createClobbered,
    fileExpectedMerged,
    sameFileDisjointMerged,
    headRegressed

vars == <<head, commitRegion, commitBase, filePresent, laneOwner,
          pc, mode, target, boundHead, readHead, sinceVer, expectedHead,
          lostUpdate, wsExpectedViolated, createClobbered,
          fileExpectedMerged, sameFileDisjointMerged, headRegressed>>

SymWriters == Permutations(Writers)
SymRegions == Permutations(Regions)
SymAll == SymWriters \cup SymRegions

Modes ==
    (IF AllowWsExpected THEN {"ws_expected"} ELSE {})
    \cup (IF AllowFileExpected THEN {"file_expected"} ELSE {})
    \cup (IF AllowFileSince THEN {"file_since"} ELSE {})
    \cup (IF AllowFileUnguarded THEN {"file_unguarded"} ELSE {})
    \cup {"file_create"}

\* Version at commit c for region r
VerAt(c, r) == commitRegion[c][r]

Init ==
    /\ head = 0
    /\ commitRegion = [c \in 0..MaxCommits |-> [r \in Regions |-> 0]]
    /\ commitBase = [c \in 0..MaxCommits |-> 0]
    /\ filePresent = [r \in Regions |-> FALSE]
    /\ laneOwner = NONE
    /\ pc = [w \in Writers |-> "idle"]
    /\ mode = [w \in Writers |-> "none"]
    /\ target = [w \in Writers |-> NONE]
    /\ boundHead = [w \in Writers |-> 0]
    /\ readHead = [w \in Writers |-> 0]
    /\ sinceVer = [w \in Writers |-> 0]
    /\ expectedHead = [w \in Writers |-> 0]
    /\ lostUpdate = FALSE
    /\ wsExpectedViolated = FALSE
    /\ createClobbered = FALSE
    /\ fileExpectedMerged = FALSE
    /\ sameFileDisjointMerged = FALSE
    /\ headRegressed = FALSE

\* Helper: reset dead local variables when CanonicalIdle is enabled
ClearLocal(w) ==
    IF CanonicalIdle THEN
        /\ mode' = [mode EXCEPT ![w] = "none"]
        /\ target' = [target EXCEPT ![w] = NONE]
        /\ boundHead' = [boundHead EXCEPT ![w] = 0]
        /\ readHead' = [readHead EXCEPT ![w] = 0]
        /\ sinceVer' = [sinceVer EXCEPT ![w] = 0]
        /\ expectedHead' = [expectedHead EXCEPT ![w] = 0]
    ELSE
        UNCHANGED <<mode, target, boundHead, readHead, sinceVer, expectedHead>>

\* Bind a private Workspace (file call) or read current head (workspace commit)
Bind(w, m, r, useStaleSince) ==
    /\ pc[w] = "idle"
    /\ head < MaxCommits
    /\ m \in Modes
    /\ r \in Regions
    /\ IF m = "file_create" /\ EnforceCreate THEN ~filePresent[r] ELSE TRUE
    /\ IF m = "file_since" THEN
           \* Either unchanged since current head, or stale (only refused if modified)
           LET s == IF useStaleSince /\ head > 0 THEN 0 ELSE head IN
           VerAt(s, r) = VerAt(head, r)
       ELSE TRUE
    /\ pc' = [pc EXCEPT ![w] = "bound"]
    /\ mode' = [mode EXCEPT ![w] = m]
    /\ target' = [target EXCEPT ![w] = r]
    /\ boundHead' = [boundHead EXCEPT ![w] = head]
    /\ readHead' = [readHead EXCEPT ![w] = head]
    /\ sinceVer' = [sinceVer EXCEPT ![w] = VerAt(head, r)]
    /\ expectedHead' = [expectedHead EXCEPT ![w] = head]
    /\ UNCHANGED <<head, commitRegion, commitBase, filePresent, laneOwner,
                   lostUpdate, wsExpectedViolated, createClobbered,
                   fileExpectedMerged, sameFileDisjointMerged, headRegressed>>

\* Enter commit_branch: acquire lane (if UseLane) and snapshot head row
EnterLane(w) ==
    /\ pc[w] = "bound"
    /\ head < MaxCommits
    /\ IF UseLane THEN laneOwner = NONE ELSE TRUE
    /\ laneOwner' = IF UseLane THEN w ELSE laneOwner
    /\ pc' = [pc EXCEPT ![w] = "in_lane"]
    /\ readHead' = [readHead EXCEPT ![w] = head]
    /\ UNCHANGED <<head, commitRegion, commitBase, filePresent, mode, target,
                   boundHead, sinceVer, expectedHead,
                   lostUpdate, wsExpectedViolated, createClobbered,
                   fileExpectedMerged, sameFileDisjointMerged, headRegressed>>

\* Finish commit_branch: check required_head, merge, advance head CAS
Publish(w) ==
    /\ pc[w] = "in_lane"
    /\ LET r == target[w]
           m == mode[w]
           rh == readHead[w]
           bh == boundHead[w]
           eh == expectedHead[w]
           rhVer == VerAt(rh, r)
           bhVer == VerAt(bh, r)
           nextC == head + 1
           \* Check whether commit_branch refuses due to required_head mismatch
           wsRefused == (m = "ws_expected" /\ EnforceWsExpected /\ rh # eh)
           \* Check whether ADVANCE_BRANCH CAS predicate refuses
           advRefused == (UseAdvancePred /\ head # rh)
           \* Check whether line-level merge conflicts on same region r
           \* (file_since on same region conflicts only if r itself changed; disjoint region merges!)
           sameRegionMoved == (rhVer # bhVer)
           otherRegionMoved == \E r2 \in Regions : r2 # r /\ VerAt(rh, r2) # VerAt(bh, r2)
           mergeConflict == (m \in {"file_expected", "file_since", "file_create"} /\ sameRegionMoved)
       IN
       IF wsRefused \/ advRefused \/ mergeConflict \/ nextC > MaxCommits THEN
           /\ laneOwner' = IF UseLane /\ laneOwner = w THEN NONE ELSE laneOwner
           /\ pc' = [pc EXCEPT ![w] = "done"]
           /\ ClearLocal(w)
           /\ UNCHANGED <<head, commitRegion, commitBase, filePresent,
                          lostUpdate, wsExpectedViolated, createClobbered,
                          fileExpectedMerged, sameFileDisjointMerged, headRegressed>>
       ELSE
           LET \* Update only target region r; preserve other regions from current head
               \* UNLESS both lane and advance predicate are missing and head moved past rh!
               racedNoGuard == (~UseLane /\ ~UseAdvancePred /\ head # rh)
               baseForWrite == IF racedNoGuard THEN rh ELSE head
               newSnap == [commitRegion[baseForWrite] EXCEPT ![r] = nextC]
               \* Was another writer's update to r or any other region clobbered?
               lostR == (m = "file_unguarded" /\ VerAt(head, r) # bhVer)
               lostRace == (racedNoGuard /\ \E r2 \in Regions : VerAt(head, r2) # VerAt(rh, r2))
               badCreate == (m = "file_create" /\ filePresent[r])
               badWsExp == (m = "ws_expected" /\ rh # eh)
               feMerged == (m = "file_expected" /\ rh # eh /\ ~sameRegionMoved)
               disjointMerged == (m = "file_since" /\ otherRegionMoved /\ ~sameRegionMoved)
               regressed == (nextC < head)
           IN
           /\ head' = nextC
           /\ commitRegion' = [commitRegion EXCEPT ![nextC] = newSnap]
           /\ commitBase' = [commitBase EXCEPT ![nextC] = baseForWrite]
           /\ filePresent' = [filePresent EXCEPT ![r] = TRUE]
           /\ laneOwner' = IF UseLane /\ laneOwner = w THEN NONE ELSE laneOwner
           /\ pc' = [pc EXCEPT ![w] = "done"]
           /\ ClearLocal(w)
           /\ lostUpdate' = (lostUpdate \/ lostR \/ lostRace)
           /\ wsExpectedViolated' = (wsExpectedViolated \/ badWsExp)
           /\ createClobbered' = (createClobbered \/ badCreate)
           /\ fileExpectedMerged' = (fileExpectedMerged \/ feMerged)
           /\ sameFileDisjointMerged' = (sameFileDisjointMerged \/ disjointMerged)
           /\ headRegressed' = (headRegressed \/ regressed)

\* Explicit abort/release (keeps progress model realistic)
Abort(w) ==
    /\ pc[w] = "bound"
    /\ pc' = [pc EXCEPT ![w] = "done"]
    /\ ClearLocal(w)
    /\ UNCHANGED <<head, commitRegion, commitBase, filePresent, laneOwner,
                   lostUpdate, wsExpectedViolated, createClobbered,
                   fileExpectedMerged, sameFileDisjointMerged, headRegressed>>

\* Allow a terminal state once all writers complete (avoid false deadlock reports)
Terminated ==
    /\ \A w \in Writers : pc[w] = "done"
    /\ UNCHANGED vars

Next ==
    \/ \E w \in Writers, m \in Modes, r \in Regions, st \in BOOLEAN : Bind(w, m, r, st)
    \/ \E w \in Writers : EnterLane(w)
    \/ \E w \in Writers : Publish(w)
    \/ \E w \in Writers : Abort(w)
    \/ Terminated

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ head \in 0..MaxCommits
    /\ laneOwner \in Writers \cup {NONE}
    /\ pc \in [Writers -> {"idle", "bound", "in_lane", "done"}]

NoLostUpdate == ~lostUpdate
StrictExpectedHolds == ~wsExpectedViolated
CreateNoSilentClobber == ~createClobbered
HeadMonotonic == ~headRegressed
FileExpectedIsCas == ~fileExpectedMerged
StrictSamePathRefusal == ~sameFileDisjointMerged

\* State constraint when exploring beyond MaxCommits is unnecessary (already bounded by head < MaxCommits)
====
