//! Scratch ownership, legacy debris and incomplete cleanup.
use super::*;
use std::collections::BTreeSet;

#[test]
fn future_generation_malformed_and_unrecorded_strays_stay_untouched() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let seed = seed_fixture();
    let scope = artifacts::scope(&seed.path, catalog_id().as_slice());

    // Future-generation record: neither the marker nor new scratch it sits beside is touched.
    let marker_op = [0x91u8; 16];
    let text = artifacts::legacy_op_text(
        marker_op,
        (seed.before + 5) as i64,
        "compact",
        catalog_id().as_slice(),
        None,
    );
    std::fs::write(artifacts::op_path(&seed.path), &text).unwrap();
    let future_scratch = artifacts::scratch_name(
        &seed.path,
        &scope,
        &artifacts::hex(&marker_op),
        &"ab".repeat(16),
        "db",
    );
    std::fs::write(&future_scratch, b"future run scratch").unwrap();
    let err = seed.handles.unwrap().compact(&request(0x92)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "future generation: {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(artifacts::op_path(&seed.path)).unwrap(),
        text
    );
    assert_eq!(
        std::fs::read(&future_scratch).unwrap(),
        b"future run scratch"
    );
    std::fs::remove_file(artifacts::op_path(&seed.path)).unwrap();
    std::fs::remove_file(&future_scratch).unwrap();

    // Malformed markers: left byte-identical, and new scratch beside them is untouched.
    let good = artifacts::legacy_op_text(
        marker_op,
        seed.before as i64,
        "mark",
        catalog_id().as_slice(),
        None,
    );
    let bad_texts = vec![
        "not a key value record\n".to_owned(),
        good.replace("version=1", "version=9"),
        artifacts::without_line(&good, "generation"),
    ];
    for bad in bad_texts {
        std::fs::write(artifacts::op_path(&seed.path), &bad).unwrap();
        let scratch =
            artifacts::scratch_name(&seed.path, &scope, &"12".repeat(16), &"cd".repeat(16), "db");
        std::fs::write(&scratch, b"scratch beside malformed").unwrap();
        let err = reopen(&seed.path).compact(&request(0x93)).unwrap_err();
        assert!(
            matches!(err, HistoryError::Integrity(_)),
            "malformed marker: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(artifacts::op_path(&seed.path)).unwrap(),
            bad
        );
        assert_eq!(
            std::fs::read(&scratch).unwrap(),
            b"scratch beside malformed"
        );
        std::fs::remove_file(artifacts::op_path(&seed.path)).unwrap();
        std::fs::remove_file(&scratch).unwrap();
    }

    // Unrecorded legacy `.compact-mj0001` stray: exact Exists, nothing deleted or written.
    let mj = with_suffix(&seed.path, ".compact-mj0001");
    std::fs::write(&mj, b"unrecorded super-journal").unwrap();
    let orphan =
        artifacts::scratch_name(&seed.path, &scope, &"13".repeat(16), &"ef".repeat(16), "db");
    std::fs::write(&orphan, b"orphan new scratch").unwrap();
    let err = reopen(&seed.path).compact(&request(0x94)).unwrap_err();
    match err {
        HistoryError::Exists(text) => assert_eq!(text, "unrecorded compaction artifact"),
        other => panic!("expected Exists for unrecorded .compact-mj0001, got {other:?}"),
    }
    assert_eq!(std::fs::read(&mj).unwrap(), b"unrecorded super-journal");
    assert_eq!(std::fs::read(&orphan).unwrap(), b"orphan new scratch");
    assert!(
        !artifacts::op_path(&seed.path).exists(),
        "no marker written on Exists refusal"
    );

    // Once the unrecorded legacy stray is gone, orphan new scratch of this catalog is reclaimed.
    std::fs::remove_file(&mj).unwrap();
    let receipt = reopen(&seed.path).compact(&request(0x95)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert!(
        !orphan.exists(),
        "orphan new scratch reclaimed once legacy stray removed"
    );
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );
}

