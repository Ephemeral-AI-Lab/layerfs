//! The bounded retained-`done` audit read: oldest first, page/limit, and
//! invisible to admission. The live queries keep filtering `state <> 'done'`.
use crate::support;

use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::{
    BranchId, HistoryCatalog, HistoryCatalogConfig, LayerStackId, PlaceAuthority,
};
use layerfs_persistence::HistoryProvider;
use rusqlite::params;
use support::{branch_id, name, root, stack, Temp};

const BINDING: &[u8] = b"gc-done-audit";
const CURSOR: [u8; 32] = [65; 32];

fn catalog(temp: &Temp) -> HistoryProvider {
    support::sqlite::create(
        &temp.join("store.sqlite"),
        &HistoryCatalogConfig {
            cursor_key: CURSOR,
            binding_key: BINDING.to_vec(),
            incarnation: 7,
        },
    )
    .expect("catalog")
}

fn project(history: &dyn HistoryCatalog) -> (LayerStackId, BranchId) {
    history
        .initialize_layerstack(&layerfs_history::records::StackInitialization {
            logical: 1,
            stack: stack(1),
            name: name("proj"),
            scope: root(30),
            profile: root(31),
            genesis_root: root(1),
        })
        .unwrap();
    let branch = branch_id(1);
    history
        .fork(&layerfs_history::records::ForkRequest {
            stack: stack(1),
            branch,
            name: name("work"),
            source: layerfs_history::records::ForkSource::Layer(
                history.layer_stack(stack(1)).unwrap().unwrap().head_layer,
            ),
        })
        .unwrap();
    (stack(1), branch)
}

fn op(body: u8) -> [u8; 16] {
    [body; 16]
}

/// Inserts one retained done row, as an operator release leaves it: owner
/// columns cleared so the unique owner key can never block a remount.
fn done_row(path: &std::path::Path, branch: BranchId, body: u8, evidence: &str, updated_ms: i64) {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute(
            "INSERT INTO gc_intent (
                op_id, kind, scope_kind, scope_id, workspace, sandbox, machine,
                project, branch, owner_runtime, owner_boot, state, uncertain,
                phase, evidence, updated_ms
             ) VALUES (?1, 'mount', 'branch', ?2, NULL, 'box', 'box',
                'proj', 'work', NULL, NULL, 'done', 0, 'release', ?3, ?4)",
            params![op(body).as_slice(), branch.as_slice(), evidence, updated_ms],
        )
        .unwrap();
}

#[test]
fn the_done_audit_reads_oldest_first_in_bounded_pages() {
    let temp = Temp::new("gc-done-audit-page");
    let history = catalog(&temp);
    let (_, branch) = project(&history);
    let path = temp.join("store.sqlite");
    done_row(&path, branch, 3, "release three", 30);
    done_row(&path, branch, 1, "release one", 10);
    done_row(&path, branch, 2, "release two", 20);

    let first = history.gc_done_intents(0, 2).unwrap();
    assert_eq!(first.page, 0);
    assert_eq!(first.limit, 2);
    assert!(first.has_more);
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.items[0].op_id, op(1));
    assert_eq!(first.items[0].evidence.as_deref(), Some("release one"));
    assert_eq!(first.items[1].op_id, op(2));

    let second = history.gc_done_intents(1, 2).unwrap();
    assert!(!second.has_more);
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].op_id, op(3));
    assert_eq!(second.items[0].updated_ms, 30);

    // The limit is bounded, not the caller's number.
    let clamped = history.gc_done_intents(0, u32::MAX).unwrap();
    assert_eq!(clamped.limit, layerfs_history::MAXIMUM_AUDIT_PAGE);
}

