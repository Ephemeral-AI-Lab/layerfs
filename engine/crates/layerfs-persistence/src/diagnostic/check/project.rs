//! One project's data (`project verify`): every object reachable from main's
//! head and each live Branch's head, checked once in one pinned read view.
use super::super::{
    pipeline::{Pipeline, Window},
    reader::{Locations, Reader, OBJECTS, PACK_BYTES},
    scratch::Scratch,
    view::View,
    Observation, Options, Outcome, Update,
};
use super::batch::{self, CheckItem};
use crate::backend::error::BackendError;
use crate::backend::seam::Param;
use layerfs_content::{
    filesystem::{
        topology::{qualify_root, QualificationWork, RootContext},
        FilesystemRootId, InodeScope,
    },
    object::hex::hex,
    ObjectId,
};
use layerfs_history::LayerStackId;
use layerfs_storage::{StorageError, StorageResult};
use rusqlite::{params, OptionalExtension};
use std::collections::{HashMap, VecDeque};

/// The check id every observation of this audit carries.
pub const CHECK: &str = "project.data";

/// What one project's audit covered.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProjectCoverage {
    /// Distinct trees read: main's and each Branch's head, one per root.
    pub trees: u64,
    /// Heads resolved: main and each live Branch.
    pub heads: u64,
    /// Distinct objects read and checked.
    pub objects: u64,
    /// Concrete problems found.
    pub failed: u64,
    /// Whether some object or tree could not be checked.
    pub incomplete: bool,
}

/// Progress of one audit: `(done, total)` trees.
pub(crate) type Progress<'a> = dyn FnMut(u64, u64) + 'a;

/// Audits project `stack` in `view`, pinned to packs at or below `ceiling`.
pub(crate) fn run(
    view: &dyn View,
    ceiling: i64,
    stack: LayerStackId,
    options: Options,
    observer: &mut dyn FnMut(Observation),
    progress: &mut Progress<'_>,
) -> Result<ProjectCoverage, BackendError> {
    let mut scratch = Scratch::new().map_err(|_| BackendError::Capacity)?;
    scratch.observe(options, |scratch| {
        let mut audit = Audit {
            view,
            scratch,
            options,
            observer,
            coverage: ProjectCoverage::default(),
        };
        let result = audit.run(ceiling, stack, progress);
        audit.scanned();
        result.map(|()| audit.coverage)
    })
}

struct Audit<'a, 'o> {
    view: &'a dyn View,
    scratch: &'a mut Scratch,
    options: Options<'a>,
    observer: &'o mut dyn FnMut(Observation),
    coverage: ProjectCoverage,
}

struct Stack {
    scope: Vec<u8>,
    profile: Vec<u8>,
}

struct PendingHead {
    table: &'static str,
    node: Vec<u8>,
    rank: i64,
    label: String,
}

