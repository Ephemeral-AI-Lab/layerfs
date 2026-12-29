//! Where a handle's Store calls come from and how long it waits on them
//! (#414): locate statements by the Save step that asked, and the wall of
//! each kind of call.
use super::fetch::Fetch;
use crate::save::{
    select::counters::{LocateSite, PortWait},
    LocateSites, PortWaits,
};
use std::cell::Cell;

/// Restores the locate site in force before a step marked its own
/// ([`Fetch::locate_site`]).
pub(crate) struct SiteScope<'a>(&'a Cell<LocateSite>, LocateSite);
impl Drop for SiteScope<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

impl Fetch {
    /// Counts this handle's locate statements as `site`'s until the guard
    /// drops.
    pub(crate) fn locate_site(&self, site: LocateSite) -> SiteScope<'_> {
        SiteScope(&self.site, self.site.replace(site))
    }
    /// Locate statements and ids by site so far.
    pub(crate) fn locate_sites(&self) -> LocateSites {
        self.sites.get()
    }
    /// One locate statement for `ids` ids, counted as the current site's.
    pub(super) fn note_locate(&self, ids: usize) {
        self.note(|c| c.locate += 1);
        let mut sites = self.sites.get();
        sites.note(self.site.get(), ids);
        self.sites.set(sites);
    }
    /// Runs one Store call, counting it and its wall as `kind`.
    pub(super) fn waited<T>(&self, kind: PortWait, call: impl FnOnce() -> T) -> T {
        let started = std::time::Instant::now();
        let answer = call();
        let mut waits = self.waits.get();
        waits.note(kind, started.elapsed().as_nanos() as u64);
        self.waits.set(waits);
        answer
    }
    /// The calls counted so far.
    pub(crate) fn port_waits(&self) -> PortWaits {
        self.waits.get()
    }
}