#[test]
fn drop_rechecks_the_current_holder_and_creates_no_audit() {
    let temp = Temp::new("gc-drop-holder");
    let history = catalog(&temp);
    let (_, branch) = project(&history);
    let label = holder(branch, 20);
    let listed = || {
        history
            .gc_intents(GcScopeKind::Branch, branch.as_slice())
            .unwrap()
    };
    assert!(matches!(
        history.gc_register(&label.clone().uncertain()),
        Err(layerfs_history::HistoryError::Conflict(_))
    ));
    assert!(listed().is_empty());
    let mut unplaced = label.clone();
    unplaced.machine = None;
    unplaced.sandbox = None;
    unplaced.owner_boot = Some(format!("boot:22:ws:{}", "14".repeat(32)));
    history.gc_register(&unplaced).unwrap();
    let old = listed().remove(0);
    assert!(matches!(
        history.gc_drop_holder(&old, true),
        Err(layerfs_history::HistoryError::Busy)
    ));
    history.gc_release(&old.op_id).unwrap();
    history.gc_register(&label).unwrap();
    let first = listed().remove(0);
    assert!(matches!(
        history.gc_drop_holder(&first, false),
        Err(layerfs_history::HistoryError::Conflict(_))
    ));
    history
        .gc_register(&label.owned(Some("pid:2@0"), Some("boot:22")))
        .unwrap();
    assert!(matches!(
        history.gc_drop_holder(&first, true),
        Err(layerfs_history::HistoryError::Conflict(_))
    ));
    let current = listed().remove(0);
    let db = rusqlite::Connection::open(temp.join("store.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER keep_label BEFORE DELETE ON gc_intent BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    assert!(matches!(
        history.gc_drop_holder(&current, true),
        Err(layerfs_history::HistoryError::Conflict(_))
    ));
    assert_eq!(listed(), [current.clone()]);
    db.execute_batch("DROP TRIGGER keep_label").unwrap();
    assert!(history.gc_drop_holder(&current, true).unwrap());
    assert!(!history.gc_drop_holder(&current, true).unwrap());
    assert!(listed().is_empty());
    assert!(audit_page(&history, None, 10).items.is_empty());
}

#[test]
fn a_done_row_is_never_a_live_holder() {
    let temp = Temp::new("gc-done-audit-hidden");
    let history = catalog(&temp);
    let (_, branch) = project(&history);
    let path = temp.join("store.sqlite");
    done_row(&path, branch, 9, "release nine", 10);

    // The live read on the scope does not report it.
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap()
        .is_empty());

    // A later mount on the Branch is admitted: the done row's cleared owner
    // key cannot block it, and admission filters done.
    let mount = GcIntent::shared(
        op(10),
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack(1).as_slice())
    .named(Some("proj"), Some("work"))
    .placed(Some([10; 32]), Some("box"), Some("box"))
    .owned(Some("runtime-private"), Some("boot-private"))
    .authorized(PlaceAuthority::default());
    history
        .gc_register(&mount)
        .expect("the done row does not hold");
}

/// The operator audit is scoped to the Branch it names: a done row of one
/// Branch never appears in another Branch's page, even at the same Store.
#[test]
fn a_branch_audit_reads_only_its_own_done_rows() {
    let temp = Temp::new("gc-done-audit-scope");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (_, first) = project(&history);
    let second = branch_id(2);
    history
        .fork(&layerfs_history::records::ForkRequest {
            stack: stack(1),
            branch: second,
            name: name("other"),
            source: layerfs_history::records::ForkSource::Layer(
                history.layer_stack(stack(1)).unwrap().unwrap().head_layer,
            ),
        })
        .unwrap();
    done_row(&path, first, 0x01, "action=preview;operator=alice", 10);
    done_row(&path, second, 0x02, "action=preview;operator=alice", 20);
    // The done row keeps the Branch name it recorded, so the scoped audit
    // reads it even after the Branch itself is removed.
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE gc_intent SET branch = 'other' WHERE op_id = ?1",
                [op(0x02).as_slice()],
            )
            .unwrap();
    }

    let page = history
        .gc_done_intents_branch("proj", "work", None, 10)
        .unwrap();
    assert_eq!(page.items.len(), 1, "only the named Branch's row");
    assert_eq!(page.items[0].op_id, op(0x01));
    let other = history
        .gc_done_intents_branch("proj", "other", None, 10)
        .unwrap();
    assert_eq!(other.items.len(), 1);
    assert_eq!(other.items[0].op_id, op(0x02));
}

