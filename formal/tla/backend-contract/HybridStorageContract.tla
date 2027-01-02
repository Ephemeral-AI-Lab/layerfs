----------------------- MODULE HybridStorageContract -----------------------
(*
 * Formal TLA+ model of LayerFS #525 unified storage backend contract:
 *   - CatalogBackend<C, E> prepare_publication -> ExternalPackStore confirm
 *   - PostgresHybridCatalog (Schema 9): pack, object_location, object_location_slot,
 *     attempt_binding, catalog_outbox, catalog_incarnation (FOR SHARE),
 *     DisabledRetirement (external blobs never deleted on abort/failure).
 *
 * Models concurrent writers, lost external PUT acknowledgements (Uncertain),
 * pre-existing / colliding external blobs, compaction generation bumps,
 * cross-store misrouting, and process crashes between catalog transactions.
 *
 * Mutant flags reproduce real protocol gaps (notably MutSeparateTx, which
 * exposes the crash window when register, append_outbox, and bind_attempt
 * execute in separate PostgreSQL transactions) and structural regressions.
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Writers,                \* e.g. {"w1", "w2"}
    Objects,                \* e.g. {"o1", "o2"}
    Stores,                 \* e.g. {"storeA", "storeB"}
    MaxGen,                 \* e.g. 2
    AtomicRegisterOutbox,   \* TRUE: single atomic PG tx; FALSE: separate txs (Gap 4)
    EnforceGenFence,        \* TRUE: verify CatalogPublication.catalog_generation
    VerifySameKeyReadback,  \* TRUE: confirm_with_key verifies bytes on AlreadyExists/Uncertain
    AllowDeleteOnAbort,     \* FALSE: DisabledRetirement (immutable external store)
    EnforceStoreIdMatch,    \* TRUE: refuse external packs from foreign store_id at register
    EnforceUniqueSlot,      \* TRUE: unique index object_location_slot blocks cross-batch aliasing
    EnforceAttemptFinality  \* TRUE: attempt_binding refuses Aborted->Committed / Committed->Bound

ASSUME "storeA" \in Stores

Keys == {"k_o1", "k_o2"}
KeyFor(o) == IF o = "o1" THEN "k_o1" ELSE "k_o2"
ValidContent(o) == IF o = "o1" THEN "val_o1" ELSE "val_o2"

VARIABLES
    extStore,             \* [Stores -> [Keys -> {"none", "val_o1", "val_o2", "corrupt"}]]
    corruptSeeded,        \* BOOLEAN: allow at most one pre-existing corrupt external key
    catGen,               \* 1..MaxGen (history_meta.catalog_incarnation)
    catPacks,             \* set of [packId, key, expected, op, prepGen, store]
    catObjLoc,            \* [Objects -> 0..3] (0 = absent; first-writer-wins)
    catSlots,             \* [1..3 -> {"none"} \cup Objects] (unique object_location_slot)
    attempts,             \* [Writers -> [state, commitSeq, packId]]
    outbox,               \* set of [seq, gen, op, obj]
    nextSeq,              \* 1..4
    nextPackId,           \* 1..4
    wState,               \* [Writers -> record]
    badAttemptTransition, \* BOOLEAN
    badSlotAlias          \* BOOLEAN

vars == <<
    extStore, corruptSeeded, catGen, catPacks, catObjLoc, catSlots,
    attempts, outbox, nextSeq, nextPackId, wState,
    badAttemptTransition, badSlotAlias
>>

IdleWriter == [
    pc          |-> "idle",
    obj         |-> "none",
    key         |-> "none",
    packId      |-> 0,
    prepGen     |-> 0,
    targetStore |-> "none",
    seq         |-> 0
]

Init ==
    /\ extStore = [s \in Stores |-> [k \in Keys |-> "none"]]
    /\ corruptSeeded = FALSE
    /\ catGen = 1
    /\ catPacks = {}
    /\ catObjLoc = [o \in Objects |-> 0]
    /\ catSlots = [pid \in 1..3 |-> "none"]
    /\ attempts = [w \in Writers |-> [state |-> "none", commitSeq |-> 0, packId |-> 0]]
    /\ outbox = {}
    /\ nextSeq = 1
    /\ nextPackId = 1
    /\ wState = [w \in Writers |-> IdleWriter]
    /\ badAttemptTransition = FALSE
    /\ badSlotAlias = FALSE

(* Environment fault: an unrelated or corrupt blob already occupies a key before put *)
SeedCorruptExternal(k) ==
    /\ ~corruptSeeded
    /\ extStore["storeA"][k] = "none"
    /\ extStore' = [extStore EXCEPT !["storeA"][k] = "corrupt"]
    /\ corruptSeeded' = TRUE
    /\ UNCHANGED <<
        catGen, catPacks, catObjLoc, catSlots, attempts, outbox,
        nextSeq, nextPackId, wState, badAttemptTransition, badSlotAlias
       >>

(* Compaction advances history_meta.catalog_incarnation *)
BumpGeneration ==
    /\ catGen < MaxGen
    /\ catGen' = catGen + 1
    /\ UNCHANGED <<
        extStore, corruptSeeded, catPacks, catObjLoc, catSlots, attempts, outbox,
        nextSeq, nextPackId, wState, badAttemptTransition, badSlotAlias
       >>

(* Step 1: prepare_publication reserves pack_id (or targets slot 1 to test slot-aliasing guard),
   captures catalog_generation, and pre-binds attempt *)
Prepare(w, o, s, aliasSlot) ==
    LET pid == IF aliasSlot /\ nextPackId > 1 THEN 1 ELSE nextPackId IN
    /\ wState[w].pc = "idle"
    /\ nextPackId <= 3
    /\ (aliasSlot => nextPackId > 1)
    /\ wState' = [wState EXCEPT ![w] = [
            pc          |-> "prepared",
            obj         |-> o,
            key         |-> KeyFor(o),
            packId      |-> pid,
            prepGen     |-> catGen,
            targetStore |-> s,
            seq         |-> 0
       ]]
    /\ attempts' = [attempts EXCEPT ![w] = [
            state     |-> "Bound",
            commitSeq |-> 0,
            packId    |-> pid
       ]]
    /\ nextPackId' = IF aliasSlot THEN nextPackId ELSE nextPackId + 1
    /\ UNCHANGED <<
        extStore, corruptSeeded, catGen, catPacks, catObjLoc, catSlots,
        outbox, nextSeq, badAttemptTransition, badSlotAlias
       >>

