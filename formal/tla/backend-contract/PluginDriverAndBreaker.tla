----------------------- MODULE PluginDriverAndBreaker -----------------------
(*
 * Formal TLA+ model of LayerFS #525 plugin runtime isolation & LanceDB driver:
 *   1. CircuitBreaker (plugin/runtime.rs):
 *      - Epoch-guarded Closed -> Open -> HalfOpen transitions.
 *      - Exposes Gap 2 (MutNoBreakerEpoch): without permit epochs, a stale
 *        pre-Open caller calling record_ok() prematurely closes HalfOpen
 *        while the active probe is still in flight or failing.
 *   2. LanceDbDriver (plugin/drivers/lancedb.rs):
 *      - V2 reverse-padded manifest conditional PUT (If-None-Match: "*") with
 *        lost-reply Uncertain outcomes and 412 Conflict.
 *      - Exposes Gap 3a (MutNoAdvancePutVer): if next_put_version is not
 *        reserved before PUT, an Uncertain PUT that succeeded on S3 leaves
 *        manifest_version stuck and livelocks all future apply_delta calls
 *        with permanent 412 Conflict.
 *      - Exposes Gap 3b (MutConcurrentLanceOutOfOrder): concurrent apply_delta
 *        calls advance applied_seq out of order, tearing ReadBarrier visibility
 *        and dropping older fork-visible branch_refs records.
 *      - Exposes Gap 3c (MutNoPostExchangeGenFence): advance_generation mid-PUT
 *        allows a stale-generation apply_delta to commit after exchange.
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Callers,              \* e.g. {"c1", "c2"}
    MaxGen,               \* e.g. 2
    MaxVer,               \* e.g. 4
    MaxEpoch,             \* e.g. 2
    UseBreakerEpoch,      \* TRUE: fix Gap 2; FALSE: stale caller closes HalfOpen
    ReservePutVersion,    \* TRUE: fix Gap 3a; FALSE: Uncertain PUT livelocks on 412
    SerializeApplyDelta,  \* TRUE: fix Gap 3b; FALSE: concurrent out-of-order tears barrier & drops fork history
    CheckGenPostExchange  \* TRUE: fix Gap 3c; FALSE: stale generation commits post-PUT

Batches == {1, 2}

VARIABLES
    \* CircuitBreaker state
    cbState,            \* "Closed" | "Open" | "HalfOpen"
    cbEpoch,            \* 0..MaxEpoch
    cbCall,             \* [Callers -> [active: BOOLEAN, epoch: 0..MaxEpoch]]
    staleBreakerClosed, \* BOOLEAN
    staleBreakerFailed, \* BOOLEAN

    \* LanceDbDriver state (branch "main", child branch forked at fork_seq = 1)
    s3Manifests,        \* subset of 1..MaxVer
    manifestVer,        \* 0..MaxVer (highest confirmed manifest version)
    nextPutVer,         \* 0..MaxVer (reserved version before PUT when ReservePutVersion=TRUE)
    appliedSeq,         \* 0..2
    lanceGen,           \* 1..MaxGen
    applyInFlight,      \* BOOLEAN
    branchHist,         \* subset of Batches (records present in branch_refs[("main", "p")])
    worker,             \* [Callers -> [pc, batchSeq, putVer, prepGen]]
    staleGenApplied     \* BOOLEAN

vars == <<
    cbState, cbEpoch, cbCall, staleBreakerClosed, staleBreakerFailed,
    s3Manifests, manifestVer, nextPutVer, appliedSeq, lanceGen,
    applyInFlight, branchHist, worker, staleGenApplied
>>

IdleWorker == [pc |-> "idle", batchSeq |-> 0, putVer |-> 0, prepGen |-> 1]

Init ==
    /\ cbState = "Closed"
    /\ cbEpoch = 0
    /\ cbCall = [c \in Callers |-> [active |-> FALSE, epoch |-> 0]]
    /\ staleBreakerClosed = FALSE
    /\ staleBreakerFailed = FALSE
    /\ s3Manifests = {}
    /\ manifestVer = 0
    /\ nextPutVer = 0
    /\ appliedSeq = 0
    /\ lanceGen = 1
    /\ applyInFlight = FALSE
    /\ branchHist = {}
    /\ worker = [c \in Callers |-> IdleWorker]
    /\ staleGenApplied = FALSE

(* ---------------- Part A: CircuitBreaker ---------------- *)

(* Acquire permit while Closed *)
BreakerAcquireClosed(c) ==
    /\ ~cbCall[c].active
    /\ cbState = "Closed"
    /\ cbCall' = [cbCall EXCEPT ![c] = [active |-> TRUE, epoch |-> cbEpoch]]
    /\ UNCHANGED <<
        cbState, cbEpoch, staleBreakerClosed, staleBreakerFailed,
        s3Manifests, manifestVer, nextPutVer, appliedSeq, lanceGen,
        applyInFlight, branchHist, worker, staleGenApplied
       >>

(* Cooldown expires (Open -> HalfOpen) or hung probe expires (HalfOpen -> new epoch) *)
BreakerAcquireHalfOpen(c) ==
    /\ ~cbCall[c].active
    /\ cbState \in {"Open", "HalfOpen"}
    /\ cbEpoch < MaxEpoch
    /\ cbState' = "HalfOpen"
    /\ cbEpoch' = cbEpoch + 1
    /\ cbCall' = [cbCall EXCEPT ![c] = [active |-> TRUE, epoch |-> cbEpoch + 1]]
    /\ UNCHANGED <<
        staleBreakerClosed, staleBreakerFailed,
        s3Manifests, manifestVer, nextPutVer, appliedSeq, lanceGen,
        applyInFlight, branchHist, worker, staleGenApplied
       >>

(* Caller reports success *)
BreakerRecordOk(c) ==
    LET callEpoch == cbCall[c].epoch
        isStale   == callEpoch < cbEpoch
    IN
    /\ cbCall[c].active
    /\ cbCall' = [cbCall EXCEPT ![c].active = FALSE]
    /\ IF cbState = "Open"
       THEN \* Open always ignores record_ok
            /\ UNCHANGED <<cbState, cbEpoch, staleBreakerClosed>>
       ELSE IF cbState = "HalfOpen"
            THEN IF UseBreakerEpoch
                 THEN IF ~isStale
                      THEN /\ cbState' = "Closed"
                           /\ UNCHANGED <<cbEpoch, staleBreakerClosed>>
                      ELSE \* Stale caller ignored; probe stays HalfOpen
                           /\ UNCHANGED <<cbState, cbEpoch, staleBreakerClosed>>
                 ELSE \* Mutant (Gap 2): stale caller closes HalfOpen prematurely!
                      /\ cbState' = "Closed"
                      /\ staleBreakerClosed' = (staleBreakerClosed \/ isStale)
                      /\ UNCHANGED cbEpoch
            ELSE \* Already Closed
                 /\ UNCHANGED <<cbState, cbEpoch, staleBreakerClosed>>
    /\ UNCHANGED <<
        staleBreakerFailed,
        s3Manifests, manifestVer, nextPutVer, appliedSeq, lanceGen,
        applyInFlight, branchHist, worker, staleGenApplied
       >>

(* Caller reports timeout / 5xx failure (threshold = 1); trips to Open and bumps epoch *)
BreakerRecordFail(c) ==
    LET callEpoch == cbCall[c].epoch
        isStale   == callEpoch < cbEpoch
    IN
    /\ cbCall[c].active
    /\ cbCall' = [cbCall EXCEPT ![c].active = FALSE]
    /\ IF UseBreakerEpoch /\ isStale
       THEN \* Stale failure cannot abort a newer epoch's Closed/HalfOpen state
            /\ UNCHANGED <<cbState, cbEpoch, staleBreakerFailed>>
       ELSE /\ cbState' = "Open"
            /\ cbEpoch' = IF UseBreakerEpoch /\ cbEpoch < MaxEpoch THEN cbEpoch + 1 ELSE cbEpoch
            /\ staleBreakerFailed' = (staleBreakerFailed \/ isStale)
    /\ UNCHANGED <<
        staleBreakerClosed,
        s3Manifests, manifestVer, nextPutVer, appliedSeq, lanceGen,
        applyInFlight, branchHist, worker, staleGenApplied
       >>

(* ---------------- Part B: LanceDbDriver ---------------- *)

AdvanceLanceGen ==
    /\ lanceGen < MaxGen
    /\ lanceGen' = lanceGen + 1
    /\ UNCHANGED <<
        cbState, cbEpoch, cbCall, staleBreakerClosed, staleBreakerFailed,
        s3Manifests, manifestVer, nextPutVer, appliedSeq,
        applyInFlight, branchHist, worker, staleGenApplied
       >>

StartApply(c, seq) ==
    LET ver == IF ReservePutVersion THEN nextPutVer + 1 ELSE manifestVer + 1 IN
    /\ worker[c].pc = "idle"
    /\ seq \in Batches
    /\ seq \notin branchHist
    /\ \A other \in Callers : worker[other].batchSeq # seq
    /\ ver <= MaxVer
    /\ (SerializeApplyDelta => (~applyInFlight /\ seq = appliedSeq + 1))
    /\ applyInFlight' = IF SerializeApplyDelta THEN TRUE ELSE applyInFlight
    /\ nextPutVer' = IF ReservePutVersion THEN ver ELSE nextPutVer
    /\ worker' = [worker EXCEPT ![c] = [
            pc       |-> "putting",
            batchSeq |-> seq,
            putVer   |-> ver,
            prepGen  |-> lanceGen
       ]]
    /\ UNCHANGED <<
        cbState, cbEpoch, cbCall, staleBreakerClosed, staleBreakerFailed,
        s3Manifests, manifestVer, appliedSeq, lanceGen,
        branchHist, staleGenApplied
       >>

