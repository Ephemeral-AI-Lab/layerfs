---- MODULE MergeTx ----
EXTENDS Naturals, FiniteSets

\* Models LayerFS merge transactions on main:
\* - `core/crates/layerfs-content/src/merge/roots.rs`:
\*     * `WalkSide::Theirs` may fall back to `WalkSide::Ours` at most once (no cycle!)
\* - `engine/crates/layerfs-store-service/src/workspace/commit/settle.rs`:
\*     * definite nonpublication keeps old local view
\*     * published writeback whose install failed sets `PendingMerge.merge_base = Some(ours)`
\* - `engine/crates/layerfs-store-service/src/workspace/commit/live.rs`:
\*     * writeback Workspace rechecks kernel references inside the root-swap owner job
\*       before installing a merged root

CONSTANTS
    MaxOps,
    AllowCycleFallback,      \* FALSE on main; TRUE = cycling mutant
    KeepMergeBaseOnFold,     \* TRUE on main (`settle.rs:46`); FALSE = mutant
    RecheckKernelRefs,       \* TRUE on main (`live.rs:24-26`); FALSE = mutant
    CanonicalIdle

VARIABLES
    opsDone,          \* 0..MaxOps
    \* Merge phase: "idle" | "walk_theirs" | "walk_ours" | "published" | "installed" | "folded"
    phase,
    fallbackCount,    \* 0..2
    kernelRef,        \* BOOLEAN: kernel acquired LOOKUP ref on changed file
    pendingMergeBase, \* BOOLEAN: PendingMerge.merge_base = Some(ours) recorded
    pendingPublished, \* BOOLEAN: candidate was published in history before install failed
    \* Observable safety / mutant flags
    cycled,
    lostMergeBase,
    staleWritebackInstall,
    editLost

vars == <<opsDone, phase, fallbackCount, kernelRef, pendingMergeBase, pendingPublished,
          cycled, lostMergeBase, staleWritebackInstall, editLost>>

Init ==
    /\ opsDone = 0
    /\ phase = "idle"
    /\ fallbackCount = 0
    /\ kernelRef = FALSE
    /\ pendingMergeBase = FALSE
    /\ pendingPublished = FALSE
    /\ cycled = FALSE
    /\ lostMergeBase = FALSE
    /\ staleWritebackInstall = FALSE
    /\ editLost = FALSE

StartMerge ==
    /\ phase = "idle"
    /\ opsDone < MaxOps
    /\ phase' = "walk_theirs"
    /\ fallbackCount' = 0
    /\ kernelRef' = FALSE
    /\ UNCHANGED <<opsDone, pendingMergeBase, pendingPublished,
                   cycled, lostMergeBase, staleWritebackInstall, editLost>>

\* WalkSide::Theirs hits a case only Ours decides -> single fallback to WalkSide::Ours
FallbackToOurs ==
    /\ phase = "walk_theirs"
    /\ fallbackCount < 2
    /\ phase' = "walk_ours"
    /\ fallbackCount' = fallbackCount + 1
    /\ UNCHANGED <<opsDone, kernelRef, pendingMergeBase, pendingPublished,
                   cycled, lostMergeBase, staleWritebackInstall, editLost>>

\* Mutant: WalkSide::Ours cycles back to WalkSide::Theirs
CycleToTheirs ==
    /\ AllowCycleFallback
    /\ phase = "walk_ours"
    /\ fallbackCount < 2
    /\ phase' = "walk_theirs"
    /\ fallbackCount' = fallbackCount + 1
    /\ cycled' = TRUE
    /\ UNCHANGED <<opsDone, kernelRef, pendingMergeBase, pendingPublished,
                   lostMergeBase, staleWritebackInstall, editLost>>

\* Concurrent LOOKUP makes kernel cache a changed file's old size before root swap
KernelLookup ==
    /\ phase \in {"walk_theirs", "walk_ours", "published"}
    /\ ~kernelRef
    /\ kernelRef' = TRUE
    /\ UNCHANGED <<opsDone, phase, fallbackCount, pendingMergeBase, pendingPublished,
                   cycled, lostMergeBase, staleWritebackInstall, editLost>>

PublishMerge ==
    /\ phase \in {"walk_theirs", "walk_ours"}
    /\ phase' = "published"
    /\ pendingPublished' = TRUE
    /\ UNCHANGED <<opsDone, fallbackCount, kernelRef, pendingMergeBase,
                   cycled, lostMergeBase, staleWritebackInstall, editLost>>

\* Install step: recheck kernelRef if RecheckKernelRefs; else fold back (settle_failure)
InstallOrFold ==
    /\ phase = "published"
    /\ IF RecheckKernelRefs /\ kernelRef THEN
           \* Definite LiveConflict refusal after publication: fold back with merge_base = Some(ours)
           /\ phase' = "folded"
           /\ pendingMergeBase' = KeepMergeBaseOnFold
           /\ lostMergeBase' = (lostMergeBase \/ ~KeepMergeBaseOnFold)
           /\ editLost' = (editLost \/ ~KeepMergeBaseOnFold)
           /\ UNCHANGED <<pendingPublished, staleWritebackInstall>>
       ELSE
           /\ phase' = "installed"
           /\ staleWritebackInstall' = (staleWritebackInstall \/ kernelRef)
           /\ pendingMergeBase' = FALSE
           /\ pendingPublished' = FALSE
           /\ UNCHANGED <<lostMergeBase, editLost>>
    /\ opsDone' = opsDone + 1
    /\ IF CanonicalIdle THEN
           /\ fallbackCount' = 0
           /\ kernelRef' = FALSE
       ELSE
           UNCHANGED <<fallbackCount, kernelRef>>
    /\ UNCHANGED cycled

\* Next merge after folded publication clears pending state once consumed
ResumeFromFold ==
    /\ phase = "folded"
    /\ opsDone < MaxOps
    /\ phase' = "idle"
    /\ editLost' = (editLost \/ (pendingPublished /\ ~pendingMergeBase))
    /\ pendingMergeBase' = FALSE
    /\ pendingPublished' = FALSE
    /\ UNCHANGED <<opsDone, fallbackCount, kernelRef, cycled, lostMergeBase, staleWritebackInstall>>

ResetInstalled ==
    /\ phase = "installed"
    /\ opsDone < MaxOps
    /\ phase' = "idle"
    /\ UNCHANGED <<opsDone, fallbackCount, kernelRef, pendingMergeBase, pendingPublished,
                   cycled, lostMergeBase, staleWritebackInstall, editLost>>

Terminated ==
    /\ opsDone = MaxOps
    /\ phase \in {"installed", "folded"}
    /\ UNCHANGED vars

Next ==
    \/ StartMerge
    \/ FallbackToOurs
    \/ CycleToTheirs
    \/ KernelLookup
    \/ PublishMerge
    \/ InstallOrFold
    \/ ResumeFromFold
    \/ ResetInstalled
    \/ Terminated

Spec == Init /\ [][Next]_vars

AtMostOneFallback == ~cycled /\ fallbackCount <= 1
Terminates == (phase \in {"walk_theirs", "walk_ours"} => fallbackCount <= 1)
PublishedFoldKeepsBase == ~lostMergeBase
NoStaleWritebackInstall == ~staleWritebackInstall
NoLostMergedEdit == ~editLost
====
