//! Cargo-sized merge diagnostics must use the normal bounded control encoder.
use layerfs_content::merge::{Conflict, ConflictKind, Hunk, LwwDecision};
use layerfs_protocol::{
    daemon::{Answer, ConflictReport, Reply},
    sdk::{conflicts, conflicts_truncated, lww, lww_truncated, SdkValue},
};

#[test]
fn cargo_lww_result_fits_the_unchanged_control_frame() {
    let decisions: Vec<_> = (0..700)
        .map(|index| LwwDecision {
            path: format!(
                "/target/debug/.fingerprint/long-package-name-{index:016x}/output-build-script-build"
            ),
            kept_ours: index % 2 == 0,
            deleted: false,
            rule: "target/".into(),
        })
        .collect();
    let answer = Answer {
        id: 2,
        reply: Reply::Sdk(SdkValue::map([
            ("kind", SdkValue::text("Merged")),
            ("lww", lww(&decisions)),
            ("lwwTruncated", SdkValue::Bool(lww_truncated(&decisions))),
        ])),
    };
    let bytes = answer
        .encode()
        .expect("Cargo-sized diagnostics must not lose a completed merge reply");
    assert_eq!(Answer::decode(&bytes).unwrap(), answer);
    assert!(lww_truncated(&decisions));
    assert!(bytes.len() < 16 * 1024);
}

#[test]
fn many_multibyte_conflict_paths_fit_beside_generated_decisions() {
    let conflicts_input: Vec<_> = (0..900)
        .map(|index| Conflict {
            path: format!("/source/{index}/{}", "界".repeat(64)),
            kind: ConflictKind::Binary,
            hunks: Vec::new(),
        })
        .collect();
    let answer = Answer {
        id: 2,
        reply: Reply::Sdk(SdkValue::map([
            ("conflicts", conflicts(&conflicts_input)),
            (
                "conflictsTruncated",
                SdkValue::Bool(conflicts_truncated(&conflicts_input)),
            ),
        ])),
    };
    let bytes = answer
        .encode()
        .expect("UTF-8 byte length, not character count, bounds the reply");
    assert_eq!(Answer::decode(&bytes).unwrap(), answer);
    assert!(conflicts_truncated(&conflicts_input));
    assert!(bytes.len() < 16 * 1024);
}

#[test]
fn oversized_hunks_are_explicit_and_small_conflicts_keep_exact_text() {
    let values = [Conflict {
        path: "/src/界.rs".into(),
        kind: ConflictKind::Content,
        hunks: vec![
            Hunk {
                line: 3,
                ours: vec!["left\n".into()],
                theirs: vec!["right\n".into()],
            },
            Hunk {
                line: 7,
                ours: vec!["界".repeat(16 * 1024)],
                theirs: vec!["right\n".into()],
            },
        ],
    }];
    let value = conflicts(&values);
    let SdkValue::List(items) = &value else {
        panic!("conflicts are a list")
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].get_int("blocks"), Some(2));
    assert!(items[0].get_bool("hunksOmitted"));
    assert!(!conflicts_truncated(&values));
    let SdkValue::List(hunks) = items[0].get("hunks").unwrap() else {
        panic!("hunks are a list")
    };
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].get_int("line"), Some(3));
    assert_eq!(
        hunks[0].get("ours"),
        Some(&SdkValue::List(vec![SdkValue::text("left\n")]))
    );
    let answer = Answer {
        id: 2,
        reply: Reply::Sdk(value),
    };
    assert_eq!(Answer::decode(&answer.encode().unwrap()).unwrap(), answer);
    assert!(!lww_truncated(&[]));
}

#[test]
fn conflict_reply_flags_clipped_hunk_lines() {
    let ascii = "a".repeat(4096);
    let utf8_prefix = "a".repeat(4095);
    for (ours, theirs, expected, truncated) in [
        (ascii.clone(), ascii.clone(), ascii.as_str(), false),
        (
            format!("{ascii}a"),
            format!("{ascii}b"),
            ascii.as_str(),
            true,
        ),
        (
            format!("{utf8_prefix}é"),
            format!("{utf8_prefix}ê"),
            utf8_prefix.as_str(),
            true,
        ),
    ] {
        let answer = Answer {
            id: 2,
            reply: Reply::Conflict(Box::new(ConflictReport {
                head: None,
                base: None,
                markers: false,
                conflict_count: 1,
                markers_written: 1,
                conflicts: vec![Conflict {
                    path: "/src/file.txt".into(),
                    kind: ConflictKind::Content,
                    hunks: vec![Hunk {
                        line: 1,
                        ours: vec![ours],
                        theirs: vec![theirs],
                    }],
                }],
                lww: Vec::new(),
                written: Vec::new(),
                truncated: false,
            })),
        };
        let decoded = Answer::decode(&answer.encode().unwrap()).unwrap();
        let Reply::Conflict(report) = decoded.reply else {
            panic!("expected a conflict reply");
        };
        assert_eq!(report.truncated, truncated);
        assert_eq!(report.conflicts[0].hunks[0].ours, [expected]);
        assert_eq!(report.conflicts[0].hunks[0].theirs, [expected]);
    }
}