#[test]
fn symlinks_directories_and_collisions_refuse_without_deleting() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use std::os::unix::fs::symlink;
    let seed = seed_fixture();
    let scope = artifacts::scope(&seed.path, catalog_id().as_slice());
    let victim = seed.path.with_file_name("victim-sentinel");
    // Even valid marker text behind the symlink must never be opened through it.
    let victim_bytes = artifacts::legacy_op_text(
        [0x99; 16],
        seed.before as i64,
        "build",
        catalog_id().as_slice(),
        None,
    );
    std::fs::write(&victim, &victim_bytes).unwrap();

    // 1. Symlink at `.compact-op`.
    symlink(&victim, artifacts::op_path(&seed.path)).unwrap();
    let err = seed.handles.unwrap().compact(&request(0x96)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "symlink marker: {err:?}"
    );
    assert!(std::fs::symlink_metadata(artifacts::op_path(&seed.path))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);
    std::fs::remove_file(artifacts::op_path(&seed.path)).unwrap();

    // 1b. Non-regular `.compact-op.tmp` (symlink or directory) with no marker refuses
    // `Integrity` in settlement and is never followed, deleted or overwritten.
    let tmp_link = artifacts::with_suffix(&seed.path, ".compact-op.tmp");
    symlink(&victim, &tmp_link).unwrap();
    let err = reopen(&seed.path).compact(&request(0x9d)).unwrap_err();
    assert!(
        matches!(
            err,
            HistoryError::Integrity("compaction temporary record is not a regular file")
        ),
        ".compact-op.tmp symlink no marker: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&tmp_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);
    assert!(!artifacts::op_path(&seed.path).exists());
    std::fs::remove_file(&tmp_link).unwrap();

    let tmp_dir = artifacts::with_suffix(&seed.path, ".compact-op.tmp");
    std::fs::create_dir(&tmp_dir).unwrap();
    std::fs::write(tmp_dir.join("inner"), b"tmp dir inner sentinel").unwrap();
    let err = reopen(&seed.path).compact(&request(0x9e)).unwrap_err();
    assert!(
        matches!(
            err,
            HistoryError::Integrity("compaction temporary record is not a regular file")
        ),
        ".compact-op.tmp directory no marker: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&tmp_dir)
        .unwrap()
        .file_type()
        .is_dir());
    assert_eq!(
        std::fs::read(tmp_dir.join("inner")).unwrap(),
        b"tmp dir inner sentinel"
    );
    assert!(!artifacts::op_path(&seed.path).exists());
    std::fs::remove_dir_all(&tmp_dir).unwrap();
    assert_eq!(generation(&reopen(&seed.path)), seed.before);

    // 2. Symlink at a matching new-scratch `.db` name with no marker.
    let link_scratch =
        artifacts::scratch_name(&seed.path, &scope, &"21".repeat(16), &"22".repeat(16), "db");
    symlink(&victim, &link_scratch).unwrap();
    let err = reopen(&seed.path).compact(&request(0x97)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "symlink scratch: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&link_scratch)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);
    assert!(!artifacts::op_path(&seed.path).exists());
    std::fs::remove_file(&link_scratch).unwrap();

    // 3. Directory at a matching new-scratch `.db` name with no marker.
    let dir_scratch =
        artifacts::scratch_name(&seed.path, &scope, &"23".repeat(16), &"24".repeat(16), "db");
    std::fs::create_dir(&dir_scratch).unwrap();
    let err = reopen(&seed.path).compact(&request(0x98)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "dir scratch: {err:?}"
    );
    assert!(dir_scratch.is_dir(), "directory never deleted");
    assert!(!artifacts::op_path(&seed.path).exists());
    std::fs::remove_dir(&dir_scratch).unwrap();

    // 4. Recorded leftover + nonregular new scratch -> refused in residue settlement, all kept.
    let marker_text = artifacts::legacy_op_text(
        [0x9a; 16],
        seed.before as i64,
        "compact",
        catalog_id().as_slice(),
        None,
    );
    std::fs::write(artifacts::op_path(&seed.path), marker_text).unwrap();
    let rec_link = artifacts::scratch_name(
        &seed.path,
        &scope,
        &"25".repeat(16),
        &"26".repeat(16),
        "visited",
    );
    symlink(&victim, &rec_link).unwrap();
    let err = reopen(&seed.path).compact(&request(0x9b)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "recorded nonregular scratch: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&rec_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);
    assert!(
        artifacts::op_path(&seed.path).exists(),
        "breadcrumb kept for nonregular residue"
    );
    std::fs::remove_file(&rec_link).unwrap();
    let settled = reopen(&seed.path).compact(&request(0x9c)).unwrap();
    assert_eq!(settled.path, CompactPath::Rebuild);

    // 5. Public `mark_with_scratch` collision and symlink: never deletes preexisting entries,
    // and the session stays usable afterwards.
    let handles = reopen(&seed.path);
    let existing = seed.path.with_file_name("existing-visited");
    std::fs::write(&existing, b"preexisting visited sentinel").unwrap();
    let err = handles.history.mark_with_scratch(&existing).unwrap_err();
    assert!(
        matches!(err, HistoryError::Exists(_)),
        "existing scratch path: {err:?}"
    );
    assert_eq!(
        std::fs::read(&existing).unwrap(),
        b"preexisting visited sentinel"
    );

    let link_target = seed.path.with_file_name("scratch-link-target");
    std::fs::write(&link_target, b"symlink target sentinel").unwrap();
    let link_scratch2 = seed.path.with_file_name("scratch-link");
    symlink(&link_target, &link_scratch2).unwrap();
    let err = handles
        .history
        .mark_with_scratch(&link_scratch2)
        .unwrap_err();
    assert!(
        matches!(err, HistoryError::Exists(_)),
        "symlink scratch path: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&link_scratch2)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read(&link_target).unwrap(),
        b"symlink target sentinel"
    );
    handles.history.mark().unwrap();
    drop(handles);

    assert_eq!(generation(&reopen(&seed.path)), seed.before + 1);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);

    // A link planted after the durable install receipt survives return and
    // blocks recovery before any deletion. The linked file stays intact.
    fn plant_tmp_symlink(store: &Path) {
        std::os::unix::fs::symlink(
            store.with_file_name("victim-after-write2"),
            artifacts::with_suffix(store, ".compact-op.tmp"),
        )
        .unwrap();
    }
    let seed6 = seed_fixture();
    let victim_after = seed6.path.with_file_name("victim-after-write2");
    std::fs::write(&victim_after, b"post-write2 victim sentinel").unwrap();
    let err = seed6
        .handles
        .unwrap()
        .compact(&CompactRequest {
            op_id: [0x9f; 16],
            failpoint: Some(CompactFailpoint::BeforeInstall),
            before_install_hook: Some(plant_tmp_symlink),
            ..CompactRequest::default()
        })
        .unwrap_err();
    assert!(matches!(err, HistoryError::UnknownOutcome), "{err:?}");
    let planted_tmp = artifacts::with_suffix(&seed6.path, ".compact-op.tmp");
    assert!(std::fs::symlink_metadata(&planted_tmp)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read(&victim_after).unwrap(),
        b"post-write2 victim sentinel"
    );
    let after_text = artifacts::read_op_text(&seed6.path);
    assert_eq!(artifacts::op_field(&after_text, "returned"), None);
    assert!(compact_op_status(&seed6.path).unwrap().returned);
    let before_retry = artifacts::rebuild_entries(&seed6.path);
    let err = reopen(&seed6.path).compact(&request(0x9e)).unwrap_err();
    assert!(matches!(
        err,
        HistoryError::Integrity("compaction temporary record is not a regular file")
    ));
    assert_eq!(artifacts::rebuild_entries(&seed6.path), before_retry);
    assert_eq!(artifacts::read_op_text(&seed6.path), after_text);
    assert_eq!(
        std::fs::read(&victim_after).unwrap(),
        b"post-write2 victim sentinel"
    );
    assert_eq!(
        artifacts::op_field(&after_text, "installed"),
        Some("1"),
        "write 2 had persisted report before hook"
    );
    assert!(std::fs::symlink_metadata(artifacts::op_path(&seed6.path))
        .unwrap()
        .file_type()
        .is_file());
    std::fs::remove_file(&planted_tmp).unwrap();
    let settled = reopen(&seed6.path).compact(&request(0xa0)).unwrap();
    assert_eq!(settled.path, CompactPath::Rebuild);
    assert_eq!(generation(&reopen(&seed6.path)), seed6.before + 1);
}

#[test]
fn foreign_and_malformed_scratch_names_untouched_while_own_orphans_reclaimed() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let seed = seed_fixture();
    let scope = artifacts::scope(&seed.path, catalog_id().as_slice());
    let first = if scope.starts_with('0') { '1' } else { '0' };
    let other_scope = format!("{first}{}", &scope[1..]);
    assert_ne!(other_scope, scope);
    let op_a = "11".repeat(16);
    let op_b = "22".repeat(16);
    let nonce_a = "aa".repeat(16);
    let nonce_b = "bb".repeat(16);

    // Own-catalog orphans (including a sidecar whose `.db` is already gone): all reclaimed.
    let own_db = artifacts::scratch_name(&seed.path, &scope, &op_a, &nonce_a, "db");
    let own_visited = artifacts::scratch_name(&seed.path, &scope, &op_a, &nonce_a, "visited");
    let own_journal_only = with_suffix(
        &artifacts::scratch_name(&seed.path, &scope, &op_b, &nonce_b, "db"),
        "-journal",
    );
    for path in [&own_db, &own_visited, &own_journal_only] {
        std::fs::write(path, b"own orphan").unwrap();
    }

    // Foreign catalog, wrong case and malformed names: never reclaimed, never touched.
    let mut keep = Vec::new();
    let mut plant = |path: PathBuf| {
        std::fs::write(&path, b"do not touch").unwrap();
        keep.push(path);
    };
    plant(artifacts::scratch_name(
        &seed.path,
        &other_scope,
        &op_a,
        &nonce_a,
        "db",
    ));
    plant(artifacts::scratch_name(
        &seed.path,
        &other_scope,
        &op_a,
        &nonce_a,
        "visited",
    ));
    let sibling = seed.path.with_file_name("sibling.sqlite");
    let sibling_scope = artifacts::scope(&sibling, catalog_id().as_slice());
    assert_ne!(sibling_scope, scope);
    plant(artifacts::scratch_name(
        &sibling,
        &sibling_scope,
        &op_a,
        &nonce_a,
        "db",
    ));
    plant(artifacts::scratch_name(
        &seed.path,
        &scope,
        &"AB".repeat(16),
        &nonce_a,
        "db",
    ));
    plant(artifacts::scratch_name(
        &seed.path, &scope, "abcd", &nonce_a, "db",
    ));
    for tail in [".tmp", ".db.bak", ""] {
        plant(
            seed.path
                .with_file_name(format!(".lfs-rebuild-{scope}-{op_a}-{nonce_a}{tail}")),
        );
    }

    let receipt = seed.handles.unwrap().compact(&request(0xa1)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    for path in [&own_db, &own_visited, &own_journal_only] {
        assert!(!path.exists(), "own orphan reclaimed: {}", path.display());
    }
    let remaining = artifacts::rebuild_entries(&seed.path);
    let keep_set: BTreeSet<&PathBuf> = keep.iter().collect();
    assert_eq!(
        remaining.len(),
        keep.len(),
        "no leftover of this run beside planted files"
    );
    for path in &remaining {
        assert!(
            keep_set.contains(path),
            "unexpected leftover {}",
            path.display()
        );
    }
    for path in &keep {
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"do not touch",
            "untouched {}",
            path.display()
        );
        std::fs::remove_file(path).unwrap();
    }
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );
}

