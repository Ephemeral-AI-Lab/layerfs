//! Two deferrals in a row: a writeback Workspace's merged Commit is
//! published and not installed; late rows fold it back (merge base: the
//! first capture's candidate) and the continued merged Commit is published
//! and not installed again, before any install; late rows fold that back
//! too (merge base: the second capture's candidate), and the final Commit
//! must publish exactly the second publication plus what A did since. A
//! stale first merge base would bring back `newK.txt`, which A created
//! after the first deferral (so the second publication holds it) and
//! deleted after the second.
use crate::{
    check, clean, commit_through, conflict_of, defer_on, del, head_tree, late_append, line1,
    mounted::until, rig, rig::root, set, MERGED_LATE,
};
use std::fs;

#[test]
fn two_deferrals_then_final_commit() {
    let rig = rig::Rig::built("wb4-two-deferrals", crate::base);
    let b = rig.mount(2);
    let a = rig.mount_writeback(1);
    let (first, second) = (0, 1);
    fs::write(root(&a).join("own/scratch"), b"s\n").unwrap();
    let fd = defer_on(&rig, &a, &b, first, &line1);
    // Late bytes over the first race file and a new file, both folded back.
    fs::write(root(&a).join(format!("new{first:03}.txt")), b"new\n").unwrap();
    late_append(fd, b"A-late\n");
    until("the late descriptor released", || {
        rig.harness.engine_resources(a.token).open.file_handles == 0
    });
    let fd2 = defer_on(&rig, &a, &b, second, &line1);
    let mut problems = Vec::new();
    let mut model = head_tree(&rig);
    // The second publication holds the first fold-back's merge.
    let f1 = format!("race/f{first:03}");
    let new = format!("new{first:03}.txt");
    if model.get(&f1).map(|e| e.1.as_slice()) != Some(MERGED_LATE) {
        problems.push(format!(
            "second publication's {f1}: {:?}",
            model
                .get(&f1)
                .map(|e| String::from_utf8_lossy(&e.1).into_owned())
        ));
    }
    if !model.contains_key(&new) {
        problems.push(format!("second publication lacks {new}"));
    }
    // After the second deferral: delete newK.txt, late bytes over f(second).
    fs::remove_file(root(&a).join(&new)).unwrap();
    del(&mut model, &new);
    late_append(fd2, b"A-late2\n");
    set(
        &mut model,
        &format!("race/f{second:03}"),
        b"L1-B\nl2\nl3\nA-late2\n",
    );
    let (done, answers) = commit_through(&rig, a.token, 3, "s5 final");
    println!(
        "WB4 s5: final answers {answers:?} conflict {:?}",
        conflict_of(&done)
    );
    if !clean(&done) {
        problems.push(format!(
            "final Commit: {answers:?} {:?}",
            conflict_of(&done)
        ));
    }
    problems.extend(check(&rig, Some(&a), &model, "s5"));
    let _ = rig.harness.try_unmount(a.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s5: {problems:#?}");
}
