//! Bounded keyset scans, including retained rows outside current branch heads.
use super::super::{
    emit,
    pipeline::{PeerState, Pipeline, Ticket, Window},
    reader::{Locations, Reader},
    view::View,
    Observation, Options, Outcome, Phase, Update,
};
use super::batch::{self, CheckItem};
use crate::backend::error::BackendError;
use crate::backend::seam::Param;
use layerfs_content::{object::hex::hex, ObjectRole};
use layerfs_storage::{
    location::{LocatedObject, ObjectLocation},
    port::PersistenceError,
    StorageError,
};
use std::collections::{HashMap, HashSet, VecDeque};

pub(crate) fn run(
    view: &dyn View,
    ceiling: i64,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    super::catalog::run(view, options, observer)?;
    super::acquisition::run(view, options, observer)?;
    let shared = (!options.quick).then(super::super::shared::SharedContext::default);
    blocks(view, shared.as_ref(), options, observer)?;
    let history = super::history::run(view, None, options, observer)?;
    Observation::update(observer, Update::End(Phase::Structural), None);
    Observation::update(observer, Update::Start(Phase::Content), None);
    if options.quick {
        super::auxiliary::run(view, None, None, options, observer)?;
        for (id, message) in [
            (
                "store.packs",
                "quick mode excludes complete pack-body authentication",
            ),
            (
                "store.objects",
                "quick mode excludes canonical object, dependency and complete content checks",
            ),
            (
                "store.namespace",
                "quick mode excludes whole-root topology qualification",
            ),
        ] {
            emit(observer, id, Outcome::Skipped, message);
        }
        return Ok(());
    }
    chains(view, options, observer)?;
    let policy_full = view.policy().map_err(|_| BackendError::Integrity)?;
    let policy = policy_full.construction();
    let shared = shared.unwrap_or_default();
    let reader = Reader::with_shared(
        view.content(),
        policy_full,
        ceiling,
        options,
        Some(shared.clone()),
    )
    .map_err(|_| BackendError::Integrity)?;
    let mut history = Some(history);
    view.pipeline(ceiling, options, Some(shared), &mut |pipeline| {
        content(view, pipeline, policy, options, observer)?;
        super::auxiliary::run(view, Some(&reader), Some(pipeline), options, observer)?;
        if let Some(scratch) = history.take() {
            super::history::qualify(view, scratch, pipeline, &reader, options, observer)?;
        }
        Ok(())
    })?;
    Ok(())
}

/// PostgreSQL ancestor lists (#758), full mode only: every entry must name a
/// stored pack and a group below its group count, and each list must match its
/// base row's list. Linear in the entries checked.
fn chains(
    view: &dyn View,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    if !view.has_table("store_lane")? {
        return Ok(());
    }
    super::catalog::check(view,options,observer,"store.catalog.chain_entries","SELECT count(*) FROM object_location o CROSS JOIN LATERAL ancestor_entries(o.pack_id,o.ancestors) e WHERE e.pack_id IS NULL OR NOT EXISTS (SELECT 1 FROM pack p WHERE p.pack_id=e.pack_id AND e.group_number<(get_byte(p.directory,12)|(get_byte(p.directory,13)<<8)|(get_byte(p.directory,14)<<16)|(get_byte(p.directory,15)<<24)))","malformed ancestor lists or entries naming no stored pack or group")?;
    super::catalog::check(view,options,observer,"store.catalog.chain_hints","SELECT count(*) FROM object_location o CROSS JOIN LATERAL ancestor_entries(o.pack_id,o.ancestors) e WHERE e.n=1 AND e.pack_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM object_location b WHERE b.pack_id=e.pack_id AND b.group_number=e.group_number AND b.record_number=e.record_number AND b.canonical_length=e.canonical_length AND b.ancestors=substring(o.ancestors FROM e.next))","ancestor lists whose first entry names no stored row or whose rest is not that row's list (stale chain hints a strict read refuses)")
}

struct ProgressState {
    packs: Summary,
    objects: Summary,
    bytes_done: u64,
    totals: (u64, u64, u64),
}

impl ProgressState {
    fn emit(&self, observer: &mut dyn FnMut(Observation)) {
        let (objects_total, packs_total, bytes_total) = self.totals;
        Observation::update(
            observer,
            Update::ContentProgress {
                objects: self.objects.checked,
                objects_total,
                packs: self.packs.checked,
                packs_total,
                bytes: self.bytes_done,
                bytes_total,
            },
            None,
        );
    }
    fn retire(
        &mut self,
        pipeline: &mut Pipeline<'_>,
        ticket: Ticket<WindowResult>,
        observer: &mut dyn FnMut(Observation),
    ) -> Result<(), BackendError> {
        let res = pipeline.receive(ticket)?;
        self.packs
            .record(res.pack_count, res.pack_problems, observer);
        self.objects
            .record(res.object_count, res.object_problems, observer);
        self.bytes_done = self.bytes_done.saturating_add(res.pack_bytes);
        self.emit(observer);
        Ok(())
    }
}

