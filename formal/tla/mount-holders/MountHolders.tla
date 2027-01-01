---- MODULE MountHolders ----
EXTENDS Naturals, FiniteSets, TLC

\* Models mount-holder `gc_intent` rows across mount, register, unmount,
\* `reclaim_daemon` / `destroy_daemon` (#1349), `built_ins::forget_gone`
\* (PostgreSQL HandBack discarded), `machine_stop::ended` (`discard_home`),
\* machine-start reconcile (`stores_on`: SQLite only), `PlaceAuthority::liveness`
\* (with `shared_store` downgrading Dead -> Uncertain), `doctor` (#1422),
\* `branch remove`, and `store compact`.

CONSTANTS
    Mounts,          \* Symmetric model values representing mount operations
    Branches,        \* Symmetric model values representing Branches
    NONE,            \* Sentinel value (never in a symmetry set)
    SharedStore,     \* FALSE = SQLite, TRUE = PostgreSQL
    ReclaimEndsIntents, \* TRUE on main (#1349); FALSE = pre-#1349 mutant
    ForgetGoneDropsHandBack, \* TRUE when modeling built_ins::forget_gone on PG
    DowngradeSharedDead,     \* TRUE on main (`place.rs:190`); FALSE = unsafe mutant
    UseTombstone,            \* TRUE on main (`authority.rs:264`); FALSE = mutant
    AllowObserverReleaseLive,\* FALSE on main; TRUE = unsafe mutant
    DoctorNamesEndedRemedy,  \* TRUE on main (#1422); FALSE = pre-#1422 mutant
    ClonedHomeExists,        \* TRUE to model cloned home reusing IDs on shared Store
    MaxRestarts,             \* Bound on machine incarnation / sandbox generation bumps
    CanonicalIdle

VARIABLES
    machInc,         \* Current machine incarnation (1..1+MaxRestarts)
    sbGen,           \* Current Sandbox generation (1..1+MaxRestarts)
    sbRetired,       \* Retired tombstone generation (0 = none)
    sbAlive,         \* BOOLEAN: Sandbox currently running
    daemonAlive,     \* BOOLEAN: Store daemon currently running
    \* Per-mount state: "unused" | "live" | "crashed" | "unmounted" | "reclaimed"
    mState,
    mBranch,         \* Branch this mount holds (or "none" Sentinel)
    mMachInc,        \* Recorded machine_incarnation (0 if unused)
    mSbGen,          \* Recorded sandbox_generation (0 if unused)
    \* Store `gc_intent` row per mount: "absent" | "present" | "settled"
    rowState,
    rowMachInc,
    rowSbGen,
    rowOwnerAlive,   \* Owner process alive? (from OwnerView)
    branchRemoved,   \* [Branches -> BOOLEAN]
    compacted,       \* BOOLEAN
    \* Observable safety / finding flags
    liveRemoved,
    liveCompacted,
    clonedHomeReleased,
    reclaimedLeftLive,
    silentLeakedPg,
    doctorMissedEnded

vars == <<machInc, sbGen, sbRetired, sbAlive, daemonAlive,
          mState, mBranch, mMachInc, mSbGen,
          rowState, rowMachInc, rowSbGen, rowOwnerAlive,
          branchRemoved, compacted,
          liveRemoved, liveCompacted, clonedHomeReleased,
          reclaimedLeftLive, silentLeakedPg, doctorMissedEnded>>

SymMounts == Permutations(Mounts)
SymBranches == Permutations(Branches)
SymAll == SymMounts \cup SymBranches

\* PlaceAuthority::liveness (`core/crates/layerfs-history/src/admission/authority.rs:235-300`)
RawPlaceLivenessAt(m, mi, sg, sr) ==
    IF rowMachInc[m] < mi THEN "dead"
    ELSE IF rowMachInc[m] > mi THEN "uncertain"
    ELSE IF rowSbGen[m] < sg THEN "dead"
    ELSE IF rowSbGen[m] > sg THEN "uncertain"
    ELSE IF UseTombstone /\ sr = rowSbGen[m] THEN "dead"
    ELSE "live"

RawPlaceLiveness(m) == RawPlaceLivenessAt(m, machInc, sbGen, sbRetired)

\* Store-level liveness (`engine/crates/layerfs-persistence/src/gc/admission/place.rs:174-193`)
EffectiveLivenessAt(m, mi, sg, sr) ==
    IF ~rowOwnerAlive[m] /\ ~SharedStore THEN "dead"
    ELSE
        LET raw == RawPlaceLivenessAt(m, mi, sg, sr) IN
        IF raw = "dead" /\ SharedStore /\ DowngradeSharedDead THEN "uncertain"
        ELSE raw

EffectiveLiveness(m) == EffectiveLivenessAt(m, machInc, sbGen, sbRetired)

\* Doctor verdict for an ended holder (`doctor/probe/store/mount_holders.rs:246-304`)
DoctorReportsRemedyAt(m, mi, sg, sr) ==
    LET lv == EffectiveLivenessAt(m, mi, sg, sr) IN
    IF lv = "dead" THEN TRUE
    ELSE IF lv = "uncertain" /\ (sr = rowSbGen[m] \/ rowSbGen[m] < sg \/ rowMachInc[m] < mi) THEN
        DoctorNamesEndedRemedy
    ELSE FALSE

Init ==
    /\ machInc = 1
    /\ sbGen = 1
    /\ sbRetired = 0
    /\ sbAlive = TRUE
    /\ daemonAlive = TRUE
    /\ mState = [m \in Mounts |-> "unused"]
    /\ mBranch = [m \in Mounts |-> NONE]
    /\ mMachInc = [m \in Mounts |-> 0]
    /\ mSbGen = [m \in Mounts |-> 0]
    /\ rowState = [m \in Mounts |-> "absent"]
    /\ rowMachInc = [m \in Mounts |-> 0]
    /\ rowSbGen = [m \in Mounts |-> 0]
    /\ rowOwnerAlive = [m \in Mounts |-> FALSE]
    /\ branchRemoved = [b \in Branches |-> FALSE]
    /\ compacted = FALSE
    /\ liveRemoved = FALSE
    /\ liveCompacted = FALSE
    /\ clonedHomeReleased = FALSE
    /\ reclaimedLeftLive = FALSE
    /\ silentLeakedPg = FALSE
    /\ doctorMissedEnded = FALSE

ClearMountRow(m) ==
    IF CanonicalIdle THEN
        /\ mMachInc' = [mMachInc EXCEPT ![m] = 0]
        /\ mSbGen' = [mSbGen EXCEPT ![m] = 0]
        /\ rowMachInc' = [rowMachInc EXCEPT ![m] = 0]
        /\ rowSbGen' = [rowSbGen EXCEPT ![m] = 0]
        /\ mBranch' = IF mState[m] = "live" THEN mBranch ELSE [mBranch EXCEPT ![m] = NONE]
        /\ rowOwnerAlive' = [rowOwnerAlive EXCEPT ![m] = FALSE]
    ELSE
        /\ UNCHANGED mBranch
        /\ rowOwnerAlive' = [rowOwnerAlive EXCEPT ![m] = FALSE]
        /\ UNCHANGED <<mMachInc, mSbGen, rowMachInc, rowSbGen>>

MountAndRegister(m, b) ==
    /\ sbAlive
    /\ daemonAlive
    /\ mState[m] = "unused"
    /\ ~branchRemoved[b]
    /\ mState' = [mState EXCEPT ![m] = "live"]
    /\ mBranch' = [mBranch EXCEPT ![m] = b]
    /\ mMachInc' = [mMachInc EXCEPT ![m] = machInc]
    /\ mSbGen' = [mSbGen EXCEPT ![m] = sbGen]
    /\ rowState' = [rowState EXCEPT ![m] = "present"]
    /\ rowMachInc' = [rowMachInc EXCEPT ![m] = machInc]
    /\ rowSbGen' = [rowSbGen EXCEPT ![m] = sbGen]
    /\ rowOwnerAlive' = [rowOwnerAlive EXCEPT ![m] = TRUE]
    /\ UNCHANGED <<machInc, sbGen, sbRetired, sbAlive, daemonAlive,
                   branchRemoved, compacted, liveRemoved, liveCompacted,
                   clonedHomeReleased, reclaimedLeftLive, silentLeakedPg, doctorMissedEnded>>

Unmount(m) ==
    /\ mState[m] = "live"
    /\ mState' = [mState EXCEPT ![m] = "unmounted"]
    /\ rowState' = [rowState EXCEPT ![m] = "settled"]
    /\ ClearMountRow(m)
    /\ UNCHANGED <<machInc, sbGen, sbRetired, sbAlive, daemonAlive,
                   branchRemoved, compacted, liveRemoved, liveCompacted,
                   clonedHomeReleased, reclaimedLeftLive, silentLeakedPg, doctorMissedEnded>>

\* Daemon crashes; Sandbox remains alive with same incarnation & generation
DaemonCrash ==
    /\ sbAlive
    /\ daemonAlive
    /\ daemonAlive' = FALSE
    /\ mState' = [m \in Mounts |-> IF mState[m] = "live" THEN "crashed" ELSE mState[m]]
    /\ rowOwnerAlive' = [m \in Mounts |-> IF mState[m] = "live" THEN FALSE ELSE rowOwnerAlive[m]]
    /\ UNCHANGED <<machInc, sbGen, sbRetired, sbAlive, mBranch, mMachInc, mSbGen,
                   rowState, rowMachInc, rowSbGen, branchRemoved, compacted,
                   liveRemoved, liveCompacted, clonedHomeReleased,
                   reclaimedLeftLive, silentLeakedPg, doctorMissedEnded>>

\* `reclaim_daemon` / `destroy_daemon` (`serve.rs:830`, `destroy.rs:466`, `mount_intents.rs:80`)
ReclaimDaemon ==
    /\ sbAlive
    /\ ~daemonAlive
    /\ \E m \in Mounts : mState[m] = "crashed"
    /\ LET endNow == ReclaimEndsIntents /\ ~(SharedStore /\ ForgetGoneDropsHandBack)
           \* PlaceAuthority alone judges the row live when generation & incarnation stay current (#1296).
           stillPlaceLive == \E m \in Mounts : mState[m] = "crashed" /\ rowState[m] = "present"
                             /\ RawPlaceLiveness(m) = "live"
       IN
       /\ mState' = [m \in Mounts |-> IF mState[m] = "crashed" THEN "reclaimed" ELSE mState[m]]
       /\ IF endNow THEN
              /\ rowState' = [m \in Mounts |-> IF mState[m] = "crashed" THEN "settled" ELSE rowState[m]]
              /\ UNCHANGED <<reclaimedLeftLive, silentLeakedPg>>
          ELSE
              /\ rowState' = rowState
              /\ reclaimedLeftLive' = (reclaimedLeftLive \/ (~SharedStore /\ stillPlaceLive))
              /\ silentLeakedPg' = (silentLeakedPg \/ (SharedStore /\ ForgetGoneDropsHandBack /\ stillPlaceLive))
       /\ daemonAlive' = TRUE
       /\ UNCHANGED <<machInc, sbGen, sbRetired, sbAlive, mBranch, mMachInc, mSbGen,
                      rowMachInc, rowSbGen, rowOwnerAlive, branchRemoved, compacted,
                      liveRemoved, liveCompacted, clonedHomeReleased, doctorMissedEnded>>

\* `machine_stop::ended` (`machine_stop.rs:171`): closes Sandbox, writes tombstone, discards home intents
MachineStopAndRestart ==
    /\ machInc < 1 + MaxRestarts
    /\ sbGen < 1 + MaxRestarts
    /\ LET nextMi == machInc + 1
           nextSg == sbGen + 1
           nextSr == sbGen
       IN
       /\ machInc' = nextMi
       /\ sbRetired' = nextSr
       /\ sbGen' = nextSg
       /\ sbAlive' = TRUE
       /\ daemonAlive' = TRUE
       /\ mState' = [m \in Mounts |-> IF mState[m] \in {"live", "crashed"} THEN "reclaimed" ELSE mState[m]]
       /\ rowOwnerAlive' = [m \in Mounts |-> FALSE]
       \* SQLite machine-start reconcile (`stores_on`: SQLite only!) settles old rows;
       \* PostgreSQL leaves rows until operator repair (doctor must report remedy #1422).
       /\ IF ~SharedStore THEN
              /\ rowState' = [m \in Mounts |-> IF rowState[m] = "present" THEN "settled" ELSE rowState[m]]
              /\ UNCHANGED doctorMissedEnded
          ELSE
              /\ rowState' = rowState
              /\ doctorMissedEnded' =
                   (doctorMissedEnded \/ \E m \in Mounts :
                       rowState[m] = "present" /\ ~DoctorReportsRemedyAt(m, nextMi, nextSg, nextSr))
       /\ UNCHANGED <<mBranch, mMachInc, mSbGen, rowMachInc, rowSbGen,
                      branchRemoved, compacted, liveRemoved, liveCompacted,
                      clonedHomeReleased, reclaimedLeftLive, silentLeakedPg>>

\* Observer settles a row (safe only if EffectiveLiveness(m) = "dead")
ObserverSettle(m) ==
    /\ rowState[m] = "present"
    /\ LET lv == EffectiveLiveness(m)
           canSettle == (lv = "dead") \/ AllowObserverReleaseLive
       IN
       /\ canSettle
       /\ rowState' = [rowState EXCEPT ![m] = "settled"]
       /\ liveRemoved' = (liveRemoved \/ (mState[m] = "live" /\ ~ClonedHomeExists))
       /\ clonedHomeReleased' =
            (clonedHomeReleased \/ (SharedStore /\ ClonedHomeExists /\ RawPlaceLiveness(m) = "dead"))
       /\ ClearMountRow(m)
       /\ UNCHANGED <<machInc, sbGen, sbRetired, sbAlive, daemonAlive, mState,
                      branchRemoved, compacted, liveCompacted,
                      reclaimedLeftLive, silentLeakedPg, doctorMissedEnded>>

\* Operator repair (`store repair-mount-holders ... settle && release`) guided by doctor (#1422)
OperatorRepair(m) ==
    /\ SharedStore
    /\ rowState[m] = "present"
    /\ mState[m] = "reclaimed"
    /\ DoctorReportsRemedyAt(m, machInc, sbGen, sbRetired)
    /\ rowState' = [rowState EXCEPT ![m] = "settled"]
    /\ ClearMountRow(m)
    /\ UNCHANGED <<machInc, sbGen, sbRetired, sbAlive, daemonAlive, mState,
                   branchRemoved, compacted, liveRemoved, liveCompacted,
                   clonedHomeReleased, reclaimedLeftLive, silentLeakedPg, doctorMissedEnded>>

\* `branch remove`: refused if any `present` row protects branch b
RemoveBranch(b) ==
    /\ ~branchRemoved[b]
    /\ \A m \in Mounts : ~(rowState[m] = "present" /\ mBranch[m] = b)
    /\ branchRemoved' = [branchRemoved EXCEPT ![b] = TRUE]
    /\ liveRemoved' = (liveRemoved \/ \E m \in Mounts : mState[m] = "live" /\ mBranch[m] = b)
    /\ UNCHANGED <<machInc, sbGen, sbRetired, sbAlive, daemonAlive,
                   mState, mBranch, mMachInc, mSbGen,
                   rowState, rowMachInc, rowSbGen, rowOwnerAlive, compacted,
                   liveCompacted, clonedHomeReleased,
                   reclaimedLeftLive, silentLeakedPg, doctorMissedEnded>>

\* `store compact`: refused if any `present` row exists
CompactStore ==
    /\ ~compacted
    /\ \A m \in Mounts : rowState[m] # "present"
    /\ compacted' = TRUE
    /\ liveCompacted' = (liveCompacted \/ \E m \in Mounts : mState[m] = "live")
    /\ UNCHANGED <<machInc, sbGen, sbRetired, sbAlive, daemonAlive,
                   mState, mBranch, mMachInc, mSbGen,
                   rowState, rowMachInc, rowSbGen, rowOwnerAlive, branchRemoved,
                   liveRemoved, clonedHomeReleased,
                   reclaimedLeftLive, silentLeakedPg, doctorMissedEnded>>

Terminated ==
    /\ ((\A m \in Mounts : mState[m] \in {"unmounted", "reclaimed"})
        \/ (\A b \in Branches : branchRemoved[b])
        \/ compacted)
    /\ UNCHANGED vars

Next ==
    \/ \E m \in Mounts, b \in Branches : MountAndRegister(m, b)
    \/ \E m \in Mounts : Unmount(m)
    \/ DaemonCrash
    \/ ReclaimDaemon
    \/ MachineStopAndRestart
    \/ \E m \in Mounts : ObserverSettle(m)
    \/ \E m \in Mounts : OperatorRepair(m)
    \/ \E b \in Branches : RemoveBranch(b)
    \/ CompactStore
    \/ Terminated

Spec == Init /\ [][Next]_vars

LiveMountProtected == ~liveRemoved
OnlyOwnerMutatesLive == ~liveRemoved
CompactRespectsLive == ~liveCompacted
NoClonedHomeRelease == ~clonedHomeReleased
ReclaimedClearedSqlite == ~reclaimedLeftLive
NoSilentLeakedHolder == ~silentLeakedPg
DoctorNamesRemedyForEnded == ~doctorMissedEnded
====