struct DirModeGuard {
    dir: PathBuf,
    mode: u32,
}

impl Drop for DirModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(self.mode));
    }
}

fn restrict_dir_mode(dir: &Path, mode: u32) -> DirModeGuard {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    let old = std::fs::symlink_metadata(dir).unwrap().mode() & 0o777;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    DirModeGuard {
        dir: dir.to_path_buf(),
        mode: old,
    }
}

/// Simulates an enumeration failure on the Store's parent directory during
/// `settle` without blocking path lookup, WAL writes or unlinks (`0o311` grants
/// `wx` but not `r`): `read_dir` fails `EACCES` while file syscalls still work.
fn make_parent_unlistable_at_settle(store: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let legacy = with_suffix(store, ".compact");
    std::fs::write(&legacy, b"legacy artifact staged at settle").unwrap();
    std::fs::set_permissions(
        store.parent().unwrap(),
        std::fs::Permissions::from_mode(0o311),
    )
    .unwrap();
}

#[test]
fn scratch_enumeration_failure_never_answers_a_clean_settle() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    // Guards the `clear_artifacts` propagation fix: pre-fix `if let Ok(matches)`
    // swallowed `matching_scratch` errors and answered a clean zero-residue
    // receipt (removing the marker) while new scratch survived.
    let control = seed_fixture();
    let expected = control.handles.unwrap().compact(&request(0xb0)).unwrap();

    // Part A: `settle` after rename fails to enumerate `.lfs-rebuild-*`: returns
    // `Err`, keeps the marker and surviving scratch, and the next run replays the
    // exact report at `G + 1` and settles cleanly.
    let seed = seed_fixture();
    let guard = restrict_dir_mode(seed.path.parent().unwrap(), 0o755);
    let err = seed
        .handles
        .unwrap()
        .compact(&CompactRequest {
            op_id: [0xb1; 16],
            before_settle_hook: Some(make_parent_unlistable_at_settle),
            ..CompactRequest::default()
        })
        .unwrap_err();
    drop(guard);
    assert!(
        matches!(err, HistoryError::Integrity("Store compaction I/O")),
        "settle must propagate enumeration failure, got {err:?}"
    );
    let marker_text = artifacts::read_op_text(&seed.path);
    assert_eq!(
        artifacts::op_field(&marker_text, "installed"),
        Some("1"),
        "write-2 report marker survives unsettled: {marker_text}"
    );
    assert_eq!(
        artifacts::op_field(&marker_text, "op_id"),
        Some(artifacts::hex(&[0xb1; 16]).as_str())
    );
    let legacy_staged = with_suffix(&seed.path, ".compact");
    assert_eq!(
        std::fs::read(&legacy_staged).unwrap(),
        b"legacy artifact staged at settle",
        "no legacy artifact removed before enumeration check"
    );
    let (_, visits) = artifacts::scratch_main(&seed.path);
    assert_eq!(
        visits.len(),
        1,
        "owned .visited scratch survived: {visits:?}"
    );
    {
        let check = reopen(&seed.path);
        assert_eq!(generation(&check), seed.before + 1, "Store already at G+1");
        assert_eq!(
            object_bytes(&check, seed.live).as_slice(),
            seed.live_bytes.as_slice()
        );
    }
    let recovered = reopen(&seed.path).compact(&request(0xb2)).unwrap();
    assert_receipt_matches(&recovered, &expected);
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );

    // Part B: `abort_before_install` on a cooperative stop after write 2 whose
    // scratch enumeration fails keeps the marker breadcrumb (and removes no
    // legacy artifact) instead of settling as clean.
    static HOOK_STOP: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicBool>> =
        std::sync::OnceLock::new();
    fn abort_with_unlistable_parent(store: &Path) {
        let flag = HOOK_STOP.get().expect("stop flag installed").clone();
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let legacy = with_suffix(store, ".compact");
        std::fs::write(&legacy, b"legacy artifact before abort").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            store.parent().unwrap(),
            std::fs::Permissions::from_mode(0o311),
        )
        .unwrap();
    }
    let flag = HOOK_STOP
        .get_or_init(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)))
        .clone();
    flag.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut seed_b = seed_fixture();
    drop(seed_b.handles.take().unwrap());
    let guard = restrict_dir_mode(seed_b.path.parent().unwrap(), 0o755);
    let err_b = reopen(&seed_b.path)
        .compact(&CompactRequest {
            op_id: [0xb6; 16],
            stop: Some(flag),
            before_install_hook: Some(abort_with_unlistable_parent),
            ..CompactRequest::default()
        })
        .unwrap_err();
    drop(guard);
    assert!(
        matches!(err_b, HistoryError::Stopped),
        "expected Stopped, got {err_b:?}"
    );
    let marker_b_path = artifacts::op_path(&seed_b.path);
    assert!(
        marker_b_path.exists(),
        "breadcrumb marker kept after failed clear_artifacts"
    );
    let text_b = std::fs::read_to_string(&marker_b_path).unwrap();
    assert_eq!(artifacts::op_field(&text_b, "installed"), Some("1"));
    assert_eq!(
        artifacts::op_field(&text_b, "op_id"),
        Some(artifacts::hex(&[0xb6; 16]).as_str())
    );
    assert_eq!(
        std::fs::read(with_suffix(&seed_b.path, ".compact")).unwrap(),
        b"legacy artifact before abort",
        "legacy artifact not removed when scratch enumeration failed"
    );
    let (_, visits_b) = artifacts::scratch_main(&seed_b.path);
    assert_eq!(visits_b.len(), 1, "own visited scratch kept: {visits_b:?}");
    {
        let check = reopen(&seed_b.path);
        assert_eq!(generation(&check), seed_b.before, "Store still at G");
        assert!(located(&check, seed_b.dead));
    }
    let settled_b = reopen(&seed_b.path).compact(&request(0xb7)).unwrap();
    assert_eq!(settled_b.path, CompactPath::Rebuild);
    assert_clean_settled_store(
        &seed_b.path,
        seed_b.before + 1,
        seed_b.live,
        &seed_b.live_bytes,
        seed_b.dead,
    );
}