fn stored(path: &std::path::Path, body: u8) -> (String, Option<String>) {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT state, evidence FROM gc_intent WHERE op_id = ?1",
            params![op(body).as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

/// The place tokens live in the base format's `evidence` column: a live row
/// round-trips both, a value without the `place:v1` prefix (a `done` row's
/// audit text) or a malformed one decodes as no tokens, and the live-path
/// release, uncertain and insert-conflict statements neither delete nor
/// revive a retained `done` row.
#[test]
fn place_tokens_round_trip_through_evidence_and_live_statements_keep_a_done_row() {
    let temp = Temp::new("gc-done-place-evidence");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (_, branch) = project(&history);
    let incarnation = "p1:worker:0000000000000010:aa";
    let generation = "p1:sandbox:0000000000000020:bb";
    let mounted = GcIntent::shared(
        op(40),
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack(1).as_slice())
    .named(Some("proj"), Some("work"))
    .placed(Some([40; 32]), Some("box"), Some("box"))
    .owned(Some("pid:1@0"), Some("boot:40"))
    .authorized(PlaceAuthority {
        machine_incarnation: Some(incarnation.to_owned()),
        sandbox_generation: Some(generation.to_owned()),
    });
    history.gc_register(&mounted).unwrap();
    let encoded = format!("place:v1;inc={incarnation};gen={generation}");
    assert_eq!(stored(&path, 40), ("live".to_owned(), Some(encoded)));
    let tokens = |history: &HistoryProvider| {
        let listed = history
            .gc_intents(GcScopeKind::Branch, branch.as_slice())
            .unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        (
            listed[0].machine_incarnation.clone(),
            listed[0].sandbox_generation.clone(),
        )
    };
    assert_eq!(
        tokens(&history),
        (Some(incarnation.to_owned()), Some(generation.to_owned()))
    );

    // Foreign or malformed evidence is no proof: no token at all.
    let connection = rusqlite::Connection::open(&path).unwrap();
    for text in [
        "place:v2;inc=a",
        "place:v1",
        "place:v1;inc=",
        "place:v1;inc=a;inc=b",
        "place:v1;who=a",
    ] {
        connection
            .execute(
                "UPDATE gc_intent SET evidence = ?1 WHERE op_id = ?2",
                params![text, op(40).as_slice()],
            )
            .unwrap();
        assert_eq!(tokens(&history), (None, None), "{text}");
    }
    connection
        .execute(
            "UPDATE gc_intent SET evidence = ?1 WHERE op_id = ?2",
            params![format!("place:v1;gen={generation}"), op(40).as_slice()],
        )
        .unwrap();
    assert_eq!(tokens(&history), (None, Some(generation.to_owned())));

    // The operator retains the row as `done`; its evidence is the audit text.
    let audit = "action=release;operator=alice;op=28282828282828282828282828282828";
    crate::legacy(&path, &op(40), "done", audit);
    let done = ("done".to_owned(), Some(audit.to_owned()));
    assert_eq!(stored(&path, 40), done);

    // Owner release and registration cannot revive a retained row.
    history.gc_release(&op(40)).unwrap();
    assert_eq!(stored(&path, 40), done, "release keeps the done row");
    assert!(matches!(
        history.gc_register(&mounted),
        Err(layerfs_history::HistoryError::Conflict(_))
    ));
    assert_eq!(
        stored(&path, 40),
        done,
        "a retry does not revive the done row"
    );
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap()
        .is_empty());

    // Read as a live row, the done row's audit text decodes as no tokens.
    connection
        .execute(
            "UPDATE gc_intent SET state = 'live' WHERE op_id = ?1",
            params![op(40).as_slice()],
        )
        .unwrap();
    assert_eq!(tokens(&history), (None, None));
}

/// A live mount of `proj/work` with its own owner boot, so several can be
/// held at one Branch at once.
fn holder(branch: BranchId, body: u8) -> GcIntent {
    GcIntent::shared(
        op(body),
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack(1).as_slice())
    .named(Some("proj"), Some("work"))
    .placed(Some([body; 32]), Some("box"), Some("box"))
    .owned(Some("pid:1@0"), Some(&format!("boot:{body}")))
}

/// Every audit page of `proj/work` of `limit` rows, read from `after`.
fn audit_page(
    history: &HistoryProvider,
    after: Option<layerfs_history::GcAuditAfter>,
    limit: u32,
) -> layerfs_history::GcBranchAuditPage {
    history
        .gc_done_intents_branch("proj", "work", after, limit)
        .unwrap()
}

/// #784 review: the audit pages by `(updated_ms, op_id)`, not by offset. A
/// release between two page reads deletes the Branch's oldest row (the cap)
/// and retains a newer one; the next page still starts right after the last
/// row read, so no row is skipped or repeated, and the new rows come last.
#[test]
fn a_release_between_audit_pages_neither_skips_nor_repeats_a_row() {
    let temp = Temp::new("gc-done-audit-keyset");
    let history = catalog(&temp);
    let (_, branch) = project(&history);
    let path = temp.join("store.sqlite");
    // two rows share a time: the op orders them
    for body in 1..=100u8 {
        let ms = i64::from(body.min(99));
        done_row(&path, branch, body, "release", ms);
    }
    let mut seen: Vec<[u8; 16]> = Vec::new();
    let mut after = None;
    let mut pages = 0;
    loop {
        let page = audit_page(&history, after, 10);
        assert_eq!(page.limit, 10);
        seen.extend(page.items.iter().map(|row| row.op_id));
        pages += 1;
        // Simulate historical rows arriving from an older client.
        if pages <= 2 {
            done_row(
                &path,
                branch,
                200 + pages,
                "release",
                i64::from(200 + pages),
            );
        }
        match page.next {
            Some(next) => {
                let last = page.items.last().unwrap();
                assert_eq!((next.updated_ms, next.op_id), (last.updated_ms, last.op_id));
                after = Some(next);
            }
            None => break,
        }
        assert!(pages < 20, "the pages end");
    }
    let mut expected: Vec<[u8; 16]> = (1..=100u8).map(op).collect();
    expected.extend([op(201), op(202)]);
    assert_eq!(seen, expected, "every row once, oldest first");
    let clamped = audit_page(&history, None, u32::MAX);
    assert_eq!(clamped.limit, layerfs_history::MAXIMUM_AUDIT_PAGE);
    assert!(clamped.next.is_none());
}

/// #787 review: the audit reads by the recorded project and Branch names,
/// while a release is floored only by its own Branch identity's rows. A
/// Branch removed and created again under the same names keeps the earlier
/// identity's rows readable; here they are stamped an hour ahead of the
/// releasing host's clock, so the new identity's first release ranks before
/// them by its own stamp. A read from the first page returns every row once,
/// in stamp order. A cursor already past the earlier rows does not return
/// the new row: the documented limit of the audit's guarantee.
#[test]
fn a_recreated_branch_is_paged_by_its_own_stamps() {
    let temp = Temp::new("gc-done-audit-recreated");
    let history = catalog(&temp);
    let (_, branch) = project(&history);
    let path = temp.join("store.sqlite");
    // the removed identity's rows: same names, another Branch id
    let earlier = branch_id(9);
    let ahead = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 3_600_000;
    for body in 1..=3u8 {
        done_row(&path, earlier, body, "release", ahead + i64::from(body));
    }
    let read = audit_page(&history, None, 10);
    assert_eq!(read.items.len(), 3);
    assert!(read.next.is_none());
    let last = read.items.last().unwrap();
    let cursor = layerfs_history::GcAuditAfter {
        updated_ms: last.updated_ms,
        op_id: last.op_id,
    };

    done_row(&path, branch, 200, "release", ahead - 1);
    let all = audit_page(&history, None, 10);
    let order: Vec<[u8; 16]> = all.items.iter().map(|row| row.op_id).collect();
    assert_eq!(order, vec![op(200), op(1), op(2), op(3)], "stamp order");
    assert!(
        all.items[0].updated_ms < ahead,
        "floored by its own identity"
    );
    assert!(
        audit_page(&history, Some(cursor), 10).items.is_empty(),
        "a cursor past the earlier identity's rows does not return it"
    );
}