(* Conditional PUT (If-None-Match: "*") succeeds on S3 with 200 OK *)
PutManifestOk(c) ==
    LET w == worker[c] IN
    /\ w.pc = "putting"
    /\ w.putVer \notin s3Manifests
    /\ s3Manifests' = s3Manifests \cup {w.putVer}
    /\ worker' = [worker EXCEPT ![c].pc = "put_ok"]
    /\ UNCHANGED <<
        cbState, cbEpoch, cbCall, staleBreakerClosed, staleBreakerFailed,
        manifestVer, nextPutVer, appliedSeq, lanceGen,
        applyInFlight, branchHist, staleGenApplied
       >>

(* Conditional PUT creates manifest on S3, but HTTP reply is lost (5xx/timeout -> Uncertain) *)
PutManifestUncertain(c) ==
    LET w == worker[c] IN
    /\ w.pc = "putting"
    /\ w.putVer \notin s3Manifests
    /\ s3Manifests' = s3Manifests \cup {w.putVer}
    /\ worker' = [worker EXCEPT ![c] = IdleWorker]
    /\ applyInFlight' = IF SerializeApplyDelta THEN FALSE ELSE applyInFlight
    /\ UNCHANGED <<
        cbState, cbEpoch, cbCall, staleBreakerClosed, staleBreakerFailed,
        manifestVer, nextPutVer, appliedSeq, lanceGen,
        branchHist, staleGenApplied
       >>

