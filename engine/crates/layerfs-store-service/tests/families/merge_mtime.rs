use crate::support::{operation, write, Change, Fixture};
use layerfs_protocol::sdk::SdkValue;
use std::{
    fs, thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn stat(fixture: &Fixture, branch: &str, path: &str) -> SdkValue {
    fixture.call(
        "file.stat",
        vec![("branch", text(branch)), ("path", text(path))],
    )
}

fn time(fixture: &Fixture, branch: &str, path: &str) -> i64 {
    stat(fixture, branch, path).get_int("modifiedMs").unwrap()
}

fn merge(fixture: &Fixture, into: Option<&str>) -> SdkValue {
    let mut fields = vec![("branch", text("a")), ("with", text("b"))];
    if let Some(into) = into {
        fields.push(("name", text(into)));
    }
    fixture.call("branch.merge", fields)
}

fn commit(fixture: &Fixture, answer: &SdkValue) -> SdkValue {
    fixture.call(
        "commit.get",
        vec![("commit", text(answer.get_text("commit").unwrap()))],
    )
}

#[test]
fn branch_merge_stamps_only_changed_file_content() {
    let fixture = Fixture::new("branch-merge-mtime", |source| {
        fs::write(source.join("lib.rs"), "pub const VALUE: u32 = 1;\n").unwrap();
        fs::write(source.join("unchanged"), "same\n").unwrap();
        2
    });
    fixture.fork("a");
    fixture.fork("b");

    fixture.apply("b", vec![write("/lib.rs", "pub const VALUE: u32 = 2;\n")]);
    let incoming = time(&fixture, "b", "/lib.rs");
    thread::sleep(Duration::from_millis(10));
    let build_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!(incoming < build_time);
    // Force a divergent merge, with the source file unchanged on A.
    fixture.apply("a", vec![write("/build-note", "A advanced independently")]);
    let unchanged = time(&fixture, "a", "/unchanged");

    let answer = merge(&fixture, None);
    let merge_time = commit(&fixture, &answer).get_int("createdMs").unwrap();
    let merged = time(&fixture, "a", "/lib.rs");

    assert_eq!(time(&fixture, "a", "/unchanged"), unchanged);
    assert_eq!(time(&fixture, "b", "/lib.rs"), incoming);
    assert!(merge_time >= build_time);
    assert_eq!(
        merged, merge_time,
        "changed source must be newer than a warm build (B={incoming}, build={build_time}, merge={merge_time})"
    );
    fixture.cleanup();
}

#[test]
fn a_content_advance_stamps_the_new_branch_and_materializes_whiteouts() {
    let fixture = Fixture::new("advance-merge-mtime", |source| {
        fs::write(source.join("hidden"), "pre-frontier\n").unwrap();
        fs::write(source.join("kept"), "kept\n").unwrap();
        2
    });
    fixture.fork("a");
    fixture.fork("b");
    fixture.workspace_commit("b", &[Change::Create("/new", b"new\n")], 80, || {});
    fixture.call("project.hide_path", vec![("path", text("/hidden"))]);

    let answer = merge(&fixture, Some("result"));
    assert!(!answer.get_bool("fastForward"));
    let record = commit(&fixture, &answer);
    assert_eq!(record.get_text("via"), Some("merge"));
    assert_eq!(
        time(&fixture, "result", "/new"),
        record.get_int("createdMs").unwrap()
    );
    assert_eq!(
        time(&fixture, "result", "/kept"),
        time(&fixture, "a", "/kept")
    );
    assert_ne!(
        time(&fixture, "result", "/new"),
        time(&fixture, "b", "/new")
    );

    let refusal = fixture
        .try_call(
            "file.stat",
            vec![("branch", text("result")), ("path", text("/hidden"))],
        )
        .unwrap_err();
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");
    let refusal = fixture
        .try_call(
            "file.stat",
            vec![("branch", text("a")), ("path", text("/new"))],
        )
        .unwrap_err();
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");
    fixture.cleanup();
}

#[test]
fn identical_file_bytes_keep_the_destination_time_but_receive_the_incoming_mode() {
    let fixture = Fixture::new("same-merge-mtime", |source| {
        fs::write(source.join("source"), "base\n").unwrap();
        1
    });
    fixture.fork("a");
    fixture.fork("b");
    fixture.workspace_commit(
        "a",
        &[
            Change::Write("/source", b"same\n"),
            Change::Mtime("/source", 456),
        ],
        81,
        || {},
    );
    fixture.workspace_commit(
        "b",
        &[
            Change::Write("/source", b"same\n"),
            Change::Mode("/source", 0o600),
        ],
        82,
        || {},
    );
    let unchanged = time(&fixture, "a", "/source");
    assert_ne!(time(&fixture, "b", "/source"), unchanged);

    merge(&fixture, None);
    let file = stat(&fixture, "a", "/source");
    assert_eq!(file.get_int("modifiedMs"), Some(unchanged));
    assert_eq!(file.get_int("mode"), Some(0o600));
    fixture.cleanup();
}

#[test]
fn a_rename_over_an_existing_file_stamps_the_shared_inode() {
    let fixture = Fixture::new("replace-merge-mtime", |source| {
        fs::write(source.join("old"), "old\n").unwrap();
        fs::write(source.join("new"), "new\n").unwrap();
        fs::hard_link(source.join("new"), source.join("alias")).unwrap();
        3
    });
    fixture.fork("a");
    fixture.fork("b");
    fixture.apply(
        "b",
        vec![
            operation("rm", "/old"),
            SdkValue::map([
                ("op", text("mv")),
                ("from", text("/new")),
                ("to", text("/old")),
            ]),
        ],
    );

    let answer = merge(&fixture, None);
    let merge_time = commit(&fixture, &answer).get_int("createdMs").unwrap();
    let target = stat(&fixture, "a", "/old");
    let alias = stat(&fixture, "a", "/alias");
    assert_eq!(target.get_int("inode"), alias.get_int("inode"));
    assert_eq!(target.get_int("modifiedMs"), Some(merge_time));
    assert_eq!(alias.get_int("modifiedMs"), Some(merge_time));
    fixture.cleanup();
}

#[test]
fn metadata_only_advances_keep_the_incoming_node_and_its_explicit_time() {
    let fixture = Fixture::new("metadata-fast-forward", |source| {
        fs::write(source.join("source"), "same\n").unwrap();
        1
    });
    fixture.fork("a");
    fixture.fork("b");
    let changes = [
        Change::Mode("/source", 0o600),
        Change::Mtime("/source", 456),
    ];
    let update = fixture.workspace_commit("b", &changes, 83, || {});
    let Some(layerfs_history::CommitOutcome::Committed { record, .. }) = update.history else {
        panic!("mode and mtime change did not commit");
    };
    assert_ne!(time(&fixture, "a", "/source"), 456_000);

    let answer = merge(&fixture, None);
    assert!(answer.get_bool("fastForward"));
    assert_eq!(
        answer.get_text("commit"),
        Some(record.id.to_string().as_str())
    );
    let file = stat(&fixture, "a", "/source");
    assert_eq!(file.get_int("modifiedMs"), Some(456_000));
    assert_eq!(file.get_int("mode"), Some(0o600));
    fixture.cleanup();
}

#[test]
fn rebinding_directories_stamps_files_whose_contents_changed_at_their_paths() {
    let fixture = Fixture::new("swap-merge-mtime", |source| {
        for name in ["left", "right"] {
            fs::create_dir_all(source.join(name).join("inner")).unwrap();
            fs::write(source.join(name).join("inner/source"), name).unwrap();
        }
        6
    });
    fixture.fork("a");
    fixture.fork("b");
    let changes = [("/left", "/tmp"), ("/right", "/left"), ("/tmp", "/right")].map(|(from, to)| {
        SdkValue::map([("op", text("mv")), ("from", text(from)), ("to", text(to))])
    });
    fixture.apply("b", Vec::from(changes));

    let answer = merge(&fixture, None);
    let merge_time = commit(&fixture, &answer).get_int("createdMs").unwrap();
    for (name, content) in [("left", "right"), ("right", "left")] {
        let path = format!("/{name}/inner/source");
        let source = fixture.call(
            "file.read",
            vec![("branch", text("a")), ("path", text(&path))],
        );
        assert_eq!(source.get_text("text"), Some(content));
        assert_eq!(time(&fixture, "a", &path), merge_time);
    }
    fixture.cleanup();
}

#[test]
fn divergent_merge_stamps_ours_source_newer_than_theirs_lww_artifact() {
    let fixture = Fixture::new("symmetric-mtime-a-merges-b", |source| {
        fs::write(source.join(".lww"), "*.o\n").unwrap();
        fs::write(source.join("common.h"), "#define FACTOR 2\n").unwrap();
        fs::write(
            source.join("mod_2.c"),
            "int tag(void) { return 10 * FACTOR; }\n",
        )
        .unwrap();
        fs::write(source.join("mod_2.o"), "old-obj-base").unwrap();
        fs::write(source.join("cached.o"), "untouched-obj").unwrap();
        5
    });
    fixture.fork("a");
    fixture.fork("b");

    // A (destination) edits the shared header first.
    fixture.apply("a", vec![write("/common.h", "#define FACTOR 3\n")]);
    let hdr_a_before = time(&fixture, "a", "/common.h");
    let cached_before = time(&fixture, "a", "/cached.o");
    thread::sleep(Duration::from_millis(15));

    // B (incoming) edits mod_2.c and compiles stale mod_2.o later against the old header.
    fixture.apply(
        "b",
        vec![
            write("/mod_2.c", "int tag(void) { return 25 * FACTOR; }\n"),
            write("/mod_2.o", "stale-obj-from-b"),
        ],
    );
    let obj_b = time(&fixture, "b", "/mod_2.o");
    assert!(obj_b > hdr_a_before);

    // A <- B: common.h (ours) must be strictly newer than mod_2.o (theirs, /.lww),
    // while unrelated cached.o keeps its original mtime.
    let answer = merge(&fixture, None);
    let merge_time = commit(&fixture, &answer).get_int("createdMs").unwrap();
    let hdr_after = time(&fixture, "a", "/common.h");
    let src_after = time(&fixture, "a", "/mod_2.c");
    let obj_after = time(&fixture, "a", "/mod_2.o");

    assert_eq!(hdr_after, merge_time);
    assert_eq!(src_after, merge_time);
    assert!(
        hdr_after > obj_after,
        "ours header ({hdr_after}) must be strictly newer than incoming /.lww artifact ({obj_after})"
    );
    assert_eq!(time(&fixture, "a", "/cached.o"), cached_before);
    fixture.cleanup();
}

#[test]
fn divergent_merge_stamps_theirs_source_newer_than_ours_lww_artifact() {
    let fixture = Fixture::new("symmetric-mtime-b-merges-a", |source| {
        fs::write(source.join(".lww"), "*.o\n").unwrap();
        fs::write(source.join("common.h"), "#define FACTOR 2\n").unwrap();
        fs::write(
            source.join("mod_2.c"),
            "int tag(void) { return 10 * FACTOR; }\n",
        )
        .unwrap();
        fs::write(source.join("mod_2.o"), "old-obj-base").unwrap();
        4
    });
    fixture.fork("a");
    fixture.fork("b");

    // B edits header first; A compiles stale mod_2.o later.
    fixture.apply("b", vec![write("/common.h", "#define FACTOR 3\n")]);
    thread::sleep(Duration::from_millis(15));
    fixture.apply(
        "a",
        vec![
            write("/mod_2.c", "int tag(void) { return 25 * FACTOR; }\n"),
            write("/mod_2.o", "stale-obj-from-a"),
        ],
    );

    // A <- B (where A has stale mod_2.o and B has new common.h).
    let answer = merge(&fixture, None);
    let merge_time = commit(&fixture, &answer).get_int("createdMs").unwrap();
    let hdr_after = time(&fixture, "a", "/common.h");
    let obj_after = time(&fixture, "a", "/mod_2.o");

    assert_eq!(hdr_after, merge_time);
    assert!(
        hdr_after > obj_after,
        "incoming header ({hdr_after}) must be strictly newer than ours /.lww artifact ({obj_after})"
    );
    fixture.cleanup();
}

#[test]
fn merge_clock_advances_past_future_skewed_artifact_mtime() {
    let fixture = Fixture::new("clock-skew-merge-mtime", |source| {
        fs::write(source.join(".lww"), "*.o\n").unwrap();
        fs::write(source.join("common.h"), "#define FACTOR 2\n").unwrap();
        fs::write(source.join("mod_2.o"), "old-obj-base").unwrap();
        fs::write(source.join("cached.o"), "untouched-obj").unwrap();
        4
    });
    fixture.fork("a");
    fixture.fork("b");

    let cached_before = time(&fixture, "a", "/cached.o");
    fixture.apply("a", vec![write("/common.h", "#define FACTOR 3\n")]);

    // Simulate a remote worker whose clock is +5 seconds ahead of the merging host.
    let future_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 5;
    fixture.workspace_commit(
        "b",
        &[
            Change::Write("/mod_2.o", b"skewed-stale-obj"),
            Change::Mtime("/mod_2.o", future_sec),
        ],
        84,
        || {},
    );

    let answer = merge(&fixture, None);
    let merge_time = commit(&fixture, &answer).get_int("createdMs").unwrap();
    let hdr_after = time(&fixture, "a", "/common.h");
    let obj_after = time(&fixture, "a", "/mod_2.o");

    assert_eq!(hdr_after, merge_time);
    assert!(
        hdr_after > future_sec * 1000,
        "merge clock ({hdr_after}) must advance past skewed artifact ({}ms)",
        future_sec * 1000
    );
    assert!(
        hdr_after > obj_after,
        "changed header ({hdr_after}) must be strictly newer than skewed /.lww artifact ({obj_after})"
    );
    assert_eq!(time(&fixture, "a", "/cached.o"), cached_before);
    fixture.cleanup();
}
