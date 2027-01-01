---- MODULE SaveWaves ----
EXTENDS Naturals, Sequences, FiniteSets

\* Models the live pipelined Save wave protocol on main (#342):
\* - `core/crates/layerfs-storage/src/save/publish/register.rs`:
\*     * `IN_FLIGHT` bounded concurrent wave slots
\*     * `wave_chain` mpsc channel passing previous wave's commit verdict (`done.send(ok)`)
\*     * `hold(&batch)` keeps wave visible to local reads until `settle` verifies `lost` winners
\*     * `publication_peer() == None` fallback calls `land()` before inline publish
\* - `engine/crates/layerfs-persistence/src/backend/postgresql/objects/publish_flight.rs`:
\*     * `run_ordered`: flight 1 uploads packs (open tx); wait on `after.recv()`; flight 2 commits rows
\*     * if `after.recv() != Ok(true)` -> `Err(Cancelled)`, open tx rolls back
\* - `core/crates/layerfs-storage/src/save/operation.rs`:
\*     * `Save::drop` waits for all in-flight waves FIFO and sets `write_uncertain` on `Uncertain`
\*
\* Each wave w \in 1..MaxWaves depends on wave w-1 (chain/base dependency).

CONSTANTS
    MaxWaves,
    MaxInFlight,
    MaxFaults,
    UseWaveChain,
    CheckCancel,
    ReleaseHeldAfterCheck,
    TrackUncertain,
    LandOnInlineFallback,
    AllowSpawnFail,
    AllowLostWinner,
    CanonicalIdle

VARIABLES
    nextWave,        \* 1..MaxWaves+1: next wave to send
    faultsUsed,      \* 0..MaxFaults
    \* Per-wave lifecycle: "unsent" | "uploading" | "waiting" | "committed" | "failed" | "unknown" | "cancelled" | "settled"
    wState,
    wCommitted,      \* [1..MaxWaves -> BOOLEAN] whether Store actually committed wave w
    wKnown,          \* [1..MaxWaves -> {"none", "ok", "err", "unknown", "cancelled"}]
    wHeld,           \* [1..MaxWaves -> BOOLEAN] local held overlay active
    wWinnerVerified, \* [1..MaxWaves -> BOOLEAN] lost-winner check completed (if winner raced)
    wHasLost,        \* [1..MaxWaves -> BOOLEAN] wave met concurrent winner
    inFlight,        \* sequence of wave ids sent on peer and not yet landed
    channel,         \* channel[w] \in {"pending", "true", "false"} sent by wave w to wave w+1
    inlinePublished, \* wave published inline when peer == None
    writeUncertain,  \* Save::write_uncertain flag
    aborted,         \* Save stopped sending new waves
    \* Safety / mutant flags
    depsViolated,
    orphanAfterCancel,
    heldReleasedEarly,
    uncertainDropped,
    sendOrderViolated

vars == <<nextWave, faultsUsed, wState, wCommitted, wKnown, wHeld,
          wWinnerVerified, wHasLost, inFlight, channel, inlinePublished,
          writeUncertain, aborted,
          depsViolated, orphanAfterCancel, heldReleasedEarly,
          uncertainDropped, sendOrderViolated>>

Waves == 1..MaxWaves

Init ==
    /\ nextWave = 1
    /\ faultsUsed = 0
    /\ wState = [w \in Waves |-> "unsent"]
    /\ wCommitted = [w \in Waves |-> FALSE]
    /\ wKnown = [w \in Waves |-> "none"]
    /\ wHeld = [w \in Waves |-> FALSE]
    /\ wWinnerVerified = [w \in Waves |-> FALSE]
    /\ wHasLost = [w \in Waves |-> FALSE]
    /\ inFlight = <<>>
    /\ channel = [w \in Waves |-> "pending"]
    /\ inlinePublished = FALSE
    /\ writeUncertain = FALSE
    /\ aborted = FALSE
    /\ depsViolated = FALSE
    /\ orphanAfterCancel = FALSE
    /\ heldReleasedEarly = FALSE
    /\ uncertainDropped = FALSE
    /\ sendOrderViolated = FALSE

SendWave ==
    /\ ~aborted
    /\ nextWave <= MaxWaves
    /\ Len(inFlight) < MaxInFlight
    /\ LET w == nextWave IN
       /\ wState' = [wState EXCEPT ![w] = "uploading"]
       /\ wHeld' = [wHeld EXCEPT ![w] = TRUE]
       /\ inFlight' = Append(inFlight, w)
       /\ nextWave' = nextWave + 1
       /\ UNCHANGED <<faultsUsed, wCommitted, wKnown, wWinnerVerified, wHasLost,
                      channel, inlinePublished, writeUncertain, aborted,
                      depsViolated, orphanAfterCancel, heldReleasedEarly,
                      uncertainDropped, sendOrderViolated>>

\* Spawn of publication thread fails (register.rs:408): releases held, disconnects channel, aborts Save
SpawnFail ==
    /\ AllowSpawnFail
    /\ ~aborted
    /\ nextWave <= MaxWaves
    /\ faultsUsed < MaxFaults
    /\ Len(inFlight) < MaxInFlight
    /\ LET w == nextWave IN
       /\ faultsUsed' = faultsUsed + 1
       /\ aborted' = TRUE
       /\ wState' = [wState EXCEPT ![w] = "failed"]
       /\ wKnown' = [wKnown EXCEPT ![w] = "err"]
       /\ channel' = [channel EXCEPT ![w] = "false"]
       /\ nextWave' = nextWave + 1
       /\ UNCHANGED <<wCommitted, wHeld, wWinnerVerified, wHasLost,
                      inFlight, inlinePublished, writeUncertain,
                      depsViolated, orphanAfterCancel, heldReleasedEarly,
                      uncertainDropped, sendOrderViolated>>

\* Inline fallback when publication_peer() returns None (register.rs:358)
InlineFallback ==
    /\ ~aborted
    /\ nextWave <= MaxWaves
    /\ ~inlinePublished
    /\ IF LandOnInlineFallback THEN Len(inFlight) = 0 ELSE TRUE
    /\ LET w == nextWave
           prevOk == IF w = 1 THEN TRUE ELSE wCommitted[w - 1]
           earlierInFlight == \E i \in 1..Len(inFlight) : inFlight[i] < w
       IN
       /\ wState' = [wState EXCEPT ![w] = "committed"]
       /\ wCommitted' = [wCommitted EXCEPT ![w] = TRUE]
       /\ wKnown' = [wKnown EXCEPT ![w] = "ok"]
       /\ channel' = [channel EXCEPT ![w] = "true"]
       /\ inlinePublished' = TRUE
       /\ nextWave' = nextWave + 1
       /\ depsViolated' = (depsViolated \/ ~prevOk)
       /\ sendOrderViolated' = (sendOrderViolated \/ earlierInFlight)
       /\ UNCHANGED <<faultsUsed, wHeld, wWinnerVerified, wHasLost,
                      inFlight, writeUncertain, aborted,
                      orphanAfterCancel, heldReleasedEarly, uncertainDropped>>

\* Flight 1 completes upload cleanly and moves to wait on `after.recv()`
FinishUpload(w) ==
    /\ wState[w] = "uploading"
    /\ wState' = [wState EXCEPT ![w] = "waiting"]
    /\ UNCHANGED <<nextWave, faultsUsed, wCommitted, wKnown, wHeld,
                   wWinnerVerified, wHasLost, inFlight, channel,
                   inlinePublished, writeUncertain, aborted,
                   depsViolated, orphanAfterCancel, heldReleasedEarly,
                   uncertainDropped, sendOrderViolated>>

\* Flight 1 fails before wait (definitely rolled back, done.send(false))
UploadFail(w) ==
    /\ wState[w] = "uploading"
    /\ faultsUsed < MaxFaults
    /\ faultsUsed' = faultsUsed + 1
    /\ wState' = [wState EXCEPT ![w] = "failed"]
    /\ wKnown' = [wKnown EXCEPT ![w] = "err"]
    /\ channel' = [channel EXCEPT ![w] = "false"]
    /\ UNCHANGED <<nextWave, wCommitted, wHeld, wWinnerVerified, wHasLost,
                   inFlight, inlinePublished, writeUncertain, aborted,
                   depsViolated, orphanAfterCancel, heldReleasedEarly,
                   uncertainDropped, sendOrderViolated>>

\* Flight 2: wait for wave w-1 (if UseWaveChain), then commit (or cancel if prev failed)
CommitWave(w, hasLost) ==
    /\ wState[w] = "waiting"
    /\ (~hasLost \/ AllowLostWinner)
    /\ LET prevCh == IF w = 1 THEN "true" ELSE channel[w - 1]
           prevCmt == IF w = 1 THEN TRUE ELSE wCommitted[w - 1]
           prevReady == (w = 1) \/ (~UseWaveChain) \/ (prevCh # "pending")
           shouldCancel == (UseWaveChain /\ CheckCancel /\ w > 1 /\ prevCh = "false")
           depOk == (w = 1) \/ prevCmt
           outOfOrder == (w > 1 /\ ~prevCmt)
       IN
       /\ prevReady
       /\ IF shouldCancel THEN
              /\ wState' = [wState EXCEPT ![w] = "cancelled"]
              /\ wKnown' = [wKnown EXCEPT ![w] = "cancelled"]
              /\ channel' = [channel EXCEPT ![w] = "false"]
              /\ UNCHANGED <<wCommitted, wHasLost, depsViolated, orphanAfterCancel, sendOrderViolated>>
          ELSE
              /\ wState' = [wState EXCEPT ![w] = "committed"]
              /\ wCommitted' = [wCommitted EXCEPT ![w] = TRUE]
              /\ wKnown' = [wKnown EXCEPT ![w] = "ok"]
              /\ wHasLost' = [wHasLost EXCEPT ![w] = hasLost]
              /\ channel' = [channel EXCEPT ![w] = "true"]
              /\ depsViolated' = (depsViolated \/ ~depOk)
              /\ orphanAfterCancel' = (orphanAfterCancel \/ (w > 1 /\ prevCh = "false"))
              /\ sendOrderViolated' = (sendOrderViolated \/ outOfOrder)
       /\ UNCHANGED <<nextWave, faultsUsed, wHeld, wWinnerVerified,
                      inFlight, inlinePublished, writeUncertain, aborted,
                      heldReleasedEarly, uncertainDropped>>

\* Flight 2 ends Unknown (connection dropped after COMMIT sent; server may have committed)
CommitUnknown(w, actuallyCommitted) ==
    /\ wState[w] = "waiting"
    /\ faultsUsed < MaxFaults
    /\ LET prevCh == IF w = 1 THEN "true" ELSE channel[w - 1]
           prevCmt == IF w = 1 THEN TRUE ELSE wCommitted[w - 1]
           prevReady == (w = 1) \/ (~UseWaveChain) \/ (prevCh # "pending")
           shouldCancel == (UseWaveChain /\ CheckCancel /\ w > 1 /\ prevCh = "false")
       IN
       /\ prevReady
       /\ ~shouldCancel
       /\ faultsUsed' = faultsUsed + 1
       /\ wState' = [wState EXCEPT ![w] = "unknown"]
       /\ wCommitted' = [wCommitted EXCEPT ![w] = actuallyCommitted]
       /\ wKnown' = [wKnown EXCEPT ![w] = "unknown"]
       /\ channel' = [channel EXCEPT ![w] = "false"]
       /\ depsViolated' = (depsViolated \/ (actuallyCommitted /\ w > 1 /\ ~prevCmt))
       /\ UNCHANGED <<nextWave, wHeld, wWinnerVerified, wHasLost,
                      inFlight, inlinePublished, writeUncertain, aborted,
                      orphanAfterCancel, heldReleasedEarly, uncertainDropped, sendOrderViolated>>

\* Land oldest wave in flight (register.rs:433 `land_oldest` + `settle`)
LandOldest ==
    /\ Len(inFlight) > 0
    /\ LET w == Head(inFlight)
           k == wKnown[w]
       IN
       /\ k \in {"ok", "err", "unknown", "cancelled"}
       /\ inFlight' = Tail(inFlight)
       /\ IF k = "ok" THEN
              /\ IF ReleaseHeldAfterCheck THEN
                     /\ wWinnerVerified' = [wWinnerVerified EXCEPT ![w] = TRUE]
                     /\ wHeld' = [wHeld EXCEPT ![w] = FALSE]
                     /\ UNCHANGED heldReleasedEarly
                 ELSE
                     /\ wHeld' = [wHeld EXCEPT ![w] = FALSE]
                     /\ heldReleasedEarly' = (heldReleasedEarly \/ (wHasLost[w] /\ ~wWinnerVerified[w]))
                     /\ UNCHANGED wWinnerVerified
              /\ wState' = [wState EXCEPT ![w] = "settled"]
              /\ UNCHANGED <<aborted, writeUncertain, uncertainDropped>>
          ELSE
              /\ aborted' = TRUE
              /\ wHeld' = [wHeld EXCEPT ![w] = FALSE]
              /\ IF k = "unknown" THEN
                     IF TrackUncertain THEN
                         /\ writeUncertain' = TRUE
                         /\ UNCHANGED uncertainDropped
                     ELSE
                         /\ uncertainDropped' = TRUE
                         /\ UNCHANGED writeUncertain
                 ELSE
                     UNCHANGED <<writeUncertain, uncertainDropped>>
              /\ UNCHANGED <<wState, wWinnerVerified, heldReleasedEarly>>
       /\ UNCHANGED <<nextWave, faultsUsed, wCommitted, wKnown, wHasLost,
                      channel, inlinePublished,
                      depsViolated, orphanAfterCancel, sendOrderViolated>>

Terminated ==
    /\ (nextWave > MaxWaves \/ aborted)
    /\ Len(inFlight) = 0
    /\ UNCHANGED vars

Next ==
    \/ SendWave
    \/ SpawnFail
    \/ InlineFallback
    \/ \E w \in Waves : FinishUpload(w)
    \/ \E w \in Waves : UploadFail(w)
    \/ \E w \in Waves, l \in BOOLEAN : CommitWave(w, l)
    \/ \E w \in Waves, c \in BOOLEAN : CommitUnknown(w, c)
    \/ LandOldest
    \/ Terminated

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ nextWave \in 1..(MaxWaves + 1)
    /\ faultsUsed \in 0..MaxFaults
    /\ Len(inFlight) <= MaxInFlight

DepsBeforeRef == ~depsViolated
SendOrderCommit == ~sendOrderViolated
NoOrphanAfterCancel == ~orphanAfterCancel
HeldUntilLostChecked == ~heldReleasedEarly
UnknownSetsUncertain == ~uncertainDropped
====