(* Step 2a: create_if_absent succeeds on empty key with acknowledged reply *)
PutExternalOk(w) ==
    LET ws == wState[w] IN
    /\ ws.pc = "prepared"
    /\ extStore[ws.targetStore][ws.key] = "none"
    /\ extStore' = [extStore EXCEPT ![ws.targetStore][ws.key] = ValidContent(ws.obj)]
    /\ wState' = [wState EXCEPT ![w].pc = "confirmed"]
    /\ UNCHANGED <<
        corruptSeeded, catGen, catPacks, catObjLoc, catSlots, attempts, outbox,
        nextSeq, nextPackId, badAttemptTransition, badSlotAlias
       >>

(* Step 2b: create_if_absent writes blob on external store, but HTTP reply is lost (Uncertain):
   matches external.rs confirm_with_key, which immediately propagates Uncertain without readback *)
PutExternalUncertain(w) ==
    LET ws == wState[w] IN
    /\ ws.pc = "prepared"
    /\ extStore' = IF extStore[ws.targetStore][ws.key] = "none"
                   THEN [extStore EXCEPT ![ws.targetStore][ws.key] = ValidContent(ws.obj)]
                   ELSE extStore
    /\ wState' = [wState EXCEPT ![w].pc = "aborted"]
    /\ attempts' = [attempts EXCEPT ![w].state = "Aborted"]
    /\ UNCHANGED <<
        corruptSeeded, catGen, catPacks, catObjLoc, catSlots, outbox,
        nextSeq, nextPackId, badAttemptTransition, badSlotAlias
       >>

