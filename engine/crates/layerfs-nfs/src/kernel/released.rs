//! What the synthetic kernel gives back, counted.
//!
//! [`Kernel::release`] runs once, before the engine mount is revoked; [`Kernel::held`]
//! reports the same counts while the export serves, for diagnostics.
use super::state::{Kernel, Table};
use super::wait::wait;
use std::sync::atomic::{AtomicU64, Ordering};

impl Kernel {
    /// Gives back everything the synthetic kernel holds in one request:
    /// descriptors first, then lookup references. Run once, before the engine
    /// mount is revoked. Retained mutation failures keep their custody and are
    /// only counted.
    pub fn release(&self) -> Released {
        let table = std::mem::take(&mut *self.table());
        let companions = self.companions_release();
        let released = self.holdings(&table, companions);
        let files: Vec<(u64, u64)> = table
            .files
            .into_iter()
            .map(|(serial, held)| (serial, held.handle))
            .collect();
        let directories: Vec<(u64, u64)> = table
            .directories
            .into_iter()
            .map(|(handle, (serial, _))| (serial, handle))
            .collect();
        let lookups: Vec<(u64, u64)> = table
            .lookups
            .into_iter()
            .map(|serial| (serial, 1))
            .collect();
        if !files.is_empty() || !directories.is_empty() || !lookups.is_empty() {
            if let Ok((services, _)) = self.request() {
                drop(wait(services.release_mount(
                    self.mount,
                    files,
                    directories,
                    lookups,
                )));
            }
        }
        released
    }
    fn retained_count(&self) -> usize {
        self.retained
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len()
    }
    /// Current holdings, for diagnostics.
    pub fn held(&self) -> Released {
        let table = self.table();
        let companions = self.companions_held();
        self.holdings(&table, companions)
    }
    /// What this export holds now, as [`Released`] reports it.
    fn holdings(
        &self,
        table: &Table,
        companions: crate::apple_double::companions::Holding,
    ) -> Released {
        let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        Released {
            companions: companions.held,
            companion_bytes: companions.resident_bytes,
            companions_slotted: companions.slotted,
            companions_decoded: companions.decoded,
            companions_unreachable: companions.unreachable,
            files: table.files.len(),
            directories: table.directories.len(),
            directory_parents: table.parents.len(),
            cookies: table.cookies.len(),
            cookie_prunings: table.cookie_prunings,
            lookups: table.lookups.len(),
            silly: table.silly.len(),
            retained: self.retained_count(),
            silly_renamed: count(&self.silly_renamed),
            names_refused: count(&self.names_refused),
            names_detached: count(&self.names_detached),
            collected: count(&self.collected),
            resolved: count(&self.resolved),
            unresolved: count(&self.unresolved),
        }
    }
}

/// What [`Kernel::release`] gave back.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Released {
    pub files: usize,
    pub directories: usize,
    /// Parent records retained by the export for directory handles and moves.
    pub directory_parents: usize,
    /// Directory cookie entries currently held in the export's cookie table.
    pub cookies: usize,
    /// Number of cookie-table prunings performed over the export's life.
    pub cookie_prunings: u64,
    pub lookups: usize,
    /// Silly names whose inode was kept alive until release.
    pub silly: usize,
    /// Failed mutations still holding engine custody.
    pub retained: usize,
    /// Client silly renames served as unlinks, over the export's life.
    pub silly_renamed: u64,
    /// Creations refused for their AppleDouble name, over the export's life.
    pub names_refused: u64,
    /// AppleDouble companions held in the export's index (see
    /// [`crate::apple_double`]), whole images included.
    pub companions: usize,
    /// Companion body bytes currently counted against the export's resident
    /// budget: a body kept as written at its length, a decoded one at what its
    /// attributes are counted as.
    pub companion_bytes: usize,
    /// Of the companions held, those taking a slot of the index bound: all but
    /// the ones holding a whole image.
    pub companions_slotted: usize,
    /// Of the companions held, those kept decoded.
    pub companions_decoded: usize,
    /// Of the companions held, those no name reaches: neither the name a
    /// companion records nor another name of its inode finds it. It is what a
    /// status read and the release line both report, so a client that lost
    /// attributes can be told whether the export still held the body with no
    /// way to ask for it.
    pub companions_unreachable: usize,
    /// AppleDouble companions created, over the export's life.
    pub names_detached: u64,
    /// References collected beyond the bound, over the export's life.
    pub collected: u64,
    /// SqliteHandles of collected serials resolved again by their name.
    pub resolved: u64,
    /// SqliteHandles of collected serials whose name no longer reaches them.
    pub unresolved: u64,
}
