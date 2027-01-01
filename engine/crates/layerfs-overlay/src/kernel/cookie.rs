//! The cookies of published READDIR replies: one memory page per reply, holding
//! exactly the names its buffer accepted.
use super::directory::INLINE_PAGES;
use super::directory_read::decode_names;
use crate::{
    contract::kernel_directory::Published, db::integer, KernelCookieOffer, KernelDirectoryCursor,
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
                .get(&directory.owner)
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
            base: self.state()?.base_root,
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
    /// when its reply accepted no name. On a handle that has a floor, every
    /// publication deletes at most `INLINE_PAGES` replies below it; what is
    /// left goes with a later publication or with the handle. An offer made
    /// before the floor passed its range is Stale and writes nothing.
    pub fn publish_kernel_cookies<N: AsRef<[u8]>>(
        &self,
        offer: &KernelCookieOffer,
        names: &[N],
    ) -> OverlayResult<Vec<u64>> {
        if names.len() > PAGE_ROWS {
            return Err(OverlayError::Invalid("kernel cookie names"));
        }
        let mut blob = Vec::with_capacity(names.len() * 16);
        let mut last = offer.after.as_slice();
        for name in names {
            let name = name.as_ref();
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
        if blob.is_empty() && !offer.rewinds() {
            return Err(OverlayError::Invalid("kernel cookie names"));
        }
        let directory = offer.directory;
        self.atomic(|| {
            let (state, mut floor) =
                self.directory_fence(directory.mount, directory.serial, directory.owner, true)?;
            if offer.first < floor {
                return Err(OverlayError::Stale);
            }
            if offer.rewinds() {
                floor = offer.first;
                let mut state = self.open.borrow_mut();
                let (mut held, _) = state
                    .directories
                    .get(directory.owner)
                    .ok_or(OverlayError::Stale)?;
                held.floor = floor;
                state.directories.update(directory.owner, held)?;
            }
            if floor != 0 {
                self.open
                    .borrow_mut()
                    .retire_cookies(directory.owner, floor, INLINE_PAGES)?;
            }
            if blob.is_empty() {
                return Ok(Vec::new());
            }
            self.open.borrow_mut().put_cookie(
                directory.owner,
                offer.first,
                crate::open::CookiePage {
                    after: offer.after.clone(),
                    names: blob,
                },
            )?;
            // The handles this reply hands out hold one kernel lookup
            // reference each, taken here in the same job that made their
            // offsets valid: the client may present one at any time, so the
            // entry's fence answers without a LOOKUP of its own. A name that
            // is no longer current still holds its reference, and a later
            // LOOKUP of it gives the extra one back, as one answered by
            // `entry_taken`. Check `outgoing` in the same job so callers
            // reply TTL=0 atomically with acquiring the lookup reference.
            let at = directory.serial;
            let at_i64 = integer(at)?;
            let names_clean = state.dirty_directory_entries == 0
                && state.sealed_directory_entries == 0
                && state.captured.is_none()
                && state.consolidating.is_none();
            let same_base = offer.base == state.base_root;
            let outgoing_guard = self.outgoing.borrow();
            let outgoing_slice: &[u64] = &outgoing_guard;
            let mut outgoing = Vec::new();
            let mut present = Vec::with_capacity(offer.handled.len());
            for entry in &offer.handled {
                if !outgoing_slice.is_empty() && outgoing_slice.binary_search(&entry.serial).is_ok()
                {
                    outgoing.push(entry.serial);
                }
                let there = if names_clean {
                    same_base
                } else {
                    // Listed in an earlier job: it may have been moved since.
                    let layers = self.name_layers(&state, at_i64, &entry.name)?;
                    layers
                        .active
                        .or(layers.lower)
                        .map_or(same_base, |now| now == Some(entry.serial))
                };
                present.push(there);
            }
            drop(outgoing_guard);
            let mut open = self.open.borrow_mut();
            open.held_mount(directory.mount.owner)
                .ok_or(OverlayError::Stale)?;
            let naming = open.naming.rows.contains_key(&());
            for (entry, there) in offer.handled.iter().zip(present) {
                Self::add_kernel_lookup_held(&mut open, || self.mint_owner(), entry.serial, at)?;
                let name = entry.name.as_slice();
                if !entry.directory {
                    if there && (entry.regular || !naming) {
                        integer(entry.serial)?;
                        open.names.add(entry.serial, at, name, true);
                    }
                } else if there
                    || open
                        .parents
                        .rows
                        .get(&entry.serial)
                        .is_none_or(|row| row.owner != directory.mount.owner)
                {
                    Self::set_kernel_parent_held(
                        &mut open,
                        directory.mount,
                        entry.serial,
                        (at, there),
                        name,
                    )?;
                }
            }
            Ok(outgoing)
        })
    }
}