fn content(
    view: &dyn View,
    pipeline: &mut Pipeline<'_>,
    policy: layerfs_content::ConstructionPolicy,
    options: Options<'_>,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let mut inventory = super::inventory::Inventory::new(view, options)?;
    let mut progress = ProgressState {
        packs: Summary::default(),
        objects: Summary::default(),
        bytes_done: 0,
        totals: inventory.totals(),
    };
    progress.emit(observer);
    let mut pending = VecDeque::new();
    while let Some((window, candidates)) = inventory.next(options)? {
        emit(
            observer,
            "store.packs.progress",
            Outcome::Pass,
            "processing next bounded pack window",
        );
        emit(
            observer,
            "store.objects.progress",
            Outcome::Pass,
            "processing next bounded inventory window",
        );
        options.check()?;
        pipeline.poll_ready(&mut pending);
        while !pending.is_empty()
            && (pending.len() >= super::super::pipeline::MAX_PENDING || !pipeline.can_fit(&window))
        {
            let ticket = pending.pop_front().ok_or(BackendError::Integrity)?;
            progress.retire(pipeline, ticket, observer)?;
        }
        pending.push_back(pipeline.submit(window, move |state, window, options| {
            inspect(state, window, &candidates, policy, options)
        })?);
    }
    for ticket in pending {
        progress.retire(pipeline, ticket, observer)?;
    }
    progress.packs.emit(
        observer,
        "store.packs.summary",
        "packs acquired and length/digest/directory checked",
    );
    progress.objects.emit(observer, "store.objects.summary", "winning stored objects authenticated, locally decoded and reference-checked, including retained unreachable rows");
    Ok(())
}

#[derive(Default)]
struct Summary {
    checked: u64,
    failed: u64,
    incomplete: bool,
}

impl Summary {
    fn record(
        &mut self,
        count: u64,
        problems: Vec<Observation>,
        observer: &mut dyn FnMut(Observation),
    ) {
        self.checked += count;
        for problem in problems {
            if problem.outcome == Outcome::Fail {
                self.failed += 1;
            } else {
                self.incomplete = true;
            }
            observer(problem);
        }
    }

    fn emit(&self, observer: &mut dyn FnMut(Observation), id: &'static str, checked: &str) {
        let outcome = if self.failed != 0 {
            Outcome::Fail
        } else if self.incomplete {
            Outcome::Unknown
        } else {
            Outcome::Pass
        };
        emit(
            observer,
            id,
            outcome,
            format!("{} {checked}; {} failed", self.checked, self.failed),
        );
    }
}

#[derive(Default)]
struct WindowResult {
    pack_count: u64,
    pack_bytes: u64,
    object_count: u64,
    pack_problems: Vec<Observation>,
    object_problems: Vec<Observation>,
}