impl Audit<'_, '_> {
    fn run(
        &mut self,
        ceiling: i64,
        stack: LayerStackId,
        progress: &mut Progress<'_>,
    ) -> Result<(), BackendError> {
        self.scratch
            .0
            .execute_batch(
                "CREATE TABLE heads(root BLOB NOT NULL,rank INTEGER NOT NULL,label TEXT NOT NULL,PRIMARY KEY(root,rank,label)) WITHOUT ROWID;
                 CREATE TABLE visited(id BLOB PRIMARY KEY,parent BLOB,done INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
                 CREATE INDEX visited_pending ON visited(done,id);",
            )
            .map_err(sql)?;
        let Some(found) = self.heads(stack)? else {
            return Ok(());
        };
        let shared = super::super::shared::SharedContext::default();
        let policy_full = self.view.policy().map_err(|_| BackendError::Integrity)?;
        let reader = Reader::with_shared(
            self.view.content(),
            policy_full,
            ceiling,
            self.options,
            Some(shared.clone()),
        )
        .map_err(|_| BackendError::Integrity)?;
        let total: i64 = (self.scratch.0)
            .query_row("SELECT count(DISTINCT root) FROM heads", [], |r| r.get(0))
            .map_err(sql)?;
        let total = u64::try_from(total).unwrap_or(0);
        progress(0, total);
        let view = self.view;
        view.pipeline(ceiling, self.options, Some(shared), &mut |pipeline| {
            let mut after = Vec::<u8>::new();
            while let Some((root, label)) = self.next_tree(&after)? {
                self.options.check()?;
                self.tree(&reader, pipeline, &found, &root, &label)?;
                self.coverage.trees += 1;
                self.scanned();
                progress(self.coverage.trees, total);
                after = root;
            }
            Ok(())
        })
    }

    fn scanned(&mut self) {
        Observation::update(
            self.observer,
            Update::Scanned {
                objects: self.coverage.objects,
                trees: self.coverage.trees,
            },
            None,
        );
    }

    fn report(&mut self, outcome: Outcome, message: String) {
        self.coverage.incomplete = true;
        self.report_observation(Observation::new("store.history.heads", outcome, message));
    }

    fn report_object(&mut self, outcome: Outcome, message: String, id: &[u8], label: &str) {
        self.report_observation(
            Observation::new(CHECK, outcome, message).for_object(id, Some(label)),
        );
    }

    fn report_observation(&mut self, observation: Observation) {
        match observation.outcome {
            Outcome::Fail => self.coverage.failed += 1,
            _ => self.coverage.incomplete = true,
        }
        (self.observer)(observation);
    }

    fn heads(&mut self, stack: LayerStackId) -> Result<Option<Stack>, BackendError> {
        let id = stack.as_slice().to_vec();
        let rows = self.view.query("SELECT CASE WHEN blob_length(scope_id)=32 THEN scope_id END,CASE WHEN blob_length(profile_id)=32 THEN profile_id END,CASE WHEN blob_length(head_layer_id)=33 THEN head_layer_id END FROM layer_stack s WHERE layer_stack_id=?1 AND NOT EXISTS(SELECT 1 FROM layer_stack_retired r WHERE r.layer_stack_id=s.layer_stack_id)", vec![Param::Bytes(id.clone())])?;
        let Some(row) = rows.first() else {
            self.report(
                Outcome::Fail,
                "the Store holds no live project with the id its list named".to_owned(),
            );
            return Ok(None);
        };
        let (scope, profile, head) = match (
            row.get::<Option<Vec<u8>>>(0)?,
            row.get::<Option<Vec<u8>>>(1)?,
            row.get::<Option<Vec<u8>>>(2)?,
        ) {
            (Some(scope), Some(profile), Some(head)) => (scope, profile, head),
            _ => {
                self.report(
                    Outcome::Fail,
                    "the project's record in the Store has malformed fields".to_owned(),
                );
                return Ok(None);
            }
        };
        self.resolve_heads(
            &id,
            vec![PendingHead {
                table: "layer",
                node: head,
                rank: 0,
                label: "main".to_owned(),
            }],
        )?;
        let malformed = self.view.query(
            "SELECT count(*) FROM branch b WHERE layer_stack_id=?1 AND b.name<>'main'
             AND (blob_length(branch_id)!=17 OR byte_length(name)>63)
             AND NOT EXISTS(SELECT 1 FROM branch_retired r WHERE r.branch_id=b.branch_id)
             AND NOT EXISTS(SELECT 1 FROM layer_stack_retired s WHERE s.layer_stack_id=b.layer_stack_id)",
            vec![Param::Bytes(id.clone())],
        )?;
        if malformed
            .first()
            .ok_or(BackendError::Integrity)?
            .get::<i64>(0)?
            != 0
        {
            self.report(
                Outcome::Fail,
                "one or more live Branches have malformed identifiers or names".to_owned(),
            );
        }
        let mut after = Vec::<u8>::new();
        loop {
            self.options.check()?;
            let rows = self.view.query("SELECT branch_id,name,CASE WHEN blob_length(base_layer_id)=33 THEN base_layer_id END,CASE WHEN blob_length(head_commit_id)=33 THEN head_commit_id END,CASE WHEN head_commit_id IS NULL THEN 0 ELSE 1 END FROM branch b WHERE layer_stack_id=?1 AND b.name<>'main' AND blob_length(branch_id)=17 AND byte_length(name)<=63 AND branch_id>?2 AND NOT EXISTS(SELECT 1 FROM branch_retired r WHERE r.branch_id=b.branch_id) AND NOT EXISTS(SELECT 1 FROM layer_stack_retired s WHERE s.layer_stack_id=b.layer_stack_id) ORDER BY branch_id LIMIT 64", vec![Param::Bytes(id.clone()), Param::Bytes(after.clone())])?;
            if rows.is_empty() {
                break;
            }
            let mut batch = Vec::new();
            for row in rows {
                after = row.get(0)?;
                let name = format!("Branch {}", row.get::<String>(1)?);
                match (
                    row.get::<Option<Vec<u8>>>(3)?,
                    row.get::<Option<Vec<u8>>>(2)?,
                    row.get::<i64>(4)? != 0,
                ) {
                    (Some(commit), _, _) => batch.push(PendingHead {
                        table: "\"commit\"",
                        node: commit,
                        rank: 1,
                        label: name,
                    }),
                    (None, _, true) => {
                        self.coverage.heads += 1;
                        self.report(Outcome::Fail, format!("{name} names a malformed head"));
                    }
                    (None, Some(layer), false) => batch.push(PendingHead {
                        table: "layer",
                        node: layer,
                        rank: 1,
                        label: name,
                    }),
                    (None, None, false) => {
                        self.coverage.heads += 1;
                        self.report(Outcome::Fail, format!("{name} names no head and no base"));
                    }
                }
            }
            self.resolve_heads(&id, batch)?;
        }
        Ok(Some(Stack { scope, profile }))
    }

    fn resolve_heads(&mut self, stack: &[u8], heads: Vec<PendingHead>) -> Result<(), BackendError> {
        let mut found = HashMap::new();
        for (table, key) in [("layer", "layer_id"), ("\"commit\"", "commit_id")] {
            let mut ids: Vec<Vec<u8>> = heads
                .iter()
                .filter(|h| h.table == table)
                .map(|h| h.node.clone())
                .collect();
            ids.sort();
            ids.dedup();
            for chunk in ids.chunks(16) {
                let placeholders = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let params = chunk.iter().cloned().map(Param::Bytes).collect();
                let rows = self.view.query(
                    &format!(
                        "SELECT {key},layer_stack_id,CASE WHEN blob_length(root_id)=32 THEN root_id END FROM {table} WHERE {key} IN ({placeholders})"
                    ),
                    params,
                )?;
                for row in rows {
                    found.insert(
                        (table, row.get::<Vec<u8>>(0)?),
                        (row.get::<Vec<u8>>(1)?, row.get::<Option<Vec<u8>>>(2)?),
                    );
                }
            }
        }
        for head in heads {
            self.coverage.heads += 1;
            match found.get(&(head.table, head.node.clone())) {
                Some((owner, Some(root))) if owner.as_slice() == stack => {
                    (self.scratch.0)
                        .execute(
                            "INSERT OR IGNORE INTO heads(root,rank,label) VALUES(?1,?2,?3)",
                            params![root, head.rank, head.label],
                        )
                        .map_err(sql)?;
                }
                Some((owner, _)) if owner.as_slice() != stack => self.report(
                    Outcome::Fail,
                    format!(
                        "the head of {} ({}) belongs to another project",
                        head.label,
                        hex(&head.node)
                    ),
                ),
                Some(_) => self.report(
                    Outcome::Fail,
                    format!(
                        "the head of {} ({}) names a malformed root",
                        head.label,
                        hex(&head.node)
                    ),
                ),
                None => self.report(
                    Outcome::Fail,
                    format!(
                        "the head of {} ({}) is missing",
                        head.label,
                        hex(&head.node)
                    ),
                ),
            }
        }
        Ok(())
    }

    fn next_tree(&mut self, after: &[u8]) -> Result<Option<(Vec<u8>, String)>, BackendError> {
        (self.scratch.0)
            .query_row(
                "SELECT root,label FROM heads WHERE root>?1 ORDER BY root,rank,label LIMIT 1",
                [after],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql)
    }

    fn tree(
        &mut self,
        reader: &Reader<'_>,
        pipeline: &mut Pipeline<'_>,
        stack: &Stack,
        root: &[u8],
        label: &str,
    ) -> Result<(), BackendError> {
        (self.scratch.0)
            .execute(
                "INSERT OR IGNORE INTO visited(id,parent) VALUES(?1,NULL)",
                [root],
            )
            .map_err(sql)?;
        let policy = self
            .view
            .policy()
            .map_err(|_| BackendError::Integrity)?
            .construction();
        let shared_loc = reader.shared_locations();
        loop {
            self.options.check()?;
            let batch: Vec<(u64, Vec<u8>, Option<Vec<u8>>)> = {
                let mut statement = (self.scratch.0)
                    .prepare_cached(
                        "SELECT id,parent FROM visited WHERE done=0 ORDER BY id LIMIT ?1",
                    )
                    .map_err(sql)?;
                let rows = statement
                    .query_map([OBJECTS as i64], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(sql)?;
                rows.enumerate()
                    .map(|(ord, row)| row.map(|(id, parent)| (ord as u64, id, parent)))
                    .collect::<Result<_, _>>()
                    .map_err(sql)?
            };
            if batch.is_empty() {
                break;
            }
            let mut locations = Locations::default();
            let frontier_ids = batch
                .iter()
                .map(|(_, id, _)| ObjectId::from_bytes(id))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| BackendError::Integrity)?;
            locations.fetch_shared(
                self.view.content(),
                &frontier_ids,
                self.options,
                shared_loc.as_ref(),
            );
            self.options.check()?;
            let mut retired_wave: Vec<Checked> = Vec::with_capacity(batch.len());
            let mut to_fetch = Vec::with_capacity(batch.len());
            for item in batch {
                let oid = ObjectId::from_bytes(&item.1).map_err(|_| BackendError::Integrity)?;
                let valid_chunk = matches!(
                    locations.get(&oid),
                    Some(Ok(m)) if !m.duplicate && m.first.as_ref().is_some_and(|r| {
                        r.location.object_id == oid && batch::is_valid_chunk_fact(reader, &oid, &r.location)
                    })
                );
                if valid_chunk {
                    retired_wave.push((item.0, item.1, item.2, Ok(Some((Vec::new(), None)))));
                } else {
                    to_fetch.push(item);
                }
            }
            // Sort once by physical pack (keeping logical `ordinal` assigned above)
            // and cut windows directly by actual pack bytes (<= PACK_BYTES).
            to_fetch.sort_by_key(|(_, id, _)| {
                ObjectId::from_bytes(id)
                    .ok()
                    .and_then(|id| locations.pack_id(&id))
            });
            let batch = to_fetch;
            let mut pending = VecDeque::new();
            let mut cursor = 0usize;
            while cursor < batch.len() {
                let mut pack_bytes = HashMap::new();
                let mut window_bytes = 0usize;
                let mut end = cursor;
                while end < batch.len() && end - cursor < OBJECTS {
                    let oid =
                        ObjectId::from_bytes(&batch[end].1).map_err(|_| BackendError::Integrity)?;
                    let added = if let Some(pid) = locations.pack_id(&oid) {
                        if let std::collections::hash_map::Entry::Vacant(e) = pack_bytes.entry(pid)
                        {
                            let len = *locations.packs(&[oid]).get(&pid).unwrap_or(&0);
                            e.insert(len);
                            len
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    if end > cursor && window_bytes.saturating_add(added) > PACK_BYTES {
                        break;
                    }
                    window_bytes = window_bytes.saturating_add(added);
                    end += 1;
                }
                let items = batch[cursor..end].to_vec();
                let ids = items
                    .iter()
                    .map(|(_, id, _)| ObjectId::from_bytes(id))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| BackendError::Integrity)?;
                let window_loc = locations.take(&ids);
                let window = Window {
                    locations: Some(window_loc),
                    ids,
                    packs: Vec::new(),
                    bytes: window_bytes,
                    pinned_pack: None,
                    keep_pinned: false,
                };
                pipeline.poll_ready(&mut pending);
                while !pending.is_empty() && !pipeline.can_fit(&window) {
                    let ticket = pending.pop_front().ok_or(BackendError::Integrity)?;
                    retired_wave.extend(pipeline.receive(ticket)?);
                }
                pending.push_back(pipeline.submit(window, move |state, window, options| {
                    state.stage_window(window, options)?;
                    visit_batch(state.reader, policy, items, options)
                })?);
                cursor = end;
            }
            for ticket in pending {
                retired_wave.extend(pipeline.receive(ticket)?);
            }
            // Restore original ID-ordered frontier order before emitting findings
            // and applying first-parent labels in `visited`.
            retired_wave.sort_by_key(|c| c.0);
            self.retire(retired_wave, label)?;
        }
        self.scratch.clear().map_err(|_| BackendError::Capacity)?;
        let qualified = (|| {
            let context = RootContext {
                root: FilesystemRootId(ObjectId::from_bytes(root)?),
                scope: InodeScope::from_object(ObjectId::from_bytes(&stack.scope)?),
                profile: ObjectId::from_bytes(&stack.profile)?,
                root_serial: None,
            };
            qualify_root(
                reader,
                &mut *self.scratch,
                &context,
                &mut QualificationWork::default(),
            )
        })();
        self.options.check()?;
        if let Err(error) = qualified {
            let outcome =
                super::super::observation::storage_outcome(&StorageError::Content(error.clone()));
            self.report_object(
                outcome,
                format!("the tree of {label} (root {}): {error}", hex(root)),
                root,
                label,
            );
        }
        self.scratch.clear().map_err(|_| BackendError::Capacity)?;
        Ok(())
    }

    fn retire(&mut self, batch: Vec<Checked>, label: &str) -> Result<(), BackendError> {
        let mut reached = Vec::new();
        for (_, id, parent, inspected) in &batch {
            self.options.check()?;
            self.coverage.objects += 1;
            match inspected {
                Ok(Some((children, failed))) => {
                    reached.extend(children.iter().map(|child| (child, id)));
                    if let Some(error) = failed {
                        let outcome = super::super::observation::storage_outcome(error);
                        self.report_object(
                            outcome,
                            format!("object {}: {error} (tree of {label})", hex(id)),
                            id,
                            label,
                        );
                    }
                }
                Ok(None) => {
                    let by = parent.as_deref().map_or_else(
                        || "it is the tree's root".to_owned(),
                        |parent| format!("object {} refers to it", hex(parent)),
                    );
                    self.report_object(
                        Outcome::Fail,
                        format!("object {} is missing; {by} (tree of {label})", hex(id)),
                        id,
                        label,
                    );
                }
                Err(error) => {
                    let outcome = super::super::observation::storage_outcome(error);
                    self.report_object(
                        outcome,
                        format!("object {}: {error} (tree of {label})", hex(id)),
                        id,
                        label,
                    );
                }
            }
        }
        self.scanned();
        let tx = self.scratch.0.transaction().map_err(sql)?;
        {
            let mut mark = tx
                .prepare_cached("UPDATE visited SET done=1 WHERE id=?1")
                .map_err(sql)?;
            for (_, id, _, _) in &batch {
                mark.execute([id]).map_err(sql)?;
            }
            let mut visit = tx
                .prepare_cached("INSERT OR IGNORE INTO visited(id,parent) VALUES(?1,?2)")
                .map_err(sql)?;
            for (child, parent) in reached {
                self.options.check()?;
                visit
                    .execute(params![child.as_bytes().as_slice(), parent])
                    .map_err(sql)?;
            }
        }
        tx.commit().map_err(sql)
    }
}

type Checked = (
    u64,
    Vec<u8>,
    Option<Vec<u8>>,
    StorageResult<Option<(Vec<ObjectId>, Option<StorageError>)>>,
);

fn visit_batch(
    reader: &Reader<'_>,
    policy: layerfs_content::ConstructionPolicy,
    items: Vec<(u64, Vec<u8>, Option<Vec<u8>>)>,
    options: Options<'_>,
) -> Result<Vec<Checked>, BackendError> {
    let mut check_items = Vec::with_capacity(items.len());
    let mut meta = Vec::with_capacity(items.len());
    for (ord, raw_id, parent) in items {
        let oid = ObjectId::from_bytes(&raw_id).map_err(|_| BackendError::Integrity)?;
        let loc = reader.cached_location(&oid);
        check_items.push(CheckItem {
            id: oid,
            location: loc,
            pre_error: None,
        });
        meta.push((ord, raw_id, parent));
    }
    let checked = batch::check_items(reader, check_items, policy, options, true)?;
    Ok(meta
        .into_iter()
        .zip(checked)
        .map(|((ord, raw_id, parent), c)| (ord, raw_id, parent, c.outcome))
        .collect())
}

/// Admits a namespace object and returns its logical outgoing references.
pub(in crate::diagnostic) fn children(
    reader: &Reader<'_>,
    policy: layerfs_content::ConstructionPolicy,
    location: &layerfs_storage::location::ObjectLocation,
) -> StorageResult<Vec<ObjectId>> {
    if !location.role.has_references() {
        return Ok(Vec::new());
    }
    batch::admit_verified_one(reader, location.object_id, *location, policy)
        .map(|object| object.references().to_vec())
}

fn sql(_: rusqlite::Error) -> BackendError {
    BackendError::Capacity
}
