//! #862 item 4 as layerfs-project#471 states it: a publication reads `gc_intent`
//! in one place only — its own label, by primary key, inside a statement it
//! already sent — and takes no lock on the table and writes no row of it.
//!
//! * The static scan names the six templates allowed to read a label and
//!   checks each against the statement it extends.
//! * SQLite: `EXPLAIN QUERY PLAN` of the bound templates searches the
//!   primary key; a held Commit leaves `gc_intent` as it found it, with
//!   triggers that fail any write to it; a label that is gone, uncertain or
//!   retained `done` refuses; an unheld publication still never needs the
//!   table, and a held one cannot succeed without it. A label the writer's
//!   own trigger revokes after the read is caught by the epoch re-check, and
//!   the rollback takes the revocation with it.
//! * PostgreSQL 17: the plans of the real prepared templates (custom and
//!   generic) seek the primary key, a held publication adds no sequential
//!   scan and no tuple write, and it finishes under the table locks an
//!   operator or another statement may hold. `ACCESS EXCLUSIVE` blocks it.
//!
//! The PostgreSQL halves need `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::support;
use layerfs_content::ObjectRole;
use layerfs_history::records::{
    AddLayerOutcome, CommitOutcome, ForkRequest, ForkSource, GcIntent, GcIntentKind, GcScopeKind,
    StackInitialization,
};
use layerfs_history::{BranchId, HistoryCatalog, HistoryError, HistoryResult, LayerStackId};
use layerfs_persistence::internals;
use layerfs_persistence::{
    PersistenceConfig, PostgresHandles, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::location::{ObjectLocation, PackDomain};
use layerfs_storage::pack::{assemble, build_group, layout::PackLane};
use layerfs_storage::port::{PackPersistence, Publication, PublishedPack, Reserve};
use layerfs_storage::StoragePolicy;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::pg::{catalog, commit, commit_request, layer_request, project, url, Schema};
use support::Temp;
use support::{branch_id, name, root, stack as stack_id};

const CURSOR: [u8; 32] = [86; 32];

/// The templates that read a label: where, the kind of label and its scope.
const HELD: [(&str, &str, &str); 6] = [
    (
        "sql/sqlite/history/commit/snapshot_epoch_held.sql",
        "mount",
        "branch",
    ),
    ("sql/sqlite/gc/epoch/read_held.sql", "merge", "project"),
    ("sql/sqlite/history/stack/init_held.sql", "init", "project"),
    (
        "sql/sqlite/history/branch/by_id_held.sql",
        "removal",
        "branch",
    ),
    (
        "sql/sqlite/history/stack/by_id_held.sql",
        "removal",
        "project",
    ),
    ("sql/postgresql/fused/head_held.sql", "mount", "branch"),
];

/// The try-locks a PostgreSQL sweep takes: they name the lane keys and no
/// table of labels.
const LANE_KEYS: [&str; 2] = [
    "sql/postgresql/gc/lock_xact_key_shared.sql",
    "sql/postgresql/gc/lock_xact_key_exclusive.sql",
];

fn shipped(path: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap()
}

/// A template without its comment lines, every run of whitespace one space.
fn statement(path: &str) -> String {
    shipped(path)
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("( ", "(")
        .replace(" ;", ";")
}

fn collect_sql(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    assert!(dir.exists(), "expected SQL root {dir:?} to exist");
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(name, "gc" | "mount" | "schema") {
                continue;
            }
            collect_sql(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("sql") {
            out.push(path);
        }
    }
}

use layerfs_content::object::hex::hex;

fn label_read(kind: &str, scope: &str, op: &str, resource: &str, table: &str) -> String {
    format!(
        "SELECT 1 FROM {table}gc_intent g WHERE g.op_id = {op} AND g.state = 'live' AND NOT \
         g.uncertain AND g.kind = '{kind}' AND g.scope_kind = '{scope}' AND g.scope_id = {resource}"
    )
}

/// `text` without the label read that follows what it keeps.
fn without_label(text: &str) -> String {
    let start = text.find("CASE WHEN EXISTS (").unwrap();
    let tail = "ELSE CAST(0 AS BIGINT) END";
    let end = start + text[start..].find(tail).unwrap() + tail.len();
    let kept = text[..start].trim_end().trim_end_matches(',');
    format!(
        "{kept} {}",
        text[end..].trim_start().trim_start_matches(',')
    )
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ")
    .replace("( ", "(")
    .replace(" ;", ";")
}

#[test]
fn publication_sql_reads_a_label_only_in_the_six_held_templates() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_sql(&manifest.join("sql/postgresql"), &mut files);
    collect_sql(&manifest.join("sql/sqlite"), &mut files);
    assert!(
        files.len() >= 20,
        "expected exhaustive non-GC SQL scan, found {}",
        files.len()
    );
    let held: Vec<&str> = HELD.iter().map(|(path, _, _)| *path).collect();
    let offenders: Vec<String> = files
        .iter()
        .filter(|file| {
            let path = file.strip_prefix(manifest).unwrap();
            !held.iter().any(|held| Path::new(held) == path)
                && std::fs::read_to_string(file)
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains("gc_intent")
        })
        .map(|file| file.strip_prefix(manifest).unwrap().display().to_string())
        .collect();
    assert!(
        offenders.is_empty(),
        "only a held template may read a label: {offenders:?}"
    );
    for path in LANE_KEYS {
        let text = shipped(path).to_ascii_lowercase();
        assert!(
            !text.contains("gc_intent"),
            "{path} names no table of labels"
        );
        assert!(
            text.contains("pg_try_advisory_xact_lock"),
            "{path} tries a lane key"
        );
    }

    let forbidden = [
        "insert",
        "update",
        "delete",
        "merge into",
        "truncate",
        " lock ",
        "for update",
        "for share",
        "for no key",
        "for key share",
    ];
    for (path, kind, scope) in HELD {
        let text = statement(path);
        let (op, resource, table) = if path.starts_with("sql/postgresql") {
            ("$7::bytea", "$1::bytea", "{s}.")
        } else {
            ("$1", "$2", "")
        };
        assert_eq!(
            text.matches("gc_intent").count(),
            1,
            "{path} reads one label"
        );
        assert!(
            text.contains(&label_read(kind, scope, op, resource, table)),
            "{path} reads its label by operation id, live and of its own kind and scope:\n{text}"
        );
        let lower = text.to_ascii_lowercase();
        for word in forbidden {
            assert!(
                !lower.contains(word),
                "{path} neither writes nor locks a label ({word}):\n{text}"
            );
        }
        assert!(text.matches(';').count() <= 1, "{path} is one statement");
    }

    // Each template is the statement it extends and one label read.
    let plain = |path: &str| statement(path);
    let unnumbered = |text: &str| text.replace("$2", "$1");
    let (held, base) = (
        statement(HELD[0].0),
        plain("sql/sqlite/history/commit/snapshot_epoch.sql"),
    );
    assert_eq!(
        unnumbered(&without_label(&held)),
        base,
        "the held snapshot reads every column of the plain one"
    );
    let (held, base) = (statement(HELD[1].0), plain("sql/sqlite/gc/epoch/read.sql"));
    assert_eq!(
        unnumbered(&without_label(&held)),
        base,
        "the held epoch read adds only the label"
    );
    for (held_path, plain_path) in [
        (HELD[3].0, "sql/sqlite/history/branch/by_id.sql"),
        (HELD[4].0, "sql/sqlite/history/stack/by_id.sql"),
    ] {
        let held = statement(held_path);
        let rest = without_label(&format!("SELECT {}", &held[6..]));
        assert_eq!(
            unnumbered(&rest),
            plain(plain_path),
            "{held_path} is {plain_path} behind its label"
        );
    }
    // The Init read is one row whether or not the project exists: the plain
    // read's columns after a label that comes first, or the same columns
    // empty.
    let init = statement(HELD[2].0);
    let visible = plain("sql/sqlite/history/stack/by_id.sql");
    let (columns, predicate) = visible
        .strip_prefix("SELECT ")
        .and_then(|rest| rest.split_once(" FROM layer_stack WHERE "))
        .expect("the plain stack read selects its columns from layer_stack");
    let scoped = predicate.trim_end_matches(';').replace("$1", "$2");
    assert!(
        init.ends_with(&format!(
            ", {columns} FROM (SELECT 1) LEFT JOIN layer_stack ON {scoped};"
        )),
        "the Init read is one row with the plain read's columns and its visible predicate:\n{init}"
    );
    let head = statement("sql/postgresql/fused/head.sql");
    let held_head = statement(HELD[5].0);
    let refusal = "WHEN NOT x.held THEN ('holder' || x.n::text)::int4::text ";
    let read = format!(
        "EXISTS ({}) AS held, ",
        label_read("mount", "branch", "$7::bytea", "$1::bytea", "{s}.")
    );
    assert!(
        held_head.contains(refusal) && held_head.contains(&read),
        "the fused head carries the label read and its refusal:\n{held_head}"
    );
    assert_eq!(
        held_head.replace(refusal, "").replace(&read, ""),
        head,
        "the held head is the plain head, its refusal before set_config"
    );
}