(* Step 2c: create_if_absent observes AlreadyExists on external store (must verify via read_pack) *)
PutExternalAlreadyExists(w) ==
    LET ws == wState[w] IN
    /\ ws.pc = "prepared"
    /\ extStore[ws.targetStore][ws.key] # "none"
    /\ wState' = [wState EXCEPT ![w].pc = "already_exists"]
    /\ UNCHANGED <<
        extStore, corruptSeeded, catGen, catPacks, catObjLoc, catSlots, attempts,
        outbox, nextSeq, nextPackId, badAttemptTransition, badSlotAlias
       >>

(* Step 2d: bounded read_pack confirmation after AlreadyExists *)
ConfirmReadback(w) ==
    LET ws == wState[w]
        actual == extStore[ws.targetStore][ws.key]
    IN
    /\ ws.pc = "already_exists"
    /\ actual # "none"
    /\ IF VerifySameKeyReadback
       THEN IF actual = ValidContent(ws.obj)
            THEN /\ wState' = [wState EXCEPT ![w].pc = "confirmed"]
                 /\ UNCHANGED <<attempts, badAttemptTransition>>
            ELSE \* Mismatched external bytes: refuse and abort attempt
                 /\ wState' = [wState EXCEPT ![w].pc = "aborted"]
                 /\ attempts' = [attempts EXCEPT ![w].state = "Aborted"]
                 /\ badAttemptTransition' = (badAttemptTransition \/ attempts[w].state # "Bound")
       ELSE \* Mutant: trusts AlreadyExists/Uncertain without readback digest check
            /\ wState' = [wState EXCEPT ![w].pc = "confirmed"]
            /\ UNCHANGED <<attempts, badAttemptTransition>>
    /\ UNCHANGED <<
        extStore, corruptSeeded, catGen, catPacks, catObjLoc, catSlots,
        outbox, nextSeq, nextPackId, badSlotAlias
       >>

(* Abort path before registration; tests DisabledRetirement vs DeleteOnAbort *)
AbortBeforeRegister(w) ==
    LET ws == wState[w] IN
    /\ ws.pc \in {"prepared", "already_exists", "confirmed"}
    /\ wState' = [wState EXCEPT ![w].pc = "aborted"]
    /\ attempts' = [attempts EXCEPT ![w].state = "Aborted"]
    /\ badAttemptTransition' = (badAttemptTransition \/ attempts[w].state # "Bound")
    /\ extStore' = IF AllowDeleteOnAbort
                   THEN [extStore EXCEPT ![ws.targetStore][ws.key] = "none"]
                   ELSE extStore
    /\ UNCHANGED <<
        corruptSeeded, catGen, catPacks, catObjLoc, catSlots,
        outbox, nextSeq, nextPackId, badSlotAlias
       >>

