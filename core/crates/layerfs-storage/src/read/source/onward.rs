//! Reading on in a pack (#412). A first read of a tree asks for its small files
//! about in the order in which they were saved, a group or two of a pack at a
//! time, and on a network each time is a round trip. So a demand that goes on
//! where the groups held of a pack end reads the rest of that pack with it.
//! A group nobody asked for never fails a demand: the one statement returns
//! what the pack has ([`GroupRead::short`]), and an extra group that did not
//! come whole is left out.
use super::{super::Fetch, hints::check_directory, units::Planned};
use crate::{
    encoding::PackCache,
    pack::layout::{self, PackLane},
    policy::DEPENDENCY_PACK_CACHE_BYTES,
    port::{GroupRead, GroupReadAnswer, PersistenceError},
};
use std::collections::BTreeMap;

impl Fetch {
    /// Adds the later groups of each pack of `page` in which a wanted group
    /// follows one that `packs` holds, while what the page reads and keeps,
    /// `bytes`, fits the pack cache. They come by the same statement and are
    /// kept as the wanted ones are. Chunk packs are left out: a file read on
    /// has a read-ahead of its own.
    pub(super) fn read_on(&self, page: &mut [Planned], mut bytes: usize, packs: &PackCache) {
        for planned in page {
            let id = planned.info.pack_id;
            let held = |group: usize| packs.held(id, group).is_some();
            let follows = |group: &&usize| group.checked_sub(1).is_some_and(held);
            let Some(&first) = planned.groups.iter().find(follows) else {
                continue;
            };
            let hints = self.hints.borrow();
            let prefix = hints.prefix(planned.info);
            let header =
                prefix.and_then(|p| layout::parse_directory_header(p, planned.info.length).ok());
            drop(hints);
            let Some(header) = header.filter(|h| planned.own && h.lane != PackLane::Chunk) else {
                continue;
            };
            let extra: Vec<_> = (first + 1..header.group_count)
                .filter(|g| !planned.groups.contains(g) && !held(*g))
                .collect();
            if extra.is_empty() {
                continue;
            }
            let mut groups = [&planned.groups[..], &extra].concat();
            groups.sort_unstable();
            let before = bytes - planned.cost();
            let Some((mut read, cost)) = self.plan_read(planned.info, &groups, false, false) else {
                continue;
            };
            // Never the whole pack instead of ranges: its digest covers the
            // groups nobody asked for too.
            let whole = |read: &GroupRead| read.ranges.is_empty();
            let was_whole = planned.read.as_ref().is_some_and(|read| whole(&read.0));
            if whole(&read) && !was_whole || before + cost > DEPENDENCY_PACK_CACHE_BYTES {
                continue;
            }
            bytes = before + cost;
            read.short = !whole(&read);
            (planned.groups, planned.extra, planned.read) = (groups, extra, Some((read, cost)));
        }
    }
    /// The groups that came whole of each pack of `page` whose longer read came
    /// back short, because the pack is cut. `Malformed` when one of the others
    /// is a consumer's, as the answer to a read that asks for no more.
    pub(super) fn cut_packs(
        &self,
        reads: &[GroupRead],
        page: &[&Planned],
        answers: &[GroupReadAnswer],
    ) -> Result<BTreeMap<i64, Vec<usize>>, PersistenceError> {
        let mut cut = BTreeMap::new();
        for ((read, planned), answer) in reads.iter().zip(page).zip(answers) {
            let GroupReadAnswer::Ranges(bodies) = answer else {
                continue;
            };
            let came = || read.ranges.iter().zip(bodies);
            if !read.short || came().all(|(range, body)| body.len() == range.length) {
                continue;
            }
            let hints = self.hints.borrow();
            let directory = hints.prefix(read.pack);
            let directory = directory.and_then(|prefix| check_directory(read.pack, prefix).ok());
            let (_, views) = directory.ok_or(PersistenceError::Malformed)?;
            let whole = |group: &usize| {
                views.get(*group).is_some_and(|view| {
                    came().any(|(range, body)| {
                        range.offset <= view.start && view.end <= range.offset + body.len()
                    })
                })
            };
            let (groups, lost): (Vec<_>, Vec<_>) = planned.groups.iter().partition(|g| whole(g));
            if lost.iter().any(|group| !planned.extra.contains(group)) {
                return Err(PersistenceError::Malformed);
            }
            cut.insert(read.pack.pack_id, groups);
        }
        Ok(cut)
    }
}
