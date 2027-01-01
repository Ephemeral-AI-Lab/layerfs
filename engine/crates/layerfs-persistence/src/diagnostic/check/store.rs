//! Bounded keyset scans, including retained rows outside current branch heads.
use super::super::{
    emit,
    pipeline::{Pipeline, Prepared, Ticket},
    reader::{Locations, Reader, PACK_BYTES},
    view::View,
    Observation, Options, Outcome, Phase, Update,
};
use crate::backend::error::BackendError;
use crate::backend::seam::Param;
use layerfs_content::{
    filesystem::{FilesystemRoot, InodeScope},
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{pack::layout, StorageError, StorageResult};
use layerfs_telemetry::timer::Timing;

pub(crate) fn run(
    view: &dyn View,
    ceiling: i64,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    super::catalog::run(view, options, observer)?;
    super::acquisition::run(view, options, observer)?;
    self::blocks(view, options, observer)?;
    let history = super::history::run(view, None, options, observer)?;
    Observation::update(observer, Update::End(Phase::Structural), None);
    Observation::update(observer, Update::Start(Phase::Content), None);
    if options.quick {
        super::auxiliary::run(view, None, options, observer)?;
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
    let policy = view
        .policy()
        .map_err(|_| BackendError::Integrity)?
        .construction();
    let shared = super::super::shared::SharedContext::store();
    let policy_full = view.policy().map_err(|_| BackendError::Integrity)?;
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
        content(view, pipeline, &reader, policy, options, observer)?;
        super::auxiliary::run(view, Some(&reader), options, observer)?;
        if let Some(scratch) = history.take() {
            super::history::qualify(view, scratch, pipeline, &reader, options, observer)?;
        }
        Ok(())
    })?;
    Ok(())
}

/// PostgreSQL ancestor lists (#758), full mode only: every entry must name a
/// stored pack and a group below its group count, and each list must be the
/// first entry's row's list behind that entry, exactly what a strict reader
/// verifies (`chain_hint_stale`); a stale or unresolvable list costs a reader
/// speed, never correctness, but no 2.0 publication or compaction makes one.
/// Linear in the entries checked.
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

fn content(
    view: &dyn View,
    pipeline: &mut Pipeline<'_>,
    reader: &Reader<'_>,
    policy: layerfs_content::ConstructionPolicy,
    options: Options<'_>,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let mut inventory = super::inventory::Inventory::new(view, options)?;
    let totals = inventory.totals();
    let mut bytes_done = 0u64;
    Observation::update(
        observer,
        Update::ContentProgress {
            objects: 0,
            objects_total: totals.0,
            packs: 0,
            packs_total: totals.1,
            bytes: 0,
            bytes_total: totals.2,
        },
        None,
    );
    let mut pending = std::collections::VecDeque::new();
    let mut packs = Summary::default();
    let mut objects = Summary::default();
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
        // Drain oldest windows until both byte and window budgets fit; waiting
        // only on pending.len() deadlocks once in-flight bytes hit IN_FLIGHT_BYTES.
        while !pending.is_empty() && !pipeline.can_fit(&window) {
            let ticket = pending.pop_front().ok_or(BackendError::Integrity)?;
            // Retire in inventory order so that progress and the capped
            // findings do not depend on which reader ran first.
            retire(
                pipeline,
                ticket,
                reader,
                &mut packs,
                &mut objects,
                &mut bytes_done,
                totals,
                observer,
            )?;
        }
        pending.push_back(pipeline.submit(window, move |reader, input, options| {
            inspect(reader, input, &candidates, policy, options)
        })?);
    }
    for ticket in pending {
        retire(
            pipeline,
            ticket,
            reader,
            &mut packs,
            &mut objects,
            &mut bytes_done,
            totals,
            observer,
        )?;
    }
    packs.emit(
        observer,
        "store.packs.summary",
        "packs acquired and length/digest/directory checked",
    );
    objects.emit(observer, "store.objects.summary",
        "winning stored objects authenticated, locally decoded and reference-checked, including retained unreachable rows");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn retire(
    pipeline: &mut Pipeline<'_>,
    ticket: Ticket<WindowResult>,
    reader: &Reader<'_>,
    packs: &mut Summary,
    objects: &mut Summary,
    bytes_done: &mut u64,
    totals: (u64, u64, u64),
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let WindowResult {
        pack_count,
        pack_bytes,
        object_count,
        pack_problems,
        object_problems,
        locations,
    } = pipeline.receive(ticket)?;
    reader.retain_locations(locations);
    packs.record(pack_count, pack_problems, observer);
    objects.record(object_count, object_problems, observer);
    *bytes_done = bytes_done.saturating_add(pack_bytes);
    Observation::update(
        observer,
        Update::ContentProgress {
            objects: objects.checked,
            objects_total: totals.0,
            packs: packs.checked,
            packs_total: totals.1,
            bytes: *bytes_done,
            bytes_total: totals.2,
        },
        None,
    );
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
    locations: Locations,
    pack_problems: Vec<Observation>,
    object_problems: Vec<Observation>,
}

