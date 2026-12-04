//! The pending merge base across the Workspace's own lifecycle: a fold-back
//! that conflicts and is resolved while another Workspace publishes, a
//! fold-back conflict settled by a forced Commit followed by an ordinary
//! merge, a normal unmount that resolves the custody and a remount, and a
//! discarding unmount while the merge base is pending.
use crate::{
    append, base, bounded_commit, bounded_unmount, check, clean, commit_ok, commit_through,
    conflict_of, count, del, force_commit, head_tree, late_append, line1, live_conflict,
    ordinary_changes, outcome, refusal_text, ren, rig, rig::root, scratch, set, setup, view_tree,
    Deferred, B_APPEND, MERGED_LATE,
};
use layerfs_protocol::daemon::{Activity, CommitControl, ReadyMount, Reply, Request};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    sync::mpsc,
    time::Duration,
};

const RESOLVED: &[u8] = b"l1\nl2\nl3\nB-append\nA-late\n";

fn setup_conflicting_append() -> (rig::Rig, ReadyMount, Deferred) {
    let rig = rig::Rig::built("wb4-conflict-between", base);
    let a = rig.mount_writeback(10);
    let b = rig.mount(2);
    scratch(root(&a), 0);
    let name = "race/f000".to_owned();
    append(&root(&b).join(&name));
    commit_ok(&rig, b.token, "B publishes the append");

    let target = root(&a).join(&name);
    let late_target = target.clone();
    let service = rig.harness.service.clone();
    let token = a.token;
    let (opened, descriptor) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    std::thread::spawn(move || {
        let _recording = Recording::start();
        mark_phases(Some(Box::new(move |phase, end| {
            // Publication is complete. Keep the descriptor through the
            // install's second check of live references.
            if phase == "install" && !end {
                let fd = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(&late_target)
                    .expect("open the merge-changed file before install");
                let _ = opened.send(fd);
            }
        })));
        let done = service.execute_control(&Request::Commit(CommitControl {
            token,
            force: false,
            message: None,
            expected: None,
        }));
        mark_phases(None);
        let _ = finished.send(done);
    });
    let done = result
        .recv_timeout(Duration::from_secs(30))
        .expect("A's Commit did not return");
    assert_eq!(
        live_conflict(&done),
        Some(true),
        "A must publish but defer installation: {}",
        outcome(&done)
    );
    let fd = descriptor
        .try_recv()
        .expect("install opened the late descriptor");
    (
        rig,
        b,
        Deferred {
            a,
            fd,
            target,
            name,
            round: 0,
        },
    )
}

