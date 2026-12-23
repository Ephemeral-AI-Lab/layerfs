//! File times after a Workspace Commit that merged a moved head (#1409).
//! The Workspace is built in while others commit, so a file whose content
//! the merge changed must be newer than every output built before it, live
//! and in the Commit; every other file keeps the time it had. Workspaces
//! that take the same head from each other must settle: once nothing is new
//! to either, no Commit is made and no time moves.
use crate::{live, support};
use layerfs_content::filesystem::PathName;
use layerfs_history::CommitOutcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::store::{
    BoundWorkspace, CommitError, CommitOptions, CommitSuccess, LANE_MERGE_PATHS,
};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{cell::Cell, rc::Rc};
use support::{operation, write, Change, Fixture};

type Time = (i64, u32);

/// The time every live change carries.
const EDITED: Time = (123, 0);

fn now() -> Time {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    (now.as_secs() as i64, now.subsec_nanos())
}

fn options() -> CommitOptions {
    CommitOptions {
        caller: None,
        force: false,
        message: Some("merge times".into()),
        expected: None,
        writeback: false,
    }
}

fn commit(workspace: &BoundWorkspace) -> CommitSuccess {
    workspace
        .commit_captured(&options())
        .unwrap_or_else(|failure| panic!("{failure:?}"))
}

fn rename(from: &str, to: &str) -> SdkValue {
    let text = |text: &str| SdkValue::Text(text.into());
    SdkValue::map([("op", text("mv")), ("from", text(from)), ("to", text(to))])
}

fn committed(success: &CommitSuccess) -> bool {
    matches!(success.history, Some(CommitOutcome::Committed { .. }))
}

/// The mtime the Workspace's live view shows at `path`.
fn time(workspace: &BoundWorkspace, path: &str) -> Time {
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9103)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let mut serial = view.root_serial();
    let mut time = None;
    for name in path.split('/').filter(|part| !part.is_empty()) {
        let stat = view
            .lookup(operation.overlay(), serial, &PathName::new(name).unwrap())
            .unwrap_or_else(|error| panic!("{path}: {error:?}"));
        serial = stat.serial;
        time = Some((stat.metadata.mtime_seconds, stat.metadata.mtime_nanoseconds));
    }
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
    time.expect("a named file")
}

/// The mtime `lane`'s head holds at `path`, in milliseconds.
fn head_time(fixture: &Fixture, path: &str) -> i64 {
    fixture
        .call(
            "file.stat",
            vec![
                ("branch", SdkValue::text("lane")),
                ("path", SdkValue::text(path)),
            ],
        )
        .get_int("modifiedMs")
        .unwrap()
}

fn millis(time: Time) -> i64 {
    time.0 * 1_000 + i64::from(time.1 / 1_000_000)
}

/// A Store with `files` at an old time and a Branch `lane` on them.
fn lane(label: &str, files: &[(&str, &[u8])]) -> Fixture {
    let fixture = Fixture::new(label, |source| {
        for (name, bytes) in files {
            let file = source.join(name);
            std::fs::write(&file, bytes).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(50))
                .unwrap();
        }
        files.len()
    });
    fixture.fork("lane");
    fixture
}

/// `path` is newer than `built`, live and in the Commit, at one time.
fn fresh(fixture: &Fixture, workspace: &BoundWorkspace, path: &str, built: Time) {
    let live = time(workspace, path);
    assert!(live > built, "{path}: live {live:?}, built {built:?}");
    assert_eq!(head_time(fixture, path), millis(live), "{path}: committed");
}

/// Commits (`run`) with `during` run once on this thread as `phase` starts.
fn during<T>(
    phase: &'static str,
    moved: impl FnOnce(&Fixture) + 'static,
    fixture: &Fixture,
    run: impl FnOnce() -> T,
) -> T {
    let pending = Cell::new(Some((moved, fixture as *const Fixture)));
    let ran = Rc::new(Cell::new(false));
    let seen = ran.clone();
    // Phases are marked only while a recording runs.
    let recording = Recording::start();
    mark_phases(Some(Box::new(move |name, end| {
        if name == phase && !end {
            if let Some((moved, fixture)) = pending.take() {
                seen.set(true);
                // SAFETY: `fixture` outlives `run`, which runs on this
                // thread; the hook is removed after it.
                moved(unsafe { &*fixture });
            }
        }
    })));
    let result = run();
    mark_phases(None);
    drop(recording.finish());
    assert!(ran.get(), "{phase} was reached");
    result
}