/// One control record's most bytes (`u16::MAX - 16`).
const RECORD: usize = u16::MAX as usize - 16;

fn hunk(index: usize) -> Hunk {
    let line = |side: char, k: usize| format!("{side}{}", "x".repeat(39 - (index + k) % 7));
    Hunk {
        line: index * 4 + 1,
        ours: (0..3).map(|k| line('a', k)).collect(),
        theirs: (0..3).map(|k| line('b', k)).collect(),
    }
}

fn conflict_answer(conflicts: Vec<Conflict>, written: Vec<String>) -> Answer {
    let (conflict_count, markers_written) = ConflictReport::totals(&conflicts);
    Answer {
        id: 7,
        reply: Reply::Conflict(Box::new(ConflictReport {
            head: None,
            base: None,
            markers: false,
            conflict_count,
            markers_written,
            conflicts,
            lww: Vec::new(),
            written,
            truncated: false,
        })),
    }
}

/// Encodes within one record and decodes back to a conflict report.
fn round_trip(answer: &Answer) -> ConflictReport {
    let bytes = answer
        .encode()
        .expect("a conflict report the merge can produce must encode");
    assert!(bytes.len() <= RECORD, "{} bytes", bytes.len());
    let Reply::Conflict(report) = Answer::decode(&bytes).unwrap().reply else {
        panic!("expected a conflict reply");
    };
    *report
}

#[test]
fn a_conflict_with_more_hunks_than_fit_keeps_the_first_and_says_truncated() {
    for count in [20, 300, 600, 1200] {
        let hunks: Vec<_> = (0..count).map(hunk).collect();
        let answer = conflict_answer(
            vec![Conflict {
                path: "/project/generated.config".into(),
                kind: ConflictKind::Content,
                hunks: hunks.clone(),
            }],
            Vec::new(),
        );
        let report = round_trip(&answer);
        let kept = &report.conflicts[0].hunks;
        assert_eq!(kept[..], hunks[..kept.len()], "{count} hunks");
        assert_eq!(report.truncated, kept.len() < count, "{count} hunks");
        if report.truncated {
            // The next hunk (under 300 bytes) did not fit: the record is
            // full but for the encoder's 1,024-byte trailer room.
            let bytes = answer.encode().unwrap().len();
            assert!(bytes + 300 > RECORD - 1024, "{count} hunks: {bytes} bytes");
        }
    }
}

#[test]
fn many_conflicting_files_with_hunks_fit_one_record() {
    // A Cargo target merged against another build of it (#689): thousands
    // of conflicting files, each with a few hunks.
    let conflicts: Vec<_> = (0..3000)
        .map(|index| Conflict {
            path: format!(
                "/target/debug/.fingerprint/long-package-name-{index:016x}/output-build-script-build"
            ),
            kind: ConflictKind::Content,
            hunks: (0..3).map(hunk).collect(),
        })
        .collect();
    let written: Vec<_> = (0..3000)
        .map(|index| format!("/target/debug/deps/liblong_package_name-{index:016x}.rmeta"))
        .collect();
    let report = round_trip(&conflict_answer(conflicts.clone(), written));
    assert!(report.truncated);
    assert!(!report.conflicts.is_empty() && report.conflicts.len() < conflicts.len());
    for (kept, original) in report.conflicts.iter().zip(&conflicts) {
        assert_eq!(kept.path, original.path);
        assert_eq!(kept.hunks[..], original.hunks[..kept.hunks.len()]);
    }
}

