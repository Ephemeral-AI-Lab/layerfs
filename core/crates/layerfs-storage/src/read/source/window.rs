//! The locators a Save's own acknowledged publications won (#414).
//!
//! While a Save is open, `Fetch::published` keeps each winning row here
//! instead of inserting it into the shared locator cache, where 828k rows
//! of one large Commit evicted every located entry about once a wave. A
//! demand that misses the cache takes a row from here, or from the ring
//! locators (`ring.rs`), before it locates: the row is promoted into the
//! cache exactly as a located row is, and no statement is sent. A row is
//! the Store's winner: a lost id never enters (its winner is located), and
//! an invalidated one leaves. At most [`SAVE_PUBLISHED_LOCATORS`] rows are
//! kept, oldest dropped first. When the Save completes, its newest rows (a
//! cache's worth) go into the cache, as the last of its publications would
//! have left them there; a Save that does not finish drops them.
use super::fetch::Fetch;
use crate::{
    location::LocatedObject,
    policy::{READ_OBJECT_LIMIT, SAVE_PUBLISHED_LOCATORS},
};
use layerfs_content::ObjectId;
use std::collections::{BTreeSet, HashMap, VecDeque};

#[derive(Default)]
pub(crate) struct Window {
    pub(super) open: bool,
    /// Each row with its stamp.
    rows: HashMap<ObjectId, (u64, LocatedObject)>,
    /// Stamps in insertion order; a stamp the map no longer holds for its
    /// id is skipped.
    order: VecDeque<(u64, ObjectId)>,
    stamp: u64,
    hits: u64,
    peak_bytes: u64,
}
/// Bytes a std `HashMap` holding `capacity` entries of `T` allocates: its
/// buckets (capacity is 7/8 of them past 8) and one control byte per bucket
/// plus one 16-byte group. A diagnostic estimate of the table, not the heap.
pub(super) fn table_bytes<T>(capacity: usize) -> usize {
    let buckets = match capacity {
        0 => return 0,
        1..=7 => capacity + 1,
        _ => capacity / 7 * 8,
    };
    buckets * (std::mem::size_of::<T>() + 1) + 16
}
impl Window {
    fn live(&self, (stamp, id): &(u64, ObjectId)) -> bool {
        self.rows.get(id).is_some_and(|(kept, _)| kept == stamp)
    }
    fn keep(&mut self, row: LocatedObject) {
        let id = row.location.object_id;
        // Room first, so the table never holds more than the bound.
        while self.order.len() >= SAVE_PUBLISHED_LOCATORS {
            if let Some(old) = self.order.pop_front().filter(|old| self.live(old)) {
                self.rows.remove(&old.1);
            }
        }
        self.stamp += 1;
        self.rows.insert(id, (self.stamp, row));
        self.order.push_back((self.stamp, id));
        let bytes = table_bytes::<(ObjectId, (u64, LocatedObject))>(self.rows.capacity())
            + self.order.capacity() * std::mem::size_of::<(u64, ObjectId)>();
        self.peak_bytes = self.peak_bytes.max(bytes as u64);
    }
    /// The newest rows, at most a locator cache's worth, oldest first.
    fn newest(&self) -> Vec<LocatedObject> {
        let mut newest: Vec<_> = self
            .order
            .iter()
            .rev()
            .filter(|kept| self.live(kept))
            .take(READ_OBJECT_LIMIT)
            .map(|(_, id)| self.rows[id].1)
            .collect();
        newest.reverse();
        newest
    }
}

impl Fetch {
    /// Opens the window, the ring locators and the kept packs for a Save
    /// that starts on this handle.
    pub(crate) fn open_window(&self) {
        *self.window.borrow_mut() = Window {
            open: true,
            ..Window::default()
        };
        self.open_ring();
        self.open_own_packs();
    }
    /// Closes the window and the ring locators: with `keep`, the window's
    /// newest rows enter the locator cache first. Returns the window's hits
    /// (rows that answered a demand) and the peak bytes it allocated.
    pub(crate) fn close_window(&self, keep: bool) -> (u64, u64) {
        let window = std::mem::take(&mut *self.window.borrow_mut());
        if keep {
            for row in window.newest() {
                self.keep_locator(row, false);
            }
        }
        (window.hits, window.peak_bytes)
    }
    /// Keeps a published winner: in the window while a Save holds it open
    /// and the cache has no entry for it, else in the cache.
    pub(super) fn keep_published(&self, row: LocatedObject) {
        let mut window = self.window.borrow_mut();
        if window.open && !self.locators.borrow().holds(&row.location.object_id) {
            window.keep(row);
        } else {
            drop(window);
            self.keep_locator(row, false);
        }
    }
    /// Takes the ids the window or the ring locators hold out of `missing`,
    /// their rows appended to `rows` for the caller to insert.
    pub(super) fn window_locations(
        &self,
        missing: &mut BTreeSet<ObjectId>,
        rows: &mut Vec<LocatedObject>,
    ) {
        let mut window = self.window.borrow_mut();
        if !window.open {
            return;
        }
        let found: Vec<_> = missing
            .iter()
            .filter_map(|id| window.rows.get(id).map(|(_, row)| *row))
            .collect();
        window.hits += found.len() as u64;
        drop(window);
        for row in found {
            missing.remove(&row.location.object_id);
            rows.push(row);
        }
        self.ring_locations(missing, rows);
    }
    /// Whether the window or the ring locators hold a row for `id`.
    pub(super) fn window_holds(&self, id: &ObjectId) -> bool {
        self.window.borrow().rows.contains_key(id) || self.ring_holds(id)
    }
    /// Drops `id` from the window and the ring locators: it was invalidated.
    pub(super) fn window_forget(&self, id: &ObjectId) {
        self.window.borrow_mut().rows.remove(id);
        self.ring_forget(id);
    }
}