pub(super) fn dummy_publication(pack_id: i64, object_tag: u8) -> Publication {
    let payload = vec![object_tag; 32];
    let mut record = vec![0u8];
    record.extend_from_slice(&payload);
    let assembled = assemble(
        PackLane::Chunk,
        &[build_group(PackLane::Chunk, &[record], None).unwrap()],
    )
    .unwrap();
    Publication {
        bases: Vec::new(),
        depths: Vec::new(),
        packs: vec![PublishedPack::seal(
            pack_id,
            PackDomain::Payload,
            Arc::new(assembled),
        )],
        objects: vec![ObjectLocation {
            object_id: root(object_tag),
            role: ObjectRole::Chunk,
            canonical_length: payload.len(),
            pack_id,
            group_number: 0,
            record_number: 0,
            base: None,
        }],
        inode_values: Vec::new(),
        signatures: Vec::new(),
        release_ordinals: None,
    }
}

/// A mount label on `branch`, as a Workspace's bind registers one.
fn mount(branch: BranchId, stack: LayerStackId, tag: u8) -> GcIntent {
    GcIntent::shared(
        [tag; 16],
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack.as_slice())
    .named(Some("project-1"), Some("work"))
}

fn gone(error: &HistoryError) -> bool {
    *error == internals::holder_gone()
}

