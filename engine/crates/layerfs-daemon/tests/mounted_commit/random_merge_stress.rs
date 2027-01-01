//! Real Linux FUSE stress test: >= 1,000 rounds of concurrent reader/writer
//! traffic on Workspace A while Workspace B commits random creates, edits,
//! renames, replacements, hard links, unlinks, and rmdirs and Workspace A
//! merges each round (#549 blocker #1).
#![cfg(target_os = "linux")]
use crate::model::assert_same;
use crate::rig::{host, root, Rig};
use layerfs_history::CommitOutcome;
use layerfs_protocol::daemon::{ControlCode, Reply};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread,
};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn seed_tree(source: &Path) {
    fs::create_dir_all(source.join("shared/sub")).unwrap();
    fs::create_dir_all(source.join("a_dir")).unwrap();
    fs::create_dir_all(source.join("b_dir")).unwrap();
    for i in 0..24 {
        fs::write(
            source.join(format!("shared/f{i:02}")),
            format!("init-{i}\n"),
        )
        .unwrap();
    }
    fs::write(source.join("shared/sub/item"), b"sub-init\n").unwrap();
    fs::write(source.join("a_dir/own"), b"a-init\n").unwrap();
    fs::write(source.join("b_dir/item"), b"b-init\n").unwrap();
}

fn allowed_concurrent_err(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::NotFound
            | ErrorKind::AlreadyExists
            | ErrorKind::NotADirectory
            | ErrorKind::IsADirectory
    )
}

fn mutate_b(b_root: &Path, round: usize, rng: &mut Rng) {
    let shared = b_root.join("shared");
    let b_dir = b_root.join("b_dir");
    let slot = rng.below(24);
    let target = shared.join(format!("f{slot:02}"));
    let tmp = shared.join(format!(".tmp-{round}"));
    match rng.below(10) {
        0 | 1 => {
            let body = format!("r{round}-len-{}\n", "x".repeat(rng.below(256)));
            fs::write(&tmp, body).unwrap();
            fs::rename(&tmp, &target).unwrap();
        }
        2 => {
            let _ = fs::remove_file(&target);
        }
        3 => {
            let other = shared.join(format!("f{:02}", rng.below(24)));
            let _ = fs::rename(&target, &other);
        }
        4 => {
            let _ = fs::write(
                b_dir.join(format!("b-{}", round % 16)),
                format!("b-round-{round}\n"),
            );
        }
        5 => {
            let link = shared.join(format!("hl-{}", round % 8));
            let _ = fs::remove_file(&link);
            if target.exists() {
                let _ = fs::hard_link(&target, &link);
            }
        }
        6 => {
            let sub = shared.join("sub");
            let _ = fs::remove_dir_all(&sub);
            fs::create_dir(&sub).unwrap();
            fs::write(sub.join(format!("s-{round}")), format!("sub-{round}\n")).unwrap();
        }
        7 => {
            let _ = fs::write(&target, format!("overwrite-{round}\n"));
        }
        8 => {
            let _ = fs::remove_file(b_dir.join(format!("b-{}", round % 16)));
        }
        _ => {
            let extra = b_dir.join(format!("d-{}", round % 4));
            let _ = fs::remove_dir_all(&extra);
            let _ = fs::create_dir(&extra);
            let _ = fs::write(extra.join("x"), format!("dx-{round}\n"));
        }
    }
}

