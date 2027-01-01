//! Storage-owned complete-group selection and bounded adjacent coalescing.
use crate::{
    location::{PackDomain, PackInfo},
    pack::layout::{self, PackLane},
    port::{GroupRead, PackRange, PackReadChoice, PackReadPlan, PersistenceError},
    StorageError, StorageResult,
};

/// One pack a page plans: its uncached wanted groups, sorted, whether an
/// authoritative row names it, its request with its returned-byte cost, and
/// those of its groups that no consumer wants
/// ([`Fetch::read_on`](super::super::Fetch::read_on)).
#[derive(Clone)]
pub(super) struct Planned {
    pub(super) info: PackInfo,
    pub(super) groups: Vec<usize>,
    pub(super) own: bool,
    pub(super) read: Option<(GroupRead, usize)>,
    pub(super) extra: Vec<usize>,
}
impl Planned {
    pub(super) fn cost(&self) -> usize {
        self.read.as_ref().map_or(0, |read| read.1)
    }
}

pub(crate) struct GroupPlan<'a> {
    id: i64,
    groups: &'a [usize],
    whole_for_reuse: bool,
    whole_bytes: usize,
    /// A group read's plan (#758): ranges however sparse or many they are.
    ranged: bool,
    pub(crate) error: Option<StorageError>,
    pub(crate) selected_info: Option<PackInfo>,
    pub(crate) selected_choice: Option<PackReadChoice>,
    pub(crate) whole_reason: Option<&'static str>,
    /// Makes room for a whole pack of this length and may lend memory for it.
    pub(crate) lend: Option<&'a mut dyn FnMut(usize) -> Option<Vec<u8>>>,
}
impl<'a> GroupPlan<'a> {
    /// `whole_bytes` is the provider's [`whole_pack_bytes`](crate::port::PackPersistence::whole_pack_bytes).
    pub(crate) fn new(
        id: i64,
        groups: &'a [usize],
        whole_for_reuse: bool,
        whole_bytes: usize,
    ) -> Self {
        Self {
            id,
            groups,
            whole_for_reuse,
            whole_bytes,
            ranged: false,
            error: None,
            selected_info: None,
            selected_choice: None,
            whole_reason: None,
            lend: None,
        }
    }
    /// A group read's plan: whole only for a singleton or a pack within the
    /// control prefix, else the groups' ranges, all in one call.
    pub(crate) fn ranged(id: i64, groups: &'a [usize]) -> Self {
        let plan = Self::new(id, groups, false, crate::port::PACK_READ_PREFIX_BYTES);
        Self {
            ranged: true,
            ..plan
        }
    }
    fn choice(&mut self, info: PackInfo, prefix: &[u8]) -> StorageResult<PackReadChoice> {
        if info.pack_id != self.id
            || self.groups.is_empty()
            || self.groups.len() > crate::policy::READ_OBJECT_LIMIT
        {
            return Err(StorageError::Integrity("pack group demand binding"));
        }
        let header = layout::parse_directory_header(prefix, info.length)?;
        if PackDomain::for_lane(header.lane) != info.domain {
            return Err(StorageError::Integrity("sealed pack length/domain"));
        }
        let views = layout::directory_group_views(prefix, header)?;
        let mut ranges: Vec<PackRange> = Vec::new();
        let mut previous = None;
        let mut useful = 0usize;
        for &group in self.groups {
            if previous.is_some_and(|prior| prior >= group) {
                return Err(StorageError::Integrity("pack group demand order"));
            }
            previous = Some(group);
            let view = *views
                .get(group)
                .ok_or(StorageError::Integrity("group ordinal"))?;
            useful = useful
                .checked_add(view.end - view.start)
                .ok_or(StorageError::Integrity("selected group bytes"))?;
            if let Some(prior) = ranges
                .last_mut()
                .filter(|prior| prior.offset + prior.length == view.start)
            {
                prior.length += view.end - view.start;
            } else {
                ranges.push(PackRange {
                    offset: view.start,
                    length: view.end - view.start,
                });
            }
        }
        // self.groups is already checked strictly increasing and < views.len(),
        // so equal lengths mean every group of the pack is demanded. For a
        // chunk pack that leaves no unread sibling to reuse and each returned
        // object is authenticated by its id, so the density arm is skipped
        // (singleton and small packs still go whole).
        let complete_chunk = header.lane == PackLane::Chunk && self.groups.len() == views.len();
        self.whole_reason = if header.lane == PackLane::Singleton {
            Some("singleton")
        } else if info.length <= self.whole_bytes.max(crate::port::PACK_READ_PREFIX_BYTES) {
            Some("small")
        } else if !self.ranged
            && !complete_chunk
            && (useful >= info.length.div_ceil(2) || ranges.len() > 4)
        {
            Some("density")
        } else if self.whole_for_reuse {
            Some("reuse")
        } else {
            None
        };
        Ok(if self.whole_reason.is_some() {
            PackReadChoice::Whole
        } else {
            PackReadChoice::Ranges(ranges)
        })
    }
}
impl PackReadPlan for GroupPlan<'_> {
    fn select(
        &mut self,
        info: PackInfo,
        prefix: &[u8],
    ) -> Result<PackReadChoice, PersistenceError> {
        if self.selected_info.is_some() {
            return Err(PersistenceError::Malformed);
        }
        self.choice(info, prefix)
            .inspect(|choice| {
                self.selected_info = Some(info);
                self.selected_choice = Some(choice.clone());
            })
            .map_err(|error| {
                self.error = Some(error);
                PersistenceError::Malformed
            })
    }
    fn memory(&mut self, length: usize) -> Option<Vec<u8>> {
        self.lend.as_mut().and_then(|lend| lend(length))
    }
}
