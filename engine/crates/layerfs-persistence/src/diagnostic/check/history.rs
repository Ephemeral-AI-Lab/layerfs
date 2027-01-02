//! Authoritative history validation and exact root-context qualification.
use super::super::{
    emit, reader::Reader, scratch::Scratch, view::View, Observation, Options, Outcome,
};
use crate::backend::error::BackendError;
use crate::backend::seam::Param;
use layerfs_content::{
    filesystem::{
        topology::{qualify_root, QualificationWork, RootContext},
        FilesystemRootId, InodeScope,
    },
    ObjectId,
};
use layerfs_history::{CommitId, LayerId, LayerStackId};
use rusqlite::params;

pub(crate) fn run(
    view: &dyn View,
    stack: Option<LayerStackId>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<Scratch, BackendError> {
    let mut scratch = Scratch::new().map_err(|_| BackendError::Capacity)?;
    scratch.observe(options, |scratch| {
        inspect(view, scratch, stack, options, observer)
    })?;
    Ok(scratch)
}

fn inspect(
    view: &dyn View,
    scratch: &mut Scratch,
    stack: Option<LayerStackId>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    scratch.0.execute_batch("CREATE TABLE nodes(id BLOB PRIMARY KEY,kind INTEGER NOT NULL,stack BLOB NOT NULL,root BLOB NOT NULL,parent BLOB,base BLOB,second BLOB,source BLOB,source_branch BLOB,serial INTEGER,done INTEGER NOT NULL DEFAULT 0,height INTEGER,depth INTEGER,newest INTEGER,run BLOB,overwrote INTEGER NOT NULL DEFAULT 0,branch BLOB) WITHOUT ROWID; CREATE TABLE edges(child BLOB NOT NULL,parent BLOB NOT NULL,PRIMARY KEY(child,parent)) WITHOUT ROWID; CREATE INDEX parent_edges ON edges(parent,child); CREATE TABLE stacks(id BLOB PRIMARY KEY,scope BLOB NOT NULL,profile BLOB NOT NULL,head BLOB NOT NULL) WITHOUT ROWID; CREATE TABLE branches(id BLOB PRIMARY KEY,stack BLOB NOT NULL,base BLOB NOT NULL,head BLOB,fork BLOB) WITHOUT ROWID; CREATE TABLE contexts(root BLOB,scope BLOB,profile BLOB,PRIMARY KEY(root,scope,profile)) WITHOUT ROWID;").map_err(sql)?;
    super::facts::run(view, stack, options, observer)?;
    let mut failures = 0u64;
    inventory(view, scratch, stack, options, observer, &mut failures)?;
    for (id,query,message) in [
        ("store.history.references","SELECT e.child,e.parent FROM edges e LEFT JOIN nodes p ON p.id=e.parent LEFT JOIN nodes c ON c.id=e.child WHERE p.id IS NULL OR p.stack!=c.stack","missing or cross-stack history dependency"),
        ("store.history.stacks","SELECT n.id,n.stack FROM nodes n LEFT JOIN stacks s ON s.id=n.stack WHERE s.id IS NULL","history node references absent stack"),
        ("store.history.heads","SELECT s.id,s.head FROM stacks s LEFT JOIN nodes n ON n.id=s.head WHERE n.id IS NULL OR n.kind!=2 OR n.stack!=s.id","stack head is missing or belongs to another stack"),
        ("store.history.branches","SELECT b.id,b.base FROM branches b LEFT JOIN nodes n ON n.id=b.base LEFT JOIN stacks s ON s.id=b.stack WHERE n.id IS NULL OR n.kind!=2 OR n.stack!=b.stack OR s.id IS NULL","branch base/stack invalid"),
        ("store.history.branches","SELECT b.id,b.head FROM branches b LEFT JOIN nodes n ON n.id=b.head WHERE b.head IS NOT NULL AND (n.id IS NULL OR n.kind!=1 OR n.stack!=b.stack)","branch head invalid"),
        ("store.history.branches","SELECT b.id,b.fork FROM branches b LEFT JOIN nodes n ON n.id=b.fork WHERE b.fork IS NOT NULL AND (n.id IS NULL OR n.stack!=b.stack)","branch fork provenance invalid"),
        ("store.history.branches","SELECT n.id,n.branch FROM nodes n LEFT JOIN branches b ON b.id=n.branch WHERE n.kind=1 AND n.branch IS NOT NULL AND (b.id IS NULL OR b.stack!=n.stack)","Commit names absent or cross-stack Branch"),
        ("store.history.provenance","SELECT n.id,n.source FROM nodes n LEFT JOIN nodes c ON c.id=n.source LEFT JOIN branches b ON b.id=n.source_branch WHERE n.kind=2 AND n.parent IS NOT NULL AND (c.id IS NULL OR c.kind!=1 OR c.stack!=n.stack OR c.serial!=n.serial OR b.id IS NULL OR b.stack!=n.stack)","Layer source Commit/Branch/serial mismatch"),
    ]{
        let mut stmt=scratch.0.prepare(query).map_err(sql)?;
        let mut rows=stmt.query([]).map_err(sql)?;
        while let Some(row)=rows.next().map_err(sql)? {options.check()?;failures+=1;let entity:Vec<u8>=row.get(0).map_err(sql)?;emit(observer,id,Outcome::Fail,format!("{}: {message}",hex(&entity)));}
    }
    scratch.0.execute("INSERT OR IGNORE INTO edges(child,parent) SELECT id,parent FROM nodes WHERE parent IS NOT NULL",[]).map_err(sql)?;
    // Cut 6: O(V + E) indexed in-degree peeling via parent_edges(parent, child).
    scratch
        .0
        .execute_batch(
            "CREATE TABLE indeg(id BLOB PRIMARY KEY, rem INTEGER NOT NULL) WITHOUT ROWID;
             INSERT INTO indeg(id, rem)
             SELECT n.id, count(p.id) FROM nodes n
             LEFT JOIN edges e ON e.child=n.id
             LEFT JOIN nodes p ON p.id=e.parent
             GROUP BY n.id;
             CREATE INDEX indeg_ready ON indeg(rem, id);",
        )
        .map_err(sql)?;
    const READY_CAP: usize = 256;
    let mut ready: std::collections::VecDeque<Vec<u8>> = std::collections::VecDeque::new();
    let mut topo_seq = 0i64;
    loop {
        options.check()?;
        if ready.is_empty() {
            let mut stmt = scratch
                .0
                .prepare_cached("SELECT id FROM indeg WHERE rem=0 ORDER BY id LIMIT 256")
                .map_err(sql)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, Vec<u8>>(0))
                .map_err(sql)?;
            let page = rows.collect::<Result<Vec<_>, _>>().map_err(sql)?;
            ready.extend(page);
            if ready.is_empty() {
                break;
            }
        }
        let tx = scratch.0.transaction().map_err(sql)?;
        {
            let mut mark_done = tx
                .prepare_cached("UPDATE nodes SET done=?1 WHERE id=?2")
                .map_err(sql)?;
            let mut mark_indeg = tx
                .prepare_cached("UPDATE indeg SET rem=-1 WHERE id=?1")
                .map_err(sql)?;
            let mut children = tx
                .prepare_cached(
                    "SELECT e.child FROM edges e JOIN indeg d ON d.id=e.child WHERE e.parent=?1 AND e.child>?2 AND d.rem>0 ORDER BY e.child LIMIT 256",
                )
                .map_err(sql)?;
            let mut dec = tx
                .prepare_cached("UPDATE indeg SET rem=rem-1 WHERE id=?1 RETURNING rem")
                .map_err(sql)?;
            for _ in 0..READY_CAP {
                let Some(id) = ready.pop_front() else {
                    break;
                };
                options.check()?;
                topo_seq += 1;
                mark_done
                    .execute(params![topo_seq, id.as_slice()])
                    .map_err(sql)?;
                mark_indeg.execute([id.as_slice()]).map_err(sql)?;
                let mut after_child = Vec::<u8>::new();
                loop {
                    options.check()?;
                    let child_ids = children
                        .query_map(params![id.as_slice(), after_child.as_slice()], |r| {
                            r.get::<_, Vec<u8>>(0)
                        })
                        .map_err(sql)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(sql)?;
                    let done_children = child_ids.len() < 256;
                    if let Some(last) = child_ids.last() {
                        after_child = last.clone();
                    }
                    for cid in child_ids {
                        let rem: i64 =
                            dec.query_row([cid.as_slice()], |r| r.get(0)).map_err(sql)?;
                        if rem == 0 && ready.len() < READY_CAP {
                            ready.push_back(cid);
                        }
                    }
                    if done_children {
                        break;
                    }
                }
            }
        }
        tx.commit().map_err(sql)?;
    }
    scratch
        .0
        .execute("CREATE INDEX nodes_topo ON nodes(done) WHERE done>0", [])
        .map_err(sql)?;
    let cyclic: i64 = scratch
        .0
        .query_row("SELECT count(*) FROM nodes WHERE done=0", [], |r| r.get(0))
        .map_err(sql)?;
    if cyclic > 0 {
        failures += 1;
        emit(
            observer,
            "store.history.cycles",
            Outcome::Fail,
            format!("{cyclic} nodes are in or depend on cyclic history"),
        );
    }
    emit(observer,"store.history.summary",if failures==0{Outcome::Pass}else{Outcome::Fail},format!("all stored history records, identities, references, stack membership and graph checked; {failures} findings"));
    if failures == 0 {
        super::lineage::run(view, scratch, stack, options, observer)?;
    } else {
        emit(
            observer,
            "store.history.lineage",
            Outcome::Unknown,
            "independent lineage reconstruction blocked by invalid authoritative history",
        );
    }
    Ok(())
}

