//! The unmount guard's record file across a forced attempt (layerfs-project#136):
//! an attempt that changed nothing must leave the earlier record as it was.
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{
    AbortDisposition, CommitKnowledge, ControlCode, ControlRefusal, DetachDisposition, ForcedFacts,
    Request, TeardownCustody, TeardownStage, UnmountControl, WorkspaceToken,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::unmount_guard::{
    admits, begin_at, cancel, find_in, finish, forceable, repeat, retryable,
};
use layerfs_sandbox::{OperationCause, OperationFailure};
use layerfs_store::data::project::record::discovery;
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// A Sandbox folder with its `workspace/` subfolder, both private.
fn fixture(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-unmount-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    for path in [&dir, &workspace] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

fn record_file(dir: &Path) -> PathBuf {
    dir.join("workspace").join("01.unmount")
}

/// A completed record a force may replace: the daemon answered `Retained`
/// with its export still held at `Detach`.
fn completed() -> SdkValue {
    SdkValue::map([
        ("v", SdkValue::Int(1)),
        ("state", SdkValue::text("Retained")),
        ("startedMs", SdkValue::Int(7)),
        ("path", SdkValue::text("/w")),
        ("forced", SdkValue::Bool(false)),
        ("stage", SdkValue::text("Detach")),
        ("code", SdkValue::text("Failed")),
        ("message", SdkValue::text("detach not established")),
        ("detail", SdkValue::Null),
    ])
}

/// The same shape with another daemon stage, or with no stage at all (a send
/// or connect failure, or a refusal before any effect).
fn completed_at(stage: Option<&str>) -> SdkValue {
    let mut fields = Vec::new();
    for (name, value) in [
        ("v", SdkValue::Int(1)),
        ("state", SdkValue::text("Retained")),
        ("startedMs", SdkValue::Int(7)),
        ("path", SdkValue::text("/w")),
        ("forced", SdkValue::Bool(false)),
    ] {
        fields.push((name.to_owned(), value));
    }
    if let Some(stage) = stage {
        fields.push(("stage".to_owned(), SdkValue::text(stage)));
    }
    for (name, value) in [
        ("code", SdkValue::text("Failed")),
        ("message", SdkValue::text("detach not established")),
        ("detail", SdkValue::Null),
    ] {
        fields.push((name.to_owned(), value));
    }
    SdkValue::Map(fields)
}

fn refused(code: &str) -> SdkRefusal {
    SdkRefusal {
        code: code.into(),
        message: code.into(),
        detail: SdkValue::Null,
    }
}

/// The earlier record comes back exactly, and still answers as it did.
fn assert_restored(file: &Path, prior: &SdkValue) {
    let kept = discovery::load(file).unwrap();
    assert_eq!(kept.get_text("state"), prior.get_text("state"));
    assert_eq!(kept.get_text("code"), prior.get_text("code"));
    assert_eq!(kept.get("forced"), prior.get("forced"));
    assert_eq!(kept.get_int("startedMs"), prior.get_int("startedMs"));
    assert!(forceable(&kept), "the earlier record answers as it did");
}

#[test]
fn a_busy_force_keeps_the_record_it_replaced() {
    let dir = fixture("busy");
    let file = record_file(&dir);
    let prior = completed();
    discovery::save(&file, prior.clone()).unwrap();
    let attempt = begin_at(file.clone(), "/w", true).unwrap();
    assert_eq!(
        discovery::load(&file).unwrap().get_text("state"),
        Some("Unmounting")
    );
    finish(&attempt, "/w", &Err(refused("Busy")), false, false).unwrap();
    assert_restored(&file, &prior);
    drop(attempt);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_dirty_force_keeps_the_record_it_replaced() {
    let dir = fixture("dirty");
    let file = record_file(&dir);
    let prior = completed();
    discovery::save(&file, prior.clone()).unwrap();
    let attempt = begin_at(file.clone(), "/w", true).unwrap();
    finish(&attempt, "/w", &Err(refused("Dirty")), false, false).unwrap();
    assert_restored(&file, &prior);
    drop(attempt);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_call_that_sent_nothing_keeps_the_record_it_replaced() {
    let dir = fixture("cancel");
    let file = record_file(&dir);
    let prior = completed();
    discovery::save(&file, prior.clone()).unwrap();
    let attempt = begin_at(file.clone(), "/w", false).unwrap();
    cancel(&attempt).unwrap();
    assert_restored(&file, &prior);
    drop(attempt);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_first_attempt_that_does_not_run_leaves_no_record() {
    let dir = fixture("first");
    let file = record_file(&dir);
    let attempt = begin_at(file.clone(), "/w", false).unwrap();
    finish(&attempt, "/w", &Err(refused("Busy")), false, false).unwrap();
    assert!(!file.exists());
    drop(attempt);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Only the daemon's own `Retained(Detach)` answer is replaceable. A stage
/// another step stopped at, or a failure that never got a stage, is answered
/// as it stands: the daemon would refuse it, and `force` must not overwrite
/// the earlier answer with an attempt of its own.
#[test]
fn a_record_force_cannot_replace_keeps_its_answer() {
    for (label, stage) in [
        ("join", Some("Join")),
        ("revoke", Some("Revoke")),
        ("close", Some("Close")),
        ("abort", Some("Abort")),
        ("no-stage", None),
    ] {
        let value = completed_at(stage);
        assert!(!forceable(&value), "{label}: {value:?}");
        let answer = repeat(&value);
        let error = answer.expect_err("a retained record answers Retained");
        assert_eq!(error.code, "Failed");
        assert_eq!(error.detail.get_text("state"), Some("Retained"));
    }
}

/// The daemon's own answer carries the stage the record keeps: a `Retained`
/// reply becomes `Failed` with `detail.stage`, while a refusal or a lost
/// exchange has no stage at all.
#[test]
fn a_retained_answer_carries_its_stage_into_the_record() {
    let token = WorkspaceToken {
        workspace: WorkspaceId::from_authority([9; 32]).unwrap(),
        namespace: 3,
    };
    let failure = |stage: TeardownStage| {
        Box::new(OperationFailure {
            request: Request::Unmount(UnmountControl {
                token,
                discard: true,
            }),
            cause: OperationCause::Retained(Box::new(TeardownCustody {
                token,
                stage,
                detached: false,
                work: None,
                detail: "client unmount failed".into(),
                forced: None,
                force_admitted: true,
            })),
        })
    };
    let refusal = layerfs_sandbox::route::daemon::refusal::failure(failure(TeardownStage::Detach));
    assert_eq!(refusal.code, "Failed");
    assert_eq!(refusal.detail.get_text("stage"), Some("Detach"));
    assert!(!refusal.detail.get_bool("detached"));

    // The same record shape the attempt publishes: the stage it keeps is the
    // daemon's, so this one is forceable and a `Join` one is not.
    for (stage, forceable_stage) in [("Detach", true), ("Join", false)] {
        let dir = fixture(&format!("stage-{stage}"));
        let file = record_file(&dir);
        let attempt = begin_at(file.clone(), "/w", false).unwrap();
        finish(&attempt, "/w", &Err(refusal_at(stage)), false, false).unwrap();
        let kept = discovery::load(&file).unwrap();
        assert_eq!(kept.get_text("stage"), Some(stage));
        assert_eq!(forceable(&kept), forceable_stage, "{stage}: {kept:?}");
        drop(attempt);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A forced detach the kernel refused `EBUSY` (#538), or one that failed
/// otherwise (#1230): its record is sent again by a later unmount or force
/// instead of answered, while a stop with no forced facts, or the same stop
/// at another stage, keeps its answer. Every refusal keeps the custody's
/// own words in its message.
#[test]
fn a_forced_detach_refused_busy_is_sent_again() {
    let token = WorkspaceToken {
        workspace: WorkspaceId::from_authority([9; 32]).unwrap(),
        namespace: 3,
    };
    let failure = |stage: TeardownStage, detach: Option<DetachDisposition>| {
        Box::new(OperationFailure {
            request: Request::ForceUnmount {
                token,
                relinquish_unknown: false,
            },
            cause: OperationCause::Retained(Box::new(TeardownCustody {
                token,
                stage,
                detached: false,
                work: None,
                detail: "forced drain stopped".into(),
                forced: detach.map(|detach| ForcedFacts {
                    abort: AbortDisposition::Written,
                    detach,
                    commit: CommitKnowledge::Absent,
                    fenced: 0,
                }),
                force_admitted: detach.is_some() && stage == TeardownStage::Detach,
            })),
        })
    };
    let cases = [
        (
            "busy",
            TeardownStage::Detach,
            Some(DetachDisposition::Busy),
            true,
        ),
        (
            "failed",
            TeardownStage::Detach,
            Some(DetachDisposition::Failed),
            true,
        ),
        (
            "join",
            TeardownStage::Join,
            Some(DetachDisposition::Busy),
            false,
        ),
        ("unforced", TeardownStage::Detach, None, false),
    ];
    for (label, stage, detach, expected) in cases {
        let refusal = layerfs_sandbox::route::daemon::refusal::failure(failure(stage, detach));
        assert!(
            refusal.message.ends_with(": forced drain stopped"),
            "{label}: {refusal:?}"
        );
        let dir = fixture(&format!("retry-{label}"));
        let file = record_file(&dir);
        let attempt = begin_at(file.clone(), "/w", true).unwrap();
        finish(&attempt, "/w", &Err(refusal), false, false).unwrap();
        let kept = discovery::load(&file).unwrap();
        assert_eq!(retryable(&kept), expected, "{label}: {kept:?}");
        assert_eq!(admits(&kept, false), expected, "{label}: {kept:?}");
        // Already forced: no second force replaces it, only the retry.
        assert!(!forceable(&kept), "{label}: {kept:?}");
        assert_eq!(admits(&kept, true), expected, "{label}: {kept:?}");
        drop(attempt);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The advice names a later `--force` only when the daemon admits one
/// (#1242). The same forced facts describe custody the daemon keeps until it
/// exits (an NFS client unmount killed at its deadline, a FUSE detach that
/// failed, a teardown that panicked): there the advice is not to resend.
#[test]
fn the_advice_names_a_later_force_only_when_the_daemon_admits_one() {
    let token = WorkspaceToken {
        workspace: WorkspaceId::from_authority([9; 32]).unwrap(),
        namespace: 3,
    };
    let message = |stage: TeardownStage, detach: Option<DetachDisposition>, admitted: bool| {
        layerfs_sandbox::route::daemon::refusal::failure(Box::new(OperationFailure {
            request: Request::ForceUnmount {
                token,
                relinquish_unknown: false,
            },
            cause: OperationCause::Retained(Box::new(TeardownCustody {
                token,
                stage,
                detached: false,
                work: None,
                detail: "why".into(),
                forced: detach.map(|detach| ForcedFacts {
                    abort: AbortDisposition::Written,
                    detach,
                    commit: CommitKnowledge::Absent,
                    fenced: 0,
                }),
                force_admitted: admitted,
            })),
        }))
        .message
    };
    for detach in [
        None,
        Some(DetachDisposition::Busy),
        Some(DetachDisposition::Failed),
    ] {
        let admitted = message(TeardownStage::Detach, detach, true);
        assert!(
            admitted.contains("unmount again") && !admitted.contains("do not resend"),
            "{detach:?}: {admitted}"
        );
        assert_eq!(
            message(TeardownStage::Detach, detach, false),
            "teardown custody retained at Detach; do not resend: why",
            "{detach:?}"
        );
    }
    // Only a custody at `Detach` is advised a later force.
    assert_eq!(
        message(TeardownStage::Join, Some(DetachDisposition::Busy), true),
        "teardown custody retained at Join; do not resend: why"
    );
}

/// The refusal shape `daemon::values::failure` builds from a daemon `Retained`
/// answer at `stage`.
fn refusal_at(stage: &str) -> SdkRefusal {
    SdkRefusal {
        code: "Failed".into(),
        message: "retained".into(),
        detail: SdkValue::map([("stage", SdkValue::text(stage))]),
    }
}

/// A version-0 record (the base of #644): no `v`, no `forced`, no `stage`.
fn version_zero() -> SdkValue {
    SdkValue::map([
        ("state", SdkValue::text("Retained")),
        ("startedMs", SdkValue::Int(7)),
        ("path", SdkValue::text("/w")),
        ("code", SdkValue::text("Failed")),
        ("message", SdkValue::text("client unmount: exit 1")),
        ("detail", SdkValue::Null),
    ])
}

/// A record written before the forced fields existed is still read and
/// answered exactly as it was, and is never forceable.
#[test]
fn a_version_zero_record_is_answered_and_never_forced() {
    let dir = fixture("version-zero");
    let file = record_file(&dir);
    discovery::save(&file, version_zero()).unwrap();
    let value = find_in(&dir, "/w").unwrap().expect("version-0 record");
    assert_eq!(value.get_text("state"), Some("Retained"));
    assert_eq!(value.get_text("code"), Some("Failed"));
    assert!(!forceable(&value), "a pre-forced record is not forceable");
    let error = repeat(&value).expect_err("a retained record answers Retained");
    assert_eq!(error.code, "Failed");
    assert_eq!(
        error.message, "client unmount: exit 1",
        "the version-0 message is answered unchanged"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A version-1 record answers every field the version-0 reader used, with the
/// values it wrote: the new fields are additive, so an older reader reads the
/// record it expects and ignores the rest.
#[test]
fn a_current_record_answers_every_version_zero_field() {
    let dir = fixture("version-one");
    let file = record_file(&dir);
    let attempt = begin_at(file.clone(), "/w", false).unwrap();
    finish(&attempt, "/w", &Err(refusal_at("Detach")), false, false).unwrap();
    let value = discovery::load(&file).unwrap();
    assert_eq!(value.get_int("v"), Some(1));

    // The version-0 field set, and only it, is what the older reader sees.
    let older = SdkValue::Map(
        ["state", "startedMs", "path", "code", "message", "detail"]
            .into_iter()
            .filter_map(|name| Some((name.to_owned(), value.get(name)?.clone())))
            .collect(),
    );
    assert_eq!(older.get_text("state"), Some("Retained"));
    assert!(older.get_int("startedMs").is_some());
    assert_eq!(older.get_text("path"), Some("/w"));
    assert_eq!(older.get_text("code"), Some("Failed"));
    assert_eq!(older.get_text("message"), Some("retained"));
    assert!(older.get("detail").is_some());
    // The same answer either way: the newer fields never change the reading.
    let current = repeat(&value).expect_err("retained");
    let before = repeat(&older).expect_err("retained");
    assert_eq!(
        (current.code, current.message),
        (before.code, before.message)
    );
    drop(attempt);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A record from a newer version is answered as it stands and is never
/// forced: this build cannot know what the newer fields mean.
#[test]
fn a_newer_record_is_rejected_before_replacement() {
    let dir = fixture("version-two");
    let file = record_file(&dir);
    let mut fields = match completed() {
        SdkValue::Map(fields) => fields,
        _ => unreachable!(),
    };
    fields[0].1 = SdkValue::Int(2);
    discovery::save(&file, SdkValue::Map(fields)).unwrap();
    let prior = std::fs::read(&file).unwrap();
    assert_eq!(find_in(&dir, "/w").unwrap_err().code, "Unknown");
    assert!(begin_at(file.clone(), "/w", true).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), prior);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A normal unmount the daemon refused `Failed` before any effect (its
/// writeback drain, or an unreported write-out failure) leaves no record: the
/// next unmount or Commit reaches the daemon. An earlier record comes back.
#[test]
fn a_refusal_before_any_effect_keeps_no_record() {
    let token = WorkspaceToken {
        workspace: WorkspaceId::from_authority([9; 32]).unwrap(),
        namespace: 3,
    };
    for phase in ["unmount:drain", "unmount:flush", "unmount:writeback"] {
        let refusal =
            layerfs_sandbox::route::daemon::refusal::failure(Box::new(OperationFailure {
                request: Request::Unmount(UnmountControl {
                    token,
                    discard: false,
                }),
                cause: OperationCause::Remote(ControlRefusal {
                    code: ControlCode::Failed,
                    phase: phase.into(),
                    moved: None,
                    published: None,
                    detail: "write-out refused".into(),
                }),
            }));
        assert_eq!(refusal.code, "Failed");
        let dir = fixture(&format!("before-{}", phase.replace(':', "-")));
        let file = record_file(&dir);
        let attempt = begin_at(file.clone(), "/w", false).unwrap();
        finish(&attempt, "/w", &Err(refusal.clone()), false, false).unwrap();
        assert!(!file.exists(), "{phase}");
        drop(attempt);
        let prior = completed();
        discovery::save(&file, prior.clone()).unwrap();
        let attempt = begin_at(file.clone(), "/w", true).unwrap();
        finish(&attempt, "/w", &Err(refusal), false, false).unwrap();
        assert_restored(&file, &prior);
        drop(attempt);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn repeat_preserves_unknown_and_held_during_cleanup_and_after_failure() {
    use layerfs_sandbox::record::unmount_guard::settled;
    let dir = fixture("pending-receipt");
    let file = record_file(&dir);
    let attempt = begin_at(file.clone(), "/w", true).unwrap();
    let receipt = SdkValue::map([
        ("kind", SdkValue::text("ForceUnmounted")),
        ("abort", SdkValue::text("Written")),
        ("detach", SdkValue::text("Detached")),
        ("cleanup", SdkValue::text("Held")),
        ("commit", SdkValue::text("unknown")),
    ]);
    finish(&attempt, "/w", &Ok(receipt.clone()), false, false).unwrap();
    let repeated = || repeat(&find_in(&dir, "/w").unwrap().unwrap()).unwrap();
    let during = repeated();
    assert!(during.get_bool("cleanupPending"));
    assert_eq!(during.get_text("commit"), Some("unknown"));
    assert_eq!(during.get_text("cleanup"), Some("Held"));
    settled(&attempt, Some(&refused("output folder"))).unwrap();
    let failed = repeated();
    assert_eq!(failed.get_text("cleanupError"), Some("output folder"));
    assert_eq!(failed.get_text("commit"), Some("unknown"));
    assert_eq!(failed.get_text("detach"), Some("Detached"));
    settled(&attempt, None).unwrap();
    assert_eq!(repeated(), receipt);
    drop(attempt);
    std::fs::remove_dir_all(dir).unwrap();
}
