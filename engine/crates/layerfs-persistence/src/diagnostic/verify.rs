//! Audit coordination and bounded reverse attribution in the pinned Store view.
use super::{
    check, emit, reader::Reader, scratch::Scratch, view::View, Observation, Options, Outcome,
    Phase, Reach, Update,
};
use crate::backend::{error::BackendError, seam::Param};
use layerfs_content::ObjectId;
use layerfs_history::LayerStackId;
use rusqlite::params;

const PROBLEM_LIMIT: usize = 64;

pub(crate) fn ceiling(view: &dyn View) -> Result<i64, BackendError> {
    view.query("SELECT COALESCE(MAX(pack_id),0) FROM pack", vec![])?
        .first()
        .ok_or(BackendError::Integrity)?
        .get(0)
}

pub(crate) fn stack(view: &dyn View, name: &str) -> Result<Option<LayerStackId>, BackendError> {
    view.query(
        "SELECT layer_stack_id FROM layer_stack s WHERE name=?1 AND NOT EXISTS (SELECT 1 FROM layer_stack_retired r WHERE r.layer_stack_id=s.layer_stack_id)",
        vec![Param::Text(name.to_owned())],
    )?
    .first()
    .map(|row| {
        let id: Vec<u8> = row.get(0)?;
        LayerStackId::from_slice(&id).map_err(|_| BackendError::Integrity)
    })
    .transpose()
}

pub(crate) fn scope_parameters(
    stack: Option<LayerStackId>,
    predicate: &str,
) -> (String, Vec<Param>) {
    stack.map_or_else(
        || (String::new(), Vec::new()),
        |stack| {
            (
                format!(" AND {predicate}"),
                vec![Param::Bytes(stack.as_slice().to_vec())],
            )
        },
    )
}

pub(crate) fn logical(
    view: &dyn View,
    project: Option<&str>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<bool, BackendError> {
    let mut findings = Findings::new(observer);
    let mut observe = |observation| findings.record(observation);
    let scope = match project {
        Some(name) => match stack(view, name)? {
            Some(id) => Some(id),
            None => return Ok(false),
        },
        None => None,
    };
    let ceiling = ceiling(view)?;
    if let Some(stack) = scope {
        check::history::run(view, Some(stack), options, &mut observe)?;
        Observation::update(&mut observe, Update::End(Phase::Structural), None);
        Observation::update(&mut observe, Update::Start(Phase::Content), None);
        let coverage =
            check::project::run(view, ceiling, stack, options, &mut observe, &mut |_, _| {})?;
        if coverage.incomplete {
            emit(
                &mut observe,
                "project.data",
                Outcome::Unknown,
                "some live content could not be checked",
            );
        }
    } else {
        check::store::run(view, ceiling, options, &mut observe)?;
    }
    if !options.quick {
        if let Err(error) = findings.reach(view, ceiling, scope, options) {
            options.check()?;
            if error == BackendError::Unknown {
                return Err(error);
            }
            emit(
                observer,
                "store.objects.reach",
                Outcome::Unknown,
                "live head attribution did not complete",
            );
        }
        Observation::update(observer, Update::End(Phase::Content), None);
    }
    Ok(true)
}

struct Findings<'a> {
    observer: &'a mut dyn FnMut(Observation),
    detailed: usize,
    keys: Vec<ObjectId>,
}

impl<'a> Findings<'a> {
    pub fn new(observer: &'a mut dyn FnMut(Observation)) -> Self {
        Self {
            observer,
            detailed: 0,
            keys: Vec::new(),
        }
    }

    pub fn record(&mut self, observation: Observation) {
        if observation.outcome == Outcome::Fail
            && !observation.id.ends_with(".summary")
            && self.detailed < PROBLEM_LIMIT
        {
            if let Some(id) = observation.object.filter(|id| !self.keys.contains(id)) {
                self.keys.push(id);
            }
            self.detailed += 1;
        }
        (self.observer)(observation);
    }

