//! The fold-back Commit while another Workspace X publishes a Commit every
//! few milliseconds. X adds one file per Commit and rewrites
//! `keep/stay.txt`, which A's published capture changed; A does not touch
//! it again. Against the capture as merge base, X's latest `keep/stay.txt`
//! wins with no Conflict (against the old base it would conflict).
use crate::{
    bounded_commit, check, clean, commit_through, conflict_of, defer_same, head_tree, late_append,
    ordinary_changes, outcome, rig, rig::root, set, short, Window, MERGED_LATE,
};
use layerfs_protocol::daemon::{CommitControl, Request};
use std::{
    fs,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

#[test]
fn foldback_against_commit_stream() {
    let rig = rig::Rig::built("wb4-stream", crate::base);
    let b = rig.mount(2);
    let a = rig.mount_writeback(1);
    let mount = root(&a).to_path_buf();
    let before = |k: usize| {
        fs::write(mount.join("keep/stay.txt"), format!("stay-A{k}\n")).unwrap();
    };
    let mut window = Window::default();
    let mut next = 0;
    let deadline = Instant::now() + Duration::from_secs(60);
    let Some((fd, k)) = defer_same(&rig, &a, &b, &mut window, &mut next, deadline, &before) else {
        let _ = rig.harness.try_unmount(a.token);
        rig.harness.unmount(&b);
        rig.finish();
        panic!("NOT_REACHED: no published-not-installed attempt");
    };
    let name = format!("race/f{k:03}");
    let mut problems = Vec::new();
    let mut model = head_tree(&rig);
    if model["keep/stay.txt"].1 != format!("stay-A{k}\n").as_bytes() {
        problems.push("the publication lacks the capture's stay-A".to_owned());
    }
    ordinary_changes(&a, &mut model);
    late_append(fd, b"A-late\n");
    set(&mut model, &name, MERGED_LATE);
    let x = rig.mount(3);
    let stop = Arc::new(AtomicBool::new(false));
    let published = Arc::new(AtomicUsize::new(0));
    let (finished, joined) = mpsc::channel();
    let writer = {
        let (stop, published) = (stop.clone(), published.clone());
        let service = rig.harness.service.clone();
        let (token, dir) = (x.token, root(&x).to_path_buf());
        std::thread::spawn(move || {
            let mut written = 0usize;
            let mut refusals = Vec::new();
            while !stop.load(Ordering::SeqCst) && written < 400 {
                fs::write(
                    dir.join(format!("cdir/s{written:03}")),
                    format!("s{written}\n"),
                )
                .unwrap();
                fs::write(dir.join("keep/stay.txt"), format!("stay-X{written}\n")).unwrap();
                written += 1;
                let done = service.execute_control(&Request::Commit(CommitControl {
                    caller: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                }));
                match done {
                    Ok(_) => {
                        published.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(f) => refusals.push(short(&f)),
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = finished.send((written, refusals));
        })
    };
    std::thread::sleep(Duration::from_millis(40));
    let before = published.load(Ordering::SeqCst);
    let (done, answers) = commit_through(&rig, a.token, 3, "s9 fold-back");
    let during = published.load(Ordering::SeqCst) - before;
    std::thread::sleep(Duration::from_millis(200));
    stop.store(true, Ordering::SeqCst);
    let (written, refusals) = joined
        .recv_timeout(Duration::from_secs(40))
        .expect("X's stream hung");
    writer.join().unwrap();
    println!(
        "WB4 s9: A answers {answers:?} conflict {:?}; X published {} ({during} during A's), wrote {written}, refusals {refusals:?}",
        conflict_of(&done),
        published.load(Ordering::SeqCst)
    );
    if during == 0 {
        problems.push("NOT_REACHED: the head did not move during the fold-back".to_owned());
    }
    if !clean(&done) {
        problems.push(format!(
            "fold-back Commit: {answers:?} {:?}",
            conflict_of(&done)
        ));
    }
    for k in 0..written {
        set(
            &mut model,
            &format!("cdir/s{k:03}"),
            format!("s{k}\n").as_bytes(),
        );
    }
    if written > 0 {
        set(
            &mut model,
            "keep/stay.txt",
            format!("stay-X{}\n", written - 1).as_bytes(),
        );
    }
    let last_x = bounded_commit(&rig, x.token, "s9 X final");
    let last_a = bounded_commit(&rig, a.token, "s9 A final");
    for (who, done) in [("X", &last_x), ("A", &last_a)] {
        if !clean(done) {
            problems.push(format!("s9 final {who}: {}", outcome(done)));
        }
    }
    problems.extend(check(&rig, Some(&a), &model, "s9"));
    let _ = rig.harness.try_unmount(a.token);
    let _ = rig.harness.try_unmount(x.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s9: {problems:#?}");
}