(* Step 3 (Safe): Atomic register_committed_with_outbox in ONE PostgreSQL transaction *)
RegisterAtomic(w) ==
    LET ws == wState[w]
        packRec == [
            packId   |-> ws.packId,
            key      |-> ws.key,
            expected |-> ValidContent(ws.obj),
            op       |-> w,
            prepGen  |-> ws.prepGen,
            store    |-> ws.targetStore
        ]
        winObj == (catObjLoc[ws.obj] = 0)
        slotFree == (catSlots[ws.packId] = "none")
    IN
    /\ AtomicRegisterOutbox
    /\ ws.pc = "confirmed"
    /\ nextSeq <= 3
    /\ (EnforceGenFence => ws.prepGen = catGen)
    /\ (EnforceStoreIdMatch => ws.targetStore = "storeA")
    /\ (EnforceUniqueSlot => (~winObj \/ slotFree))
    /\ attempts[w].state = "Bound"
    /\ catPacks' = catPacks \cup {packRec}
    /\ catObjLoc' = IF winObj THEN [catObjLoc EXCEPT ![ws.obj] = ws.packId] ELSE catObjLoc
    /\ catSlots' = IF winObj /\ slotFree
                   THEN [catSlots EXCEPT ![ws.packId] = ws.obj]
                   ELSE catSlots
    /\ badSlotAlias' = (badSlotAlias \/ (winObj /\ ~slotFree))
    /\ outbox' = outbox \cup {[seq |-> nextSeq, gen |-> catGen, op |-> w, obj |-> ws.obj]}
    /\ attempts' = [attempts EXCEPT ![w].state = "Committed", ![w].commitSeq = nextSeq]
    /\ nextSeq' = nextSeq + 1
    /\ wState' = [wState EXCEPT ![w].pc = "done", ![w].seq = nextSeq]
    /\ UNCHANGED <<extStore, corruptSeeded, catGen, nextPackId, badAttemptTransition>>

(* Step 3 (Mutant MutSeparateTx): 3 separate PG transactions with crash points between *)
RegisterPackOnly(w) ==
    LET ws == wState[w]
        packRec == [
            packId   |-> ws.packId,
            key      |-> ws.key,
            expected |-> ValidContent(ws.obj),
            op       |-> w,
            prepGen  |-> ws.prepGen,
            store    |-> ws.targetStore
        ]
        winObj == (catObjLoc[ws.obj] = 0)
        slotFree == (catSlots[ws.packId] = "none")
    IN
    /\ ~AtomicRegisterOutbox
    /\ ws.pc = "confirmed"
    /\ (EnforceGenFence => ws.prepGen = catGen)
    /\ (EnforceStoreIdMatch => ws.targetStore = "storeA")
    /\ (EnforceUniqueSlot => (~winObj \/ slotFree))
    /\ catPacks' = catPacks \cup {packRec}
    /\ catObjLoc' = IF winObj THEN [catObjLoc EXCEPT ![ws.obj] = ws.packId] ELSE catObjLoc
    /\ catSlots' = IF winObj /\ slotFree
                   THEN [catSlots EXCEPT ![ws.packId] = ws.obj]
                   ELSE catSlots
    /\ badSlotAlias' = (badSlotAlias \/ (winObj /\ ~slotFree))
    /\ wState' = [wState EXCEPT ![w].pc = "reg_only"]
    /\ UNCHANGED <<
        extStore, corruptSeeded, catGen, attempts, outbox,
        nextSeq, nextPackId, badAttemptTransition
       >>

AppendOutboxSeparate(w) ==
    LET ws == wState[w] IN
    /\ ~AtomicRegisterOutbox
    /\ ws.pc = "reg_only"
    /\ nextSeq <= 3
    /\ outbox' = outbox \cup {[seq |-> nextSeq, gen |-> catGen, op |-> w, obj |-> ws.obj]}
    /\ wState' = [wState EXCEPT ![w].pc = "reg_outbox", ![w].seq = nextSeq]
    /\ nextSeq' = nextSeq + 1
    /\ UNCHANGED <<
        extStore, corruptSeeded, catGen, catPacks, catObjLoc, catSlots,
        attempts, nextPackId, badAttemptTransition, badSlotAlias
       >>

BindCommittedSeparate(w) ==
    LET ws == wState[w] IN
    /\ ~AtomicRegisterOutbox
    /\ ws.pc = "reg_outbox"
    /\ attempts' = [attempts EXCEPT ![w].state = "Committed", ![w].commitSeq = ws.seq]
    /\ badAttemptTransition' = (badAttemptTransition \/ attempts[w].state # "Bound")
    /\ wState' = [wState EXCEPT ![w].pc = "done"]
    /\ UNCHANGED <<
        extStore, corruptSeeded, catGen, catPacks, catObjLoc, catSlots,
        outbox, nextSeq, nextPackId, badSlotAlias
       >>

