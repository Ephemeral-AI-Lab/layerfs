//! The published-not-installed fold-back: a writeback
//! Workspace whose merged Commit was published but not installed, then
//! written to (rows over the merge-changed file), folds its capture back
//! onto the old base and its next Commit merges with the head that holds
//! the publication. Each test checks the Branch's final tree exactly
//! against a model built from that head plus the Workspace's own later
//! changes: every byte present, nothing duplicated beyond a reported
//! Conflict, nothing resurrected or lost.
use crate::{
    bounded_commit, commit_ok, commit_through, conflict_of, del, diff, head_tree, live_conflict,
    outcome, put, quota, refusal_text, ren, rig, rig::root, rw, set, view_tree, Tree,
};
use layerfs_protocol::daemon::{CommitControl, ReadyMount, Request};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};

const TARGET: &str = "race/f";
const B_LINE1: &[u8] = b"L1-B\nl2\nl3\n";
const B_APPEND: &[u8] = b"l1\nl2\nl3\nB-append\n";

struct Deferred {
    a: ReadyMount,
    fd: File,
    target: PathBuf,
}

fn base(source: &Path) {
    for directory in ["race", "keep", "own", "cdir"] {
        fs::create_dir(source.join(directory)).unwrap();
    }
    fs::write(source.join(TARGET), b"l1\nl2\nl3\n").unwrap();
    fs::write(source.join("keep/del.txt"), b"del\n").unwrap();
    fs::write(source.join("keep/ren.txt"), b"ren\n").unwrap();
    fs::write(source.join("keep/stay.txt"), b"stay\n").unwrap();
    fs::write(source.join("cdir/seed"), b"seed\n").unwrap();
}
fn scratch(root: &Path) {
    fs::write(root.join("own/scratch"), b"scratch\n").unwrap();
}
fn line1(path: &Path) {
    fs::write(path, B_LINE1).unwrap();
}
fn append(path: &Path) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(b"B-append\n").unwrap();
}
fn setup(
    label: &str,
    profile: Option<layerfs_overlay::ProfileConfig>,
    prepare: &dyn Fn(&Path),
    change: &dyn Fn(&Path),
) -> (rig::Rig, ReadyMount, Deferred) {
    let rig = match profile {
        Some(profile) => rig::Rig::profiled(label, profile, base),
        None => rig::Rig::built(label, base),
    };
    let a = rig.mount_writeback(10);
    let b = rig.mount(2);
    prepare(root(&a));
    change(&root(&b).join(TARGET));
    commit_ok(&rig, b.token, "B publishes the change to the target");

    let target = root(&a).join(TARGET);
    let service = rig.harness.service.clone();
    let token = a.token;
    let late_target = target.clone();
    let (opened, descriptor) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    std::thread::spawn(move || {
        let _recording = Recording::start();
        mark_phases(Some(Box::new(move |phase, end| {
            // Publication is complete. The install checks references again
            // while mutations are held, but opening without truncation is
            // still allowed. Keep the descriptor through that check.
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
            caller: None,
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
    (rig, b, Deferred { a, fd, target })
}
/// The new file, deletion and rename every fold-back test makes after the
/// deferral, applied to the mount and to the model.
fn ordinary_changes(a: &ReadyMount, model: &mut Tree) {
    let mount = root(a);
    fs::write(mount.join("new.txt"), b"new\n").unwrap();
    fs::remove_file(mount.join("keep/del.txt")).unwrap();
    fs::rename(mount.join("keep/ren.txt"), mount.join("keep/renamed.txt")).unwrap();
    set(model, "new.txt", b"new\n");
    del(model, "keep/del.txt");
    ren(model, "keep/ren.txt", "keep/renamed.txt");
}
fn report(what: &str, lines: &[String]) {
    println!("WB3 {what}: {} difference(s)", lines.len());
    for line in lines.iter().take(40) {
        println!("WB3 {what}:   {line}");
    }
}

/// Clean fold-back: the merge changed line 1 of `f`; after the deferral A
/// appends through the late descriptor, makes a new file, deletes one and
/// renames one, closes, Commits. Model: head + A's changes, `f` merged as
/// text (line 1 from the merge, A's line at the end).
#[test]
fn foldback_clean_model() {
    let (rig, b, d) = setup("wb3-fold-clean", None, &scratch, &line1);
    let mut model = head_tree(&rig);
    assert_eq!(model[TARGET].1, B_LINE1, "head holds the merge's change");
    assert!(model.contains_key("own/scratch"));
    println!(
        "WB3 fold_clean: A view of {TARGET} after deferral {:?}",
        String::from_utf8_lossy(&fs::read(&d.target).unwrap())
    );
    ordinary_changes(&d.a, &mut model);
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    drop(fd);
    set(&mut model, TARGET, b"L1-B\nl2\nl3\nA-late\n");
    let (done, answers) = commit_through(&rig, d.a.token, 3, "fold_clean");
    println!("WB3 fold_clean: answers {answers:?}");
    let conflict = conflict_of(&done);
    let lines = match (&done, &conflict) {
        (Ok(_), None) => {
            let head = diff(&head_tree(&rig), &model);
            let view = diff(&view_tree(&d.a), &model);
            report("fold_clean head", &head);
            report("fold_clean view", &view);
            [head, view].concat()
        }
        _ => vec![format!(
            "no clean Commit: {answers:?} conflict {conflict:?}"
        )],
    };
    let _ = rig.harness.try_unmount(d.a.token);
    rig.harness.unmount(&b);
    assert!(lines.is_empty(), "fold-back clean: {lines:#?}");
    rig.finish();
}

/// Conflicting fold-back: the merge appended to `f`, A appends too, plus
/// the ordinary changes. The Commit must answer a content Conflict naming
/// `f` alone, keeping both lines and A's other changes in the view; after
/// A resolves `f` the next Commit publishes exactly the model.
#[test]
fn foldback_conflict_then_resolve() {
    let (rig, b, d) = setup("wb3-fold-conflict", None, &scratch, &append);
    let mut model = head_tree(&rig);
    assert_eq!(model[TARGET].1, B_APPEND);
    ordinary_changes(&d.a, &mut model);
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    drop(fd);
    let (done, answers) = commit_through(&rig, d.a.token, 3, "fold_conflict");
    let conflict = conflict_of(&done);
    println!("WB3 fold_conflict: answers {answers:?} conflict {conflict:?}");
    let mut problems = Vec::new();
    match &conflict {
        Some(paths) => {
            if !paths.contains(TARGET) || paths.matches("\", \"").count() > 1 {
                problems.push(format!("conflict paths {paths}"));
            }
            let view = fs::read(&d.target).unwrap();
            println!(
                "WB3 fold_conflict: view of f {:?}",
                String::from_utf8_lossy(&view)
            );
            for part in [&b"B-append\n"[..], b"A-late\n"] {
                if crate::count(&view, part) != 1 {
                    problems.push(format!("{part:?} not once in conflicted view"));
                }
            }
        }
        None => problems.push(format!("expected a content Conflict: {answers:?}")),
    }
    // Resolve and commit.
    let resolved = b"l1\nl2\nl3\nB-append\nA-late\n";
    fs::write(&d.target, resolved).unwrap();
    set(&mut model, TARGET, resolved);
    let (done, answers) = commit_through(&rig, d.a.token, 3, "fold_conflict resolved");
    println!("WB3 fold_conflict: resolved answers {answers:?}");
    if done.is_ok() && conflict_of(&done).is_none() {
        let head = diff(&head_tree(&rig), &model);
        let view = diff(&view_tree(&d.a), &model);
        report("fold_conflict head", &head);
        report("fold_conflict view", &view);
        problems.extend(head);
        problems.extend(view);
    } else {
        problems.push(format!("resolved Commit refused: {answers:?}"));
    }
    let _ = rig.harness.try_unmount(d.a.token);
    rig.harness.unmount(&b);
    assert!(problems.is_empty(), "fold-back conflict: {problems:#?}");
    rig.finish();
}

/// The files A's own published capture created, changed after the
/// deferral: one deleted, one renamed, one rewritten, while the late
/// descriptor's append forces the fold-back. The head already holds the
/// capture's versions; the fold-back's merge must not bring the deleted
/// file back, keep the renamed one under both names, or lose the rewrite.
#[test]
fn foldback_own_published_files() {
    let prepare = |root: &Path| {
        for (name, body) in [("x", "x\n"), ("y", "y\n"), ("z", "z\n")] {
            fs::write(root.join(format!("own/{name}")), body).unwrap();
        }
    };
    let (rig, b, d) = setup("wb3-fold-own", None, &prepare, &line1);
    let mut model = head_tree(&rig);
    for name in ["x", "y", "z"] {
        assert!(
            model.contains_key(&format!("own/{name}")),
            "the published capture holds own/{name}"
        );
    }
    let mount = root(&d.a).to_path_buf();
    fs::remove_file(mount.join("own/x")).unwrap();
    fs::rename(mount.join("own/y"), mount.join("own/y-moved")).unwrap();
    fs::write(mount.join("own/z"), b"z2\n").unwrap();
    del(&mut model, "own/x");
    ren(&mut model, "own/y", "own/y-moved");
    set(&mut model, "own/z", b"z2\n");
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    drop(fd);
    set(&mut model, TARGET, b"L1-B\nl2\nl3\nA-late\n");
    let (done, answers) = commit_through(&rig, d.a.token, 3, "fold_own");
    let conflict = conflict_of(&done);
    println!("WB3 fold_own: answers {answers:?} conflict {conflict:?}");
    let mut problems = Vec::new();
    if let Some(paths) = &conflict {
        problems.push(format!(
            "content Conflict against its own publication: {paths}"
        ));
        // Resolve as the model says and commit again, to see the tree.
        fs::write(mount.join("own/z"), b"z2\n").unwrap();
        fs::write(&d.target, b"L1-B\nl2\nl3\nA-late\n").unwrap();
        let (again, answers) = commit_through(&rig, d.a.token, 3, "fold_own resolved");
        println!("WB3 fold_own: resolved answers {answers:?}");
        if again.is_err() || conflict_of(&again).is_some() {
            problems.push(format!("resolved Commit refused: {answers:?}"));
        }
    } else if done.is_err() {
        problems.push(format!("no Commit: {answers:?}"));
    }
    let head = diff(&head_tree(&rig), &model);
    let view = diff(&view_tree(&d.a), &model);
    report("fold_own head", &head);
    report("fold_own view", &view);
    problems.extend(head.into_iter().map(|l| format!("head: {l}")));
    problems.extend(view.into_iter().map(|l| format!("view: {l}")));
    let _ = rig.harness.try_unmount(d.a.token);
    rig.harness.unmount(&b);
    assert!(problems.is_empty(), "fold-back of own files: {problems:#?}");
    rig.finish();
}

/// The fold-back Commit while the default Workspace B keeps publishing new
/// files to the Branch, so the head moves during it. Final head: the model
/// (head at deferral + A's changes + `f` merged) plus every file B wrote.
#[test]
fn foldback_while_head_moves() {
    let (rig, b, d) = setup("wb3-fold-moving", None, &scratch, &line1);
    let mut model = head_tree(&rig);
    ordinary_changes(&d.a, &mut model);
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    drop(fd);
    set(&mut model, TARGET, b"L1-B\nl2\nl3\nA-late\n");
    let stop = Arc::new(AtomicBool::new(false));
    let published = Arc::new(AtomicUsize::new(0));
    let (finished, joined) = mpsc::channel();
    let writer = {
        let (stop, published) = (stop.clone(), published.clone());
        let service = rig.harness.service.clone();
        let (token, dir) = (b.token, root(&b).join("cdir"));
        std::thread::spawn(move || {
            let mut written = 0;
            let mut refusals = Vec::new();
            while !stop.load(Ordering::SeqCst) && written < 200 {
                fs::write(dir.join(format!("k{written:03}")), format!("k{written}\n")).unwrap();
                written += 1;
                let done = service.execute_control(&layerfs_protocol::daemon::Request::Commit(
                    layerfs_protocol::daemon::CommitControl {
                        caller: None,
                        token,
                        force: false,
                        message: None,
                        expected: None,
                    },
                ));
                match done {
                    Ok(_) => {
                        published.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(f) => refusals.push(crate::short(&f)),
                }
            }
            let _ = finished.send((written, refusals));
        })
    };
    std::thread::sleep(Duration::from_millis(30));
    let before = published.load(Ordering::SeqCst);
    let (done, answers) = commit_through(&rig, d.a.token, 3, "fold_moving");
    let during = published.load(Ordering::SeqCst) - before;
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::SeqCst);
    let (written, refusals) = joined
        .recv_timeout(Duration::from_secs(40))
        .expect("B's publishing loop hung");
    writer.join().unwrap();
    println!(
        "WB3 fold_moving: A answers {answers:?} conflict {:?}; B published {} Commits ({during} during A's), wrote {written}, refusals {refusals:?}",
        conflict_of(&done),
        published.load(Ordering::SeqCst)
    );
    for k in 0..written {
        set(
            &mut model,
            &format!("cdir/k{k:03}"),
            format!("k{k}\n").as_bytes(),
        );
    }
    let mut problems = Vec::new();
    if done.is_err() || conflict_of(&done).is_some() {
        problems.push(format!("fold-back Commit: {answers:?}"));
    }
    // Settle: B publishes what it has left, A merges it.
    let last_b = bounded_commit(&rig, b.token, "fold_moving: B final");
    let last_a = bounded_commit(&rig, d.a.token, "fold_moving: A final");
    println!(
        "WB3 fold_moving: B final {} A final {}",
        outcome(&last_b),
        outcome(&last_a)
    );
    let head = diff(&head_tree(&rig), &model);
    let view = diff(&view_tree(&d.a), &model);
    report("fold_moving head", &head);
    report("fold_moving view", &view);
    problems.extend(head.into_iter().map(|l| format!("head: {l}")));
    problems.extend(view.into_iter().map(|l| format!("view: {l}")));
    let _ = rig.harness.try_unmount(d.a.token);
    rig.harness.unmount(&b);
    assert!(
        problems.is_empty(),
        "fold-back under a moving head: {problems:#?}"
    );
    rig.finish();
}

/// Write-out `NoSpace` during the fold-back Commit: A writes 4 MiB it never
/// syncs to a fresh file (the overlay quota is far smaller) and appends
/// through the late descriptor. The Commit that resolves the custody must
/// refuse `Failed` at `commit:writeback` naming the file; after A removes
/// it, the next Commit publishes the model exactly.
#[test]
fn nospace_during_foldback() {
    let (rig, b, d) = setup("wb3-fold-nospace", Some(quota(96)), &scratch, &line1);
    let mut model = head_tree(&rig);
    let mount = root(&d.a).to_path_buf();
    fs::write(mount.join("new.txt"), b"new\n").unwrap();
    set(&mut model, "new.txt", b"new\n");
    let big = rw(&mount.join("big.bin"));
    put(&big, 0, &crate::bytes_seeded(91, 4 << 20));
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    drop(fd);
    set(&mut model, TARGET, b"L1-B\nl2\nl3\nA-late\n");
    let first = bounded_commit(&rig, d.a.token, "fold_nospace: resolving Commit");
    let text = refusal_text(&first);
    println!("WB3 fold_nospace: first {text}");
    let status = rig.harness.status(d.a.token);
    println!(
        "WB3 fold_nospace: activity after {:?}",
        format!("{:?}", status.activity)
    );
    let mut problems = Vec::new();
    if !(text.contains("commit:writeback") && text.contains("big.bin")) {
        problems.push(format!(
            "expected Failed commit:writeback naming big.bin: {text}"
        ));
    }
    let synced = big.sync_all();
    println!("WB3 fold_nospace: writer fsync after {synced:?}");
    drop(big);
    fs::remove_file(mount.join("big.bin")).unwrap();
    let (done, answers) = commit_through(&rig, d.a.token, 3, "fold_nospace: after removal");
    println!(
        "WB3 fold_nospace: answers {answers:?} conflict {:?}",
        conflict_of(&done)
    );
    if done.is_err() || conflict_of(&done).is_some() {
        problems.push(format!("Commit after removal: {answers:?}"));
    }
    let head = diff(&head_tree(&rig), &model);
    let view = diff(&view_tree(&d.a), &model);
    report("fold_nospace head", &head);
    report("fold_nospace view", &view);
    problems.extend(head.into_iter().map(|l| format!("head: {l}")));
    problems.extend(view.into_iter().map(|l| format!("view: {l}")));
    let _ = rig.harness.try_unmount(d.a.token);
    rig.harness.unmount(&b);
    assert!(
        problems.is_empty(),
        "NoSpace during fold-back: {problems:#?}"
    );
    rig.finish();
}

/// A base file the published capture modified, deleted after the deferral
/// (with the late append forcing the fold-back): the final head must not
/// hold it, and the Workspace must not be told it conflicts with itself.
#[test]
fn foldback_capture_modified_then_deleted() {
    let prepare = |root: &Path| {
        fs::write(root.join("keep/stay.txt"), b"stay-A\n").unwrap();
    };
    let (rig, b, d) = setup("wb3-fold-moddel", None, &prepare, &line1);
    let mut model = head_tree(&rig);
    assert_eq!(
        model["keep/stay.txt"].1, b"stay-A\n",
        "the capture's change is published"
    );
    fs::remove_file(root(&d.a).join("keep/stay.txt")).unwrap();
    del(&mut model, "keep/stay.txt");
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    drop(fd);
    set(&mut model, TARGET, b"L1-B\nl2\nl3\nA-late\n");
    let (done, answers) = commit_through(&rig, d.a.token, 3, "fold_moddel");
    let conflict = conflict_of(&done);
    println!("WB3 fold_moddel: answers {answers:?} conflict {conflict:?}");
    let mut problems = Vec::new();
    if let Some(paths) = &conflict {
        problems.push(format!(
            "content Conflict against its own publication: {paths}"
        ));
        println!(
            "WB3 fold_moddel: view has keep/stay.txt {:?}",
            fs::read(root(&d.a).join("keep/stay.txt"))
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        );
        let _ = fs::remove_file(root(&d.a).join("keep/stay.txt"));
        fs::write(&d.target, b"L1-B\nl2\nl3\nA-late\n").unwrap();
        let (again, answers) = commit_through(&rig, d.a.token, 3, "fold_moddel resolved");
        println!("WB3 fold_moddel: resolved answers {answers:?}");
        if again.is_err() || conflict_of(&again).is_some() {
            problems.push(format!("resolved Commit refused: {answers:?}"));
        }
    } else if done.is_err() {
        problems.push(format!("no Commit: {answers:?}"));
    }
    let head = diff(&head_tree(&rig), &model);
    report("fold_moddel head", &head);
    problems.extend(head.into_iter().map(|l| format!("head: {l}")));
    let _ = rig.harness.try_unmount(d.a.token);
    rig.harness.unmount(&b);
    assert!(
        problems.is_empty(),
        "fold-back of a modified then deleted file: {problems:#?}"
    );
    rig.finish();
}

/// The reviewer's case: after the deferral another Workspace X, bound at
/// the head that holds W's publication, deletes a file W's capture created
/// and reverts a base file W's capture changed, and publishes. W's
/// fold-back must merge against its capture, not the old base: the head
/// keeps X's delete and revert, with no Conflict, and W's late append.
#[test]
fn foldback_keeps_another_workspaces_delete_and_revert() {
    let prepare = |root: &Path| {
        fs::write(root.join("own/c"), b"c\n").unwrap();
        fs::write(root.join("keep/stay.txt"), b"stay-A\n").unwrap();
    };
    let (rig, b, d) = setup("wb3-fold-other", None, &prepare, &line1);
    let created = "own/c";
    let published = head_tree(&rig);
    assert!(published.contains_key(created), "the capture is published");
    assert_eq!(published["keep/stay.txt"].1, b"stay-A\n");
    // X binds at the head with W's publication, deletes and reverts.
    let x = rig.mount(3);
    fs::remove_file(root(&x).join(created)).unwrap();
    fs::write(root(&x).join("keep/stay.txt"), b"stay\n").unwrap();
    let pushed = bounded_commit(&rig, x.token, "fold_other: X publishes");
    println!("WB3 fold_other: X {}", outcome(&pushed));
    let mut model = head_tree(&rig);
    let mut problems = Vec::new();
    if model.contains_key(created) || model["keep/stay.txt"].1 != b"stay\n" {
        problems.push("X's Commit did not publish its delete and revert".to_owned());
    }
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    drop(fd);
    set(&mut model, TARGET, b"L1-B\nl2\nl3\nA-late\n");
    let (done, answers) = commit_through(&rig, d.a.token, 3, "fold_other");
    let conflict = conflict_of(&done);
    println!("WB3 fold_other: answers {answers:?} conflict {conflict:?}");
    if conflict.is_some() || done.is_err() {
        problems.push(format!(
            "fold-back Commit: {answers:?} conflict {conflict:?}"
        ));
    }
    let head = diff(&head_tree(&rig), &model);
    let view = diff(&view_tree(&d.a), &model);
    report("fold_other head", &head);
    report("fold_other view", &view);
    problems.extend(head.into_iter().map(|l| format!("head: {l}")));
    problems.extend(view.into_iter().map(|l| format!("view: {l}")));
    let _ = rig.harness.try_unmount(d.a.token);
    rig.harness.unmount(&x);
    rig.harness.unmount(&b);
    assert!(
        problems.is_empty(),
        "fold-back over another Workspace's delete and revert: {problems:#?}"
    );
    rig.finish();
}

/// Late bytes written through the still-open descriptor and never synced
/// (dirty pages in the kernel, no rows yet), then a Commit. The Commit route
/// drains before it resolves the custody, so they are rows the resolution
/// sees and the capture folds back; the answer is not the waiting
/// `LiveConflict` with the publication known, whether or not a status
/// drained first. With the descriptor still open the folded-back merge is
/// refused `LiveConflict` with nothing published; once it is closed the next
/// Commit merges the late bytes.
#[test]
fn foldback_unsynced_late_bytes_are_drained_before_the_resolution() {
    let (rig, b, d) = setup("wb3-fold-unsynced", None, &scratch, &line1);
    let mut model = head_tree(&rig);
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    let first = bounded_commit(&rig, d.a.token, "fold_unsynced: descriptor open");
    let activity = format!("{:?}", rig.harness.status(d.a.token).activity);
    println!(
        "WB3 fold_unsynced: first {} activity {activity}",
        outcome(&first)
    );
    let mut problems = Vec::new();
    if crate::live_conflict(&first) == Some(true) {
        problems.push(format!(
            "resolution waited instead of folding back: {}",
            outcome(&first)
        ));
    }
    if activity.contains("LocalFailure") {
        problems.push(format!("custody still retained: {activity}"));
    }
    drop(fd);
    set(&mut model, TARGET, b"L1-B\nl2\nl3\nA-late\n");
    let (done, answers) = commit_through(&rig, d.a.token, 3, "fold_unsynced: closed");
    let conflict = conflict_of(&done);
    println!("WB3 fold_unsynced: answers {answers:?} conflict {conflict:?}");
    if done.is_err() || conflict.is_some() {
        problems.push(format!(
            "Commit after close: {answers:?} conflict {conflict:?}"
        ));
    }
    let head = diff(&head_tree(&rig), &model);
    let view = diff(&view_tree(&d.a), &model);
    report("fold_unsynced head", &head);
    report("fold_unsynced view", &view);
    problems.extend(head.into_iter().map(|l| format!("head: {l}")));
    problems.extend(view.into_iter().map(|l| format!("view: {l}")));
    let _ = rig.harness.try_unmount(d.a.token);
    rig.harness.unmount(&b);
    assert!(
        problems.is_empty(),
        "unsynced late bytes before the resolution: {problems:#?}"
    );
    rig.finish();
}
