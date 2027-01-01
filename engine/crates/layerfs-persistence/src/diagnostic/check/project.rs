//! One project's data (call surface 2.0, `project verify`): every
//! object reachable from main's head and from the head of each of the
//! project's live Branches, what a mount of any of them can reach, read once
//! and checked in one pinned read view. Nothing is written to the Store.
//!
//! The checks are the whole-Store scan's ([`super::store`]), on a smaller
//! set: each tree's namespace is qualified ([`qualify_root`]) and each
//! object is located, reconstructed by the shared [`Reader`], admitted and
//! its stored children's context checked, as the scan checks every stored
//! row. The set is the closure of the heads' roots over each object's
//! references instead of every row of the object table.
//!
//! Memory does not follow the project's size: the heads, the visited set
//! and the queue of objects still to read live in the private SQLite
//! temporary database of [`Scratch`], outside the Store, removed when the
//! check's connection closes; resident state is bounded windows of
//! identities and the Readers' caches. An object two of the project's trees
//! share is read once; a second project's check has its own visited set.
use super::super::{
    pipeline::{Pipeline, Window},
    reader::{Locations, Reader, OBJECTS, PACK_BYTES},
    scratch::Scratch,
    view::View,
    Observation, Options, Outcome, Update,
};
use crate::backend::error::BackendError;
use crate::backend::seam::Param;
use layerfs_content::{
    filesystem::{
        topology::{qualify_root, QualificationWork, RootContext},
        FilesystemRoot, FilesystemRootId, InodeScope,
    },
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_history::LayerStackId;
use layerfs_storage::{StorageError, StorageResult};
use layerfs_telemetry::timer::Timing;
use rusqlite::{params, OptionalExtension};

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
/// Each problem is one observation with id [`CHECK`]: `Fail` for a
/// concrete inconsistency, `Unknown` for something that could not be read.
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

/// The project's stack row: its scope and profile.
struct Stack {
    scope: Vec<u8>,
    profile: Vec<u8>,
}

impl Audit<'_, '_> {
    fn run(
        &mut self,
        ceiling: i64,
        stack: LayerStackId,
        progress: &mut Progress<'_>,
    ) -> Result<(), BackendError> {
        self.scratch.0.execute_batch("CREATE TABLE heads(root BLOB NOT NULL,rank INTEGER NOT NULL,label TEXT NOT NULL,PRIMARY KEY(root,rank,label)) WITHOUT ROWID; CREATE TABLE visited(id BLOB PRIMARY KEY,parent BLOB,pack INTEGER NOT NULL DEFAULT 0,done INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID; CREATE INDEX visited_pending ON visited(done,pack,id);").map_err(sql)?;
        let Some(found) = self.heads(stack)? else {
            return Ok(());
        };
        let shared = super::super::shared::SharedContext::project();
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

    /// Resolves the stack's heads into the scratch `heads` table: main's
    /// head Layer and each live Branch's newest node, by their roots. `None`
    /// when the Store holds no live project with this id.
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
        self.head(&id, "layer", &head, 0, "main")?;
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
            for row in rows {
                after = row.get(0)?;
                let name = format!("Branch {}", row.get::<String>(1)?);
                match (
                    row.get::<Option<Vec<u8>>>(3)?,
                    row.get::<Option<Vec<u8>>>(2)?,
                    row.get::<i64>(4)? != 0,
                ) {
                    (Some(commit), _, _) => self.head(&id, "\"commit\"", &commit, 1, &name)?,
                    (None, _, true) => {
                        self.report(Outcome::Fail, format!("{name} names a malformed head"));
                    }
                    (None, Some(layer), false) => self.head(&id, "layer", &layer, 1, &name)?,
                    (None, None, false) => {
                        self.report(Outcome::Fail, format!("{name} names no head and no base"))
                    }
                }
            }
        }
        Ok(Some(Stack { scope, profile }))
    }

    /// Records the root of head `node` (a row of `table`) under `label`, or
    /// reports a head that is missing or belongs to another project.
    fn head(
        &mut self,
        stack: &[u8],
        table: &str,
        node: &[u8],
        rank: i64,
        label: &str,
    ) -> Result<(), BackendError> {
        self.coverage.heads += 1;
        let key = if table == "layer" {
            "layer_id"
        } else {
            "commit_id"
        };
        let rows = self.view.query(
            &format!("SELECT layer_stack_id,CASE WHEN blob_length(root_id)=32 THEN root_id END FROM {table} WHERE {key}=?1"),
            vec![Param::Bytes(node.to_vec())],
        )?;
        let found = match rows.first() {
            Some(row) => Some((row.get::<Vec<u8>>(0)?, row.get::<Option<Vec<u8>>>(1)?)),
            None => None,
        };
        match found {
            Some((owner, Some(root))) if owner == stack => {
                (self.scratch.0)
                    .execute(
                        "INSERT OR IGNORE INTO heads(root,rank,label) VALUES(?1,?2,?3)",
                        params![root, rank, label],
                    )
                    .map_err(sql)?;
            }
            Some((owner, _)) if owner != stack => self.report(
                Outcome::Fail,
                format!(
                    "the head of {label} ({}) belongs to another project",
                    hex(node)
                ),
            ),
            Some(_) => self.report(
                Outcome::Fail,
                format!("the head of {label} ({}) names a malformed root", hex(node)),
            ),
            None => self.report(
                Outcome::Fail,
                format!("the head of {label} ({}) is missing", hex(node)),
            ),
        }
        Ok(())
    }

    /// The first root after `after`, with the label of its first head
    /// (main before any Branch).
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

    /// One tree: its namespace qualified, then every object it reaches that
    /// no tree read before.
    fn tree(
        &mut self,
        reader: &Reader<'_>,
        pipeline: &mut Pipeline<'_>,
        stack: &Stack,
        root: &[u8],
        label: &str,
    ) -> Result<(), BackendError> {
        // Walk the batched frontier first so SharedContext holds the tree's
        // locators and packs before qualify_root reads them page by page.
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
            let mut batch: Vec<(Vec<u8>, Option<Vec<u8>>)> = {
                let mut statement = (self.scratch.0)
                    .prepare_cached(
                        "SELECT id,parent FROM visited WHERE done=0 ORDER BY pack,id LIMIT ?1",
                    )
                    .map_err(sql)?;
                let rows = statement
                    .query_map([OBJECTS as i64], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(sql)?;
                rows.collect::<Result<_, _>>().map_err(sql)?
            };
            if batch.is_empty() {
                break;
            }
            // Group the frontier by physical pack on both SQLite and PostgreSQL
            // before cutting checker windows, so neighboring objects share one
            // pack acquisition instead of fanning out across readers.
            let mut locations = Locations::default();
            let frontier_ids = batch
                .iter()
                .map(|(id, _)| ObjectId::from_bytes(id))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| BackendError::Integrity)?;
            locations.fetch_shared(
                self.view.content(),
                &frontier_ids,
                self.options,
                shared_loc.as_ref(),
            );
            self.options.check()?;
            batch.sort_by_key(|(id, _)| {
                ObjectId::from_bytes(id)
                    .ok()
                    .and_then(|id| locations.pack_id(&id))
            });
            let mut pending = std::collections::VecDeque::new();
            for chunk in batch.chunks(256) {
                let items = chunk.to_vec();
                let ids = items
                    .iter()
                    .map(|(id, _)| ObjectId::from_bytes(id))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| BackendError::Integrity)?;
                let window_loc = locations.take(&ids);
                let window_bytes = window_loc.packs(&ids).values().sum();
                let window = Window {
                    locations: Some(window_loc),
                    ids,
                    packs: Vec::new(),
                    bytes: window_bytes,
                };
                while !pending.is_empty() && !pipeline.can_fit(&window) {
                    let ticket = pending.pop_front().ok_or(BackendError::Integrity)?;
                    self.retire(pipeline.receive(ticket)?, label)?;
                }
                pending.push_back(pipeline.submit(window, move |reader, input, options| {
                    let mut ordered = items.into_iter().enumerate().collect::<Vec<_>>();
                    ordered.sort_by_key(|(_, (id, _))| {
                        ObjectId::from_bytes(id)
                            .ok()
                            .and_then(|id| input.pack_id(&id))
                    });
                    input.install(reader);
                    visit_batch(reader, policy, ordered, options)
                })?);
            }
            for ticket in pending {
                self.retire(pipeline.receive(ticket)?, label)?;
            }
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
        for (id, parent, inspected) in &batch {
            self.options.check()?;
            self.coverage.objects += 1;
            match inspected {
                Ok(Some((children, failed))) => {
                    reached.extend(children.iter().map(|(child, pack)| (child, id, *pack)));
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
                .prepare("UPDATE visited SET done=1 WHERE id=?1")
                .map_err(sql)?;
            for (id, _, _) in &batch {
                mark.execute([id]).map_err(sql)?;
            }
            let mut visit = tx
                .prepare_cached("INSERT OR IGNORE INTO visited(id,parent,pack) VALUES(?1,?2,?3)")
                .map_err(sql)?;
            for (child, parent, pack) in reached {
                self.options.check()?;
                visit
                    .execute(params![child.as_bytes().as_slice(), parent, pack])
                    .map_err(sql)?;
            }
        }
        tx.commit().map_err(sql)
    }
}

type Checked = (Vec<u8>, Option<Vec<u8>>, StorageResult<Option<Visited>>);
type OrderedItem = (usize, (Vec<u8>, Option<Vec<u8>>));
type AdmittedItem = (usize, Vec<u8>, Option<Vec<u8>>, FinalizedObject);

const CHILD_WAVE_REFS: usize = 2048;

/// Reads and checks a pack-sorted window of objects in two batched phases:
/// delta-base prefetch + admit across the whole window, then bounded child
/// waves sorted by child pack so locator and pack reads stay batched.
fn visit_batch(
    reader: &Reader<'_>,
    policy: layerfs_content::ConstructionPolicy,
    ordered: Vec<OrderedItem>,
    options: Options<'_>,
) -> Result<Vec<Checked>, BackendError> {
    let mut all_ids = Vec::with_capacity(ordered.len());
    for (_, (id, _)) in &ordered {
        if let Ok(oid) = ObjectId::from_bytes(id) {
            all_ids.push(oid);
        }
    }
    reader.prefetch_delta_bases(&all_ids);
    let mut out: Vec<Option<Checked>> = (0..ordered.len()).map(|_| None).collect();
    let mut admitted: Vec<AdmittedItem> = Vec::new();
    for (orig_idx, (raw_id, parent)) in ordered {
        options.check()?;
        let outcome = (|| -> StorageResult<Option<FinalizedObject>> {
            let id = ObjectId::from_bytes(&raw_id)?;
            let Some(location) = reader.location(id)? else {
                return Ok(None);
            };
            admit(reader, policy, id, &location).map(Some)
        })();
        match outcome {
            Ok(Some(object)) => admitted.push((orig_idx, raw_id, parent, object)),
            Ok(None) => out[orig_idx] = Some((raw_id, parent, Ok(None))),
            Err(error) => out[orig_idx] = Some((raw_id, parent, Err(error))),
        }
        options.check()?;
    }
    let mut wave_start = 0;
    while wave_start < admitted.len() {
        options.check()?;
        let mut wave_refs = Vec::new();
        let mut unique = std::collections::HashSet::new();
        let mut wave_end = wave_start;
        while wave_end < admitted.len() {
            let refs = admitted[wave_end].3.references();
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
        if !wave_refs.is_empty() {
            reader.locations(&wave_refs);
        }
        let mut order: Vec<(usize, Option<i64>)> = (wave_start..wave_end)
            .map(|idx| {
                let first_pack = admitted[idx]
                    .3
                    .references()
                    .iter()
                    .filter_map(|child| reader.cached_pack_id(child))
                    .min();
                (idx, first_pack)
            })
            .collect();
        order.sort_by_key(|&(_, pack)| pack);
        let mut pos = 0;
        while pos < order.len() {
            options.check()?;
            let mut sub_packs = std::collections::BTreeMap::new();
            let mut sub_bytes = 0usize;
            let mut sub_refs = Vec::new();
            let mut sub_end = pos;
            while sub_end < order.len() {
                let refs = admitted[order[sub_end].0].3.references();
                let needed = reader.child_pack_map(refs);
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
                sub_refs.extend_from_slice(refs);
                sub_end += 1;
            }
            if !sub_refs.is_empty() {
                sub_refs.sort_unstable();
                sub_refs.dedup();
                reader.child_packs(&sub_refs);
                reader.prefetch_delta_bases(&sub_refs);
                reader.prefetch_file_state_roots(&sub_refs);
            }
            for &(idx, _) in &order[pos..sub_end] {
                options.check()?;
                let (orig_idx, raw_id, parent, object) = (
                    admitted[idx].0,
                    admitted[idx].1.clone(),
                    admitted[idx].2.clone(),
                    &admitted[idx].3,
                );
                let children: Vec<(ObjectId, i64)> = object
                    .references()
                    .iter()
                    .map(|child| (*child, reader.cached_pack_id(child).unwrap_or(0)))
                    .collect();
                let failed = Timing::disabled("diagnostic.context", |timing| {
                    object.validate_stored_children(reader, policy, timing.child("context"))
                })
                .0;
                let visited = match failed {
                    Ok(()) => Ok(Some((children, None))),
                    Err(error) => {
                        let mut missing = false;
                        let mut loc_err = None;
                        for (child, _) in &children {
                            match reader.location(*child) {
                                Ok(None) => missing = true,
                                Ok(Some(_)) => {}
                                Err(e) => {
                                    loc_err = Some(e);
                                    break;
                                }
                            }
                        }
                        match loc_err {
                            Some(e) => Err(e),
                            None => Ok(Some((
                                children,
                                (!missing).then_some(StorageError::Content(error)),
                            ))),
                        }
                    }
                };
                out[orig_idx] = Some((raw_id, parent, visited));
                options.check()?;
            }
            pos = sub_end;
        }
        wave_start = wave_end;
    }
    Ok(out.into_iter().flatten().collect())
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
    admit(reader, policy, location.object_id, location).map(|object| object.references().to_vec())
}

fn admit(
    reader: &Reader<'_>,
    policy: layerfs_content::ConstructionPolicy,
    id: ObjectId,
    location: &layerfs_storage::location::ObjectLocation,
) -> StorageResult<FinalizedObject> {
    let canonical = reader.read(id)?;
    if canonical.len() != location.canonical_length {
        return Err(StorageError::Integrity("canonical length"));
    }
    let scope = if location.role == ObjectRole::FilesystemRoot {
        FilesystemRoot::decode(&canonical)?.scope()
    } else {
        InodeScope::from_object(ObjectId::for_bytes(b"diagnostic-local-grammar"))
    };
    Timing::disabled("diagnostic.admit", |timing| {
        FinalizedObject::admit(
            id,
            location.role,
            canonical,
            policy,
            scope,
            timing.child("admit"),
        )
        .map_err(StorageError::from)
    })
    .0
}

/// An object's children and the failure of its own check, if it failed.
type Visited = (Vec<(ObjectId, i64)>, Option<StorageError>);

fn sql(_: rusqlite::Error) -> BackendError {
    BackendError::Capacity
}

use layerfs_content::object::hex::hex;
