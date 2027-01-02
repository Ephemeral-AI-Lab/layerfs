//! The cookies of published READDIR replies: one memory page per reply, holding
//! exactly the names its buffer accepted.
use super::directory::INLINE_PAGES;
use super::directory_read::decode_names;
use crate::{
    contract::kernel_directory::Published, KernelCookieOffer, KernelDirectoryCursor,
    KernelDirectoryPage, Overlay, OverlayError, OverlayResult, PAGE_ROWS,
};
impl Overlay {
    /// Inside the reading visit's job, for a window that may list a name:
    /// the latest published reply of this open directory listed after the
    /// same name, and a fresh range of `PAGE_ROWS` numbers from the engine's
    /// owner counter. One read; nothing is written, and neither makes an
    /// offset valid.
    ///
    /// A reply at or above the floor listed from the start exists exactly
    /// when the handle has an offset left, so finding one at offset 0 is the
    /// rewind: the offer reuses nothing and its publication retires them.
    pub fn offer_kernel_cookies(
        &self,
        page: &KernelDirectoryPage,
    ) -> OverlayResult<KernelCookieOffer> {
        let directory = page.directory;
        self.available()?;
        let after = page.cursor.after_name().unwrap_or(&[]).to_vec();
        let published = {
            let state = self.open.borrow();
            let store = state
                .cookies
                .get(&directory.cookies)
                .ok_or(OverlayError::Stale)?;
            let existing = store
                .after
                .range((after.clone(), page.floor)..=(after.clone(), u64::MAX))
                .next_back()
                .and_then(|((_, first), _)| store.offsets.get(first).map(|page| (*first, page)));
            match existing {
                None => Published::None,
                Some(_) if page.cursor == KernelDirectoryCursor::Start => Published::Rewind,
                Some((first, page)) => Published::Latest(
                    first,
                    decode_names(&page.names).ok_or(OverlayError::Invalid("cookie names"))?,
                ),
            }
        };
        let first = self.mint_owners(PAGE_ROWS as u64)?;
        if first < 3 {
            return Err(OverlayError::Invalid("directory cookie range"));
        }
        Ok(KernelCookieOffer {
            directory,
            base: page.local.source.root,
            installed: page.local.source.installed,
            revision: page.revision,
            require_current: false,
            exhausted: false,
            after,
            first,
            published,
            handled: Vec::new(),
        })
    }
    /// READDIR's publishing visit, before the reply is sent: the names the
    /// reply buffer accepted become the offsets `first..first+names.len()`
    /// of the offer's fresh range, as one page, in one atomic memory job behind the
    /// fence on the still open descriptor. A closed or released handle, a
    /// revoked mount and a closed Workspace publish nothing. An unavailable
    /// send outcome keeps the row; a second publication of one offer fails
    /// whole on the row's key. Never replay it.
    ///
    /// A rewinding offer first raises the handle's floor to its range, also
    /// when its reply accepted no name. A cached listing is replaced as a
    /// whole. On a private handle that has a floor, every
    /// publication deletes at most `INLINE_PAGES` replies below it; what is
    /// left goes with a later publication or with the handle. An offer made
    /// before the floor passed its range is Stale and writes nothing.
    ///
    /// Returns true exactly when the entries' lookup references were taken.
    /// A guarded publication can grant the offsets alone.
    pub fn publish_kernel_cookies<N: AsRef<[u8]>>(
        &self,
        offer: &KernelCookieOffer,
        names: &[N],
    ) -> OverlayResult<bool> {
        let names = names.iter().map(N::as_ref);
        let mut blob = Vec::with_capacity(names.clone().map(|name| 1 + name.len()).sum());
        let mut last = offer.after.as_slice();
        for name in names.clone() {
            // Every byte is looked at: a name is short.
            let refused = |bad, byte: &u8| bad | (*byte == 0) | (*byte == b'/');
            if name.is_empty()
                || name.len() > 255
                || name == b"."
                || name == b".."
                || name.iter().fold(false, refused)
                || name <= last
            {
                return Err(OverlayError::Invalid("kernel cookie names"));
            }
            blob.push(name.len() as u8);
            blob.extend_from_slice(name);
            last = name;
        }
        if names.len() > PAGE_ROWS || (blob.is_empty() && !offer.rewinds()) {
            return Err(OverlayError::Invalid("kernel cookie names"));
        }
        let directory = offer.directory;
        self.atomic(|| {
            let (state, mut floor) =
                self.directory_fence(directory.mount, directory.serial, directory.owner, true)?;
            if offer.first < floor {
                return Err(OverlayError::Stale);
            }
            let key = directory.cookies;
            let end = directory.caches_listing() && offer.exhausted && !blob.is_empty();
            if offer.rewinds() || end {
                let mut state = self.open.borrow_mut();
                // No other handle can consume the inode cache. Replacing
                // the whole store detaches the previous listing in one job.
                if offer.rewinds() && directory.caches_listing() {
                    if offer.first == floor {
                        return Err(OverlayError::Invalid("duplicate directory cookie"));
                    }
                    state.close_cookies(key)?;
                    state.open_cookies(key)?;
                }
                let (mut held, _) = state
                    .directories
                    .get(directory.owner)
                    .ok_or(OverlayError::Stale)?;
                if offer.rewinds() {
                    floor = offer.first;
                    held.floor = floor;
                }
                held.end = end.then(|| {
                    (
                        offer.first + names.len() as u64 - 1,
                        offer.revision,
                        offer.installed,
                        offer.base,
                    )
                });
                state.directories.update(directory.owner, held)?;
            }
            if !directory.caches_listing() && floor != 0 {
                self.open
                    .borrow_mut()
                    .retire_cookies(key, floor, INLINE_PAGES)?;
            }
            if blob.is_empty() {
                return Ok(false);
            }
            self.open.borrow_mut().put_cookie(
                key,
                offer.first,
                crate::open::CookiePage {
                    after: offer.after.clone(),
                    names: blob,
                },
            )?;
            // An old page may still list names, but cannot populate a cache.
            // This decision and recording the outstanding lookup answers are
            // one owner job: a later install must see them before invalidating.
            if offer.require_current
                && (offer.base != state.base_root
                    || offer.installed != state.installed
                    || offer.revision != state.revision
                    || self.outgoing(directory.serial)
                    || offer.handled.iter().any(|entry| {
                        self.outgoing(entry.serial)
                            || self
                                .open
                                .borrow()
                                .kernel_reference(directory.mount.owner, entry.serial)
                                .is_some()
                    }))
            {
                return Ok(false);
            }
            // The handles this reply hands out hold one kernel lookup
            // reference each, taken here in the same job that made their
            // offsets valid: the client may present one at any time, so the
            // entry's fence answers without a LOOKUP of its own. A name that
            // is no longer current still holds its reference, and a later
            // LOOKUP of it gives the extra one back, as one answered by
            // `entry_taken`.
            for entry in &offer.handled {
                self.add_kernel_lookup(directory.mount, entry.serial, directory.serial)?;
                // Listed in an earlier job: it may have been moved since.
                let now = self.name_change(&state, directory.serial, &entry.name)?;
                let there = now.map_or(offer.base == state.base_root, |(now, _)| {
                    now == Some(entry.serial)
                });
                let (at, name) = (directory.serial, entry.name.as_slice());
                if !entry.directory {
                    if there {
                        let file = (entry.serial, entry.regular);
                        self.note_kernel_name(directory.mount, file, at, name)?;
                    }
                } else if there || self.kernel_parent(directory.mount, entry.serial).is_err() {
                    self.set_kernel_parent(directory.mount, entry.serial, (at, there), name)?;
                }
            }
            Ok(!offer.handled.is_empty())
        })
    }
}
