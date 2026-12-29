//! A Save's local spill of its own published packs (#414): the packs it
//! drops from memory (`read/source/own_packs.rs`) kept on the local disk of
//! the process doing the Save, so a later read of one is not a Store read.
//! Never in the Store, never durable: a spill lives as long as its Save.
use super::PersistenceError;

/// Where Saves spill. Each Save decides once, at the first pack it drops
/// from memory, with [`PackSpills::open`]: a spill of its own, or none.
pub trait PackSpills: Send + Sync {
    /// The decision for one Save, from conditions known now: `Ok(None)`
    /// when this Save does not spill (the folder is gone, or its disk has
    /// less free space than every spill in the process may still write,
    /// [`crate::policy::SPILL_PROCESS_BYTES`] less what they hold, and a
    /// floor), so it reads a dropped pack from the Store as a Save without a
    /// spill does; a new, empty spill otherwise, which goes with everything
    /// in it when it drops, however the Save or the process ends. An error,
    /// including a folder that is there but cannot be used, fails the Save.
    fn open(&self) -> Result<Option<Box<dyn PackSpill>>, PersistenceError>;
    /// Bytes of packs one Save may spill: [`crate::policy::SAVE_SPILL_BYTES`],
    /// which only a test lowers. Past them it spills no more packs.
    fn limit(&self) -> usize {
        crate::policy::SAVE_SPILL_BYTES
    }
}

/// One Save's spill: sealed pack bytes by pack id, used only on that Save's
/// thread. The bytes are stored and returned as given; the caller
/// authenticates what it reads back against the pack's descriptor. Every
/// error fails the Save.
pub trait PackSpill: Send {
    /// Stores `body` as pack `pack_id`'s bytes: `false`, storing nothing,
    /// when every Save's spill in this process together would pass their
    /// bound ([`crate::policy::SPILL_PROCESS_BYTES`], counted in file bytes).
    fn put(&mut self, pack_id: i64, body: &[u8]) -> Result<bool, PersistenceError>;
    /// The bytes stored for `pack_id`, if any.
    fn get(&mut self, pack_id: i64) -> Result<Option<Vec<u8>>, PersistenceError>;
}