/// Fold-back that conflicts (the merge appended to `f`, so did A's late
/// descriptor); another Workspace X publishes between the Conflict and the
/// resolution; the resolution Commit merges X's change. Model: the head at
/// the deferral + A's changes + `f` resolved + X's changes.
#[test]
fn conflict_other_publishes_then_resolve() {
    let (rig, b, d) = setup_conflicting_append();
    let mut problems = Vec::new();
    let mut model = head_tree(&rig);
    if model[&d.name].1 != B_APPEND {
        problems.push("head lacks the merge's append".to_owned());
    }
    ordinary_changes(&d.a, &mut model);
    late_append(d.fd, b"A-late\n");
    let (done, answers) = commit_through(&rig, d.a.token, 3, "s1 fold-back");
    let conflict = conflict_of(&done);
    println!("WB4 s1: fold-back answers {answers:?} conflict {conflict:?}");
    match &conflict {
        Some(paths) => {
            if !paths.contains(&d.name) || paths.matches("\", \"").count() > 1 {
                problems.push(format!("conflict paths {paths}"));
            }
            let view = fs::read(&d.target).unwrap();
            for part in [&b"B-append\n"[..], b"A-late\n"] {
                if count(&view, part) != 1 {
                    problems.push(format!(
                        "{:?} not once in the conflicted view {:?}",
                        String::from_utf8_lossy(part),
                        String::from_utf8_lossy(&view)
                    ));
                }
            }
        }
        None => problems.push(format!("expected a content Conflict: {answers:?}")),
    }
    // X publishes between the Conflict and the resolution.
    let x = rig.mount(3);
    fs::write(root(&x).join("keep/stay.txt"), b"stay-X\n").unwrap();
    fs::write(root(&x).join("x.txt"), b"x\n").unwrap();
    let pushed = bounded_commit(&rig, x.token, "s1 X publishes");
    if !clean(&pushed) {
        problems.push(format!("X: {}", outcome(&pushed)));
    }
    set(&mut model, "keep/stay.txt", b"stay-X\n");
    set(&mut model, "x.txt", b"x\n");
    fs::write(&d.target, RESOLVED).unwrap();
    set(&mut model, &d.name, RESOLVED);
    let (done, answers) = commit_through(&rig, d.a.token, 3, "s1 resolution");
    println!("WB4 s1: resolution answers {answers:?}");
    if !clean(&done) {
        problems.push(format!("resolution Commit: {answers:?}"));
    }
    problems.extend(check(&rig, Some(&d.a), &model, "s1"));
    let _ = rig.harness.try_unmount(d.a.token);
    let _ = rig.harness.try_unmount(x.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s1: {problems:#?}");
}

/// Fold-back that conflicts, resolved and then published with `--force`;
/// X (bound at the forced head) deletes the file A wrote after the deferral
/// and edits the renamed one; A's next ordinary Commit merges X's change. A
/// stale merge base (the old capture, which lacks `new.txt`) would bring
/// `new.txt` back and conflict on `keep/renamed.txt`.
#[test]
fn conflict_then_forced_then_merge() {
    let (rig, b, d) = setup("wb4-forced", &scratch, &append);
    let mut problems = Vec::new();
    let mut model = head_tree(&rig);
    ordinary_changes(&d.a, &mut model);
    late_append(d.fd, b"A-late\n");
    let (done, answers) = commit_through(&rig, d.a.token, 3, "s2 fold-back");
    println!(
        "WB4 s2: fold-back answers {answers:?} conflict {:?}",
        conflict_of(&done)
    );
    if conflict_of(&done).is_none() {
        problems.push(format!("expected a content Conflict: {answers:?}"));
    }
    fs::write(&d.target, RESOLVED).unwrap();
    set(&mut model, &d.name, RESOLVED);
    let forced = force_commit(&rig, d.a.token, "s2 forced");
    if !clean(&forced) {
        problems.push(format!("forced Commit: {}", refusal_text(&forced)));
    }
    problems.extend(check(&rig, Some(&d.a), &model, "s2 after force"));
    // X binds at the forced head.
    let x = rig.mount(3);
    fs::remove_file(root(&x).join("new.txt")).unwrap();
    fs::write(root(&x).join("keep/renamed.txt"), b"ren-X\n").unwrap();
    fs::write(root(&x).join("x.txt"), b"x\n").unwrap();
    let pushed = bounded_commit(&rig, x.token, "s2 X publishes");
    if !clean(&pushed) {
        problems.push(format!("X: {}", outcome(&pushed)));
    }
    del(&mut model, "new.txt");
    set(&mut model, "keep/renamed.txt", b"ren-X\n");
    set(&mut model, "x.txt", b"x\n");
    fs::write(root(&d.a).join("a2.txt"), b"a2\n").unwrap();
    set(&mut model, "a2.txt", b"a2\n");
    let (done, answers) = commit_through(&rig, d.a.token, 3, "s2 merge after force");
    println!(
        "WB4 s2: merge answers {answers:?} conflict {:?}",
        conflict_of(&done)
    );
    if !clean(&done) {
        problems.push(format!(
            "merge after force: {answers:?} {:?}",
            conflict_of(&done)
        ));
    }
    problems.extend(check(&rig, Some(&d.a), &model, "s2 final"));
    let _ = rig.harness.try_unmount(d.a.token);
    let _ = rig.harness.try_unmount(x.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s2: {problems:#?}");
}

/// Published, not installed; A writes over the merged file and makes the
/// ordinary changes; a normal unmount resolves the custody (fold-back) and
/// answers `Dirty`; the Commit publishes the model; a normal unmount ends
/// the Workspace; a new writeback Workspace W2 of the Branch shows the
/// model and runs two more merges with B.
#[test]
fn foldback_normal_unmount_remount() {
    let (rig, b, d) = setup("wb4-normal-unmount", &scratch, &line1);
    let mut problems = Vec::new();
    let mut model = head_tree(&rig);
    ordinary_changes(&d.a, &mut model);
    late_append(d.fd, b"A-late\n");
    set(&mut model, &d.name, MERGED_LATE);
    let first = bounded_unmount(&rig, d.a.token, false, "s3 normal unmount (custody)");
    match &first {
        Ok(done) if matches!(done.reply, Reply::Dirty(_)) => {}
        other => problems.push(format!(
            "normal unmount with late rows: expected Dirty, got {}",
            refusal_text(other)
        )),
    }
    let a_alive = !matches!(&first, Ok(done) if matches!(done.reply, Reply::Unmounted(_)));
    if a_alive {
        let (done, answers) = commit_through(&rig, d.a.token, 3, "s3 commit");
        println!(
            "WB4 s3: answers {answers:?} conflict {:?}",
            conflict_of(&done)
        );
        if !clean(&done) {
            problems.push(format!("Commit after the custody unmount: {answers:?}"));
        }
        problems.extend(check(&rig, Some(&d.a), &model, "s3 committed"));
        let gone = bounded_unmount(&rig, d.a.token, false, "s3 normal unmount");
        if !matches!(&gone, Ok(done) if matches!(done.reply, Reply::Unmounted(_))) {
            problems.push(format!("normal unmount: {}", refusal_text(&gone)));
            let _ = rig.harness.try_unmount(d.a.token);
        }
    }
    let w2 = rig.mount_writeback(120);
    let seen = crate::diff(&view_tree(&w2), &head_tree(&rig));
    crate::report("s3 remount view vs head", &seen);
    problems.extend(seen.into_iter().map(|l| format!("s3 remount: {l}")));
    // Merge round 1: B and W2 write different files and one shared one.
    fs::write(root(&w2).join("w2.txt"), b"w2\n").unwrap();
    fs::write(root(&w2).join("keep/stay.txt"), b"stay-W2\n").unwrap();
    fs::write(root(&b).join("b2.txt"), b"b2\n").unwrap();
    let pushed = bounded_commit(&rig, b.token, "s3 B round 1");
    let merged = bounded_commit(&rig, w2.token, "s3 W2 round 1");
    for (who, done) in [("B", &pushed), ("W2", &merged)] {
        if !clean(done) {
            problems.push(format!("s3 round 1 {who}: {}", outcome(done)));
        }
    }
    set(&mut model, "w2.txt", b"w2\n");
    set(&mut model, "keep/stay.txt", b"stay-W2\n");
    set(&mut model, "b2.txt", b"b2\n");
    problems.extend(check(&rig, Some(&w2), &model, "s3 round 1"));
    // Merge round 2: B deletes what A wrote after the deferral, W2 renames.
    fs::remove_file(root(&b).join("new.txt")).unwrap();
    fs::rename(
        root(&w2).join("keep/renamed.txt"),
        root(&w2).join("keep/r2.txt"),
    )
    .unwrap();
    let pushed = bounded_commit(&rig, b.token, "s3 B round 2");
    let merged = bounded_commit(&rig, w2.token, "s3 W2 round 2");
    for (who, done) in [("B", &pushed), ("W2", &merged)] {
        if !clean(done) {
            problems.push(format!("s3 round 2 {who}: {}", outcome(done)));
        }
    }
    del(&mut model, "new.txt");
    ren(&mut model, "keep/renamed.txt", "keep/r2.txt");
    problems.extend(check(&rig, Some(&w2), &model, "s3 round 2"));
    let _ = rig.harness.try_unmount(w2.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s3: {problems:#?}");
}

/// Published, not installed; A writes over the merged file through the
/// still-open late descriptor, so the Commit folds back (merge base now
/// pending) and refuses `LiveConflict` unpublished. A discarding unmount
/// ends it: the head is exactly the publication. A new Workspace W2 shows
/// it and merges with B.
#[test]
fn pending_merge_base_discard_remount() {
    let (rig, b, d) = setup("wb4-discard", &scratch, &line1);
    let n = d.round;
    let mut problems = Vec::new();
    let published = head_tree(&rig);
    let mut throwaway = published.clone();
    ordinary_changes(&d.a, &mut throwaway);
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    // Observation: the custody's resolution runs before the Commit's drain,
    // so bytes still in the kernel's dirty pages are not rows yet.
    let unsynced = bounded_commit(&rig, d.a.token, "s4 unsynced late bytes");
    println!(
        "WB4 s4: OBSERVATION unsynced late write, descriptor open -> {} (live conflict published={:?})",
        crate::outcome(&unsynced),
        live_conflict(&unsynced)
    );
    fd.sync_all().unwrap();
    let first = bounded_commit(&rig, d.a.token, "s4 fold-back, descriptor open");
    let refused = live_conflict(&first);
    println!(
        "WB4 s4: with the descriptor open: {} (live conflict published={refused:?})",
        refusal_text(&first)
    );
    if refused != Some(false) {
        problems.push(format!(
            "expected LiveConflict unpublished after the fold-back: {}",
            refusal_text(&first)
        ));
    }
    drop(fd);
    let gone = bounded_unmount(&rig, d.a.token, true, "s4 discard");
    if !matches!(&gone, Ok(done) if matches!(done.reply, Reply::Unmounted(_))) {
        problems.push(format!("discard: {}", refusal_text(&gone)));
    }
    let mut model = published.clone();
    problems.extend(check(&rig, None, &model, "s4 after discard"));
    let w2 = rig.mount_writeback(120);
    let seen = crate::diff(&view_tree(&w2), &model);
    crate::report("s4 remount view", &seen);
    problems.extend(seen.into_iter().map(|l| format!("s4 remount: {l}")));
    fs::write(root(&w2).join("w.txt"), b"w\n").unwrap();
    fs::remove_file(root(&w2).join(format!("own/scratch{n:03}"))).unwrap();
    fs::write(root(&b).join("b.txt"), b"b\n").unwrap();
    fs::write(root(&b).join("keep/stay.txt"), b"stay-B\n").unwrap();
    let pushed = bounded_commit(&rig, b.token, "s4 B");
    let merged = bounded_commit(&rig, w2.token, "s4 W2");
    for (who, done) in [("B", &pushed), ("W2", &merged)] {
        if !clean(done) {
            problems.push(format!("s4 {who}: {}", outcome(done)));
        }
    }
    set(&mut model, "w.txt", b"w\n");
    del(&mut model, &format!("own/scratch{n:03}"));
    set(&mut model, "b.txt", b"b\n");
    set(&mut model, "keep/stay.txt", b"stay-B\n");
    problems.extend(check(&rig, Some(&w2), &model, "s4 final"));
    let _ = rig.harness.try_unmount(w2.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s4: {problems:#?}");
}

/// Published, not installed; a discarding unmount while the late descriptor
/// is still held is refused by the kernel as busy. The Workspace keeps its
/// publication's custody (`LocalFailure`, not ready), so the next Commit
/// resolves it instead of failing over it, and the unmount succeeds once
/// the descriptor is closed.
#[test]
fn busy_discard_keeps_the_published_custody() {
    let (rig, b, d) = setup("wb4-busy-discard", &scratch, &line1);
    let state = || rig.harness.status(d.a.token).activity;
    assert_eq!(state(), Activity::LocalFailure, "published, not installed");
    let busy = bounded_unmount(&rig, d.a.token, true, "s5 discard, descriptor held");
    let text = refusal_text(&busy);
    assert!(
        text.contains("Busy") && text.contains("unmount:kernel"),
        "the kernel holds the mount: {text}"
    );
    assert_eq!(state(), Activity::LocalFailure, "custody kept: {text}");
    // The next Commit resolves the custody; it is not refused over it.
    let next = bounded_commit(&rig, d.a.token, "s5 Commit, descriptor held");
    println!("WB4 s5: {} activity {:?}", refusal_text(&next), state());
    assert_ne!(state(), Activity::Uncertain, "{}", refusal_text(&next));
    drop(d.fd);
    let (done, answers) = commit_through(&rig, d.a.token, 3, "s5 closed");
    assert!(done.is_ok(), "{answers:?}");
    assert_eq!(state(), Activity::Idle);
    let gone = bounded_unmount(&rig, d.a.token, true, "s5 discard, closed");
    assert!(
        matches!(&gone, Ok(done) if matches!(done.reply, Reply::Unmounted(_))),
        "{}",
        refusal_text(&gone)
    );
    rig.harness.unmount(&b);
    rig.finish();
}