fn inventory(
    view: &dyn View,
    scratch: &mut Scratch,
    stack: Option<LayerStackId>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
    failures: &mut u64,
) -> Result<(), BackendError> {
    for (table,key,columns,kind) in [
        ("layer_stack","layer_stack_id","layer_stack_id,name,scope_id,profile_id,head_layer_id",0),
        ("branch","branch_id","branch_id,layer_stack_id,name,base_layer_id,head_commit_id,forked_from_id",3),
        ("layer","layer_id","layer_id,layer_stack_id,parent_layer_id,root_id,source_branch_id,source_commit_id,logical,0,history_serial",2),
        ("\"commit\"","commit_id","commit_id,layer_stack_id,root_id,parent_commit_id,base_layer_id,second_parent_id,branch_id,via,message,merged_from_id,created_ms,logical,new_canonical,new_stored,new_metadata,substr(lww,1,0),displaced_id,attempt,caller,history_serial",1),
    ] {
        let widths:&[(&str,usize)]=&[("layer_stack_id",17),("branch_id",17),("source_branch_id",17),("commit_id",33),("layer_id",33),("parent_layer_id",33),("source_commit_id",33),("parent_commit_id",33),("base_layer_id",33),("second_parent_id",33),("head_layer_id",33),("head_commit_id",33),("forked_from_id",33),("merged_from_id",33),("displaced_id",33),("attempt",16),("root_id",32),("scope_id",32),("profile_id",32)];
        let selected=columns.replace("substr(lww,1,0)","lww").split(',').map(|field|{
            if let Some((_,width))=widths.iter().find(|(name,_)|*name==field){format!("CASE WHEN blob_length({field})={width} THEN {field} END")}
            else if field=="name"{format!("CASE WHEN byte_length({field})<=63 THEN {field} END")}
            else if field=="message"{format!("CASE WHEN byte_length({field})<=4096 THEN {field} END")}
            else if field=="caller"{format!("CASE WHEN byte_length({field})<=255 THEN {field} END")}
            else if field=="lww"{"substr(root_id,1,0)".to_owned()}else{field.to_owned()}
        }).collect::<Vec<_>>().join(",");
        let malformed=columns.replace("substr(lww,1,0)","lww").split(',').filter_map(|field|{
            if let Some((_,width))=widths.iter().find(|(name,_)|*name==field){Some(format!("({field} IS NOT NULL AND blob_length({field})!={width})"))}
            else if field=="name"{Some("byte_length(name)>63".to_owned())}else if field=="message"{Some("byte_length(message)>4096".to_owned())}else if field=="caller"{Some("byte_length(caller)>255".to_owned())}else{None}
        }).collect::<Vec<_>>().join(" OR ");
        let (scope_sql, scope_parameters) = super::super::verify::scope_parameters(stack, "layer_stack_id=?1");
        let scoped_count = |predicate: &str| -> Result<i64, BackendError> {
            view.query(&format!("SELECT count(*) FROM {table} WHERE ({predicate}){scope_sql}"), scope_parameters.clone())?
                .first().ok_or(BackendError::Integrity)?.get(0)
        };
        let malformed_count=scoped_count(&malformed)?;
        if malformed_count!=0{*failures+=malformed_count as u64;emit(observer,"store.history.record",Outcome::Fail,format!("{table}: {malformed_count} malformed field widths; bounded projection retained"));}
        let key_width=if kind==0||kind==3{17}else{33};
        let count=scoped_count(&format!("blob_length({key})!={key_width}"))?;
        if count!=0{*failures+=count as u64;emit(observer,"store.history.record",Outcome::Fail,format!("{table}: {count} malformed identity-key widths; rejected before extraction"));}
        let mut after=Vec::<u8>::new();
        loop {
            options.check()?;
            let (filter, mut parameters) = super::super::verify::scope_parameters(stack, "layer_stack_id=?2");
            parameters.insert(0, Param::Bytes(after.clone()));
            let rows=view.query(&format!("SELECT {selected} FROM {table} WHERE blob_length({key})={key_width} AND {key}>?1{filter} ORDER BY {key} LIMIT 64"),parameters)?;
            if rows.is_empty(){break;}
            for row in rows{
                after=row.get(0)?;
                let result=(||->Result<(),String>{
                    match kind{
                        0=>{let s=crate::history::diagnostic_stack(&row).map_err(|e|e.to_string())?;scratch.0.execute("INSERT INTO stacks(id,scope,profile,head) VALUES(?1,?2,?3,?4)",params![s.id.as_slice(),s.scope.as_bytes().as_slice(),s.profile.as_bytes().as_slice(),s.head_layer.as_slice()]).map_err(|_|"diagnostic scratch".to_owned())?;},
                        3=>{let b=crate::history::diagnostic_branch(&row).map_err(|e|e.to_string())?;scratch.0.execute("INSERT INTO branches(id,stack,base,head,fork) VALUES(?1,?2,?3,?4,?5)",params![b.id.as_slice(),b.stack.as_slice(),b.base_layer.as_slice(),b.head_commit.map(|v|v.as_slice().to_vec()),b.forked_from.map(|v|v.as_slice().to_vec())]).map_err(|_|"diagnostic scratch".to_owned())?;},
                        2=>{let l=crate::history::diagnostic_layer(&row).map_err(|e|e.to_string())?;scratch.0.execute("INSERT INTO nodes(id,kind,stack,root,parent,source,source_branch,overwrote,serial) VALUES(?1,2,?2,?3,?4,?5,?6,?7,?8)",params![l.id.as_slice(),l.stack.as_slice(),l.root.as_bytes().as_slice(),l.parent.map(|v|v.as_slice().to_vec()),l.source_commit.map(|v|v.as_slice().to_vec()),l.source_branch.map(|v|v.as_slice().to_vec()),i64::try_from(l.overwrote_count).map_err(|_|"Layer overwrite count".to_owned())?,row.get::<i64>(8).map_err(|_|"Layer visibility serial".to_owned())?]).map_err(|_|"diagnostic scratch".to_owned())?;if LayerId::derive(l.stack,l.parent,l.root)!=l.id{return Err("Layer identity mismatch".to_owned());}},
                        _=>{let c=crate::history::diagnostic_commit_graph(&row).map_err(|e|e.to_string())?;scratch.0.execute("INSERT INTO nodes(id,kind,stack,root,parent,base,second,branch,serial) VALUES(?1,1,?2,?3,?4,?5,?6,?7,?8)",params![c.id.as_slice(),c.stack.as_slice(),c.root.as_bytes().as_slice(),c.parent.map(|v|v.as_slice().to_vec()),c.base_layer.as_slice(),c.second_parent.map(|v|v.as_slice().to_vec()),c.meta.branch.map(|v|v.as_slice().to_vec()),row.get::<i64>(19).map_err(|_|"Commit visibility serial".to_owned())?]).map_err(|_|"diagnostic scratch".to_owned())?;
                            for edge in [c.meta.merged_from,c.meta.displaced.map(layerfs_history::NodeId::Commit)].into_iter().flatten(){scratch.0.execute("INSERT OR IGNORE INTO edges VALUES(?1,?2)",params![c.id.as_slice(),edge.as_slice()]).map_err(|_|"diagnostic scratch".to_owned())?;}
                            if CommitId::derive(c.root,c.parent,c.base_layer,c.second_parent,&c.meta)!=c.id{return Err("Commit v3 identity mismatch".to_owned());}
                        }
                    }Ok(())
                })();
                if let Err(message)=result{*failures+=1;emit(observer,"store.history.record",Outcome::Fail,format!("{table} {}: {message}",hex(&after)));}
            }
        }
    }
    scratch.0.execute_batch("INSERT OR IGNORE INTO edges SELECT id,parent FROM nodes WHERE parent IS NOT NULL; INSERT OR IGNORE INTO edges SELECT id,base FROM nodes WHERE base IS NOT NULL; INSERT OR IGNORE INTO edges SELECT id,second FROM nodes WHERE second IS NOT NULL; INSERT OR IGNORE INTO edges SELECT id,source FROM nodes WHERE source IS NOT NULL; INSERT OR IGNORE INTO contexts SELECT n.root,s.scope,s.profile FROM nodes n JOIN stacks s ON s.id=n.stack;").map_err(sql)?;
    Ok(())
}