fn inspect(
    state: &mut PeerState<'_>,
    window: Window,
    candidates: &[super::inventory::Candidate],
    policy: layerfs_content::ConstructionPolicy,
    options: Options<'_>,
) -> Result<WindowResult, BackendError> {
    let mut result = WindowResult::default();
    let (packs, audit_packs) = state.stage_window(window, options)?;
    if audit_packs {
        let mut needed_groups: HashMap<i64, HashSet<usize>> = HashMap::new();
        for c in candidates {
            if !c.duplicate {
                if let Ok(grp) = usize::try_from(c.group) {
                    needed_groups.entry(c.pack).or_default().insert(grp);
                }
            }
        }
        let empty = HashSet::new();
        for (&id, pack) in &packs {
            options.check()?;
            result.pack_count += 1;
            let checked = match pack {
                Ok(pack) => {
                    result.pack_bytes = result.pack_bytes.saturating_add(pack.info().length as u64);
                    state.reader.audit_pack_into_cache(
                        pack,
                        needed_groups.get(&id).unwrap_or(&empty),
                        options,
                    )
                }
                Err(error) => Err(error.clone().into()),
            };
            options.check()?;
            if let Err(error) = checked {
                result.pack_problems.push(Observation::new(
                    "store.packs",
                    classify(&error),
                    format!("pack {id}: {error}"),
                ));
            }
        }
    }
    // Seed Locations in RAM from inventory candidates and fetched PackInfo so
    // the Store primary sweep sends zero locate_rows round trips to PostgreSQL.
    let mut seeded = Locations::default();
    let mut shared_locs = Vec::new();
    let items: Vec<CheckItem> = candidates
        .iter()
        .map(|c| {
            let role = u8::try_from(c.role)
                .ok()
                .and_then(|r| ObjectRole::from_code(r).ok());
            let location = (|| -> Option<ObjectLocation> {
                Some(ObjectLocation {
                    object_id: c.id,
                    role: role?,
                    canonical_length: usize::try_from(c.length).ok()?,
                    pack_id: c.pack,
                    group_number: usize::try_from(c.group).ok()?,
                    record_number: usize::try_from(c.record).ok()?,
                    base: None,
                })
            })();
            let pre_error = match packs.get(&c.pack) {
                Some(Ok(pack)) => match location {
                    Some(loc) => {
                        let matched = super::super::reader::LocatorMatch {
                            first: Some(LocatedObject {
                                location: loc,
                                pack: pack.info(),
                            }),
                            duplicate: c.duplicate,
                        };
                        if !c.duplicate {
                            shared_locs.push((c.id, matched.clone()));
                        }
                        seeded.insert(c.id, Ok(matched));
                        None
                    }
                    None => {
                        seeded.insert(c.id, Err(PersistenceError::Malformed));
                        Some(StorageError::from(PersistenceError::Malformed))
                    }
                },
                Some(Err(err)) => {
                    seeded.insert(c.id, Err(err.clone()));
                    Some(StorageError::from(err.clone()))
                }
                None => {
                    seeded.insert(c.id, Err(PersistenceError::Malformed));
                    Some(StorageError::from(PersistenceError::Malformed))
                }
            };
            let pre_error = if c.duplicate {
                Some(StorageError::Integrity("duplicate object locator"))
            } else {
                pre_error
            };
            CheckItem {
                id: c.id,
                location,
                pre_error,
            }
        })
        .collect();
    if let Some(shared_loc) = state.reader.shared_locations() {
        if !shared_locs.is_empty() {
            shared_loc.insert_batch(shared_locs, |m| {
                m.first.as_ref().is_some_and(|r| {
                    r.pack.domain == layerfs_storage::location::PackDomain::Metadata
                })
            });
        }
    }
    state.reader.set_locations(seeded);
    let checked = batch::check_items(state.reader, items, policy, options, false)?;
    for (candidate, status) in candidates.iter().zip(checked) {
        result.object_count += 1;
        if let Err(error) = status.outcome {
            let id = candidate.id;
            result.object_problems.push(
                Observation::new(
                    "store.objects",
                    classify(&error),
                    format!("object {}: {error}", hex(id.as_bytes())),
                )
                .for_object(id.as_bytes(), None),
            );
        }
    }
    Ok(result)
}

fn blocks(
    view: &dyn View,
    shared: Option<&super::super::shared::SharedContext>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let (mut after, mut end, mut seed_values, mut checked, mut failed) =
        (0i64, 0u32, true, 0u64, 0u64);
    loop {
        options.check()?;
        let rows=view.query("SELECT first_ordinal,last_ordinal,CASE WHEN blob_length(body) BETWEEN 0 AND 4000 THEN body ELSE NULL END FROM inode_value_block WHERE first_ordinal>?1 ORDER BY first_ordinal LIMIT 64",vec![Param::I64(after)])?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            after = row.get(0)?;
            checked += 1;
            let result = (|| -> Result<(), BackendError> {
                let last = row.get::<i64>(1)?;
                let body = row.get::<Vec<u8>>(2)?;
                let first_u32 = u32::try_from(after).map_err(|_| BackendError::Integrity)?;
                let last_u32 = u32::try_from(last).map_err(|_| BackendError::Integrity)?;
                if first_u32 <= end && seed_values {
                    if let Some(shared) = shared {
                        shared.values.clear();
                    }
                    seed_values = false;
                }
                end = end.max(last_u32);
                let decoded = crate::storage::blocks::values::decode(first_u32, last_u32, &body)?;
                if seed_values {
                    if let Some(shared) = shared {
                        shared
                            .values
                            .insert_all((first_u32..=last_u32).zip(decoded));
                    }
                }
                Ok(())
            })();
            if result.is_err() {
                if seed_values {
                    if let Some(shared) = shared {
                        shared.values.clear();
                    }
                    seed_values = false;
                }
                failed += 1;
                emit(observer,"store.ordinal_blocks",Outcome::Fail,format!("inode value block beginning at ordinal {after}: invalid framing/checksum/range"));
            }
        }
    }
    emit(
        observer,
        "store.ordinal_blocks.summary",
        if failed == 0 {
            Outcome::Pass
        } else {
            Outcome::Fail
        },
        format!("{checked} inode value blocks checked, including unused ordinals; {failed} failed"),
    );
    Ok(())
}

fn classify(error: &StorageError) -> Outcome {
    super::super::observation::storage_outcome(error)
}