fn inspect(
    reader: &Reader<'_>,
    input: Prepared,
    candidates: &[super::inventory::Candidate],
    policy: layerfs_content::ConstructionPolicy,
    options: Options<'_>,
) -> Result<WindowResult, BackendError> {
    let mut result = WindowResult::default();
    // Prefetch for locator-only windows can include a previously visited
    // (or dangling) pack. Only explicit inventory sentinels audit its body.
    for (&id, pack) in &input.packs {
        options.check()?;
        if !input.audit_packs {
            break;
        }
        result.pack_count += 1;
        let checked = match pack {
            Ok(pack) => {
                result.pack_bytes = result.pack_bytes.saturating_add(pack.info().length as u64);
                check_pack(pack, options)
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
    input.install(reader);
    let checked = check_objects(reader, candidates, policy, options)?;
    let mut metadata_ids = Vec::new();
    for (candidate, status) in candidates.iter().zip(checked) {
        result.object_count += 1;
        if matches!(
            u8::try_from(candidate.role)
                .ok()
                .and_then(|c| ObjectRole::from_code(c).ok()),
            Some(
                ObjectRole::FilesystemRoot
                    | ObjectRole::InodeBranch
                    | ObjectRole::InodeLeaf
                    | ObjectRole::DirectoryBranch
                    | ObjectRole::DirectoryLeaf
            )
        ) {
            metadata_ids.push(candidate.id);
        }
        if let Err(error) = status {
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
    result.locations = reader.snapshot_locations(&metadata_ids);
    Ok(result)
}

fn check_pack(
    pack: &layerfs_storage::port::PersistedPack,
    options: Options<'_>,
) -> StorageResult<()> {
    let info = pack.info();
    let header = layout::parse_header(pack.body())?;
    if info.domain != layerfs_storage::location::PackDomain::for_lane(header.lane) {
        return Err(StorageError::Integrity("pack domain"));
    }
    for number in 0..header.group_count {
        layout::group_view(pack.body(), header, number)?;
    }
    layerfs_storage::pack::audit::validate_records(pack.body(), &mut || options.check().is_ok())
        .map(drop)
}

const CHILD_WAVE_REFS: usize = 2048;

fn check_objects(
    reader: &Reader<'_>,
    candidates: &[super::inventory::Candidate],
    policy: layerfs_content::ConstructionPolicy,
    options: Options<'_>,
) -> Result<Vec<StorageResult<()>>, BackendError> {
    let candidate_ids: Vec<ObjectId> = candidates.iter().map(|c| c.id).collect();
    reader.prefetch_delta_bases(&candidate_ids);
    let mut outcomes: Vec<StorageResult<()>> = (0..candidates.len()).map(|_| Ok(())).collect();
    let mut with_refs: Vec<(usize, FinalizedObject)> = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        options.check()?;
        match admit_candidate(reader, candidate, policy) {
            Ok(object) => {
                if !object.references().is_empty() {
                    with_refs.push((index, object));
                }
            }
            Err(error) => outcomes[index] = Err(error),
        }
        options.check()?;
    }
    let mut wave_start = 0;
    while wave_start < with_refs.len() {
        options.check()?;
        let mut wave_refs = Vec::new();
        let mut unique = std::collections::HashSet::new();
        let mut wave_end = wave_start;
        while wave_end < with_refs.len() {
            let refs = with_refs[wave_end].1.references();
            let added = refs.iter().filter(|id| !unique.contains(*id)).count();
            if wave_end > wave_start && unique.len() + added > CHILD_WAVE_REFS {
                break;
            }
            for &child in refs {
                if unique.insert(child) {
                    wave_refs.push(child);
                }
            }
            wave_end += 1;
        }
        reader.locations(&wave_refs);
        let mut to_validate: Vec<(usize, Option<i64>)> = Vec::new();
        for (idx, (_, object)) in with_refs[wave_start..wave_end].iter().enumerate() {
            options.check()?;
            let out_idx = with_refs[wave_start + idx].0;
            let mut missing = None;
            for child in object.references() {
                match reader.has_one_location(*child) {
                    Ok(true) => {}
                    Ok(false) => {
                        missing = Some(StorageError::MissingDependency {
                            object: object.id(),
                            reference: *child,
                        });
                        break;
                    }
                    Err(error) => {
                        missing = Some(error);
                        break;
                    }
                }
            }
            if let Some(error) = missing {
                outcomes[out_idx] = Err(error);
            } else {
                let first_pack = object
                    .references()
                    .iter()
                    .filter_map(|child| reader.cached_pack_id(child))
                    .min();
                to_validate.push((wave_start + idx, first_pack));
            }
        }
        // Group objects sharing child packs into PACK_BYTES-bounded sub-waves so
        // child packs are fetched in batches instead of one pack per child.
        to_validate.sort_by_key(|&(_, pack)| pack);
        let mut pos = 0;
        while pos < to_validate.len() {
            options.check()?;
            let mut sub_packs = std::collections::BTreeMap::new();
            let mut sub_bytes = 0usize;
            let mut sub_refs = Vec::new();
            let mut sub_end = pos;
            while sub_end < to_validate.len() {
                let obj = &with_refs[to_validate[sub_end].0].1;
                let needed = reader.child_pack_map(obj.references());
                let mut added_bytes = 0usize;
                for (pid, len) in &needed {
                    if !reader.is_pack_resident(*pid) && !sub_packs.contains_key(pid) {
                        added_bytes = added_bytes.saturating_add(*len);
                    }
                }
                if sub_end > pos && sub_bytes.saturating_add(added_bytes) > PACK_BYTES {
                    break;
                }
                for (pid, len) in needed {
                    if !reader.is_pack_resident(pid) && sub_packs.insert(pid, len).is_none() {
                        sub_bytes = sub_bytes.saturating_add(len);
                    }
                }
                sub_refs.extend_from_slice(obj.references());
                sub_end += 1;
            }
            sub_refs.sort_unstable();
            sub_refs.dedup();
            reader.child_packs(&sub_refs);
            reader.prefetch_delta_bases(&sub_refs);
            reader.prefetch_file_state_roots(&sub_refs);
            for &(ref_idx, _) in &to_validate[pos..sub_end] {
                options.check()?;
                let (out_idx, object) = &with_refs[ref_idx];
                let checked = Timing::disabled("diagnostic.context", |timing| {
                    object.validate_stored_children(reader, policy, timing.child("context"))
                })
                .0;
                if let Err(error) = checked {
                    outcomes[*out_idx] = Err(error.into());
                }
                options.check()?;
            }
            pos = sub_end;
        }
        wave_start = wave_end;
    }
    Ok(outcomes)
}

fn admit_candidate(
    reader: &Reader<'_>,
    candidate: &super::inventory::Candidate,
    policy: layerfs_content::ConstructionPolicy,
) -> StorageResult<FinalizedObject> {
    let id = candidate.id;
    let role = ObjectRole::from_code(
        u8::try_from(candidate.role).map_err(|_| StorageError::Integrity("object role"))?,
    )?;
    let canonical = reader.read(id)?;
    if usize::try_from(candidate.length).ok() != Some(canonical.len()) {
        return Err(StorageError::Integrity("canonical length"));
    }
    let scope = if role == ObjectRole::FilesystemRoot {
        FilesystemRoot::decode(&canonical)?.scope()
    } else {
        InodeScope::from_object(ObjectId::for_bytes(b"diagnostic-local-grammar"))
    };
    Timing::disabled("diagnostic.admit", |timing| {
        FinalizedObject::admit(id, role, canonical, policy, scope, timing.child("admit"))
            .map_err(StorageError::from)
    })
    .0
}

fn blocks(
    view: &dyn View,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let (mut after, mut checked, mut failed) = (0i64, 0u64, 0u64);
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
                crate::storage::blocks::values::decode(
                    u32::try_from(after).map_err(|_| BackendError::Integrity)?,
                    u32::try_from(last).map_err(|_| BackendError::Integrity)?,
                    &body,
                )?;
                Ok(())
            })();
            if result.is_err() {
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
use layerfs_content::object::hex::hex;

fn classify(error: &StorageError) -> Outcome {
    super::super::observation::storage_outcome(error)
}
