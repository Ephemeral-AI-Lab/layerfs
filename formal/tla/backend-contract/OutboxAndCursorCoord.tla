----------------------- MODULE OutboxAndCursorCoord -----------------------
(*
 * Formal TLA+ model of LayerFS #525 distributed outbox & cursor coordination:
 *   1. PostgreSQL catalog_outbox MVCC visibility:
 *      - Concurrent transactions allocate xid8 (tx_xid) at BeginTx and
 *        non-transactional BIGSERIAL commit_seq at InsertOutbox.
 *      - pg_advisory_xact_lock serializes nextval..COMMIT/ROLLBACK so commit_seq
 *        order strictly matches commit order even under rollbacks.
 *      - poll_outbox_contiguous reads committed MVCC rows without cluster-wide xmin stalling (Gap 5).
 *   2. CommitWake lock-free 1-slot post-commit wakeup (fetch_max + swap(true) vs
 *      swap(false) + load).
 *   3. PluginCursor::validate_and_advance monotonic (catalog_generation, commit_seq)
 *      across compaction generation bumps (exposes Gap 1 when cross-gen commit_seq
 *      rewind is not rejected).
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Txs,                          \* e.g. {1, 2, 3}
    MaxGen,                       \* e.g. 2
    UseAdvisoryLock,              \* TRUE: pg_advisory_xact_lock; FALSE: xid/seq inversion
    GateByClusterXmin,            \* FALSE: advisory-lock MVCC (fix Gap 5); TRUE: cluster-wide xmin stall
    CursorRejectCrossGenSeqRewind,\* TRUE: fix Gap 1; FALSE: mutant omits cross-gen rewind guard
    CommitWakeCorrectOrder        \* TRUE: fetch_max then pending=TRUE; FALSE: reversed

Min(S) == CHOOSE x \in S : \A y \in S : x <= y
Max(S) == CHOOSE x \in S : \A y \in S : x >= y

VARIABLES
    nextXid,          \* 1..4
    nextSeq,          \* 1..4 (non-transactional PG sequence; never rolls back)
    catGen,           \* 1..MaxGen
    advLock,          \* 0 (free) or t \in Txs
    tx,               \* [Txs -> [status, xid, seq, gen]]
    outbox,           \* committed outbox rows: set of [seq, xid, gen]
    pollerHwm,        \* highest commit_seq delivered by poll_outbox_contiguous
    pollerDelivered,  \* set of commit_seq values delivered by poller
    curGen,           \* PluginCursor.catalog_generation
    curSeq,           \* PluginCursor.commit_seq
    cursorRewound,    \* TRUE iff PluginCursor ever decreased commit_seq
    wakeLatest,       \* CommitWake.latest_seq
    wakePending,      \* CommitWake.pending
    wakeProdPc,       \* [Txs -> {"none", "s1", "s2", "done"}]
    wakeConsPc,       \* {"idle", "cleared"}
    wakeConsSeen,     \* highest seq observed by consumer take()
    maxCommittedSeq,  \* highest committed outbox seq
    unrelatedXid,     \* 0 = closed, 1 = unrelated open PG tx in another schema pinning cluster xmin
    stalledByUnrelated\* TRUE iff poll_outbox_contiguous was blocked solely by unrelatedXid

vars == <<
    nextXid, nextSeq, catGen, advLock, tx, outbox,
    pollerHwm, pollerDelivered, curGen, curSeq, cursorRewound,
    wakeLatest, wakePending, wakeProdPc, wakeConsPc, wakeConsSeen,
    maxCommittedSeq, unrelatedXid, stalledByUnrelated
>>

Init ==
    /\ nextXid = 2
    /\ nextSeq = 1
    /\ catGen = 1
    /\ advLock = 0
    /\ tx = [t \in Txs |-> [status |-> "idle", xid |-> 0, seq |-> 0, gen |-> 1]]
    /\ outbox = {}
    /\ pollerHwm = 0
    /\ pollerDelivered = {}
    /\ curGen = 1
    /\ curSeq = 0
    /\ cursorRewound = FALSE
    /\ wakeLatest = 0
    /\ wakePending = FALSE
    /\ wakeProdPc = [t \in Txs |-> "none"]
    /\ wakeConsPc = "idle"
    /\ wakeConsSeen = 0
    /\ maxCommittedSeq = 0
    /\ unrelatedXid = 1
    /\ stalledByUnrelated = FALSE

ActiveXids ==
    {tx[t].xid : t \in {u \in Txs : tx[u].status \in {"started", "inserted"}}}
    \cup (IF unrelatedXid # 0 THEN {unrelatedXid} ELSE {})

SnapshotXmin ==
    IF ActiveXids = {} THEN nextXid ELSE Min(ActiveXids)

(* Compaction advances catalog_generation *)
BumpCatalogGen ==
    /\ catGen < MaxGen
    /\ catGen' = catGen + 1
    /\ UNCHANGED <<
        nextXid, nextSeq, advLock, tx, outbox, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeLatest, wakePending, wakeProdPc,
        wakeConsPc, wakeConsSeen, maxCommittedSeq, unrelatedXid, stalledByUnrelated
       >>

(* Unrelated transaction in another schema finishes *)
CloseUnrelatedTx ==
    /\ unrelatedXid # 0
    /\ unrelatedXid' = 0
    /\ UNCHANGED <<
        nextXid, nextSeq, catGen, advLock, tx, outbox, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeLatest, wakePending, wakeProdPc,
        wakeConsPc, wakeConsSeen, maxCommittedSeq, stalledByUnrelated
       >>

(* PG transaction begins and receives monotonic xid8 *)
BeginTx(t) ==
    /\ tx[t].status = "idle"
    /\ nextXid <= 4
    /\ tx' = [tx EXCEPT ![t] = [status |-> "started", xid |-> nextXid, seq |-> 0, gen |-> catGen]]
    /\ nextXid' = nextXid + 1
    /\ UNCHANGED <<
        nextSeq, catGen, advLock, outbox, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeLatest, wakePending, wakeProdPc,
        wakeConsPc, wakeConsSeen, maxCommittedSeq, unrelatedXid, stalledByUnrelated
       >>

(* PG transaction acquires pg_advisory_xact_lock (when enabled) and inserts into catalog_outbox *)
InsertOutbox(t) ==
    /\ tx[t].status = "started"
    /\ nextSeq <= 3
    /\ (UseAdvisoryLock => advLock = 0)
    /\ advLock' = IF UseAdvisoryLock THEN t ELSE advLock
    /\ tx' = [tx EXCEPT ![t].status = "inserted", ![t].seq = nextSeq, ![t].gen = catGen]
    /\ nextSeq' = nextSeq + 1
    /\ UNCHANGED <<
        nextXid, catGen, outbox, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeLatest, wakePending, wakeProdPc,
        wakeConsPc, wakeConsSeen, maxCommittedSeq, unrelatedXid, stalledByUnrelated
       >>

(* PG transaction commits: outbox row becomes visible, advisory lock released, CommitWake starts *)
CommitTx(t) ==
    LET row == [seq |-> tx[t].seq, xid |-> tx[t].xid, gen |-> tx[t].gen] IN
    /\ tx[t].status = "inserted"
    /\ outbox' = outbox \cup {row}
    /\ advLock' = IF advLock = t THEN 0 ELSE advLock
    /\ tx' = [tx EXCEPT ![t].status = "committed"]
    /\ wakeProdPc' = [wakeProdPc EXCEPT ![t] = "s1"]
    /\ maxCommittedSeq' = IF tx[t].seq > maxCommittedSeq THEN tx[t].seq ELSE maxCommittedSeq
    /\ UNCHANGED <<
        nextXid, nextSeq, catGen, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeLatest, wakePending,
        wakeConsPc, wakeConsSeen, unrelatedXid, stalledByUnrelated
       >>

(* PG transaction rolls back: row discarded, advisory lock released, nextSeq NOT rolled back *)
AbortTx(t) ==
    /\ tx[t].status \in {"started", "inserted"}
    /\ advLock' = IF advLock = t THEN 0 ELSE advLock
    /\ tx' = [tx EXCEPT ![t].status = "aborted"]
    /\ UNCHANGED <<
        nextXid, nextSeq, catGen, outbox, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeLatest, wakePending, wakeProdPc,
        wakeConsPc, wakeConsSeen, maxCommittedSeq, unrelatedXid, stalledByUnrelated
       >>

(* poll_outbox_contiguous: reads committed outbox rows with seq > pollerHwm *)
PollOutbox ==
    LET candidates == {r \in outbox : r.seq > pollerHwm}
        blocking   == IF GateByClusterXmin
                      THEN {r \in candidates : r.xid >= SnapshotXmin}
                      ELSE {}
        cutoff     == IF blocking = {} THEN 999 ELSE Min({r.seq : r \in blocking})
        deliver    == {r \in candidates : r.seq < cutoff}
        inFlightOutbox == {u \in Txs : tx[u].status = "inserted"}
    IN
    /\ candidates # {}
    /\ IF deliver # {}
       THEN /\ pollerDelivered' = pollerDelivered \cup {r.seq : r \in deliver}
            /\ pollerHwm' = Max({r.seq : r \in deliver})
            /\ UNCHANGED stalledByUnrelated
       ELSE /\ GateByClusterXmin
            /\ unrelatedXid # 0
            /\ inFlightOutbox = {}
            /\ ~stalledByUnrelated
            /\ stalledByUnrelated' = TRUE
            /\ UNCHANGED <<pollerDelivered, pollerHwm>>
    /\ UNCHANGED <<
        nextXid, nextSeq, catGen, advLock, tx, outbox,
        curGen, curSeq, cursorRewound, wakeLatest, wakePending, wakeProdPc,
        wakeConsPc, wakeConsSeen, maxCommittedSeq, unrelatedXid
       >>

(* PluginCursor::validate_and_advance receiving a (gen, seq) message (possibly reordered across compaction) *)
AdvanceCursor(g, s) ==
    LET accept ==
            IF CursorRejectCrossGenSeqRewind
            THEN (g >= curGen /\ s >= curSeq)
            ELSE (g > curGen \/ (g = curGen /\ s >= curSeq))
    IN
    /\ g \in 1..catGen
    /\ s \in 1..3
    /\ (g # curGen \/ s # curSeq)
    /\ accept
    /\ ~cursorRewound
    /\ curGen' = g
    /\ curSeq' = s
    /\ cursorRewound' = (cursorRewound \/ (s < curSeq))
    /\ UNCHANGED <<
        nextXid, nextSeq, catGen, advLock, tx, outbox, pollerHwm, pollerDelivered,
        wakeLatest, wakePending, wakeProdPc, wakeConsPc, wakeConsSeen, maxCommittedSeq,
        unrelatedXid, stalledByUnrelated
       >>

(* CommitWake producer step 1 *)
WakeNotifyStep1(t) ==
    /\ wakeProdPc[t] = "s1"
    /\ IF CommitWakeCorrectOrder
       THEN /\ wakeLatest' = IF tx[t].seq > wakeLatest THEN tx[t].seq ELSE wakeLatest
            /\ UNCHANGED wakePending
       ELSE /\ wakePending' = TRUE
            /\ UNCHANGED wakeLatest
    /\ wakeProdPc' = [wakeProdPc EXCEPT ![t] = "s2"]
    /\ UNCHANGED <<
        nextXid, nextSeq, catGen, advLock, tx, outbox, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeConsPc, wakeConsSeen, maxCommittedSeq,
        unrelatedXid, stalledByUnrelated
       >>

(* CommitWake producer step 2 *)
WakeNotifyStep2(t) ==
    /\ wakeProdPc[t] = "s2"
    /\ IF CommitWakeCorrectOrder
       THEN /\ wakePending' = TRUE
            /\ UNCHANGED wakeLatest
       ELSE /\ wakeLatest' = IF tx[t].seq > wakeLatest THEN tx[t].seq ELSE wakeLatest
            /\ UNCHANGED wakePending
    /\ wakeProdPc' = [wakeProdPc EXCEPT ![t] = "done"]
    /\ UNCHANGED <<
        nextXid, nextSeq, catGen, advLock, tx, outbox, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeConsPc, wakeConsSeen, maxCommittedSeq,
        unrelatedXid, stalledByUnrelated
       >>

(* CommitWake consumer take() step 1: pending.swap(false) *)
WakeTakeStep1 ==
    /\ wakeConsPc = "idle"
    /\ wakePending = TRUE
    /\ wakePending' = FALSE
    /\ wakeConsPc' = "cleared"
    /\ UNCHANGED <<
        nextXid, nextSeq, catGen, advLock, tx, outbox, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeLatest, wakeProdPc, wakeConsSeen, maxCommittedSeq,
        unrelatedXid, stalledByUnrelated
       >>

(* CommitWake consumer take() step 2: latest_seq.load() *)
WakeTakeStep2 ==
    /\ wakeConsPc = "cleared"
    /\ wakeConsSeen' = IF wakeLatest > wakeConsSeen THEN wakeLatest ELSE wakeConsSeen
    /\ wakeConsPc' = "idle"
    /\ UNCHANGED <<
        nextXid, nextSeq, catGen, advLock, tx, outbox, pollerHwm, pollerDelivered,
        curGen, curSeq, cursorRewound, wakeLatest, wakePending, wakeProdPc, maxCommittedSeq,
        unrelatedXid, stalledByUnrelated
       >>

Terminated ==
    /\ \A t \in Txs : tx[t].status \in {"committed", "aborted"}
    /\ \A t \in Txs : wakeProdPc[t] \in {"none", "done"}
    /\ wakeConsPc = "idle"
    /\ ~wakePending
    /\ \A r \in outbox : r.seq <= pollerHwm
    /\ UNCHANGED vars

Next ==
    \/ BumpCatalogGen
    \/ CloseUnrelatedTx
    \/ \E t \in Txs :
           \/ BeginTx(t)
           \/ InsertOutbox(t)
           \/ CommitTx(t)
           \/ AbortTx(t)
           \/ WakeNotifyStep1(t)
           \/ WakeNotifyStep2(t)
    \/ PollOutbox
    \/ \E g \in 1..MaxGen, s \in 1..3 : AdvanceCursor(g, s)
    \/ WakeTakeStep1
    \/ WakeTakeStep2
    \/ Terminated

Spec == Init /\ [][Next]_vars

(* ---------------- Safety Invariants ---------------- *)

(* No committed or in-flight outbox row with seq <= pollerHwm is ever skipped *)
NoOutboxGap ==
    /\ \A r \in outbox : (r.seq <= pollerHwm) => (r.seq \in pollerDelivered)
    /\ \A t \in Txs : (tx[t].status = "inserted") => (tx[t].seq > pollerHwm)

(* PluginCursor.commit_seq never decreases, even across catalog_generation bumps *)
CursorCommitSeqMonotonic ==
    ~cursorRewound

(* Once all notify() calls and take() finish with pending=FALSE, consumer saw maxCommittedSeq *)
CommitWakeNoLostSignal ==
    ( /\ \A t \in Txs : wakeProdPc[t] \in {"none", "done"}
      /\ wakeConsPc = "idle"
      /\ ~wakePending )
    => (wakeConsSeen >= maxCommittedSeq)

(* Gap 5: An unrelated open PG transaction in another schema must never stall outbox polling *)
NoUnrelatedTxOutboxStall ==
    ~stalledByUnrelated

=============================================================================
