//! A write to one Branch is never refused because another Branch publishes.
//! A file call binds a private Workspace, whose admission registers a mount;
//! `branch.publish` and `branch.merge` hold a shared merge intent at project
//! scope while they build the root. Neither excludes the other: both only
//! hold GC away from what they read, and each publishes under a
//! compare-and-set on its target head. A write that an Init, removal or
//! compaction still holds is refused `Busy`, naming the holder and saying a
//! retry is safe; nothing is changed.
use crate::support;

use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::{history::gc_admission, lookup};
use std::time::{Duration, Instant};
use support::{write, Fixture};

/// Publishes of `a` and edits of `vm` run at once for this many rounds.
const ROUNDS: usize = 20;
/// The concurrent part's bound: far beyond what the rounds take.
const BOUND: Duration = Duration::from_secs(60);

fn two_branches(label: &str) -> Fixture {
    let fixture = Fixture::new(label, |source| {
        std::fs::write(source.join("seed.txt"), "seed\n").unwrap();
        std::fs::write(source.join("edit.txt"), "counter 0\n").unwrap();
        2
    });
    fixture.fork("a");
    fixture.fork("vm");
    fixture
}

fn edit(fixture: &Fixture, round: usize, expected: Option<&str>) -> Result<SdkValue, SdkRefusal> {
    let mut fields = vec![
        ("branch", SdkValue::text("vm")),
        ("path", SdkValue::text("/edit.txt")),
        ("oldText", SdkValue::text(format!("counter {}", round - 1))),
        ("newText", SdkValue::text(format!("counter {round}"))),
    ];
    if let Some(expected) = expected {
        fields.push(("expected", SdkValue::text(expected)));
    }
    fixture.try_call("file.edit", fields)
}

fn read(fixture: &Fixture, branch: &str, path: &str) -> String {
    let value = fixture.call(
        "file.read",
        vec![
            ("branch", SdkValue::text(branch)),
            ("path", SdkValue::text(path)),
        ],
    );
    value
        .get_text("text")
        .unwrap_or_else(|| panic!("no text in {value:?}"))
        .to_owned()
}

fn head(fixture: &Fixture, branch: &str) -> String {
    let page = fixture.call("branch.list", vec![("name", SdkValue::text(branch))]);
    support::items(&page)
        .first()
        .and_then(|item| item.get_text("head"))
        .expect("the Branch's head")
        .to_owned()
}

/// A live publish of `a` (a merge intent in phase `publish`, as
/// `branch.publish` holds it while it builds the root) and a live merge into
/// `vm` itself: a write to `vm` lands by name, and with `expected` (the bind
/// by Branch id) too.
#[test]
fn a_write_lands_while_a_merge_or_publish_holds_the_project() {
    let fixture = two_branches("write-under-publish");
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").expect("project");
    let history = store.history();
    let publish =
        gc_admission::SharedIntent::begin(history, GcIntentKind::Merge, &stack, Some("a"))
            .expect("admit the publish");
    let merge = gc_admission::SharedIntent::begin(history, GcIntentKind::Merge, &stack, Some("vm"))
        .expect("admit the merge");

    edit(&fixture, 1, None).expect("a write by name lands");
    let at = head(&fixture, "vm");
    edit(&fixture, 2, Some(&at)).expect("a write with expected lands");
    assert_eq!(read(&fixture, "vm", "/edit.txt"), "counter 2\n");

    publish.release().expect("release the publish");
    merge.release().expect("release the merge");
    fixture.cleanup();
}

/// The race Quarry hit: Branch `a` publishes in a loop while Branch `vm` is
/// edited in a loop. Every edit and every publish lands.
#[test]
fn edits_of_one_branch_land_while_another_publishes() {
    let fixture = two_branches("edits-during-publishes");
    let started = Instant::now();
    let (published, edited) = std::thread::scope(|scope| {
        let publisher = scope.spawn(|| {
            let mut published = 0;
            for round in 1..=ROUNDS {
                fixture.apply("a", vec![write("/pub.txt", format!("pub {round}\n"))]);
                let answer = fixture
                    .try_call("branch.publish", vec![("branch", SdkValue::text("a"))])
                    .unwrap_or_else(|refusal| panic!("publish {round}: {refusal:?}"));
                assert_eq!(answer.get_text("kind"), Some("Added"), "{answer:?}");
                published += 1;
                if started.elapsed() > BOUND {
                    break;
                }
            }
            published
        });
        let mut edited = 0;
        for round in 1..=ROUNDS {
            edit(&fixture, round, None).unwrap_or_else(|refusal| {
                panic!("edit {round} was refused while `a` published: {refusal:?}")
            });
            edited += 1;
            if started.elapsed() > BOUND {
                break;
            }
        }
        (publisher.join().expect("publisher"), edited)
    });
    assert_eq!((published, edited), (ROUNDS, ROUNDS));
    assert_eq!(
        read(&fixture, "vm", "/edit.txt"),
        format!("counter {ROUNDS}\n")
    );
    assert_eq!(
        read(&fixture, "main", "/pub.txt"),
        format!("pub {ROUNDS}\n")
    );
    fixture.cleanup();
}

