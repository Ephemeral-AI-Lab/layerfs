//! Bounded keyset scans, including retained rows outside current branch heads.
use super::super::{
    emit,
    pipeline::{Pipeline, Prepared, Ticket},
    reader::{Locations, Reader},
    scratch::Scratch,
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
use rusqlite::params;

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
    let reader = Reader::new(view, ceiling, options).map_err(|_| BackendError::Integrity)?;
    view.pipeline(ceiling, options, &mut |pipeline| {
        content(view, pipeline, &reader, policy, options, observer)
    })?;
    super::auxiliary::run(view, Some(&reader), options, observer)?;
    super::history::qualify(history, &reader, options, observer)?;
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
    let mut pending = std::collections::VecDeque::new();
    let mut packs = Summary::default();
    let mut objects = Summary::default();
    let mut deferred: Option<Scratch> = None;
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
        pending.push_back(pipeline.submit(window, move |reader, input, options| {
            inspect(reader, input, &candidates, policy, options)
        })?);
        if pending.len() == pipeline.width() {
            let ticket = pending.pop_front().ok_or(BackendError::Integrity)?;
            // Retire in inventory order so that progress and the capped
            // findings do not depend on which reader ran first.
            retire(
                pipeline,
                ticket,
                reader,
                &mut packs,
                &mut objects,
                &mut deferred,
                observer,
            )?;
        }
    }
    for ticket in pending {
        retire(
            pipeline,
            ticket,
            reader,
            &mut packs,
            &mut objects,
            &mut deferred,
            observer,
        )?;
    }
    if let Some(mut scratch) = deferred {
        resolve_missing_children(
            view,
            reader,
            policy,
            options,
            &mut scratch,
            &mut objects,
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

fn retire(
    pipeline: &Pipeline<'_>,
    ticket: Ticket<WindowResult>,
    reader: &Reader<'_>,
    packs: &mut Summary,
    objects: &mut Summary,
    deferred: &mut Option<Scratch>,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let WindowResult {
        pack_count,
        object_count,
        pack_problems,
        object_problems,
        missing_children,
        locations,
    } = pipeline.receive(ticket)?;
    reader.retain_locations(locations);
    packs.record(pack_count, pack_problems, observer);
    objects.record(object_count, object_problems, observer);
    if !missing_children.is_empty() {
        record_deferred(deferred, &missing_children)?;
    }
    Observation::update(observer, Update::Objects(objects.checked), None);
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
    object_count: u64,
    locations: Locations,
    pack_problems: Vec<Observation>,
    object_problems: Vec<Observation>,
    missing_children: Vec<(ObjectId, String)>,
}

enum ObjectCheck {
    Ok,
    MissingLogicalChild(String),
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
            Ok(pack) => check_pack(pack, options),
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
    for candidate in candidates {
        options.check()?;
        let checked = check_object(reader, candidate, policy);
        options.check()?;
        result.object_count += 1;
        match checked {
            Ok(ObjectCheck::Ok) => {}
            Ok(ObjectCheck::MissingLogicalChild(message)) => {
                result.missing_children.push((candidate.id, message));
            }
            Err(error) => {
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
    }
    result.locations = reader.take_locations();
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

fn check_object(
    reader: &Reader<'_>,
    candidate: &super::inventory::Candidate,
    policy: layerfs_content::ConstructionPolicy,
) -> StorageResult<ObjectCheck> {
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
    Timing::disabled(
        "diagnostic.admit",
        |timing| -> Result<ObjectCheck, StorageError> {
            let object =
                FinalizedObject::admit(id, role, canonical, policy, scope, timing.child("admit"))?;
            reader.locations(object.references());
            for child in object.references() {
                if !reader.has_one_location(*child)? {
                    let error = StorageError::MissingDependency {
                        object: id,
                        reference: *child,
                    };
                    return Ok(ObjectCheck::MissingLogicalChild(format!(
                        "object {}: {error}",
                        hex(id.as_bytes())
                    )));
                }
            }
            object.validate_stored_children(reader, policy, timing.child("context"))?;
            Ok(ObjectCheck::Ok)
        },
    )
    .0
}

fn sql(_: rusqlite::Error) -> BackendError {
    BackendError::Capacity
}

fn record_deferred(
    deferred: &mut Option<Scratch>,
    entries: &[(ObjectId, String)],
) -> Result<(), BackendError> {
    let scratch = match deferred {
        Some(scratch) => scratch,
        None => {
            let created = Scratch::new().map_err(|_| BackendError::Capacity)?;
            created
                .0
                .execute_batch(
                    "CREATE TABLE deferred(id BLOB PRIMARY KEY,message TEXT NOT NULL) WITHOUT ROWID;",
                )
                .map_err(sql)?;
            deferred.insert(created)
        }
    };
    let tx = scratch.0.transaction().map_err(sql)?;
    for (id, message) in entries {
        tx.execute(
            "INSERT OR IGNORE INTO deferred(id,message) VALUES(?1,?2)",
            params![id.as_bytes().as_slice(), message],
        )
        .map_err(sql)?;
    }
    tx.commit().map_err(sql)?;
    Ok(())
}

/// Resolves objects whose own bytes and delta chain authenticated but whose
/// logical children are absent: excuses only objects proven to be reached
/// strictly as a delta base from retained history roots with a complete walk.
/// Logically reached objects always fail; unproven objects report `Unknown`
/// when the closure walk could not complete.
fn resolve_missing_children(
    view: &dyn View,
    reader: &Reader<'_>,
    policy: layerfs_content::ConstructionPolicy,
    options: Options<'_>,
    scratch: &mut Scratch,
    objects: &mut Summary,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let complete = scratch.observe(options, |scratch| {
        scratch
            .0
            .execute_batch(
                "CREATE TABLE pending(id BLOB NOT NULL,mode INTEGER NOT NULL,pack INTEGER NOT NULL DEFAULT 0,done INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(id,mode)) WITHOUT ROWID;
                 CREATE INDEX pending_order ON pending(pack,id,mode) WHERE done=0;",
            )
            .map_err(sql)?;
        let mut complete = seed_retained_roots(view, options, scratch)?;
        if !walk_retained_closure(reader, policy, options, scratch, observer)? {
            complete = false;
        }
        Ok(complete)
    })?;
    let mut after: Vec<u8> = Vec::new();
    loop {
        options.check()?;
        let batch = scratch.observe(options, |scratch| {
            let mut stmt = scratch
                .0
                .prepare(
                    "SELECT d.id,d.message,
                            EXISTS(SELECT 1 FROM pending p WHERE p.id=d.id AND p.mode=1),
                            EXISTS(SELECT 1 FROM pending p WHERE p.id=d.id AND p.mode=0)
                     FROM deferred d
                     WHERE d.id>?1
                     ORDER BY d.id
                     LIMIT 64",
                )
                .map_err(sql)?;
            let rows = stmt
                .query_map([after.as_slice()], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, bool>(2)?,
                        r.get::<_, bool>(3)?,
                    ))
                })
                .map_err(sql)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sql)
        })?;
        if batch.is_empty() {
            break;
        }
        for (id_bytes, message, has_logical, has_base) in batch {
            after = id_bytes;
            if has_logical {
                objects.failed += 1;
                observer(
                    Observation::new("store.objects", Outcome::Fail, message)
                        .for_object(&after, None),
                );
            } else if complete && has_base {
                continue;
            } else if complete {
                objects.failed += 1;
                observer(
                    Observation::new("store.objects", Outcome::Fail, message)
                        .for_object(&after, None),
                );
            } else {
                objects.incomplete = true;
                observer(
                    Observation::new(
                        "store.objects",
                        Outcome::Unknown,
                        format!(
                            "{message}; retained-closure walk incomplete, cannot prove delta-base-only status"
                        ),
                    )
                    .for_object(&after, None),
                );
            }
        }
    }
    Ok(())
}

fn seed_retained_roots(
    view: &dyn View,
    options: Options<'_>,
    scratch: &mut Scratch,
) -> Result<bool, BackendError> {
    let mut complete = true;
    for (table, key) in [("layer", "layer_id"), ("\"commit\"", "commit_id")] {
        let mut after: Vec<u8> = Vec::new();
        loop {
            options.check()?;
            let rows = view.query(
                &format!(
                    "SELECT {key},CASE WHEN blob_length(root_id)=32 THEN root_id END FROM {table} WHERE {key}>?1 ORDER BY {key} LIMIT 256"
                ),
                vec![Param::Bytes(after.clone())],
            )?;
            if rows.is_empty() {
                break;
            }
            let tx = scratch.0.transaction().map_err(sql)?;
            for row in rows {
                after = row.get(0)?;
                match row.get::<Option<Vec<u8>>>(1)? {
                    Some(root) => {
                        tx.execute(
                            "INSERT OR IGNORE INTO pending(id,mode) VALUES(?1,1)",
                            params![root],
                        )
                        .map_err(sql)?;
                    }
                    None => complete = false,
                }
            }
            tx.commit().map_err(sql)?;
        }
    }
    Ok(complete)
}

fn walk_retained_closure(
    reader: &Reader<'_>,
    policy: layerfs_content::ConstructionPolicy,
    options: Options<'_>,
    scratch: &mut Scratch,
    observer: &mut dyn FnMut(Observation),
) -> Result<bool, BackendError> {
    use super::super::reader::OBJECTS;
    let mut complete = true;
    loop {
        options.check()?;
        let batch = {
            let mut stmt = scratch
                .0
                .prepare("SELECT id,mode FROM pending WHERE done=0 ORDER BY pack,id,mode LIMIT ?1")
                .map_err(sql)?;
            let rows = stmt
                .query_map([OBJECTS as i64], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(sql)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sql)?
        };
        if batch.is_empty() {
            return Ok(complete);
        }
        emit(
            observer,
            "store.objects.progress",
            Outcome::Pass,
            "classifying deferred missing dependencies against retained closure",
        );
        let ids = (batch.iter())
            .map(|(id, _)| ObjectId::from_bytes(id).map_err(|_| BackendError::Integrity))
            .collect::<Result<Vec<_>, _>>()?;
        let mut work = Vec::new();
        for (location, (_, mode)) in reader.located(&ids).into_iter().zip(&batch) {
            match location {
                // A root of a role without references has nothing to walk.
                Some(location) if !location.role.has_references() => {}
                Some(location) => work.push((location, *mode)),
                None => complete = false,
            }
        }
        work.sort_unstable_by_key(|(loc, mode)| {
            (loc.pack_id, loc.group_number, loc.record_number, *mode)
        });
        let mut discovered = Vec::new();
        for cohort in work.chunks(48) {
            options.check()?;
            // The packs of a cohort in one read, as the project check does.
            let ids: Vec<_> = cohort.iter().map(|(loc, _)| loc.object_id).collect();
            reader.child_packs(&ids);
            for (location, mode) in cohort {
                options.check()?;
                match reader.delta_base(location) {
                    Ok(Some(base)) => discovered.push((base, 0i64)),
                    Ok(None) => {}
                    Err(_) => complete = false,
                }
                if *mode == 1 {
                    match super::project::children(reader, policy, location) {
                        Ok(children) => {
                            discovered.extend(children.into_iter().map(|child| (child, 1i64)));
                        }
                        Err(_) => complete = false,
                    }
                }
            }
        }
        // Only reference-bearing roles can have logical children or appear in
        // `deferred`, and delta chains stay within one role, so an object of
        // another role (file content, above all) is done once its locator is
        // found: they are most of a Store, and none is written to the scratch
        // queue. One without a locator is queued, and leaves the walk
        // incomplete. The queue is read in pack order: the versions of one page
        // lie near each other, and share their packs, bases and children.
        discovered.sort_unstable();
        discovered.dedup();
        let mut queued = Vec::new();
        for page in discovered.chunks(OBJECTS) {
            options.check()?;
            let ids: Vec<_> = page.iter().map(|&(id, _)| id).collect();
            let located = reader.located(&ids);
            queued.extend(page.iter().zip(located).filter_map(|(found, location)| {
                location
                    .is_none_or(|location| location.role.has_references())
                    .then_some((found, location.map_or(0, |location| location.pack_id)))
            }));
        }
        let tx = scratch.0.transaction().map_err(sql)?;
        {
            let mut finish = tx
                .prepare("UPDATE pending SET done=1 WHERE id=?1 AND mode=?2")
                .map_err(sql)?;
            for (parent, mode) in &batch {
                finish.execute(params![parent, mode]).map_err(sql)?;
            }
            let mut add = tx
                .prepare("INSERT OR IGNORE INTO pending(id,mode,pack) VALUES(?1,?2,?3)")
                .map_err(sql)?;
            for (&(id, mode), pack) in queued {
                add.execute(params![id.as_bytes().as_slice(), mode, pack])
                    .map_err(sql)?;
            }
        }
        tx.commit().map_err(sql)?;
    }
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
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

fn classify(error: &StorageError) -> Outcome {
    super::super::observation::storage_outcome(error)
}