    pub fn reach(
        self,
        view: &dyn View,
        ceiling: i64,
        scope: Option<LayerStackId>,
        options: Options,
    ) -> Result<(), BackendError> {
        let mut scratch = Scratch::new().map_err(|_| BackendError::Capacity)?;
        let heads =
            scratch.observe(options, |scratch| live_heads(view, scope, options, scratch))?;
        Observation::update(self.observer, Update::Heads(heads), None);
        if self.keys.is_empty() {
            return Ok(());
        }
        let reader = Reader::new(view, ceiling, options).map_err(|_| BackendError::Integrity)?;
        let reports = scratch.observe(options, |scratch| {
            graph(view, &reader, options, scratch)?;
            self.keys
                .iter()
                .map(|id| {
                    options.check()?;
                    attribution(scratch, *id)
                })
                .collect::<Result<Vec<_>, _>>()
        })?;
        for (id, reach) in self.keys.into_iter().zip(reports) {
            if let Some(reach) = reach {
                Observation::update(self.observer, Update::Reach(reach), Some(id));
            }
        }
        Ok(())
    }
}

fn live_heads(
    view: &dyn View,
    scope: Option<LayerStackId>,
    options: Options,
    scratch: &mut Scratch,
) -> Result<u64, BackendError> {
    scratch.0.execute_batch(
        "CREATE TABLE heads(project TEXT NOT NULL, branch TEXT NOT NULL, root BLOB, PRIMARY KEY(project,branch)) WITHOUT ROWID;
         CREATE INDEX heads_by_root ON heads(root);
         CREATE TABLE pending(id BLOB NOT NULL, mode INTEGER NOT NULL, done INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(id,mode)) WITHOUT ROWID;
         CREATE INDEX pending_order ON pending(done,id,mode);
         CREATE TABLE edges(child BLOB NOT NULL, child_mode INTEGER NOT NULL,
            parent BLOB NOT NULL, parent_mode INTEGER NOT NULL,
            PRIMARY KEY(child,child_mode,parent,parent_mode)) WITHOUT ROWID;
         CREATE TABLE unresolved(id BLOB NOT NULL, mode INTEGER NOT NULL, PRIMARY KEY(id,mode)) WITHOUT ROWID;"
    ).map_err(sql)?;
    let mut count = 0;
    for query in [
        "SELECT s.layer_stack_id, s.name, 'main', CASE WHEN blob_length(l.root_id)=32 THEN l.root_id END
         FROM layer_stack s LEFT JOIN layer l ON l.layer_id=s.head_layer_id AND l.layer_stack_id=s.layer_stack_id
         WHERE s.layer_stack_id>?1 AND NOT EXISTS (SELECT 1 FROM layer_stack_retired r WHERE r.layer_stack_id=s.layer_stack_id)",
        "SELECT b.branch_id, s.name, b.name, CASE WHEN b.head_commit_id IS NULL AND blob_length(l.root_id)=32 THEN l.root_id WHEN blob_length(c.root_id)=32 THEN c.root_id END
         FROM branch b JOIN layer_stack s ON s.layer_stack_id=b.layer_stack_id
         LEFT JOIN layer l ON l.layer_id=b.base_layer_id AND l.layer_stack_id=s.layer_stack_id
         LEFT JOIN \"commit\" c ON c.commit_id=b.head_commit_id AND c.layer_stack_id=s.layer_stack_id
         WHERE b.branch_id>?1 AND b.name<>'main' AND NOT EXISTS (SELECT 1 FROM branch_retired r WHERE r.branch_id=b.branch_id)
         AND NOT EXISTS (SELECT 1 FROM layer_stack_retired r WHERE r.layer_stack_id=s.layer_stack_id)",
    ] {
        let key = if query.starts_with("SELECT s.") { "s.layer_stack_id" } else { "b.branch_id" };
        let scope_filter = if scope.is_some() { " AND s.layer_stack_id=?2" } else { "" };
        let sql_query = format!("{query}{scope_filter} ORDER BY {key} LIMIT 64");
        let mut after = Vec::new();
        loop {
            options.check()?;
            let mut params = vec![Param::Bytes(after.clone())];
            if let Some(id) = scope {
                params.push(Param::Bytes(id.as_slice().to_vec()));
            }
            let rows = view.query(&sql_query, params)?;
            if rows.is_empty() { break; }
            let tx = scratch.0.transaction().map_err(sql)?;
            for row in rows {
                after = row.get(0)?;
                let project: String = row.get(1)?;
                let branch: String = row.get(2)?;
                let root: Option<Vec<u8>> = row.get(3)?;
                tx.execute("INSERT INTO heads VALUES(?1,?2,?3)", params![project,branch,root]).map_err(sql)?;
                count += 1;
            }
            tx.commit().map_err(sql)?;
        }
    }
    Ok(count)
}