/// A fused Commit's own refusal, as the caller meets it.
fn fused(
    outcome: Result<CommitOutcome, layerfs_persistence::Fused>,
) -> HistoryResult<CommitOutcome> {
    outcome.map_err(|error| match error {
        layerfs_persistence::Fused::History(error) => error,
        _ => HistoryError::Integrity("fused Commit"),
    })
}

/// A connection of the test's own to the SQLite Store, open for `read` only:
/// the Store's writer refuses while another connection of this process holds
/// the file.
fn peek<T>(path: &std::path::Path, read: impl FnOnce(&rusqlite::Connection) -> T) -> T {
    let aux = rusqlite::Connection::open(path).unwrap();
    let found = read(&aux);
    aux.close().unwrap();
    found
}

/// SQLite: the label reads seek the primary key; a held Commit writes
/// nothing to `gc_intent` (triggers fail any write), refuses a label that is
/// gone, uncertain or retained, and cannot succeed with the table absent,
/// while the unheld publication still runs without it.
#[test]
fn sqlite_held_publication_seeks_the_label_key_writes_nothing_and_refuses() {
    let temp = Temp::new("sqlite-held-pub");
    let path = temp.join("store.sqlite");
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &catalog(b"sqlite-pub-contract", CURSOR, 3),
    )
    .unwrap();
    let history = &handles.history;
    let (stack, branch, _) = project(history, 1);
    let reserve = || {
        handles
            .storage
            .reserve(Reserve {
                packs: 1,
                ordinals: 1,
            })
            .unwrap_or_else(|error| panic!("reserve: {error:?}"))
            .first_pack_id
    };
    let templates = [
        include_str!("../../sql/sqlite/history/commit/snapshot_epoch_held.sql"),
        include_str!("../../sql/sqlite/gc/epoch/read_held.sql"),
        include_str!("../../sql/sqlite/history/stack/init_held.sql"),
        include_str!("../../sql/sqlite/history/branch/by_id_held.sql"),
        include_str!("../../sql/sqlite/history/stack/by_id_held.sql"),
    ];
    peek(&path, |aux| {
        for sql in templates {
            let sql = sql
                .replace("$1", "X'0102030405060708090A0B0C0D0E0F10'")
                .replace("$2", "X'110102030405060708090A0B0C0D0E0F10'");
            let plan: Vec<String> = aux
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let plan = plan.join(" | ");
            assert!(
                plan.contains("SEARCH g USING INDEX sqlite_autoindex_gc_intent_1 (op_id=?)"),
                "the label read searches the primary key: {plan}"
            );
            assert!(!plan.contains("SCAN g"), "no scan of the labels: {plan}");
        }
    });
    let rows = || -> Vec<String> {
        peek(&path, |aux| {
            aux.prepare("SELECT state FROM gc_intent ORDER BY op_id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        })
    };

    // The held Commits meet every state a label can be in.
    for tag in [0x11u8, 0x12, 0x13, 0x14] {
        let label = mount(branch, stack, tag);
        history.gc_register(&label).unwrap();
        let retired = tag != 0x11;
        match tag {
            0x12 => history.gc_release(&label.op_id).unwrap(),
            0x13 => assert!(history.gc_mark_uncertain(&label.op_id).unwrap()),
            0x14 => assert!(history
                .gc_release_done(&label.op_id, "operator test")
                .unwrap()),
            _ => (),
        }
        let before = history.branch_snapshot(branch).unwrap().unwrap();
        let before_rows = rows();
        let publication = dummy_publication(reserve(), tag + 0x30);
        let candidate = |tag: u8| commit_request(history, branch, root(tag));
        let fused = fused(history.committer().commit_with_holder(
            Some(&publication),
            stack,
            &candidate(tag + 0x30),
            &[],
            Some(label.op_id),
        ));
        let separate = history.commit_branch_held(&candidate(tag + 0x40), label.op_id);
        let after = history.branch_snapshot(branch).unwrap().unwrap();
        if retired {
            assert!(
                matches!(&fused, Err(error) if gone(error)),
                "label {tag:x} refuses a fused Commit: {fused:?}"
            );
            assert!(
                matches!(&separate, Err(error) if gone(error)),
                "label {tag:x} refuses a separate Commit: {separate:?}"
            );
            assert_eq!(before, after, "nothing was published");
        } else {
            assert!(
                matches!(fused, Ok(CommitOutcome::Committed { .. })),
                "{fused:?}"
            );
            assert!(
                matches!(separate, Ok(CommitOutcome::Committed { .. })),
                "{separate:?}"
            );
            assert_ne!(before, after);
        }
        assert_eq!(before_rows, rows(), "a Commit writes no label");
    }
    assert_eq!(rows(), ["live", "uncertain", "done"]);

    // From here any write to the labels fails: a held Commit still passes.
    peek(&path, |aux| {
        aux.execute_batch(
            "CREATE TRIGGER no_insert BEFORE INSERT ON gc_intent BEGIN SELECT RAISE(ABORT, 'label written'); END;
             CREATE TRIGGER no_update BEFORE UPDATE ON gc_intent BEGIN SELECT RAISE(ABORT, 'label written'); END;
             CREATE TRIGGER no_delete BEFORE DELETE ON gc_intent BEGIN SELECT RAISE(ABORT, 'label written'); END;",
        )
        .unwrap();
        // Each trap is probed once, on a row that is there.
        for sql in [
            format!(
                "INSERT INTO gc_intent (op_id, kind, scope_kind, scope_id, state, uncertain, updated_ms) \
                 VALUES (X'{}', 'mount', 'branch', X'{}', 'live', 0, 0)",
                hex(&[0x15u8; 16]),
                hex(&[0x15u8; 17])
            )
            .as_str(),
            "UPDATE gc_intent SET evidence = 'x' WHERE op_id = X'11111111111111111111111111111111'",
            "DELETE FROM gc_intent WHERE op_id = X'11111111111111111111111111111111'",
        ] {
            let refused = aux.execute(sql, []).unwrap_err();
            assert!(refused.to_string().contains("label written"), "{refused}");
        }
    });
    history
        .gc_register(&mount(branch, stack, 0x15))
        .unwrap_err();
    let before_rows = rows();
    let publication = dummy_publication(reserve(), 0x51);
    for outcome in [
        history.commit_branch_held(&commit_request(history, branch, root(0x61)), [0x11; 16]),
        fused(history.committer().commit_with_holder(
            Some(&publication),
            stack,
            &commit_request(history, branch, root(0x51)),
            &[],
            Some([0x11; 16]),
        )),
    ] {
        assert!(
            matches!(outcome, Ok(CommitOutcome::Committed { .. })),
            "{outcome:?}"
        );
    }
    assert_eq!(before_rows, rows(), "a held Commit writes no label");

    // Without the table the unheld publication runs as before, a held one
    // cannot succeed, and no label can be registered.
    peek(&path, |aux| {
        aux.execute_batch(
            "DROP TRIGGER no_insert; DROP TRIGGER no_update; DROP TRIGGER no_delete;
             ALTER TABLE gc_intent RENAME TO gc_intent_hidden;",
        )
        .unwrap();
    });
    for outcome in [
        history.commit_branch(&commit_request(history, branch, root(0x71))),
        fused(history.committer().commit(
            Some(&dummy_publication(reserve(), 0x72)),
            stack,
            &commit_request(history, branch, root(0x72)),
            &[],
        )),
    ] {
        assert!(
            matches!(outcome, Ok(CommitOutcome::Committed { .. })),
            "{outcome:?}"
        );
    }
    let head = |aux: &rusqlite::Connection| -> Option<Vec<u8>> {
        aux.query_row(
            "SELECT head_commit_id FROM branch WHERE branch_id = ?1",
            [branch.as_slice().to_vec()],
            |row| row.get(0),
        )
        .unwrap()
    };
    let before = peek(&path, head);
    let pack = reserve();
    // Both requests are read first: a held Commit on the hidden table
    // leaves this handle unsure, as a statement the Store cannot run does.
    let (separate, fused_request) = (
        commit_request(history, branch, root(0x73)),
        commit_request(history, branch, root(0x74)),
    );
    for outcome in [
        history.commit_branch_held(&separate, [0x11; 16]),
        fused(history.committer().commit_with_holder(
            Some(&dummy_publication(pack, 0x74)),
            stack,
            &fused_request,
            &[],
            Some([0x11; 16]),
        )),
    ] {
        assert!(
            outcome.is_err(),
            "a held Commit cannot succeed without the labels"
        );
    }
    assert_eq!(
        before,
        peek(&path, head),
        "the refused Commits published nothing"
    );
    history
        .gc_register(&mount(branch, stack, 0x77))
        .unwrap_err();
}

/// SQLite: one `BEGIN IMMEDIATE` transaction is the writer, so nothing
/// outside it can revoke a label between its read and the `COMMIT`. What can
/// is the writer's own doing: a trigger on the Commit's row deletes the label
/// and advances the epoch there, before the final epoch re-check. The re-check
/// refuses the publication, and the rollback takes the revocation with it.
#[test]
fn sqlite_a_label_revoked_inside_the_publication_refuses_it_and_its_own_change() {
    let temp = Temp::new("sqlite-held-inside");
    let path = temp.join("store.sqlite");
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &catalog(b"sqlite-pub-contract-inside", CURSOR, 3),
    )
    .unwrap();
    let history = &handles.history;
    let (stack, branch, _) = project(history, 1);
    let label = mount(branch, stack, 0x21);
    history.gc_register(&label).unwrap();
    let before = history.branch_snapshot(branch).unwrap().unwrap();
    let state = || {
        peek(&path, |aux| {
            let labels: i64 = aux
                .query_row(
                    "SELECT count(*) FROM gc_intent WHERE state = 'live'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let epoch: i64 = aux
                .query_row(
                    "SELECT epoch FROM project_epoch WHERE layer_stack_id = ?1",
                    [stack.as_slice().to_vec()],
                    |row| row.get(0),
                )
                .unwrap();
            (labels, epoch)
        })
    };
    let before_state = state();
    assert_eq!(before_state, (1, 0));
    peek(&path, |aux| {
        aux.execute_batch(&format!(
            "CREATE TRIGGER revoke AFTER INSERT ON \"commit\" BEGIN \
                 DELETE FROM gc_intent WHERE op_id = X'{}'; \
                 UPDATE project_epoch SET epoch = epoch + 1 WHERE layer_stack_id = X'{}'; \
             END;",
            hex(&label.op_id),
            hex(stack.as_slice()),
        ))
        .unwrap();
    });
    let publication = |tag: u8| {
        dummy_publication(
            handles
                .storage
                .reserve(Reserve {
                    packs: 1,
                    ordinals: 1,
                })
                .unwrap_or_else(|error| panic!("reserve: {error:?}"))
                .first_pack_id,
            tag,
        )
    };
    let refused = |outcome: Result<CommitOutcome, HistoryError>| {
        assert!(
            matches!(&outcome, Err(error) if *error == HistoryError::Conflict("project epoch")),
            "the epoch re-check refuses: {outcome:?}"
        );
        assert_eq!(before, history.branch_snapshot(branch).unwrap().unwrap());
        assert_eq!(
            state(),
            before_state,
            "the rollback took the revocation with it"
        );
    };
    refused(history.commit_branch_held(&commit_request(history, branch, root(0x81)), label.op_id));
    refused(fused(history.committer().commit_with_holder(
        Some(&publication(0x31)),
        stack,
        &commit_request(history, branch, root(0x31)),
        &[],
        Some(label.op_id),
    )));
    peek(&path, |aux| {
        aux.execute_batch("DROP TRIGGER revoke").unwrap()
    });
    assert!(matches!(
        fused(history.committer().commit_with_holder(
            Some(&publication(0x32)),
            stack,
            &commit_request(history, branch, root(0x32)),
            &[],
            Some(label.op_id),
        )),
        Ok(CommitOutcome::Committed { .. })
    ));
}

/// The held writers of PostgreSQL, each with the label its call registers.
#[derive(Clone, Copy, Debug)]
enum Writer {
    Commit,
    Fused,
    Publish,
    Init,
    Remove,
}

const WRITERS: [Writer; 5] = [
    Writer::Commit,
    Writer::Fused,
    Writer::Publish,
    Writer::Init,
    Writer::Remove,
];

impl Writer {
    /// The label case `n` registers before its publication. `n` names a
    /// root, a project or a Branch no other case takes (at least 0x10).
    fn label(
        self,
        history: &dyn HistoryCatalog,
        stack: LayerStackId,
        branch: BranchId,
        n: u8,
    ) -> HistoryResult<GcIntent> {
        let op = [n; 16];
        let named = |kind, scope, id: &[u8]| {
            GcIntent::shared(op, kind, scope, id).named(Some("project-1"), Some("work"))
        };
        Ok(match self {
            Self::Commit | Self::Fused => mount(branch, stack, n),
            Self::Publish => named(GcIntentKind::Merge, GcScopeKind::Project, stack.as_slice()),
            Self::Init => GcIntent::shared(
                op,
                GcIntentKind::Init,
                GcScopeKind::Project,
                stack_id(n).as_slice(),
            )
            .with_phase(Some("init")),
            Self::Remove => {
                let genesis = history
                    .layer_stack(stack)?
                    .ok_or(HistoryError::Integrity("LayerStack"))?
                    .head_layer;
                history
                    .fork(&ForkRequest {
                        stack,
                        branch: branch_id(n),
                        name: name(&format!("gone-{n}")),
                        source: ForkSource::Layer(genesis),
                    })
                    .map(drop)?;
                named(
                    GcIntentKind::Removal,
                    GcScopeKind::Branch,
                    branch_id(n).as_slice(),
                )
            }
        })
    }

    /// The held publication `n`: its label was registered before.
    fn write(
        self,
        handles: &PostgresHandles,
        stack: LayerStackId,
        branch: BranchId,
        label: &GcIntent,
        n: u8,
    ) -> HistoryResult<()> {
        let history = &handles.history;
        let scope = || {
            LayerStackId::from_slice(&label.scope_id).map_err(|_| HistoryError::Integrity("scope"))
        };
        match self {
            Self::Commit => history
                .commit_branch_held(&commit_request(history, branch, root(n)), label.op_id)
                .map(drop),
            Self::Fused => {
                let pack = handles
                    .storage
                    .reserve(Reserve {
                        packs: 1,
                        ordinals: 1,
                    })
                    .map_err(|_| HistoryError::Integrity("reserve"))?
                    .first_pack_id;
                let publication = dummy_publication(pack, n);
                let request = commit_request(history, branch, root(n));
                history
                    .committer()
                    .commit_with_holder(Some(&publication), stack, &request, &[], Some(label.op_id))
                    .map(drop)
                    .map_err(|error| match error {
                        layerfs_persistence::Fused::History(error) => error,
                        _ => HistoryError::Integrity("fused Commit"),
                    })
            }
            Self::Publish => history
                .add_layer_held(&layer_request(history, stack, branch), root(n), label.op_id)
                .and_then(|outcome| match outcome {
                    AddLayerOutcome::Added { .. } => Ok(()),
                    _ => Err(HistoryError::Integrity("published Layer")),
                }),
            Self::Init => history
                .initialize_layerstack_held(
                    &StackInitialization {
                        logical: 10,
                        stack: scope()?,
                        name: name(&format!("project-{n}")),
                        scope: root(200),
                        profile: root(201),
                        genesis_root: root(1),
                    },
                    label.op_id,
                )
                .map(drop),
            Self::Remove => {
                let gone = layerfs_history::BranchId::from_slice(&label.scope_id)
                    .map_err(|_| HistoryError::Integrity("Branch"))?;
                history.gc_remove_branch_held(gone, 1_000, label)
            }
        }
    }
}

/// Runs `call` on its own thread. It answered within [`ANSWER`], or it is
/// still blocked: then `while_blocked` runs before the thread is joined.
fn answered<T: Send>(call: impl FnOnce() -> T + Send, while_blocked: impl FnOnce()) -> (bool, T) {
    const ANSWER: Duration = Duration::from_millis(600);
    std::thread::scope(|scope| {
        let started = Instant::now();
        let worker = scope.spawn(call);
        while !worker.is_finished() && started.elapsed() < ANSWER {
            std::thread::sleep(Duration::from_millis(20));
        }
        let answered = worker.is_finished();
        if !answered {
            while_blocked();
        }
        (answered, worker.join().unwrap())
    })
}

/// PostgreSQL 17: every held writer finishes while another session holds an
/// ordinary lock on `gc_intent` — with an uncommitted write, or the writer's
/// own row `FOR UPDATE` — and is blocked only by `ACCESS EXCLUSIVE`.
#[test]
fn postgresql_held_publication_waits_for_no_ordinary_lock_on_the_labels() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "held_locks");
    let mut selection = schema.selection();
    // A writer that waits for the table meets the timeout long after it
    // answered every ordinary lock.
    selection.lock_timeout_ms = 5_000;
    let handles = PostgresHandles::create(
        &selection,
        StoragePolicy::frozen_default(),
        &catalog(b"pg-pub-contract-locks", CURSOR, 3),
    )
    .unwrap();
    let history = &handles.history;
    let (stack, branch, _) = project(history, 1);
    commit(history, branch, 0x11);

    // Each lock: how the locker takes it, how a third session meets it
    // (`55P03` under a short timeout), and how it shows in `pg_locks`.
    let insert = format!(
        "INSERT INTO gc_intent (op_id, kind, scope_kind, scope_id, state, uncertain, updated_ms) \
         VALUES ('\\x{}', 'mount', 'branch', '\\x{}', 'live', false, 0)",
        hex(&[0xF1u8; 16]),
        hex(branch.as_slice())
    );
    let locks: [(&str, String, &str, &str, bool); 4] = [
        (
            "ROW EXCLUSIVE with an uncommitted insert",
            insert,
            "LOCK TABLE gc_intent IN ACCESS EXCLUSIVE MODE",
            "RowExclusiveLock",
            false,
        ),
        (
            "the writer's own row FOR UPDATE",
            "SELECT 1 FROM gc_intent WHERE op_id = $1 FOR UPDATE".to_owned(),
            "UPDATE gc_intent SET updated_ms = 1 WHERE op_id = $1",
            "RowShareLock",
            true,
        ),
        (
            "SHARE UPDATE EXCLUSIVE",
            "LOCK TABLE gc_intent IN SHARE UPDATE EXCLUSIVE MODE".to_owned(),
            "LOCK TABLE gc_intent IN SHARE UPDATE EXCLUSIVE MODE",
            "ShareUpdateExclusiveLock",
            false,
        ),
        (
            "ACCESS EXCLUSIVE",
            "LOCK TABLE gc_intent IN ACCESS EXCLUSIVE MODE".to_owned(),
            "SELECT 1 FROM gc_intent LIMIT 1",
            "AccessExclusiveLock",
            false,
        ),
    ];
    let mut n = 0x10u8;
    for (name, taken, control, mode, own_row) in locks {
        for writer in WRITERS {
            let label = writer.label(history, stack, branch, n).unwrap();
            history.gc_register(&label).unwrap();
            let holder = label.op_id.to_vec();
            let mut locker = schema.admin();
            let locker_pid: i32 = locker
                .query_one("SELECT pg_backend_pid()", &[])
                .unwrap()
                .get(0);
            locker.batch_execute("BEGIN").unwrap();
            if own_row {
                locker.query_one(&taken, &[&holder]).unwrap();
            } else {
                locker.batch_execute(&taken).unwrap();
            }
            let held: String = locker
                .query_one(
                    "SELECT mode FROM pg_locks WHERE pid = pg_backend_pid() \
                     AND relation = 'gc_intent'::regclass AND mode = $1",
                    &[&mode],
                )
                .map(|row| row.get(0))
                .unwrap_or_default();
            assert!(held == mode, "{name}: the lock is granted, not {held}");
            let mut third = schema.admin();
            third
                .batch_execute("BEGIN; SET LOCAL lock_timeout TO 100")
                .unwrap();
            let met = if own_row {
                third.query(control, &[&holder]).map(drop)
            } else {
                third.simple_query(control).map(|_| ())
            };
            assert!(
                met.as_ref()
                    .is_err_and(|error| error.code().is_some_and(|code| code.code() == "55P03")),
                "{name}: a third session meets it ({met:?})"
            );
            third.batch_execute("ROLLBACK").unwrap();

            let exclusive = mode == "AccessExclusiveLock";
            let mut locked = true;
            let outcome = answered(
                || writer.write(&handles, stack, branch, &label, 0xC0 | n),
                || {
                    let waiting: i64 = locker
                        .query_one(
                            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                             AND $1 = ANY (pg_blocking_pids(pid))",
                            &[&locker_pid],
                        )
                        .unwrap()
                        .get(0);
                    if exclusive {
                        assert_eq!(waiting, 1, "{name}: the held {writer:?} waits for it");
                    } else {
                        assert_eq!(waiting, 0, "{name}: the held {writer:?} waits for nothing");
                    }
                    locker.batch_execute("ROLLBACK").unwrap();
                    locked = false;
                },
            );
            if locked {
                locker.batch_execute("ROLLBACK").unwrap();
            }
            let (prompt, outcome) = outcome;
            if !exclusive {
                assert!(
                    prompt,
                    "{name}: {writer:?} answered while the lock was held"
                );
            }
            outcome
                // the result of the call
                .unwrap_or_else(|error| panic!("{name}: {writer:?}: {error}"));
            history.gc_release(&label.op_id).unwrap();
            n += 1;
        }
    }
}

