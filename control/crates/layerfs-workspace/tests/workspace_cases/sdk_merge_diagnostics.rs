//! The public SDK conversion exposes diagnostic omission without changing refusal.
use layerfs_content::merge::{Conflict, ConflictKind, LwwDecision};
use layerfs_protocol::daemon::ConflictReport;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::route::daemon::workspace::CommitReply;
use layerfs_workspace::machine::values;

#[test]
fn sdk_conflict_keeps_its_outcome_and_explicit_byte_window_flags() {
    let report = ConflictReport {
        head: None,
        base: None,
        markers: false,
        conflict_count: 900,
        markers_written: 0,
        conflicts: (0..900)
            .map(|index| Conflict {
                path: format!("/source/{index}/{}", "界".repeat(64)),
                kind: ConflictKind::Binary,
                hunks: Vec::new(),
            })
            .collect(),
        lww: (0..700)
            .map(|index| LwwDecision {
                path: format!("/target/debug/{index}/{}", "generated".repeat(20)),
                kept_ours: true,
                deleted: false,
                rule: "target/".into(),
            })
            .collect(),
        written: Vec::new(),
        truncated: false,
    };
    let error = values::commit(&CommitReply::Conflict(Box::new(report))).unwrap_err();
    assert_eq!(error.code, "Conflict");
    assert!(error.detail.get_bool("conflictsTruncated"));
    assert!(error.detail.get_bool("lwwTruncated"));
    assert!(!error.detail.get_bool("markers"));
    let SdkValue::List(paths) = error.detail.get("conflicts").unwrap() else {
        panic!("conflicts are a list")
    };
    assert!(!paths.is_empty());
    assert_eq!(
        paths[0].get_text("path"),
        Some(format!("/source/0/{}", "界".repeat(64)).as_str())
    );
    assert!(!paths[0].get_bool("hunksOmitted"));
    // flat beside the code: the first 20 paths and, as the list was cut,
    // the count of all
    let next = error.detail.get("next").expect("next fields");
    let SdkValue::List(shown) = next.get("conflicts").unwrap() else {
        panic!("conflicts are a list")
    };
    assert_eq!(shown.len(), 20);
    assert_eq!(next.get_int("conflicts_count"), Some(900));
}

/// A conflict list that was not cut answers no `conflicts_count`.
#[test]
fn an_uncut_conflict_list_has_no_count() {
    let report = ConflictReport {
        head: None,
        base: None,
        markers: false,
        conflict_count: 1,
        markers_written: 0,
        conflicts: vec![Conflict {
            path: "/a".to_owned(),
            kind: ConflictKind::Binary,
            hunks: Vec::new(),
        }],
        lww: Vec::new(),
        written: Vec::new(),
        truncated: false,
    };
    let error = values::commit(&CommitReply::Conflict(Box::new(report))).unwrap_err();
    let next = error.detail.get("next").expect("next fields");
    assert_eq!(
        next.get("conflicts"),
        Some(&SdkValue::List(vec![SdkValue::text("/a")]))
    );
    assert_eq!(next.get("conflicts_count"), None, "{next:?}");
}

fn through_wire(reply: layerfs_protocol::daemon::Reply) -> layerfs_protocol::daemon::Reply {
    use layerfs_protocol::daemon::Answer;
    let bytes = Answer { id: 1, reply }.encode().unwrap();
    Answer::decode(&bytes).unwrap().reply
}

#[test]
fn workspace_overwrite_total_survives_both_byte_windows() {
    use layerfs_history::CommitOutcome;
    use layerfs_protocol::daemon::{MergedCommit, Reply};
    for (count, folded, width) in [
        (0, false, 64),
        (20, false, 64),
        (21, true, 64),
        (110, false, 64),
        (700, false, 64),
        (700, true, 64),
        // Five 3,998-byte names fit the daemon record. Only four fit the SDK window.
        (5, false, 1331),
    ] {
        let merge = MergedCommit {
            lww_count: count,
            from: None,
            head: None,
            lww: (0..count)
                .map(|i| LwwDecision {
                    path: format!("/{i:04}{}", "界".repeat(width)),
                    rule: "*".into(),
                    kept_ours: true,
                    deleted: false,
                })
                .collect(),
        };
        let reply = Reply::Committed {
            outcome: CommitOutcome::UpToDate {
                head: None,
                root: layerfs_content::ObjectId::for_bytes(b"base"),
            },
            merged: Some(Box::new(merge)),
            folded,
        };
        let Reply::Committed {
            outcome,
            merged,
            folded: warning,
        } = through_wire(reply)
        else {
            panic!("lost Commit reply")
        };
        let received = merged.as_ref().unwrap().lww.len();
        if count == 700 {
            assert!(received < count);
        } else {
            assert_eq!(received, count);
        }
        let raw = values::commit(&CommitReply::Committed {
            outcome: Box::new(outcome),
            merged,
            folded: warning,
        })
        .unwrap();
        let answer = layerfs_workspace::answers::committed(&raw);
        let SdkValue::List(paths) = answer.get("overwritten").unwrap() else {
            panic!("missing paths")
        };
        let shown = if count == 5 { 4 } else { count.min(20) };
        assert_eq!(paths.len(), shown);
        assert_eq!(
            answer.get_int("overwritten_count"),
            (count > shown).then_some(count as i64)
        );
        assert_eq!(answer.get_text("warning").is_some(), folded);
    }
}