/// An operation that does exclude a mount (here a live Init of the project)
/// refuses the write `Busy` with the holder's detail and a message that names
/// it and says a retry is safe, on both bind routes; an owner made uncertain
/// is `Unresolved`. Once it ends, the same write lands.
#[test]
fn a_held_write_is_busy_names_the_holder_and_lands_after() {
    let fixture = two_branches("write-busy-message");
    // `vm` gets a head Commit, for the bind with `expected`.
    fixture.apply("vm", vec![write("/other.txt", "other\n")]);
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").expect("project");
    let history = store.history();
    let op = [0x41; 16];
    let init = GcIntent::shared(
        op,
        GcIntentKind::Init,
        GcScopeKind::Project,
        stack.id.as_slice(),
    )
    .named(Some("installed"), None)
    .with_phase(Some("init"));
    history.gc_register(&init).expect("admit the Init");

    let message = format!(
        "Branch vm is busy: a live init at installed (phase init, op {}) holds it. \
         Nothing was changed; retrying the call is safe once that operation ends",
        lookup::hex(&op)
    );
    let at = head(&fixture, "vm");
    for expected in [None, Some(at.as_str())] {
        let refused = edit(&fixture, 1, expected).expect_err("the Init holds the project");
        assert_eq!(refused.code, "Busy", "{refused:?}");
        assert_eq!(refused.message, message, "{expected:?}");
        let entity = refused.detail.get("entity").expect("entity detail");
        assert_eq!(entity.get_text("kind"), Some("project"));
        assert_eq!(entity.get_text("name"), Some("installed"));
        assert_eq!(refused.detail.get_text("phase"), Some("init"));
        assert_eq!(
            refused.detail.get_text("op"),
            Some(lookup::hex(&op).as_str())
        );
    }

    history
        .gc_mark_uncertain(&op)
        .expect("mark the Init uncertain");
    let refused = edit(&fixture, 1, None).expect_err("the uncertain Init still holds");
    assert_eq!(refused.code, "Unresolved", "{refused:?}");
    assert!(
        refused
            .message
            .starts_with("Branch vm is held by an earlier init at installed"),
        "{}",
        refused.message
    );
    assert!(
        refused.message.contains("Nothing was changed"),
        "{}",
        refused.message
    );

    history.gc_release(&op).expect("release the Init");
    assert_eq!(
        read(&fixture, "vm", "/edit.txt"),
        "counter 0\n",
        "nothing was changed"
    );
    edit(&fixture, 1, None).expect("the write lands once the Init ends");
    assert_eq!(read(&fixture, "vm", "/edit.txt"), "counter 1\n");
    fixture.cleanup();
}

#[test]
fn file_apply_keeps_the_total_when_a_concurrent_write_fills_the_commit_window() {
    use layerfs_store_service::telemetry::{mark_phases, Recording};
    use std::sync::mpsc;

    const COUNT: usize = 80;
    let fixture = Fixture::new("apply-merge-count", |source| {
        std::fs::write(source.join(".lww"), "*.gen\n").unwrap();
        for i in 0..COUNT {
            std::fs::write(source.join(format!("p{i:02}.gen")), "base\n").unwrap();
        }
        COUNT + 1
    });
    fixture.fork("left");
    let changes = |text: &str| {
        (0..COUNT)
            .map(|i| write(&format!("/p{i:02}.gen"), text))
            .collect::<Vec<_>>()
    };
    let answer = std::thread::scope(|scope| {
        let (go, start) = mpsc::channel();
        let (done, landed) = mpsc::channel();
        let other = &fixture;
        scope.spawn(move || {
            start.recv_timeout(BOUND).unwrap();
            other.apply("left", changes("theirs\n"));
            done.send(()).unwrap();
        });
        // The private Workspace has bound its head. Advance it before capture.
        let _recording = Recording::start();
        mark_phases(Some(Box::new(move |name, end| {
            if name == "capture" && !end {
                go.send(()).unwrap();
                landed.recv_timeout(BOUND).unwrap();
            }
        })));
        let mut ours = changes("ours\n");
        // Guarantee a new Commit even if the other writer wins every rule.
        ours.push(write("/only-ours", "keep\n"));
        let answer = fixture.try_call(
            "file.apply",
            vec![
                ("branch", SdkValue::text("left")),
                ("changes", SdkValue::List(ours)),
            ],
        );
        mark_phases(None);
        answer.unwrap()
    });
    let commit = answer.get("commit").expect("new Commit");
    assert!(commit.get_bool("lwwTruncated"));
    assert!(matches!(commit.get("lww"), Some(SdkValue::List(rows)) if rows.len() < COUNT));
    assert_eq!(commit.get_int("overwrittenCount"), Some(COUNT as i64));
    assert_eq!(read(&fixture, "left", "/only-ours"), "keep\n");
    fixture.cleanup();
}