/// Each kind keeps its value on the wire; `too_large` (#1265) is the ninth
/// and `attribute` (#1395) the tenth. A reader older than either refuses a
/// report holding it (`conflict kind`).
#[test]
fn every_conflict_kind_round_trips_too_large_included() {
    let kinds = [
        ConflictKind::Content,
        ConflictKind::AddAdd,
        ConflictKind::ModifyDelete,
        ConflictKind::DeleteModify,
        ConflictKind::Type,
        ConflictKind::Binary,
        ConflictKind::Markers,
        ConflictKind::Mode,
        ConflictKind::TooLarge,
        ConflictKind::Attribute,
    ];
    let conflicts: Vec<_> = kinds
        .iter()
        .enumerate()
        .map(|(index, &kind)| Conflict {
            path: format!("/kind/{index}"),
            kind,
            hunks: Vec::new(),
        })
        .collect();
    let report = round_trip(&conflict_answer(conflicts, Vec::new()));
    assert!(!report.truncated);
    let read: Vec<_> = report
        .conflicts
        .iter()
        .map(|conflict| conflict.kind)
        .collect();
    assert_eq!(read, kinds);
}

#[test]
fn many_files_of_ten_hunks_and_paths_without_hunks_fit_one_record() {
    for (files, hunks, kind) in [
        (60, 10, ConflictKind::Content),
        (12_000, 0, ConflictKind::Binary),
    ] {
        let conflicts: Vec<_> = (0..files)
            .map(|index| Conflict {
                path: format!("/src/module_{index:05}/file.rs"),
                kind,
                hunks: (0..hunks).map(hunk).collect(),
            })
            .collect();
        let report = round_trip(&conflict_answer(conflicts, Vec::new()));
        assert!(report.truncated, "{files} files");
    }
}

#[test]
fn a_clipped_delete_hunk_still_counts_as_a_marked_path() {
    let conflict = Conflict {
        path: "/deleted".into(),
        kind: ConflictKind::ModifyDelete,
        hunks: vec![Hunk {
            line: 1,
            ours: vec!["x".repeat(4096); 18],
            theirs: vec![],
        }],
    };
    let report = round_trip(&conflict_answer(vec![conflict], vec![]));
    assert!(report.truncated);
    assert!(report.conflicts[0].hunks.is_empty());
    assert_eq!(report.conflict_count, 1);
    assert_eq!(report.markers_written, 1);
    let mut inconsistent = report;
    inconsistent.conflicts[0].kind = ConflictKind::Content;
    inconsistent.markers_written = 0;
    let answer = Answer {
        id: 3,
        reply: Reply::Conflict(Box::new(inconsistent)),
    };
    assert!(Answer::decode(&answer.encode().unwrap()).is_err());
}

#[test]
fn invalid_merge_totals_are_refused() {
    let answer = conflict_answer(
        vec![Conflict {
            path: "/binary".into(),
            kind: ConflictKind::Binary,
            hunks: vec![],
        }],
        vec![],
    );
    let bytes = answer.encode().unwrap();
    let pos = bytes.len() - 16;
    for (conflicts, marked) in [(0u64, 0u64), (2, 0), (1, 1), (1, 2), (u64::MAX, 0)] {
        let mut wrong = bytes.clone();
        wrong[pos..pos + 8].copy_from_slice(&conflicts.to_be_bytes());
        wrong[pos + 8..].copy_from_slice(&marked.to_be_bytes());
        assert!(Answer::decode(&wrong).is_err());
    }
}

#[test]
fn merged_total_must_cover_the_prefix_and_fit_an_sdk_integer() {
    use layerfs_protocol::daemon::MergedCommit;
    let merge = MergedCommit {
        from: None,
        head: None,
        lww_count: 1,
        lww: vec![LwwDecision {
            path: "/one".to_owned(),
            rule: "*".to_owned(),
            kept_ours: true,
            deleted: false,
        }],
    };
    let reply = Reply::Committed {
        outcome: layerfs_history::CommitOutcome::UpToDate {
            head: None,
            root: layerfs_content::ObjectId::for_bytes(b"root"),
        },
        merged: Some(Box::new(merge)),
        folded: false,
    };
    let mut bytes = Answer { id: 1, reply }.encode().unwrap();
    let pos = bytes.len() - 8;
    for count in [0, u64::MAX] {
        bytes[pos..].copy_from_slice(&count.to_be_bytes());
        assert!(Answer::decode(&bytes).is_err());
    }
}

#[test]
fn remaining_markers_count_each_fallback_path_once() {
    let paths = ["/a".to_owned(), "/a".to_owned(), "/b".to_owned()];
    let report = ConflictReport::remaining_markers(None, &paths);
    let decoded = round_trip(&Answer {
        id: 2,
        reply: Reply::Conflict(Box::new(report)),
    });
    assert!(decoded.markers && !decoded.truncated);
    assert_eq!((decoded.conflict_count, decoded.markers_written), (2, 0));
    let names: Vec<_> = decoded.conflicts.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(names, ["/a", "/b"]);
}
