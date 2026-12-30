//! Transaction permissions, snapshot scope and lane ownership.
/// What a transaction may do, and whether it waits for the lane row.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Mode {
    /// One read-only snapshot.
    Read,
    /// A write, serialized behind the lane row unless nested in a held lane.
    Write,
    /// A writable repeatable-read snapshot that never waits for the lane row:
    /// the mark's closure and its `kept_node` write see one fixed snapshot
    /// while publications continue. A second mark is the only row-level
    /// contention, and it reports the engine's serialization failure.
    Snapshot,
    /// A write of new immutable rows only (pack bodies), without the lane.
    Stage,

    /// Reads of immutable rows only, each statement on its own (autocommit):
    /// no `BEGIN`/`COMMIT` round trips. Statements name the schema.
    Immutable,
    /// Exactly one read statement on its own (autocommit). One PostgreSQL
    /// statement sees one snapshot, so it may read mutable rows (a Branch
    /// and the roots it resolves to) coherently without `BEGIN`/`COMMIT`.
    /// A second statement is refused before it is sent.
    Statement,
    /// A write that never waits for the lane row: a mount's GC registration
    /// (#768, whose conflicts the advisory keys taken before it exclude), a
    /// reservation, a plain publication (#389), binding hints and file digests.
    /// `READ COMMITTED` with `synchronous_commit` and `lock_timeout`, fenced in
    /// `BEGIN` like every transaction. Its rows are its own (reserved pack ids,
    /// `gc_intent`), one per id by schema 7's unique `object_id` key, or shared
    /// `file_digest` rows, taken by every statement in `(digest, length)` order.
    Admit,
    /// Exactly one statement on its own (autocommit) that may write, sent as
    /// written: no generation column is joined around it, because its text
    /// carries the check it needs (the GC session keys, an owner's release).
    /// A second statement is refused before it is sent.
    Bare,
}
