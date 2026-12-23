//! A Save's last publication held for its caller's own transaction (#768,
//! `Save::finish_prepared`), served to every read of the handle until it is
//! published or dropped.
//!
//! The Store does not have the held locations, pack bodies and inode values
//! yet, so the bounded read caches cannot stand in for them: an evicted
//! entry would be looked up in the Store and missed. The held publication is
//! in memory already and its size is bounded by the publication's own row
//! and byte bounds, so it is indexed whole and consulted before the caches
//! and the Store. A held location found here is kept in the locator cache as
//! a Store answer would be. The bodies a Save of the handle published are
//! served from here too ([`Fetch::published_body`]), the held one first.
use super::fetch::Fetch;
use crate::{
    error::StorageResult,
    location::{LocatedObject, PackInfo},
    port::Publication,
};
use layerfs_content::{inode_leaf::INODE_VALUE_BYTES, ObjectId};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// What one held publication answers.
#[derive(Default)]
pub(super) struct Held {
    locations: BTreeMap<ObjectId, LocatedObject>,
    bodies: BTreeMap<i64, (PackInfo, Arc<Vec<u8>>)>,
    values: BTreeMap<u32, [u8; INODE_VALUE_BYTES]>,
}

impl Fetch {
    /// Serves `batch` to this handle's reads until [`Self::release_held`],
    /// or [`Self::release_held_one`] with the key returned. Several batches
    /// may be held at once: a Save's publications in flight (#342).
    /// A row may name a pack an earlier batch of the same finish published
    /// (the batch split at a transaction bound inside that pack): its
    /// descriptor comes from `sealed`, the finish's sealed packs, and only
    /// its location is served here; its body is the Store's already.
    pub(crate) fn hold(
        &self,
        batch: &Publication,
        sealed: &BTreeMap<i64, PackInfo>,
    ) -> StorageResult<u64> {
        let mut held = Held::default();
        for pack in &batch.packs {
            let info = pack.info();
            super::fetch::check_info(info)?;
            held.bodies
                .insert(info.pack_id, (info, pack.body().clone()));
        }
        let mut absent = self.absent.borrow_mut();
        for row in &batch.objects {
            let pack = match held.bodies.get(&row.pack_id) {
                Some((info, _)) => *info,
                None => {
                    let info = *sealed
                        .get(&row.pack_id)
                        .ok_or(crate::error::StorageError::Integrity("held pack missing"))?;
                    super::fetch::check_info(info)?;
                    info
                }
            };
            absent.remove(&row.object_id);
            held.locations.insert(
                row.object_id,
                LocatedObject {
                    location: *row,
                    pack,
                },
            );
        }
        for row in &batch.inode_values {
            held.values.insert(row.ordinal, row.value);
        }
        let mut all = self.held.borrow_mut();
        let key = all.iter().map(|(key, _)| key + 1).max().unwrap_or(0);
        all.push((key, held));
        Ok(key)
    }
    /// Stops serving every held publication: each was published (its
    /// entries are the Store's now) or dropped.
    pub(crate) fn release_held(&self) {
        self.held.borrow_mut().clear();
    }
    /// Stops serving the held publication `key`.
    pub(crate) fn release_held_one(&self, key: u64) {
        self.held.borrow_mut().retain(|(held, _)| *held != key);
    }
    /// Takes the held locations of `missing` out of it.
    pub(super) fn held_locations(&self, missing: &mut BTreeSet<ObjectId>) -> Vec<LocatedObject> {
        let held = self.held.borrow();
        if held.is_empty() {
            return Vec::new();
        }
        let found: Vec<LocatedObject> = missing
            .iter()
            .filter_map(|id| {
                held.iter()
                    .find_map(|(_, held)| held.locations.get(id).copied())
            })
            .collect();
        for row in &found {
            missing.remove(&row.location.object_id);
        }
        found
    }
    /// Whether a held publication has `id`'s location.
    pub(super) fn is_held(&self, id: &ObjectId) -> bool {
        let held = self.held.borrow();
        held.iter().any(|(_, held)| held.locations.contains_key(id))
    }
    /// A held pack body.
    pub(super) fn held_body(&self, id: i64) -> Option<(PackInfo, Arc<Vec<u8>>)> {
        self.held
            .borrow()
            .iter()
            .find_map(|(_, held)| held.bodies.get(&id).cloned())
    }
    /// A body a Save of this handle published, to a Save or a reader that
    /// continues one, validated as a fetched one would be: held, published,
    /// kept by the open Save, or in its spill (`own_packs.rs`, which
    /// authenticates what it reads back).
    /// A held body ([`Self::held_body`]) is served to every read. The body
    /// is the one its holder keeps, shared and not copied (#393).
    pub(super) fn published_body(
        &self,
        id: i64,
    ) -> StorageResult<Option<(PackInfo, Arc<Vec<u8>>)>> {
        let found = match self.held_body(id) {
            Some(held) => Some(held),
            None if self.serve_published.get() => {
                let published = self.published.borrow().get(id).cloned();
                match published {
                    Some(found) => Some(found),
                    None => self.own_body(id)?,
                }
            }
            None => None,
        };
        let Some((info, body)) = found else {
            return Ok(None);
        };
        super::fetch::validate_frame(info, &body)?;
        self.remember_pack(info)?;
        self.note(|c| c.pack_hits += 1);
        Ok(Some((info, body)))
    }
    /// A held inode value.
    pub(super) fn held_value(&self, ordinal: u32) -> Option<[u8; INODE_VALUE_BYTES]> {
        self.held
            .borrow()
            .iter()
            .find_map(|(_, held)| held.values.get(&ordinal).copied())
    }
}

/// A shared pack body as owned bytes for [`crate::location::Source::pack_bytes`].
pub(super) fn owned(body: Arc<Vec<u8>>) -> Vec<u8> {
    Arc::try_unwrap(body).unwrap_or_else(|body| body.as_ref().clone())
}
