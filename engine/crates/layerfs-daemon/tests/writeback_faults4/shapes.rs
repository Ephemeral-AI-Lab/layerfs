//! Fold-backs over particular shapes of the capture's change: a directory
//! tree the capture created, renamed and thinned after the deferral while
//! another Workspace edits inside it; a base file the capture deleted and A
//! recreated while the other side modified it; `.lww` files changed by the
//! capture, by the late rows and by the head.
use crate::{
    bounded_commit, check, clean, commit_through, conflict_of, defer, del, head_tree, late_append,
    line1, outcome, rig, rig::root, set, setup, Tree, BUDGET, MERGED_LATE,
};
use layerfs_protocol::daemon::Reply;
use std::{fs, path::Path, time::Duration};

/// Moves every model entry at or under `from` to `to`.
fn ren_dir(t: &mut Tree, from: &str, to: &str) {
    let moved: Vec<String> = t
        .keys()
        .filter(|k| *k == from || k.starts_with(&format!("{from}/")))
        .cloned()
        .collect();
    assert!(!moved.is_empty(), "model: {from} absent");
    for key in moved {
        let value = t.remove(&key).unwrap();
        t.insert(format!("{to}{}", &key[from.len()..]), value);
    }
}

/// The capture created `treeNNN/` with ten files. After the deferral A
/// renames it to `movedNNN/`, deletes the even files and adds two; X, bound
/// at the head holding the publication, edits `t1` and `t3` in place. The
/// fold-back must merge X's edits into the moved directory: no copy left
/// under the old name, no deleted file back, no Conflict.
#[test]
fn foldback_directory_tree() {
    let prepare = |root: &Path, n: usize| {
        let dir = root.join(format!("tree{n:03}"));
        fs::create_dir(&dir).unwrap();
        for i in 0..10 {
            fs::write(dir.join(format!("t{i}")), format!("t{i}\n")).unwrap();
        }
    };
    let (rig, b, d) = setup("wb4-tree", &prepare, &line1);
    let n = d.round;
    let (old, new) = (format!("tree{n:03}"), format!("moved{n:03}"));
    let mut problems = Vec::new();
    let mut model = head_tree(&rig);
    if !model.contains_key(&format!("{old}/t9")) {
        problems.push("the publication lacks the capture's tree".to_owned());
    }
    let mount = root(&d.a).to_path_buf();
    fs::rename(mount.join(&old), mount.join(&new)).unwrap();
    ren_dir(&mut model, &old, &new);
    for i in (0..10).step_by(2) {
        fs::remove_file(mount.join(format!("{new}/t{i}"))).unwrap();
        del(&mut model, &format!("{new}/t{i}"));
    }
    for name in ["a1", "a2"] {
        fs::write(mount.join(format!("{new}/{name}")), format!("{name}\n")).unwrap();
        set(
            &mut model,
            &format!("{new}/{name}"),
            format!("{name}\n").as_bytes(),
        );
    }
    let x = rig.mount(3);
    for i in [1, 3] {
        fs::write(root(&x).join(format!("{old}/t{i}")), format!("t{i}-X\n")).unwrap();
        set(
            &mut model,
            &format!("{new}/t{i}"),
            format!("t{i}-X\n").as_bytes(),
        );
    }
    let pushed = bounded_commit(&rig, x.token, "s6 X publishes");
    if !clean(&pushed) {
        problems.push(format!("X: {}", outcome(&pushed)));
    }
    late_append(d.fd, b"A-late\n");
    set(&mut model, &d.name, MERGED_LATE);
    let (done, answers) = commit_through(&rig, d.a.token, 3, "s6 fold-back");
    println!(
        "WB4 s6: answers {answers:?} conflict {:?}",
        conflict_of(&done)
    );
    if !clean(&done) {
        problems.push(format!(
            "fold-back: {answers:?} conflict {:?}",
            conflict_of(&done)
        ));
    }
    problems.extend(check(&rig, Some(&d.a), &model, "s6"));
    let _ = rig.harness.try_unmount(d.a.token);
    let _ = rig.harness.try_unmount(x.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s6: {problems:#?}");
}

/// The capture deleted base file `gone/dNNN`; X, bound before the race
/// (at the base), modifies it, gets the modify/delete Conflict, keeps its
/// version and publishes it. A recreates the file with new bytes after the
/// deferral. The fold-back must report one Conflict, on that file only
/// (both sides added it since the capture); the resolution publishes the
/// model.
#[test]
fn foldback_deleted_then_recreated() {
    let prepare = |root: &Path, n: usize| {
        fs::remove_file(root.join(format!("gone/d{n:03}"))).unwrap();
    };
    let rig = rig::Rig::built("wb4-recreate", crate::base);
    let b = rig.mount(2);
    let x = rig.mount(3);
    let d = defer(&rig, &b, BUDGET, &prepare, &line1)
        .unwrap_or_else(|| panic!("NOT_REACHED: no published-not-installed round"));
    let n = d.round;
    let path = format!("gone/d{n:03}");
    let mut problems = Vec::new();
    if head_tree(&rig).contains_key(&path) {
        problems.push(format!("the publication still holds {path}"));
    }
    fs::write(root(&x).join(&path), b"X-mod\n").unwrap();
    let first = bounded_commit(&rig, x.token, "s7 X modifies");
    println!(
        "WB4 s7: X first {} conflict {:?}",
        outcome(&first),
        conflict_of(&first)
    );
    if conflict_of(&first).is_some() {
        fs::write(root(&x).join(&path), b"X-mod\n").unwrap();
        let again = bounded_commit(&rig, x.token, "s7 X keeps its version");
        if !clean(&again) {
            problems.push(format!("X resolution: {}", outcome(&again)));
        }
    } else if !clean(&first) {
        problems.push(format!("X: {}", outcome(&first)));
    }
    let mut model = head_tree(&rig);
    if model.get(&path).map(|e| e.1.as_slice()) != Some(&b"X-mod\n"[..]) {
        problems.push(format!("head after X lacks {path} = X-mod"));
    }
    fs::write(root(&d.a).join(&path), b"A-new\n").unwrap();
    late_append(d.fd, b"A-late\n");
    set(&mut model, &d.name, MERGED_LATE);
    let (done, answers) = commit_through(&rig, d.a.token, 3, "s7 fold-back");
    let conflict = conflict_of(&done);
    println!("WB4 s7: answers {answers:?} conflict {conflict:?}");
    match &conflict {
        Some(paths) if paths.contains(&path) && paths.matches("\", \"").count() == 1 => {}
        other => problems.push(format!(
            "expected one Conflict on {path}: {answers:?} {other:?}"
        )),
    }
    let view = fs::read(root(&d.a).join(&path)).unwrap_or_default();
    println!(
        "WB4 s7: view of {path} {:?}",
        String::from_utf8_lossy(&view)
    );
    let resolved = b"A-new\nX-mod\n";
    fs::write(root(&d.a).join(&path), resolved).unwrap();
    set(&mut model, &path, resolved);
    let (done, answers) = commit_through(&rig, d.a.token, 3, "s7 resolution");
    if !clean(&done) {
        problems.push(format!("resolution: {answers:?}"));
    }
    problems.extend(check(&rig, Some(&d.a), &model, "s7"));
    let _ = rig.harness.try_unmount(d.a.token);
    let _ = rig.harness.try_unmount(x.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s7: {problems:#?}");
}

/// `.lww` lists `*.cfg`. The capture wrote both `cfg/*.cfg`. After the
/// deferral A writes `two.cfg`, then X (bound at the head) writes both and
/// publishes, then A writes `one.cfg`. The fold-back merges with the head
/// against the capture: both sides changed both files, so the newer
/// modification wins (`.lww` rule, merge.md row 3): `one.cfg` is A's,
/// `two.cfg` is X's.
#[test]
fn foldback_lww() {
    let prepare = |root: &Path, n: usize| {
        for name in ["one", "two"] {
            fs::write(root.join(format!("cfg/{name}.cfg")), format!("A1-{n}\n")).unwrap();
        }
    };
    let (rig, b, d) = setup("wb4-lww", &prepare, &line1);
    let n = d.round;
    let mut problems = Vec::new();
    let mut model = head_tree(&rig);
    if model["cfg/one.cfg"].1 != format!("A1-{n}\n").as_bytes() {
        problems.push("the publication lacks the capture's cfg".to_owned());
    }
    let mount = root(&d.a).to_path_buf();
    fs::write(mount.join("cfg/two.cfg"), b"A2\n").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let x = rig.mount(3);
    fs::write(root(&x).join("cfg/one.cfg"), b"X3\n").unwrap();
    fs::write(root(&x).join("cfg/two.cfg"), b"X3\n").unwrap();
    let pushed = bounded_commit(&rig, x.token, "s8 X publishes");
    if !clean(&pushed) {
        problems.push(format!("X: {}", outcome(&pushed)));
    }
    std::thread::sleep(Duration::from_millis(50));
    fs::write(mount.join("cfg/one.cfg"), b"A2\n").unwrap();
    set(&mut model, "cfg/one.cfg", b"A2\n");
    set(&mut model, "cfg/two.cfg", b"X3\n");
    late_append(d.fd, b"A-late\n");
    set(&mut model, &d.name, MERGED_LATE);
    let (done, answers) = commit_through(&rig, d.a.token, 3, "s8 fold-back");
    println!(
        "WB4 s8: answers {answers:?} conflict {:?}",
        conflict_of(&done)
    );
    if let Ok(ok) = &done {
        if let Reply::MergeCommitted(merged) = &ok.reply {
            let text: String = format!("{merged:?}");
            let at = text.find("lww").unwrap_or(0);
            println!(
                "WB4 s8: merge report {}",
                &text[at..text.len().min(at + 600)]
            );
        }
    }
    if !clean(&done) {
        problems.push(format!(
            "fold-back: {answers:?} conflict {:?}",
            conflict_of(&done)
        ));
    }
    problems.extend(check(&rig, Some(&d.a), &model, "s8"));
    let _ = rig.harness.try_unmount(d.a.token);
    let _ = rig.harness.try_unmount(x.token);
    rig.harness.unmount(&b);
    rig.finish();
    assert!(problems.is_empty(), "s8: {problems:#?}");
}
