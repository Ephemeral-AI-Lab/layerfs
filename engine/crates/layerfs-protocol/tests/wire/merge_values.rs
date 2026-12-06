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

/// A Commit whose Branch head moved answers one Conflict reply carrying every
/// conflicting hunk (layerfs#689). The hunk list is bounded by the record like
/// every other list in the report: hunks are written while they fit and
/// `truncated` says some were left out. Before the bound, one list that did not
/// fit made `Writer::put` fail with "control record limit", the daemon closed
/// the control connection and the caller lost the report and the conflicted
/// paths.
fn hunk_report(hunks: usize, lines: usize, width: usize) -> ConflictReport {
    let lines = |fill: char, base: usize| -> Vec<String> {
        (0..lines)
            .map(|k| format!("{fill}{}", "x".repeat(width - 1 - (base + k) % 7)))
            .collect()
    };
    ConflictReport {
        head: None,
        base: None,
        markers: false,
        conflicts: vec![Conflict {
            path: "/project/generated.config".into(),
            kind: ConflictKind::Content,
            hunks: (0..hunks)
                .map(|index| Hunk {
                    line: index * 4 + 1,
                    ours: lines('a', index),
                    theirs: lines('b', index),
                })
                .collect(),
        }],
        lww: Vec::new(),
        written: Vec::new(),
        truncated: false,
    }
}

#[test]
fn a_small_conflict_reply_keeps_every_hunk() {
    let answer = Answer {
        id: 7,
        reply: Reply::Conflict(Box::new(hunk_report(20, 3, 40))),
    };
    let bytes = answer.encode().expect("a 20-hunk report fits one record");
    let Reply::Conflict(report) = Answer::decode(&bytes).unwrap().reply else {
        panic!("expected a conflict reply");
    };
    assert!(!report.truncated);
    assert_eq!(report.conflicts[0].hunks.len(), 20);
    assert_eq!(report.conflicts[0].hunks[19].line, 77);
}

#[test]
fn an_oversized_conflict_reply_is_truncated_and_says_so() {
    for hunks in [400usize, 600, 1200] {
        let answer = Answer {
            id: 7,
            reply: Reply::Conflict(Box::new(hunk_report(hunks, 3, 40))),
        };
        let bytes = answer
            .encode()
            .unwrap_or_else(|error| panic!("encoder refused a {hunks}-hunk report: {error}"));
        assert!(bytes.len() <= u16::MAX as usize - 16);
        let Reply::Conflict(report) = Answer::decode(&bytes).unwrap().reply else {
            panic!("expected a conflict reply");
        };
        assert!(report.truncated, "{hunks} hunks did not report truncation");
        let kept = report.conflicts[0].hunks.len();
        assert!(kept > 0 && kept < hunks, "{hunks} hunks kept {kept}");
        assert_eq!(
            report.conflicts[0].hunks[0].line, 1,
            "the first hunks are kept in order"
        );
    }
}

#[test]
fn a_many_file_conflict_reply_is_truncated_and_says_so() {
    let template = hunk_report(10, 3, 40);
    let hunks = template.conflicts[0].hunks.clone();
    let mut report = hunk_report(0, 3, 40);
    report.conflicts = (0..60)
        .map(|file| Conflict {
            path: format!("/project/file-{file:02}.conf"),
            kind: ConflictKind::Content,
            hunks: hunks.clone(),
        })
        .collect();
    let answer = Answer {
        id: 7,
        reply: Reply::Conflict(Box::new(report)),
    };
    let bytes = answer.encode().expect("a 60-file, 600-hunk report encodes");
    assert!(bytes.len() <= u16::MAX as usize - 16);
    let Reply::Conflict(report) = Answer::decode(&bytes).unwrap().reply else {
        panic!("expected a conflict reply");
    };
    assert!(report.truncated);
    let kept: usize = report.conflicts.iter().map(|c| c.hunks.len()).sum();
    assert!(kept > 0 && kept < 600, "kept {kept}");
}