fn run_stress(label: &'static str, writeback: bool, rounds: usize, tag_base: u8) {
    let rig = Rig::built(label, seed_tree);
    let a = if writeback {
        rig.mount_writeback(tag_base)
    } else {
        rig.mount(tag_base)
    };
    let b = if writeback {
        rig.mount_writeback(tag_base + 1)
    } else {
        rig.mount(tag_base + 1)
    };

    let stop = Arc::new(AtomicBool::new(false));
    let hard_errors = Arc::new(AtomicU64::new(0));
    let a_path = root(&a).to_path_buf();
    let mut workers = Vec::new();

    let pause_readers = Arc::new(AtomicBool::new(false));
    for tid in 0..4u64 {
        let stop = stop.clone();
        let pause_readers = pause_readers.clone();
        let hard_errors = hard_errors.clone();
        let base = a_path.clone();
        workers.push(thread::spawn(move || {
            let mut rng = Rng(0x517c_c1b7_2722_0a95 ^ ((tid + 1) * 0x9e37_79b9));
            let mut buf = [0u8; 512];
            let mut iter = 0usize;
            while !stop.load(Ordering::Relaxed) {
                if pause_readers.load(Ordering::Relaxed) {
                    thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                iter += 1;
                let shared = base.join("shared");
                match rng.below(5) {
                    0 => match fs::read_dir(&shared) {
                        Ok(entries) => {
                            for entry in entries {
                                match entry {
                                    Ok(entry) => {
                                        if let Err(err) = fs::symlink_metadata(entry.path()) {
                                            if !allowed_concurrent_err(err.kind()) {
                                                eprintln!(
                                                    "STRESS[{label}] t{tid} stat err: {err:?}"
                                                );
                                                hard_errors.fetch_add(1, Ordering::Relaxed);
                                            }
                                        }
                                    }
                                    Err(err) if err.raw_os_error() == Some(nix::libc::ESTALE) => {}
                                    Err(err) if allowed_concurrent_err(err.kind()) => {}
                                    Err(err) => {
                                        eprintln!("STRESS[{label}] t{tid} readdir err: {err:?}");
                                        hard_errors.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        Err(err) if err.raw_os_error() == Some(nix::libc::ESTALE) => {}
                        Err(err) if allowed_concurrent_err(err.kind()) => {}
                        Err(err) => {
                            eprintln!("STRESS[{label}] t{tid} opendir err: {err:?}");
                            hard_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                    1 => {
                        let p = shared.join(format!("f{:02}", rng.below(24)));
                        match OpenOptions::new().read(true).open(&p) {
                            Ok(mut f) => {
                                if let Err(err) = f.read(&mut buf) {
                                    if err.raw_os_error() != Some(nix::libc::ESTALE) {
                                        eprintln!("STRESS[{label}] t{tid} read err: {err:?}");
                                        hard_errors.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                            Err(err) if allowed_concurrent_err(err.kind()) => {}
                            Err(err) => {
                                eprintln!("STRESS[{label}] t{tid} open err: {err:?}");
                                hard_errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    2 => {
                        let sub = shared.join("sub");
                        if let Ok(entries) = fs::read_dir(&sub) {
                            for entry in entries.flatten() {
                                let _ = fs::read(entry.path());
                            }
                        }
                    }
                    3 => {
                        let p = base.join("b_dir").join(format!("b-{}", rng.below(16)));
                        let _ = fs::read(&p);
                    }
                    _ => {
                        if tid == 0 {
                            let p = base.join("a_dir").join(format!("w-{}-{}", tid, iter % 8));
                            if let Ok(mut f) = OpenOptions::new()
                                .create(true)
                                .write(true)
                                .truncate(true)
                                .open(&p)
                            {
                                let _ = f.write_all(format!("iter-{iter}\n").as_bytes());
                            }
                            thread::sleep(std::time::Duration::from_millis(1));
                        } else {
                            let p = base.join("a_dir").join(format!("w-0-{}", rng.below(8)));
                            let _ = fs::symlink_metadata(&p);
                        }
                    }
                }
            }
        }));
    }

    let mut rng = Rng(0xd1b5_4a32_d192_ed03 ^ u64::from(tag_base));
    let mut last_root = None;
    let mut live_conflicts = 0usize;
    let mut merged = 0usize;
    let mut round = 0usize;
    let max_attempts = rounds * 20;
    while merged < rounds {
        assert!(
            round < max_attempts,
            "STRESS[{label}] stalled: merged={merged}/{rounds} live_conflicts={live_conflicts}"
        );
        round += 1;
        mutate_b(root(&b), round, &mut rng);
        let b_res = rig.commit(b.token);
        assert!(
            b_res.is_ok(),
            "STRESS[{label}] round {round} B commit failed: {b_res:?} broken={:?}",
            rig.harness.status(b.token).broken
        );
        // Touch a disjoint file on A every round so A's Commit merges B's changes.
        fs::write(root(&a).join("a_dir/own"), format!("a-round-{round}\n")).unwrap();
        let a_res = rig.commit(a.token);
        let broken = rig.harness.status(a.token).broken;
        assert!(
            broken.is_none(),
            "STRESS[{label}] round {round} A broken={broken:?} res={a_res:?}"
        );
        let done = match a_res {
            Ok(done) => done,
            // A concurrent writer on A writing during A's merge legitimately
            // produces LiveConflict (Busy) with the capture folded back.
            Err(err) if err.wire().code == ControlCode::Busy => {
                live_conflicts += 1;
                if writeback {
                    // On writeback mounts, open handles legitimately defer merges
                    // until closed; yield briefly so retries measure merges, not spin.
                    pause_readers.store(true, Ordering::Relaxed);
                    thread::sleep(std::time::Duration::from_millis(3));
                    let retry = rig.commit(a.token);
                    pause_readers.store(false, Ordering::Relaxed);
                    if let Ok(done) = retry {
                        merged += 1;
                        if let Reply::Committed {
                            outcome: CommitOutcome::Committed { record, .. },
                            ..
                        } = done.reply
                        {
                            last_root = Some(record.root);
                        }
                    }
                }
                continue;
            }
            Err(err) => panic!("STRESS[{label}] round {round} A commit failed: {err:?}"),
        };
        merged += 1;
        if let Reply::Committed {
            outcome: CommitOutcome::Committed { record, .. },
            ..
        } = done.reply
        {
            last_root = Some(record.root);
        }
    }

    stop.store(true, Ordering::Relaxed);
    for worker in workers {
        worker.join().unwrap();
    }
    let errs = hard_errors.load(Ordering::Relaxed);
    assert_eq!(errs, 0, "STRESS[{label}] observed {errs} hard FUSE errors");
    assert!(rig.harness.status(a.token).broken.is_none());
    assert!(rig.harness.status(b.token).broken.is_none());
    // Settle any final write made by worker 0 after the last merged Commit.
    let done = rig.commit(a.token).expect("final settle commit");
    if let Reply::Committed {
        outcome: CommitOutcome::Committed { record, .. },
        ..
    } = done.reply
    {
        last_root = Some(record.root);
    }
    println!("STRESS[{label}] merged={merged} attempts={round} live_conflicts={live_conflicts}");

    // Final tree parity against published root and fresh mount.
    let published = rig.published(last_root.expect("at least one commit"));
    let expected = host(root(&a));
    let fresh = rig.mount(tag_base + 10);
    if !writeback {
        assert_same(&expected, &published, "final A tree vs published root");
        assert_same(
            &expected,
            &host(root(&fresh)),
            "final A tree vs fresh mount",
        );
    } else {
        assert_same(
            &published,
            &host(root(&fresh)),
            "published root vs fresh mount",
        );
        assert_eq!(
            expected.len(),
            published.len(),
            "STRESS[{label}] entry count mismatch: expected={} published={}",
            expected.len(),
            published.len(),
        );
        for (path, exp) in &expected {
            let act = published.get(path).unwrap_or_else(|| {
                panic!(
                    "STRESS[{label}] missing path in published root: {}",
                    String::from_utf8_lossy(path)
                )
            });
            assert_eq!(
                (exp.kind, exp.mode, exp.links, &exp.payload, &exp.identity),
                (act.kind, act.mode, act.links, &act.payload, &act.identity),
                "STRESS[{label}] content/meta mismatch on {}",
                String::from_utf8_lossy(path)
            );
            if path.starts_with(b"a_dir/") {
                // Linux FUSE_WRITEBACK_CACHE stamps i_mtime at write(2) while
                // the daemon stamps write-out/flush time; require monotonic <= 2 s.
                let exp_ns = i128::from(exp.mtime.0) * 1_000_000_000 + i128::from(exp.mtime.1);
                let pub_ns = i128::from(act.mtime.0) * 1_000_000_000 + i128::from(act.mtime.1);
                assert!(
                    pub_ns >= exp_ns && pub_ns - exp_ns <= 2_000_000_000,
                    "STRESS[{label}] writeback mtime drift on {}: expected={:?} published={:?}",
                    String::from_utf8_lossy(path),
                    exp.mtime,
                    act.mtime,
                );
            } else {
                assert_eq!(
                    exp.mtime,
                    act.mtime,
                    "STRESS[{label}] merged mtime mismatch on {}",
                    String::from_utf8_lossy(path)
                );
            }
        }
    }

    for ready in [&a, &b, &fresh] {
        let work = rig.harness.mount_work(ready.token);
        assert_eq!(
            work.terminal, 0,
            "STRESS[{label}] terminal errors: {work:?}"
        );
        rig.unmount(ready);
    }
    rig.finish();
    println!("RANDOM_MERGE_STRESS {label}: {rounds}/{rounds} rounds OK, 0 errors");
}

fn mutate_side(side_root: &Path, own_dir: &str, prefix: &str, round: usize, rng: &mut Rng) {
    let shared = side_root.join("shared");
    let own = side_root.join(own_dir);
    let slot = rng.below(24);
    let target = shared.join(format!("f{slot:02}"));
    let tmp = shared.join(format!(".tmp-{prefix}-{round}"));
    match rng.below(8) {
        0 | 1 => {
            let body = format!("{prefix}-r{round}-{}\n", "y".repeat(rng.below(128)));
            fs::write(&tmp, body).unwrap();
            fs::rename(&tmp, &target).unwrap();
        }
        2 => {
            let _ = fs::remove_file(&target);
        }
        3 => {
            let other = shared.join(format!("f{:02}", rng.below(24)));
            let _ = fs::rename(&target, &other);
        }
        4 => {
            let _ = fs::write(
                own.join(format!("{prefix}-{}", round % 8)),
                format!("{prefix}-round-{round}\n"),
            );
        }
        5 => {
            let link = shared.join(format!("hl-{prefix}-{}", round % 4));
            let _ = fs::remove_file(&link);
            if target.exists() {
                let _ = fs::hard_link(&target, &link);
            }
        }
        6 => {
            let _ = fs::write(&target, format!("{prefix}-overwrite-{round}\n"));
        }
        _ => {
            let extra = own.join(format!("d-{}", round % 3));
            let _ = fs::remove_dir_all(&extra);
            let _ = fs::create_dir(&extra);
            let _ = fs::write(extra.join("x"), format!("{prefix}-dx-{round}\n"));
        }
    }
}

#[test]
fn random_merge_bidirectional_seeded() {
    let rig = Rig::built("bidir-seeded", seed_tree);
    let a = rig.mount(41);
    let b = rig.mount(42);
    let seed = 0x549b_1d12_2027;
    println!("random_merge_bidirectional_seeded seed={seed:#x}");
    let mut rng = Rng(seed);
    let mut last_root = None;
    for round in 1..=20 {
        let (writer, writer_dir, writer_tag, reader, reader_dir, reader_tag) = if round % 2 == 1 {
            (&b, "b_dir", "b", &a, "a_dir", "a")
        } else {
            (&a, "a_dir", "a", &b, "b_dir", "b")
        };
        mutate_side(root(writer), writer_dir, writer_tag, round, &mut rng);
        rig.commit(writer.token).unwrap_or_else(|err| {
            panic!("BIDIR round {round} writer {writer_tag} commit: {err:?}")
        });
        assert!(rig.harness.status(writer.token).broken.is_none());

        fs::write(
            root(reader)
                .join(reader_dir)
                .join(format!("touch-{reader_tag}")),
            format!("r{round}-{reader_tag}\n"),
        )
        .unwrap();
        let done = rig
            .commit(reader.token)
            .unwrap_or_else(|err| panic!("BIDIR round {round} reader {reader_tag} merge: {err:?}"));
        assert!(rig.harness.status(reader.token).broken.is_none());
        if let Reply::Committed {
            outcome: CommitOutcome::Committed { record, .. },
            ..
        } = done.reply
        {
            last_root = Some(record.root);
            let published = rig.published(record.root);
            assert_same(
                &host(root(reader)),
                &published,
                &format!("round {round} {writer_tag}->{reader_tag} parity"),
            );
        } else {
            panic!(
                "BIDIR round {round} expected Committed reply, got {:?}",
                done.reply
            );
        }
    }
    let fresh = rig.mount(43);
    let published = rig.published(last_root.expect("20 committed rounds"));
    assert_same(
        &published,
        &host(root(&fresh)),
        "bidir published vs fresh mount",
    );
    for ready in [&a, &b, &fresh] {
        let work = rig.harness.mount_work(ready.token);
        assert_eq!(work.terminal, 0, "BIDIR terminal errors: {work:?}");
        rig.unmount(ready);
    }
    rig.finish();
}

#[test]
#[ignore = "1,200-round random-merge stress test; run explicitly with --ignored"]
fn random_merge_stress_1200_rounds() {
    run_stress("default-1000", false, 1000, 1);
    run_stress("writeback-200", true, 200, 20);
}