/// `gc_intent`'s scans and writes of one schema, as the server settled them.
fn scans(admin: &mut postgres::Client, schema: &str) -> (i64, i64, i64) {
    let _ = admin.execute("SELECT pg_stat_clear_snapshot()", &[]);
    let row = admin
        .query_one(
            "SELECT seq_scan, idx_scan, n_tup_ins + n_tup_upd + n_tup_del FROM pg_stat_user_tables \
             WHERE schemaname = $1 AND relname = 'gc_intent'",
            &[&schema],
        )
        .unwrap();
    (row.get(0), row.get(1), row.get(2))
}

/// `gc_intent`'s counters once `ready` holds for them. A backend sends its
/// statistics as it exits, or a second after it stopped without exiting, so
/// a window that opens and closes on a reading taken after the sessions
/// before it ended counts those of its own sessions only. Ten seconds at most.
fn landed(
    admin: &mut postgres::Client,
    schema: &str,
    ready: impl Fn((i64, i64, i64)) -> bool,
) -> (i64, i64, i64) {
    let end = Instant::now() + Duration::from_secs(10);
    let mut now = scans(admin, schema);
    while !ready(now) {
        assert!(
            Instant::now() < end,
            "the statistics of an ended session did not land: {now:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
        now = scans(admin, schema);
    }
    now
}

/// The counters once a session that scanned the labels has reported: a
/// registration, a held publication and a release each reads a label first.
fn read_landed(
    admin: &mut postgres::Client,
    schema: &str,
    since: (i64, i64, i64),
) -> (i64, i64, i64) {
    landed(admin, schema, |now| now.0 + now.1 > since.0 + since.1)
}

/// PostgreSQL 17: the plans of the prepared templates (custom and generic)
/// read the label through a unique index by equality, and held publications
/// add no sequential scan and no tuple write — over many labels, with the
/// planner unforced in the transactions a merge, an Init and a removal run.
#[test]
fn postgresql_held_publication_seeks_the_label_key_and_scans_nothing() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "held_plans");
    let mut selection = schema.selection();
    selection.lock_timeout_ms = 5_000;
    let binding = b"pg-pub-contract-plans";
    let open = |fresh| {
        if fresh {
            PostgresHandles::create(
                &selection,
                StoragePolicy::frozen_default(),
                &catalog(binding, CURSOR, 3),
            )
        } else {
            PostgresHandles::open_writable(&selection, binding, CURSOR)
        }
        .unwrap()
    };
    let handles = open(true);
    let history = &handles.history;
    let (stack, branch, _) = project(history, 1);
    commit(history, branch, 0x11);
    let mut admin = schema.admin();
    admin
        .batch_execute(&format!(
            "INSERT INTO gc_intent (op_id, kind, scope_kind, scope_id, state, uncertain, owner_boot, updated_ms) \
             SELECT decode(lpad(to_hex(n), 32, '0'), 'hex'), 'mount', 'branch', '\\x{}', 'live', false, \
             'population-' || n, 0 FROM generate_series(1, 5000) AS n; \
             ANALYZE gc_intent; \
             ALTER TABLE gc_intent SET (autovacuum_enabled = false);",
            hex(branch.as_slice())
        ))
        .unwrap();
    // The population's 5,000 writes are sent as their session ends, and are
    // waited for: none of them lands in a window below.
    drop(admin);
    let mut admin = schema.admin();
    let mut seen = landed(&mut admin, &schema.name, |now| now.2 >= 5_000);

    // The shipped templates as the product sends them: inside a transaction
    // for the five portable ones, the fused head with its schema named.
    let mut probe = schema.admin();
    let label = format!("'\\x{}'", hex(&[0xB1u8; 16]));
    for (path, _, scope) in HELD {
        let resource = hex(if scope == "branch" {
            branch.as_slice()
        } else {
            stack.as_slice()
        });
        let (types, values): (&str, String) = if path.ends_with("head_held.sql") {
            (
                "bytea, bytea, bytea, bytea, bytea, text, bytea",
                [
                    format!("'\\x{}'", hex(branch.as_slice())),
                    format!("'\\x{}'", hex(stack.as_slice())),
                    format!("'\\x{}'", hex(&[0xC1u8; 17])),
                    "NULL".to_owned(),
                    format!("'\\x{}'", hex(&[0xC2u8; 32])),
                    "'nonce'".to_owned(),
                    label.clone(),
                ]
                .join(", "),
            )
        } else {
            ("bytea, bytea", format!("{label}, '\\x{resource}'"))
        };
        probe
            .batch_execute(&format!(
                "DEALLOCATE ALL; PREPARE probe({types}) AS {}",
                shipped(path).replace("{s}", &schema.name)
            ))
            .unwrap();
        for generic in [false, true] {
            let plan: String = probe
                .simple_query(&format!(
                    "EXPLAIN (COSTS ON{}) EXECUTE probe({values})",
                    if generic { ", GENERIC_PLAN" } else { "" }
                ))
                .unwrap()
                .iter()
                .filter_map(|row| match row {
                    postgres::SimpleQueryMessage::Row(row) => row.get(0),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let plan = format!(
                "{} plan of {path}:\n{plan}",
                if generic { "generic" } else { "custom" }
            );
            assert!(
                plan.contains("Index Scan using gc_intent_pkey on gc_intent g")
                    && plan.contains("Index Cond: (op_id = ")
                    || plan.contains(
                        "Index Scan using gc_intent_scope_kind_scope_id_owner_boot_key on gc_intent g"
                    ) && plan.contains("Index Cond: ((scope_kind = "),
                "the label is read through a unique index by equality:\n{plan}"
            );
            for node in [
                "Seq Scan on gc_intent",
                "LockRows",
                "Insert on",
                "Update on",
                "Delete on",
            ] {
                assert!(!plan.contains(node), "{plan}");
            }
            eprintln!("{plan}");
        }
    }
    drop(handles);

    // A merge, an Init and a removal refuse each other, so each publishes
    // with its label alone; the two mount labels share the Branch.
    let groups: [&[Writer]; 4] = [
        &[Writer::Commit, Writer::Fused],
        &[Writer::Publish],
        &[Writer::Init],
        &[Writer::Remove],
    ];
    let mut n = 0x10u8;
    for group in groups {
        let handles = open(false);
        let labels: Vec<GcIntent> = group
            .iter()
            .map(|writer| {
                let label = writer.label(&handles.history, stack, branch, n).unwrap();
                handles.history.gc_register(&label).unwrap();
                n += 1;
                label
            })
            .collect();
        drop(handles);
        let before = read_landed(&mut admin, &schema.name, seen);

        // The held publications, on sessions of their own: no label is written.
        let handles = open(false);
        for (index, (writer, label)) in group.iter().zip(&labels).enumerate() {
            writer
                .write(&handles, stack, branch, label, 0xC0 | (0x10 + index as u8))
                .unwrap();
        }
        drop(handles);
        let after = read_landed(&mut admin, &schema.name, before);
        let counted = (after.0 - before.0, after.1 - before.1, after.2 - before.2);
        eprintln!(
            "held publications of {group:?}: seq_scan +{}, idx_scan +{}, tuple writes +{}",
            counted.0, counted.1, counted.2
        );
        assert_eq!(counted.0, 0, "no sequential scan of the labels");
        assert!(counted.1 > 0, "an index was used");
        assert_eq!(counted.2, 0, "no label was written");

        let handles = open(false);
        for label in &labels {
            handles.history.gc_release(&label.op_id).unwrap();
        }
        drop(handles);
        seen = read_landed(&mut admin, &schema.name, after);
    }
}

/// PostgreSQL 17, the planner unforced on a tiny table: what it chose for
/// the held lookup is recorded here; the publication writes no label.
#[test]
fn postgresql_held_publication_on_a_tiny_label_table_is_recorded() {
    let Some(url) = url() else { return };
    let tiny = Schema::new(url, "held_tiny");
    let binding = b"pg-pub-contract-tiny";
    let handles = PostgresHandles::create(
        &tiny.selection(),
        StoragePolicy::frozen_default(),
        &catalog(binding, CURSOR, 3),
    )
    .unwrap();
    let (stack, branch, _) = project(&handles.history, 2);
    let label = mount(branch, stack, 0xE1);
    handles.history.gc_register(&label).unwrap();
    drop(handles);
    let mut admin = tiny.admin();
    let before = landed(&mut admin, &tiny.name, |now| now.2 >= 1);
    admin
        .batch_execute(&format!(
            "PREPARE probe(bytea, bytea) AS {}",
            shipped(HELD[0].0)
        ))
        .unwrap();
    let plan: String = admin
        .simple_query(&format!(
            "EXPLAIN (COSTS OFF) EXECUTE probe('\\x{}', '\\x{}')",
            hex(&label.op_id),
            hex(branch.as_slice())
        ))
        .unwrap()
        .iter()
        .filter_map(|row| match row {
            postgres::SimpleQueryMessage::Row(row) => row.get(0),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    eprintln!("tiny table, planner unforced:\n{plan}");
    let handles = PostgresHandles::open_writable(&tiny.selection(), binding, CURSOR).unwrap();
    Writer::Commit
        .write(&handles, stack, branch, &label, 0xE2)
        .unwrap();
    drop(handles);
    let after = read_landed(&mut admin, &tiny.name, before);
    let counted = (after.0 - before.0, after.1 - before.1, after.2 - before.2);
    eprintln!(
        "tiny table: seq_scan +{}, idx_scan +{}, tuple writes +{}",
        counted.0, counted.1, counted.2
    );
    assert_eq!(counted.0, 0, "no sequential scan of the labels");
    assert!(counted.1 > 0, "an index was used");
    assert_eq!(counted.2, 0, "no label was written");
}