const BOTH: &[u8] = b"one\ntwo\nthree\nfour\nfive\n";
const OURS: &[u8] = b"ONE\ntwo\nthree\nfour\nfive\n";
const THEIRS: &[u8] = b"one\ntwo\nthree\nfour\nFIVE\n";

/// A file changed on both sides, one only the head changed and one only the
/// head has are new to the Workspace; its own edit and untouched files are
/// not.
#[test]
fn merged_content_is_newer_than_what_was_built_before_the_commit() {
    let fixture = lane(
        "merge-times-clean",
        &[
            ("both.rs", BOTH),
            ("head.rs", b"head\n"),
            ("ours.rs", b"ours\n"),
            ("still.rs", b"still\n"),
            ("mode.rs", b"mode\n"),
        ],
    );
    let workspace = live::bind(&fixture, 81, "lane");
    live::change(
        &workspace,
        &[
            Change::Write("/both.rs", OURS),
            Change::Write("/ours.rs", b"OURS\n"),
        ],
    );
    fixture.workspace_commit(
        "lane",
        &[
            Change::Write("/both.rs", THEIRS),
            Change::Write("/head.rs", b"HEAD\n"),
            Change::Create("/new.rs", b"new\n"),
            Change::Mode("/mode.rs", 0o600),
        ],
        82,
        || {},
    );
    let still = time(&workspace, "/still.rs");
    let mode = time(&workspace, "/mode.rs");
    let built = now();
    let merged = commit(&workspace);
    assert!(committed(&merged), "{:?}", merged.history);
    assert!(merged.merge.is_some_and(|merge| merge.conflicts.is_empty()));

    assert_eq!(
        live::live(&workspace, "/both.rs").unwrap(),
        b"ONE\ntwo\nthree\nfour\nFIVE\n"
    );
    for path in ["/both.rs", "/head.rs", "/new.rs"] {
        fresh(&fixture, &workspace, path, built);
    }
    for (path, kept) in [
        ("/ours.rs", EDITED),
        ("/still.rs", still),
        ("/mode.rs", mode),
    ] {
        assert_eq!(time(&workspace, path), kept, "{path}: live");
        assert_eq!(head_time(&fixture, path), millis(kept), "{path}: committed");
    }
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A conflicted merge publishes nothing, but its marker files are live: they
/// are new too, and a clean file the same merge brought in stays newer than
/// the build once the resolution is committed.
#[test]
fn a_file_with_conflict_markers_is_newer_than_the_build() {
    let fixture = lane(
        "merge-times-markers",
        &[("both.rs", b"base\n"), ("head.rs", b"head\n")],
    );
    let workspace = live::bind(&fixture, 83, "lane");
    live::change(&workspace, &[Change::Write("/both.rs", b"ours\n")]);
    fixture.workspace_commit(
        "lane",
        &[
            Change::Write("/both.rs", b"them\n"),
            Change::Write("/head.rs", b"HEAD\n"),
        ],
        84,
        || {},
    );
    let built = now();
    let conflicted = commit(&workspace);
    assert!(conflicted.history.is_none(), "{:?}", conflicted.history);
    let text = String::from_utf8(live::live(&workspace, "/both.rs").unwrap()).unwrap();
    assert!(text.contains("<<<<<<<"), "{text}");
    for path in ["/both.rs", "/head.rs"] {
        assert!(time(&workspace, path) > built, "{path}");
    }
    let head = time(&workspace, "/head.rs");

    live::change(&workspace, &[Change::SaveOver("/both.rs", b"resolved\n")]);
    assert!(committed(&commit(&workspace)));
    assert_eq!(time(&workspace, "/head.rs"), head);
    fresh(&fixture, &workspace, "/head.rs", built);
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A Workspace with no edit of its own takes the head: the files it brings
/// in are new, which is one Commit of times; taken again, there is nothing.
#[test]
fn a_clean_workspace_that_takes_the_head_commits_the_new_times_once() {
    let fixture = lane(
        "merge-times-sync",
        &[("head.rs", b"1\n"), ("still", b"s\n")],
    );
    let workspace = live::bind(&fixture, 85, "lane");
    fixture.workspace_commit("lane", &[Change::Write("/head.rs", b"2\n")], 86, || {});
    let still = time(&workspace, "/still");
    let built = now();
    let taken = commit(&workspace);
    assert!(committed(&taken), "{:?}", taken.history);
    assert_eq!(live::live(&workspace, "/head.rs").unwrap(), b"2\n");
    fresh(&fixture, &workspace, "/head.rs", built);
    assert_eq!(time(&workspace, "/still"), still);

    let settled = time(&workspace, "/head.rs");
    let again = commit(&workspace);
    assert!(!committed(&again), "{:?}", again.history);
    assert_eq!(time(&workspace, "/head.rs"), settled);
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A head that moved without changing content changes nothing here: the
/// Workspace takes the head as it is, without a Commit.
#[test]
fn a_head_that_changed_no_content_is_taken_without_a_commit() {
    let fixture = lane(
        "merge-times-no-content",
        &[("touched", b"t\n"), ("mode", b"m\n"), ("saved", b"s\n")],
    );
    let workspace = live::bind(&fixture, 87, "lane");
    fixture.workspace_commit(
        "lane",
        &[
            Change::Mtime("/touched", 77),
            Change::Mode("/mode", 0o600),
            // Another inode with the same bytes, as an editor saves.
            Change::SaveOver("/saved", b"s\n"),
        ],
        88,
        || {},
    );
    let taken = commit(&workspace);
    assert!(!committed(&taken), "{:?}", taken.history);
    assert_eq!(time(&workspace, "/touched"), (77, 0));
    assert_eq!(time(&workspace, "/mode"), (50, 0));
    assert_eq!(time(&workspace, "/saved"), EDITED);
    assert_eq!(head_time(&fixture, "/touched"), 77_000);
    workspace.close().unwrap();
    fixture.cleanup();
}

/// Two Workspaces of one Branch sync in turn, over and over. Each head that
/// brings content is stamped once by the Workspace it is new to; the other
/// then sees the same content and stamps nothing, so the Commits stop.
#[test]
fn two_workspaces_that_sync_in_turn_settle() {
    let fixture = lane("merge-times-settle", &[("a", BOTH), ("b", b"b\n")]);
    let [one, two] = [91, 92].map(|id| live::bind(&fixture, id, "lane"));
    live::change(&one, &[Change::Write("/a", OURS)]);
    live::change(
        &two,
        &[Change::Write("/a", THEIRS), Change::Write("/b", b"B\n")],
    );
    assert!(committed(&commit(&one)), "one's own edit");
    assert!(committed(&commit(&two)), "two's edit, merged with one's");
    assert!(
        committed(&commit(&one)),
        "what two brought in is new to one"
    );

    let times = |workspace| ["/a", "/b"].map(|path| time(workspace, path));
    let settled = times(&one);
    for round in 0..4 {
        for (name, workspace) in [("two", &two), ("one", &one)] {
            let taken = commit(workspace);
            assert!(!committed(&taken), "round {round}, {name}: {taken:?}");
            assert_eq!(times(workspace), settled, "round {round}, {name}");
        }
    }
    for (path, time) in ["/a", "/b"].into_iter().zip(settled) {
        assert_eq!(head_time(&fixture, path), millis(time), "{path}");
    }
    one.close().unwrap();
    two.close().unwrap();
    fixture.cleanup();
}

/// Three Workspaces, two of them behind: each that takes the change stamps
/// it once, because each may have built the old content since the last one
/// did. So one change is at most one Commit of times per Workspace behind,
/// and then no Commit is made and no time moves.
#[test]
fn workspaces_that_were_behind_settle_after_one_commit_each() {
    let fixture = lane("merge-times-behind", &[("a", b"1\n")]);
    let [author, first, second] = [101, 102, 103].map(|id| live::bind(&fixture, id, "lane"));
    live::change(&author, &[Change::Write("/a", b"2\n")]);
    assert!(committed(&commit(&author)));
    for (name, workspace) in [("first", &first), ("second", &second)] {
        let built = now();
        assert!(committed(&commit(workspace)), "{name} was behind");
        fresh(&fixture, workspace, "/a", built);
    }
    let settled = time(&second, "/a");
    for round in 0..3 {
        for (name, workspace) in [("author", &author), ("first", &first), ("second", &second)] {
            let taken = commit(workspace);
            assert!(!committed(&taken), "round {round}, {name}: {taken:?}");
            assert_eq!(time(workspace, "/a"), settled, "round {round}, {name}");
        }
    }
    assert_eq!(head_time(&fixture, "/a"), millis(settled));
    for workspace in [author, first, second] {
        workspace.close().unwrap();
    }
    fixture.cleanup();
}

/// The head moves again inside the publication lane. What that step brings
/// in is new too, and what the merge before the lane stamped keeps its time.
#[test]
fn content_the_step_in_the_lane_brings_in_is_new() {
    let fixture = lane(
        "merge-times-lane",
        &[("before", b"1\n"), ("inside", b"1\n"), ("own", b"1\n")],
    );
    let workspace = live::bind(&fixture, 93, "lane");
    live::change(&workspace, &[Change::Write("/own", b"2\n")]);
    fixture.workspace_commit("lane", &[Change::Write("/before", b"2\n")], 94, || {});
    let built = now();
    let merged = during(
        "lane",
        |fixture| {
            fixture.apply("lane", vec![write("/inside", "2\n")]);
        },
        &fixture,
        || commit(&workspace),
    );
    assert!(committed(&merged), "{:?}", merged.history);
    let report = merged.merge.expect("a merge ran");
    assert!(report.lane_paths.is_some(), "the step ran: {report:?}");
    for path in ["/before", "/inside"] {
        fresh(&fixture, &workspace, path, built);
    }
    assert!(time(&workspace, "/before") < time(&workspace, "/inside"));
    assert_eq!(time(&workspace, "/own"), EDITED);
    workspace.close().unwrap();
    fixture.cleanup();
}

/// Another Workspace that merged the same change commits its times for it
/// while this Commit waits for the lane. They are older than what was built
/// here since, so the times this Commit's own merge gave stay, whether the
/// other one changed the file or saved it over with the same bytes.
#[test]
fn an_older_time_that_lands_before_the_lane_does_not_age_new_content() {
    let files: [(&str, &[u8]); 5] = [
        ("copy", b"4\n"),
        ("new", b"1\n"),
        ("saved", b"1\n"),
        ("moved", b"1\n"),
        ("own", b"1\n"),
    ];
    let fixture = lane("merge-times-aged", &files);
    let workspace = live::bind(&fixture, 97, "lane");
    live::change(&workspace, &[Change::Write("/own", b"2\n")]);
    fixture.workspace_commit(
        "lane",
        &[
            Change::Write("/new", b"2\n"),
            Change::Write("/saved", b"3\n"),
            Change::Write("/moved", b"4\n"),
        ],
        98,
        || {},
    );
    let built = now();
    let merged = during(
        "lane",
        |fixture| {
            let changes = [
                Change::Mtime("/new", 300),
                Change::SaveOver("/saved", b"3\n"),
            ];
            fixture.apply(
                "lane",
                vec![operation("rm", "/moved"), rename("/copy", "/moved")],
            );
            fixture.workspace_commit("lane", &changes, 99, || {});
        },
        &fixture,
        || commit(&workspace),
    );
    assert!(committed(&merged), "{:?}", merged.history);
    let report = merged.merge.expect("a merge ran");
    assert!(report.lane_paths.is_some(), "the step ran: {report:?}");
    for path in ["/new", "/saved", "/moved"] {
        fresh(&fixture, &workspace, path, built);
    }
    assert_eq!(time(&workspace, "/own"), EDITED);
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A merge that conflicts installs its new content without a Commit. The
/// next one keeps those times too, when a head with earlier ones for the
/// same bytes came in between: nothing was built of them yet.
#[test]
fn an_older_time_after_a_conflict_does_not_age_new_content() {
    let files: [(&str, &[u8]); 3] = [("new", b"1\n"), ("saved", b"1\n"), ("both", b"1\n")];
    let fixture = lane("merge-times-conflict", &files);
    let workspace = live::bind(&fixture, 104, "lane");
    live::change(&workspace, &[Change::Write("/both", b"ours\n")]);
    fixture.workspace_commit(
        "lane",
        &[
            Change::Write("/new", b"2\n"),
            Change::Write("/saved", b"2\n"),
            Change::Write("/both", b"theirs\n"),
        ],
        105,
        || {},
    );
    let built = now();
    let conflicted = commit(&workspace);
    assert!(!committed(&conflicted), "{:?}", conflicted.history);
    let shown = ["/new", "/saved"].map(|path| time(&workspace, path));
    assert!(shown.iter().all(|time| *time > built), "{shown:?}");
    fixture.workspace_commit(
        "lane",
        &[
            Change::Mtime("/new", 300),
            Change::SaveOver("/saved", b"2\n"),
        ],
        106,
        || {},
    );
    live::change(&workspace, &[Change::SaveOver("/both", b"resolved\n")]);
    assert!(committed(&commit(&workspace)));
    assert_eq!(["/new", "/saved"].map(|path| time(&workspace, path)), shown);
    for path in ["/new", "/saved"] {
        fresh(&fixture, &workspace, path, built);
    }
    workspace.close().unwrap();
    fixture.cleanup();
}

/// The times one merge gives a large change are no reason to refuse the
/// Commit that meets them in the lane: only other changes count against
/// `LANE_MERGE_PATHS`.
#[test]
fn the_times_of_a_large_change_are_merged_in_the_lane() {
    let names: Vec<String> = (0..LANE_MERGE_PATHS + 100)
        .map(|n| format!("f{n}"))
        .collect();
    let mut files: Vec<(&str, &[u8])> = names.iter().map(|name| (&**name, &b"1\n"[..])).collect();
    files.push(("own", b"1\n"));
    let fixture = lane("merge-times-many", &files);
    let workspace = live::bind(&fixture, 100, "lane");
    live::change(&workspace, &[Change::Write("/own", b"2\n")]);
    let paths: Vec<String> = names.iter().map(|name| format!("/{name}")).collect();
    let merged = during(
        "lane",
        move |fixture| {
            let times: Vec<_> = paths.iter().map(|path| Change::Mtime(path, 300)).collect();
            fixture.workspace_commit("lane", &times, 101, || {});
        },
        &fixture,
        || commit(&workspace),
    );
    assert!(committed(&merged), "{:?}", merged.history);
    let report = merged.merge.expect("a merge ran");
    assert!(report.lane_paths >= Some(names.len()), "{report:?}");
    assert_eq!(time(&workspace, "/f7"), (300, 0));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A mode both sides changed is a conflict, reported by its path: such files
/// are looked up one at a time, so they count as changes and not as times.
#[test]
fn modes_changed_two_ways_count_against_the_lane_bound() {
    let names: Vec<String> = (0..=LANE_MERGE_PATHS).map(|n| format!("f{n}")).collect();
    let files: Vec<(&str, &[u8])> = names.iter().map(|name| (&**name, &b"1\n"[..])).collect();
    let fixture = lane("merge-times-modes", &files);
    let workspace = live::bind(&fixture, 109, "lane");
    let paths: Vec<String> = names.iter().map(|name| format!("/{name}")).collect();
    let modes = |mode| -> Vec<_> { paths.iter().map(|path| Change::Mode(path, mode)).collect() };
    live::change(&workspace, &modes(0o600));
    let theirs: Vec<(String, u32)> = paths.iter().map(|path| (path.clone(), 0o640)).collect();
    let refused = during(
        "lane",
        move |fixture| {
            let theirs: Vec<_> = theirs.iter().map(|(path, mode)| (&**path, *mode)).collect();
            fixture.chmods("lane", &theirs, 110);
        },
        &fixture,
        || workspace.commit_captured(&options()),
    );
    let failure = refused.expect_err("refused in the lane");
    assert!(
        matches!(failure.error, CommitError::LaneMerge { limit, .. }
            if limit == LANE_MERGE_PATHS as u64),
        "{failure:?}"
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A step that takes the head whole decides nothing, but its new content is
/// stamped, and that is held to `LANE_MERGE_PATHS` too: nothing is
/// published, and the next Commit merges the change before the lane.
#[test]
fn more_new_content_than_the_lane_bound_is_refused_and_then_committed() {
    let fixture = lane("merge-times-bound", &[("kept", b"1\n")]);
    let workspace = live::bind(&fixture, 102, "lane");
    fixture.workspace_commit("lane", &[Change::Mtime("/kept", 300)], 103, || {});
    let built = now();
    let refused = during(
        "lane",
        |fixture| {
            let changes = (0..=LANE_MERGE_PATHS)
                .map(|n| write(&format!("/new{n}"), "x\n"))
                .collect();
            fixture.apply("lane", changes);
        },
        &fixture,
        || workspace.commit_captured(&options()),
    );
    let failure = refused.expect_err("refused in the lane");
    assert!(
        matches!(failure.error, CommitError::LaneMerge { paths, limit }
            if paths == limit + 1 && limit == LANE_MERGE_PATHS as u64),
        "{failure:?}"
    );
    assert!(committed(&commit(&workspace)));
    fresh(&fixture, &workspace, "/new0", built);
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A folder swapped for a copy of itself is one change to the merge, but the
/// stamp compares every name below it: that is bounded in the lane too.
#[test]
fn a_swapped_folder_is_compared_within_the_lane_bound() {
    let fixture = lane("merge-times-swapped", &[("own", b"1\n")]);
    let names: Vec<String> = (0..8 * LANE_MERGE_PATHS + 1)
        .map(|n| format!("/a/f{n}"))
        .collect();
    let copies: Vec<String> = names
        .iter()
        .map(|name| name.replace("/a/", "/b/"))
        .collect();
    let all = names.iter().chain(&copies).map(|name| write(name, "x\n"));
    fixture.apply("lane", all.collect());
    let workspace = live::bind(&fixture, 107, "lane");
    live::change(&workspace, &[Change::Write("/own", b"2\n")]);
    fixture.apply("lane", vec![write("/other", "1\n")]);
    let refused = during(
        "lane",
        |fixture| {
            fixture.apply("lane", vec![rename("/a", "/old"), rename("/b", "/a")]);
        },
        &fixture,
        || workspace.commit_captured(&options()),
    );
    let failure = refused.expect_err("refused in the lane");
    assert!(
        matches!(failure.error, CommitError::LaneMerge { paths, limit }
            if paths > limit && limit == 8 * LANE_MERGE_PATHS as u64),
        "{failure:?}"
    );
    assert!(committed(&commit(&workspace)));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// What `/.lww` governs is derived output: made fresh, it would hide the
/// source that changed beside it. It keeps its time, and one from the
/// future is set just before the merge.
#[test]
fn derived_output_is_never_made_newer_than_the_source() {
    let fixture = lane(
        "merge-times-derived",
        &[
            (".lww", b"*.o\n"),
            ("a.rs", b"1\n"),
            ("a.o", b"1\n"),
            ("b.o", b"1\n"),
        ],
    );
    let workspace = live::bind(&fixture, 95, "lane");
    let future = now().0 + 1_000;
    fixture.workspace_commit(
        "lane",
        &[
            Change::Write("/a.rs", b"2\n"),
            Change::Write("/a.o", b"2\n"),
            Change::Write("/b.o", b"2\n"),
            Change::Mtime("/b.o", future),
        ],
        96,
        || {},
    );
    let built = now();
    assert!(committed(&commit(&workspace)));
    fresh(&fixture, &workspace, "/a.rs", built);
    assert_eq!(time(&workspace, "/a.o"), EDITED);
    assert!(time(&workspace, "/b.o") < time(&workspace, "/a.rs"));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A source stamped in the future (another machine's clock) still moves
/// forward when a merge changes it.
#[test]
fn a_changed_file_from_the_future_moves_forward() {
    let fixture = lane("merge-times-future", &[("a.rs", b"1\n")]);
    let workspace = live::bind(&fixture, 97, "lane");
    let future = now().0 + 1_000;
    fixture.workspace_commit(
        "lane",
        &[
            Change::Write("/a.rs", b"2\n"),
            Change::Mtime("/a.rs", future),
        ],
        98,
        || {},
    );
    assert!(committed(&commit(&workspace)));
    fresh(&fixture, &workspace, "/a.rs", (future, 0));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A `file` call merges through a private Workspace nobody builds in: only
/// a file it merged line by line is new, and what others committed keeps
/// the time they gave it, so their `--unchanged-since` guards still hold.
#[test]
fn a_file_call_stamps_only_what_it_merged_itself() {
    let fixture = lane(
        "merge-times-files",
        &[("both.rs", BOTH), ("head.rs", b"1\n")],
    );
    let built = now();
    during(
        "removals",
        |fixture| {
            fixture.workspace_commit(
                "lane",
                &[
                    Change::Write("/both.rs", THEIRS),
                    Change::Write("/head.rs", b"2\n"),
                ],
                99,
                || {},
            );
        },
        &fixture,
        || fixture.apply("lane", vec![write("/both.rs", OURS)]),
    );
    assert_eq!(
        live::committed(&fixture, "lane", "/both.rs").as_deref(),
        Some("ONE\ntwo\nthree\nfour\nFIVE\n")
    );
    assert!(head_time(&fixture, "/both.rs") >= millis(built));
    assert_eq!(head_time(&fixture, "/head.rs"), millis(EDITED));
    fixture.cleanup();
}