pub(super) fn qualify(
    view: &dyn View,
    mut scratch: Scratch,
    pipeline: &mut super::super::pipeline::Pipeline<'_>,
    reader: &Reader<'_>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    scratch.observe(options, |scratch| {
        qualify_roots(scratch, pipeline, reader, options, observer)?;
        qualify_publications(scratch, pipeline, reader, options, observer)?;
        if pipeline.is_remote() {
            if let Err(error) = view.query("SELECT 1", Vec::new()) {
                emit(
                    observer,
                    "store.namespace",
                    Outcome::Unknown,
                    format!("snapshot connection lost during namespace qualification: {error:?}"),
                );
                return Err(error);
            }
        }
        Ok(())
    })
}

fn qualify_publications(
    scratch: &Scratch,
    pipeline: &mut super::super::pipeline::Pipeline<'_>,
    reader: &Reader<'_>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let check_pub = |r: &Reader<'_>,
                     source: &[u8],
                     published: &[u8]|
     -> Result<Result<(), String>, BackendError> {
        let src =
            FilesystemRootId(ObjectId::from_bytes(source).map_err(|_| BackendError::Integrity)?);
        let dst =
            FilesystemRootId(ObjectId::from_bytes(published).map_err(|_| BackendError::Integrity)?);
        Ok(
            layerfs_content::merge::verify_publication_times(r, src, dst)
                .map_err(|e| e.to_string()),
        )
    };
    let mut emit_pub = |id: &[u8], res: Result<(), String>| {
        if let Err(error) = res {
            emit(
                observer,
                "store.history.provenance",
                Outcome::Fail,
                format!("{}: {error}", hex(id)),
            );
        }
    };
    type PubResult = (Vec<u8>, Result<(), String>);
    let mut pending: std::collections::VecDeque<super::super::pipeline::Ticket<Vec<PubResult>>> =
        std::collections::VecDeque::new();
    let mut after_id = Vec::<u8>::new();
    let mut stmt = scratch
        .0
        .prepare(
            "SELECT n.id, c.root, n.root FROM nodes n JOIN nodes c ON c.id=n.source
             WHERE n.id>?1 AND n.kind=2 AND c.kind=1 AND c.stack=n.stack AND c.root!=n.root
             ORDER BY n.id LIMIT 64",
        )
        .map_err(sql)?;
    loop {
        options.check()?;
        let page: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = stmt
            .query_map([after_id.as_slice()], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        let Some(last) = page.last() else {
            break;
        };
        after_id = last.0.clone();
        let is_last = page.len() < 64;
        if pipeline.is_remote() {
            for chunk in page.chunks(4) {
                options.check()?;
                let window = super::super::pipeline::Window::default();
                pipeline.poll_ready(&mut pending);
                while !pending.is_empty()
                    && (pending.len() >= super::super::pipeline::MAX_PENDING
                        || !pipeline.can_fit(&window))
                {
                    let ticket = pending.pop_front().ok_or(BackendError::Integrity)?;
                    for (id, res) in pipeline.receive(ticket)? {
                        emit_pub(&id, res);
                    }
                }
                let chunk = chunk.to_vec();
                pending.push_back(pipeline.submit(window, move |state, _, options| {
                    let mut out = Vec::with_capacity(chunk.len());
                    for (id, source, published) in chunk {
                        options.check()?;
                        let res = check_pub(state.reader, &source, &published)?;
                        options.check()?;
                        out.push((id, res));
                    }
                    Ok(out)
                })?);
            }
        } else {
            for (id, source, published) in page {
                options.check()?;
                let res = check_pub(reader, &source, &published)?;
                options.check()?;
                emit_pub(&id, res);
            }
        }
        if is_last {
            break;
        }
    }
    for ticket in pending {
        for (id, res) in pipeline.receive(ticket)? {
            emit_pub(&id, res);
        }
    }
    Ok(())
}

fn qualify_roots(
    scratch: &mut Scratch,
    pipeline: &mut super::super::pipeline::Pipeline<'_>,
    reader: &Reader<'_>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let (mut after_root, mut after_scope, mut after_profile) =
        (Vec::<u8>::new(), Vec::<u8>::new(), Vec::<u8>::new());
    let (mut checked, mut failed, mut incomplete) = (0u64, 0u64, false);
    let mut pending = std::collections::VecDeque::new();
    let mut retire_root = |(root, scope, profile, result): (Vec<u8>, Vec<u8>, Vec<u8>, _)| {
        checked += 1;
        Observation::update(observer, super::super::Update::Trees(checked), None);
        record_namespace_result(
            result,
            &root,
            &scope,
            &profile,
            &mut failed,
            &mut incomplete,
            observer,
        );
    };
    loop {
        options.check()?;
        let contexts = {
            let mut stmt = scratch
                .0
                .prepare_cached(
                    "SELECT root,scope,profile FROM contexts WHERE (root,scope,profile)>(?1,?2,?3) ORDER BY root,scope,profile LIMIT 32",
                )
                .map_err(sql)?;
            let rows = stmt
                .query_map(
                    params![
                        after_root.as_slice(),
                        after_scope.as_slice(),
                        after_profile.as_slice()
                    ],
                    |r| {
                        Ok((
                            r.get::<_, Vec<u8>>(0)?,
                            r.get::<_, Vec<u8>>(1)?,
                            r.get::<_, Vec<u8>>(2)?,
                        ))
                    },
                )
                .map_err(sql)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sql)?
        };
        if contexts.is_empty() {
            break;
        }
        if let Some((r, s, p)) = contexts.last() {
            after_root = r.clone();
            after_scope = s.clone();
            after_profile = p.clone();
        }
        if pipeline.is_remote() {
            for batch in contexts.chunks(4) {
                options.check()?;
                let window = super::super::pipeline::Window::default();
                pipeline.poll_ready(&mut pending);
                while !pending.is_empty()
                    && (pending.len() >= super::super::pipeline::MAX_PENDING
                        || !pipeline.can_fit(&window))
                {
                    let ticket = pending.pop_front().ok_or(BackendError::Integrity)?;
                    for item in pipeline.receive(ticket)? {
                        retire_root(item);
                    }
                }
                let batch = batch.to_vec();
                pending.push_back(pipeline.submit(window, move |state, _, options| {
                    let mut out = Vec::with_capacity(batch.len());
                    let reader = state.reader;
                    let scratch = state.scratch()?;
                    for (root, scope, profile) in batch {
                        options.check()?;
                        let result = qualify_one(reader, scratch, &root, &scope, &profile)?;
                        options.check()?;
                        out.push((root, scope, profile, result));
                    }
                    Ok(out)
                })?);
            }
        } else {
            for (root, scope, profile) in contexts {
                options.check()?;
                let result = qualify_one(reader, scratch, &root, &scope, &profile)?;
                options.check()?;
                retire_root((root, scope, profile, result));
            }
        }
    }
    for ticket in pending {
        for item in pipeline.receive(ticket)? {
            retire_root(item);
        }
    }
    emit(
        observer,
        "store.namespace.summary",
        if failed > 0 {
            Outcome::Fail
        } else if incomplete {
            Outcome::Unknown
        } else {
            Outcome::Pass
        },
        format!("{checked} historical root/scope/profile contexts qualified; {failed} failed"),
    );
    Ok(())
}
fn qualify_one(
    reader: &Reader<'_>,
    scratch: &mut Scratch,
    root: &[u8],
    scope: &[u8],
    profile: &[u8],
) -> Result<
    layerfs_content::ContentResult<layerfs_content::filesystem::topology::QualifiedRoot>,
    BackendError,