fn graph(
    view: &dyn View,
    reader: &Reader<'_>,
    options: Options,
    scratch: &mut Scratch,
) -> Result<(), BackendError> {
    scratch
        .0
        .execute(
            "INSERT OR IGNORE INTO pending(id,mode) SELECT root,1 FROM heads WHERE root IS NOT NULL",
            [],
        )
        .map_err(sql)?;
    let policy = view
        .policy()
        .map_err(|_| BackendError::Integrity)?
        .construction();
    loop {
        options.check()?;
        let batch = {
            let mut stmt = scratch
                .0
                .prepare("SELECT id,mode FROM pending WHERE done=0 ORDER BY id,mode LIMIT 64")
                .map_err(sql)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))
                .map_err(sql)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sql)?
        };
        if batch.is_empty() {
            return Ok(());
        }
        let tx = scratch.0.transaction().map_err(sql)?;
        for (parent, mode) in batch {
            options.check()?;
            tx.execute(
                "UPDATE pending SET done=1 WHERE id=?1 AND mode=?2",
                params![parent, mode],
            )
            .map_err(sql)?;
            let note_unresolved = || {
                tx.execute(
                    "INSERT OR IGNORE INTO unresolved VALUES(?1,?2)",
                    params![parent, mode],
                )
                .map(drop)
                .map_err(sql)
            };
            let id = ObjectId::from_bytes(&parent).map_err(|_| BackendError::Integrity)?;
            let location = match view.location(&id) {
                Ok(Some(location)) => location,
                Ok(None) | Err(_) => {
                    note_unresolved()?;
                    continue;
                }
            };
            let record = |child: ObjectId, child_mode| -> Result<(), BackendError> {
                let bytes = child.as_bytes().as_slice();
                tx.execute(
                    "INSERT OR IGNORE INTO edges VALUES(?1,?2,?3,?4)",
                    params![bytes, child_mode, parent, mode],
                )
                .map_err(sql)?;
                tx.execute(
                    "INSERT OR IGNORE INTO pending(id,mode) VALUES(?1,?2)",
                    params![bytes, child_mode],
                )
                .map_err(sql)?;
                Ok(())
            };
            match reader.delta_base(&location) {
                Ok(Some(base)) => record(base, 0)?,
                Ok(None) => {}
                Err(_) => note_unresolved()?,
            }
            if mode == 1 {
                match super::check::project::children(reader, policy, &location) {
                    Ok(children) => {
                        for child in children {
                            record(child, 1)?;
                        }
                    }
                    Err(_) => note_unresolved()?,
                }
            }
        }
        tx.commit().map_err(sql)?;
    }
}

fn attribution(scratch: &Scratch, id: ObjectId) -> Result<Option<Reach>, BackendError> {
    // An unreadable node already proved to reach the target cannot add a
    // head by revealing another outgoing edge. Any other unreadable node
    // could conceal another path from a live head.
    let mut stmt = scratch.0.prepare(
        "WITH RECURSIVE reached(id,mode) AS (
            VALUES (?1,0),(?1,1) UNION
            SELECT e.parent,e.parent_mode FROM edges e JOIN reached r ON e.child=r.id AND e.child_mode=r.mode
         ), complete(ok) AS (
            SELECT NOT EXISTS (SELECT 1 FROM heads WHERE root IS NULL)
              AND NOT EXISTS (SELECT 1 FROM unresolved u
                WHERE NOT EXISTS (SELECT 1 FROM reached r WHERE r.id=u.id AND r.mode=u.mode))
         ), hits AS (
            SELECT h.project,h.branch,count(*) OVER () AS total FROM reached r JOIN heads h ON h.root=r.id
            WHERE r.mode=1 ORDER BY h.project,h.branch LIMIT 8
         )
         SELECT hits.project,hits.branch,COALESCE(hits.total,0),complete.ok
         FROM complete LEFT JOIN hits ON complete.ok ORDER BY hits.project,hits.branch"
    ).map_err(sql)?;
    let mut rows = stmt.query([id.as_bytes().as_slice()]).map_err(sql)?;
    let mut reach = Reach {
        heads: Vec::new(),
        count: 0,
    };
    while let Some(row) = rows.next().map_err(sql)? {
        if !row.get::<_, bool>(3).map_err(sql)? {
            return Ok(None);
        }
        if let Some(project) = row.get::<_, Option<String>>(0).map_err(sql)? {
            reach.heads.push((project, row.get(1).map_err(sql)?));
            reach.count = row.get::<_, i64>(2).map_err(sql)? as u64;
        }
    }
    Ok(Some(reach))
}

fn sql(_: rusqlite::Error) -> BackendError {
    BackendError::Capacity
}