(* Conditional PUT hits 412 Precondition Failed because manifest version already exists *)
PutManifestConflict412(c) ==
    LET w == worker[c] IN
    /\ w.pc = "putting"
    /\ w.putVer \in s3Manifests
    /\ worker' = [worker EXCEPT ![c] = IdleWorker]
    /\ applyInFlight' = IF SerializeApplyDelta THEN FALSE ELSE applyInFlight
    /\ UNCHANGED <<
        cbState, cbEpoch, cbCall, staleBreakerClosed, staleBreakerFailed,
        s3Manifests, manifestVer, nextPutVer, appliedSeq, lanceGen,
        branchHist, staleGenApplied
       >>

(* Post-exchange state commit under Mutex<LanceState> *)
FinishApply(c) ==
    LET w == worker[c]
        genMismatch == (w.prepGen # lanceGen)
        hasNewer == \E s \in branchHist : w.batchSeq <= s
    IN
    /\ w.pc = "put_ok"
    /\ worker' = [worker EXCEPT ![c] = IdleWorker]
    /\ applyInFlight' = IF SerializeApplyDelta THEN FALSE ELSE applyInFlight
    /\ IF CheckGenPostExchange /\ genMismatch
       THEN \* Fix Gap 3c: refuse stale-generation manifest post-exchange
            /\ UNCHANGED <<manifestVer, appliedSeq, branchHist, staleGenApplied>>
       ELSE /\ staleGenApplied' = (staleGenApplied \/ genMismatch)
            /\ manifestVer' = IF w.putVer > manifestVer THEN w.putVer ELSE manifestVer
            /\ appliedSeq' = IF w.batchSeq > appliedSeq THEN w.batchSeq ELSE appliedSeq
            /\ branchHist' =
                IF SerializeApplyDelta
                THEN branchHist \cup {w.batchSeq}
                ELSE IF hasNewer
                     THEN branchHist \* Mutant (Gap 3b): omits sorted insert, skipping rec.commit_seq <= prev_seq
                     ELSE branchHist \cup {w.batchSeq}
    /\ UNCHANGED <<
        cbState, cbEpoch, cbCall, staleBreakerClosed, staleBreakerFailed,
        s3Manifests, nextPutVer, lanceGen
       >>

Terminated ==
    /\ \A c \in Callers : ~cbCall[c].active /\ worker[c].pc = "idle"
    /\ UNCHANGED vars

Next ==
    \/ AdvanceLanceGen
    \/ \E c \in Callers :
           \/ BreakerAcquireClosed(c)
           \/ BreakerAcquireHalfOpen(c)
           \/ BreakerRecordOk(c)
           \/ BreakerRecordFail(c)
           \/ \E seq \in Batches : StartApply(c, seq)
           \/ PutManifestOk(c)
           \/ PutManifestUncertain(c)
           \/ PutManifestConflict412(c)
           \/ FinishApply(c)
    \/ Terminated

Spec == Init /\ [][Next]_vars

(* ---------------- Safety Invariants ---------------- *)

(* Gap 2: A stale caller from an earlier epoch can never close HalfOpen or abort a newer epoch *)
NoStaleBreakerClose ==
    ~staleBreakerClosed

NoStaleBreakerFail ==
    ~staleBreakerFailed

(* Gap 3a: The next manifest version to PUT is never already occupied on S3 without an active put_ok *)
NoManifestLivelock ==
    LET nextTry == IF ReservePutVersion THEN nextPutVer + 1 ELSE manifestVer + 1 IN
    (nextTry <= MaxVer) =>
        ( nextTry \notin s3Manifests
          \/ \E c \in Callers : worker[c].pc = "put_ok" /\ worker[c].putVer = nextTry )

(* Gap 3b: ReadBarrier::WaitForCommitSeq never observes appliedSeq >= s before seq s is in branchHist *)
NoTornReadBarrier ==
    \A s \in 1..appliedSeq : s \in branchHist

(* Gap 3b: Child branch forked at fork_seq = 1 always retains seq = 1 once appliedSeq >= 1 *)
ForkHistoryPreserved ==
    (appliedSeq >= 1) => (1 \in branchHist)

(* Gap 3c: A manifest prepared under an older generation never commits after advance_generation *)
NoStaleGenManifestApply ==
    ~staleGenApplied

=============================================================================