> {
    scratch.clear().map_err(|_| BackendError::Capacity)?;
    Ok((|| {
        let context = RootContext {
            root: FilesystemRootId(ObjectId::from_bytes(root)?),
            scope: InodeScope::from_object(ObjectId::from_bytes(scope)?),
            profile: ObjectId::from_bytes(profile)?,
            root_serial: None,
        };
        qualify_root(reader, scratch, &context, &mut QualificationWork::default())
    })())
}
fn record_namespace_result(
    result: layerfs_content::ContentResult<layerfs_content::filesystem::topology::QualifiedRoot>,
    root: &[u8],
    scope: &[u8],
    profile: &[u8],
    failed: &mut u64,
    incomplete: &mut bool,
    observer: &mut dyn FnMut(Observation),
) {
    if let Err(error) = result {
        let outcome = super::super::observation::storage_outcome(
            &layerfs_storage::StorageError::Content(error.clone()),
        );
        if outcome == Outcome::Fail {
            *failed += 1;
        } else {
            *incomplete = true;
        }
        observer(
            Observation::new(
                "store.namespace",
                outcome,
                format!(
                    "root {} scope {} profile {}: {error}",
                    hex(root),
                    hex(scope),
                    hex(profile)
                ),
            )
            .for_object(root, None),
        );
    }
}

fn sql(_: rusqlite::Error) -> BackendError {
    BackendError::Capacity
}
use layerfs_content::object::hex::hex;