#[test]
fn workspace_conflict_totals_survive_omitted_paths() {
    use layerfs_protocol::daemon::Reply;
    for markers in [false, true] {
        let report = ConflictReport {
            head: None,
            base: None,
            markers,
            conflict_count: 900,
            markers_written: if markers { 0 } else { 450 },
            conflicts: (0..900)
                .map(|i| Conflict {
                    path: format!("/{i:04}{}", "界".repeat(68)),
                    kind: if markers {
                        ConflictKind::Markers
                    } else if i % 2 == 0 {
                        ConflictKind::Content
                    } else {
                        ConflictKind::Binary
                    },
                    hunks: Vec::new(),
                })
                .collect(),
            lww: Vec::new(),
            written: Vec::new(),
            truncated: false,
        };
        let Reply::Conflict(report) = through_wire(Reply::Conflict(Box::new(report))) else {
            panic!("lost conflict")
        };
        assert!(report.truncated && report.conflicts.len() < 900);
        let refusal = values::commit(&CommitReply::Conflict(report)).unwrap_err();
        let next = refusal.detail.get("next").unwrap();
        assert_eq!(next.get_int("conflicts_count"), Some(900));
        assert_eq!(
            refusal.detail.get_int("markersWritten"),
            Some(if markers { 0 } else { 450 })
        );
        assert!(refusal.message.contains("900 file(s)"));
    }
}

#[test]
fn content_and_mode_conflicts_count_as_one_file() {
    let conflicts: Vec<_> = [ConflictKind::Content, ConflictKind::Mode]
        .into_iter()
        .map(|kind| Conflict {
            path: "/one".into(),
            kind,
            hunks: vec![],
        })
        .collect();
    check_one_marked_file(conflicts, false);
}

#[test]
fn omitted_deletion_hunk_and_mode_on_one_path_keep_one_marker() {
    use layerfs_content::merge::Hunk;
    let conflicts = vec![
        Conflict {
            path: "/one".into(),
            kind: ConflictKind::ModifyDelete,
            hunks: vec![Hunk {
                line: 1,
                ours: vec!["a".repeat(4096); 16],
                theirs: vec![],
            }],
        },
        Conflict {
            path: "/one".into(),
            kind: ConflictKind::Mode,
            hunks: vec![],
        },
    ];
    check_one_marked_file(conflicts, true);
}

fn check_one_marked_file(conflicts: Vec<Conflict>, truncated: bool) {
    use layerfs_protocol::daemon::Reply;
    let (conflict_count, markers_written) = ConflictReport::totals(&conflicts);
    assert_eq!((conflict_count, markers_written), (1, 1));
    let report = ConflictReport {
        head: None,
        base: None,
        markers: false,
        conflicts,
        conflict_count,
        markers_written,
        lww: vec![],
        written: vec![],
        truncated: false,
    };
    let Reply::Conflict(report) = through_wire(Reply::Conflict(Box::new(report))) else {
        panic!("lost conflict");
    };
    assert_eq!(report.conflicts.len(), 2);
    assert_eq!(report.truncated, truncated);
    assert!(report.conflicts[0].hunks.is_empty());
    assert_eq!((report.conflict_count, report.markers_written), (1, 1));
    let refusal = values::commit(&CommitReply::Conflict(report)).unwrap_err();
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(
        next.get("conflicts"),
        Some(&SdkValue::List(vec![SdkValue::text("/one")]))
    );
    assert_eq!(next.get("conflicts_count"), None);
    assert!(refusal.message.contains("1 file(s) conflict"));
    assert_eq!(refusal.detail.get_int("markersWritten"), Some(1));
}