CrashBetweenSeparateTxs(w) ==
    /\ ~AtomicRegisterOutbox
    /\ wState[w].pc \in {"reg_only", "reg_outbox"}
    /\ wState' = [wState EXCEPT ![w].pc = "crashed"]
    /\ UNCHANGED <<
        extStore, corruptSeeded, catGen, catPacks, catObjLoc, catSlots,
        attempts, outbox, nextSeq, nextPackId, badAttemptTransition, badSlotAlias
       >>

(* Replay/race trying to mutate an already-finalized attempt_binding (Aborted->Committed or Committed->Aborted) *)
RetryFinalizedAttempt(w) ==
    /\ attempts[w].state \in {"Committed", "Aborted"}
    /\ ~EnforceAttemptFinality
    /\ ~badAttemptTransition
    /\ attempts' = [attempts EXCEPT ![w].state = IF attempts[w].state = "Aborted" THEN "Committed" ELSE "Aborted"]
    /\ badAttemptTransition' = TRUE
    /\ UNCHANGED <<
        extStore, corruptSeeded, catGen, catPacks, catObjLoc, catSlots,
        outbox, nextSeq, nextPackId, wState, badSlotAlias
       >>

(* Stuttering termination once all writers finished so TLC does not report benign end-of-run as deadlock *)
Terminated ==
    /\ \A w \in Writers : wState[w].pc \in {"done", "aborted", "crashed"}
    /\ UNCHANGED vars

Next ==
    \/ \E k \in Keys : SeedCorruptExternal(k)
    \/ BumpGeneration
    \/ \E w \in Writers, o \in Objects, s \in Stores, a \in BOOLEAN : Prepare(w, o, s, a)
    \/ \E w \in Writers :
           \/ PutExternalOk(w)
           \/ PutExternalUncertain(w)
           \/ PutExternalAlreadyExists(w)
           \/ ConfirmReadback(w)
           \/ AbortBeforeRegister(w)
           \/ RegisterAtomic(w)
           \/ RegisterPackOnly(w)
           \/ AppendOutboxSeparate(w)
           \/ BindCommittedSeparate(w)
           \/ CrashBetweenSeparateTxs(w)
           \/ RetryFinalizedAttempt(w)
    \/ Terminated

Spec == Init /\ [][Next]_vars

(* ---------------- Safety Invariants ---------------- *)

NoDanglingExternalRef ==
    \A p \in catPacks : extStore["storeA"][p.key] # "none"

NoMismatchedExternalBytes ==
    \A p \in catPacks : extStore["storeA"][p.key] = p.expected

NoCrossGenRegister ==
    \A p \in catPacks :
        \A e \in outbox : (e.op = p.op) => (p.prepGen = e.gen)

NoDuplicateSlot ==
    /\ ~badSlotAlias
    /\ \A o1, o2 \in Objects :
           (catObjLoc[o1] # 0 /\ catObjLoc[o1] = catObjLoc[o2]) => (o1 = o2)
    /\ \A o \in Objects :
           catObjLoc[o] # 0 => \E p \in catPacks : p.packId = catObjLoc[o]

AttemptFinalityMonotonic ==
    ~badAttemptTransition

NoCrossStoreConfirmation ==
    \A p \in catPacks : p.store = "storeA"

NoCrashSplitCommitAndOutbox ==
    \A w \in Writers :
        wState[w].pc \in {"crashed", "done"} =>
            ( (\E p \in catPacks : p.op = w)
              <=>
              (attempts[w].state = "Committed"
               /\ \E e \in outbox : e.op = w /\ e.seq = attempts[w].commitSeq) )

=============================================================================
