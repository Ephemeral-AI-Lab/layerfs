//! Seeded two-way merges while kernel clients still use the old names.
//! Each mount owns one directory. Both change every round, so the second
//! publication must merge, and neither writer can overwrite the other.
use crate::{
    model::assert_same,
    rig::{host, root, Rig},
};
use layerfs_history::CommitOutcome;
use layerfs_protocol::daemon::Reply;
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

const ROUNDS: usize = 1200;
const SLOTS: usize = 8;

fn change(dir: &Path, round: usize, seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    let slot = *seed as usize % SLOTS;
    let path = dir.join(format!("f{slot}"));
    let alias = dir.join(format!("link{slot}"));
    if alias.try_exists().unwrap() {
        fs::remove_file(&alias).unwrap();
    }
    let text = format!(
        "round={round} slot={slot} {}\n",
        "z".repeat((*seed >> 20) as usize % 320)
    );
    match (*seed >> 8) % 6 {
        0 => {
            fs::write(dir.join("new"), &text).unwrap();
            fs::rename(dir.join("new"), path).unwrap();
        }
        1 => {
            fs::remove_file(&path).unwrap();
            fs::write(path, &text).unwrap();
        }
        2 => {
            fs::rename(&path, &alias).unwrap();
            fs::write(path, &text).unwrap();
        }
        3 => {
            fs::write(&path, &text).unwrap();
            fs::hard_link(path, alias).unwrap();
        }
        4 => {
            let sub = dir.join("sub");
            fs::remove_dir_all(&sub).unwrap();
            fs::create_dir(&sub).unwrap();
            fs::write(sub.join("item"), &text).unwrap();
            fs::write(path, &text).unwrap();
        }
        _ => fs::write(path, &text).unwrap(),
    }
    fs::write(dir.join("marker"), round.to_string()).unwrap();
    slot
}

fn observe(dir: &Path, stop: &AtomicBool) -> (usize, usize) {
    let mut reads = 0;
    let mut stale = 0;
    while !stop.load(Ordering::Acquire) {
        // A descriptor obtained before the install may lose its serial.
        // These names exist in every installed tree.
        match fs::read(dir.join(format!("f{}", (reads + stale) % SLOTS))) {
            Ok(bytes) => {
                assert!(!bytes.is_empty());
                reads += 1;
            }
            Err(e) if e.raw_os_error() == Some(nix::libc::ESTALE) => stale += 1,
            Err(e) => panic!("reader {dir:?} after {reads} reads: {e}"),
        }
        thread::yield_now();
    }
    (reads, stale)
}

fn verify(own: &Path, installed: &Path, slot: usize, round: usize) {
    let name = format!("f{slot}");
    let link = format!("link{slot}");
    let file = installed.join(&name);
    assert_eq!(
        fs::read(&file).unwrap(),
        fs::read(own.join(&name)).unwrap(),
        "round {round}"
    );
    assert_eq!(
        fs::read_to_string(installed.join("marker")).unwrap(),
        round.to_string()
    );
    assert_eq!(
        fs::read(own.join("sub/item")).unwrap(),
        fs::read(installed.join("sub/item")).unwrap()
    );
    match fs::metadata(own.join(&link)) {
        Ok(info) => {
            let same = info.ino() == fs::metadata(own.join(&name)).unwrap().ino();
            assert_eq!(
                fs::metadata(installed.join(&link)).unwrap().ino()
                    == fs::metadata(file).unwrap().ino(),
                same,
                "round {round}"
            );
            assert_eq!(
                fs::read(own.join(&link)).unwrap(),
                fs::read(installed.join(&link)).unwrap()
            );
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            assert!(!installed.join(link).try_exists().unwrap())
        }
        Err(e) => panic!("round {round}: {e}"),
    }
}

struct Stop<'a>(&'a AtomicBool);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
#[ignore = "bounded 1200-round Linux FUSE stress test, run separately"]
fn two_way_merges_under_readers() {
    let rig = Rig::built("random-merged-links", |path| {
        for dir in ["a", "b"] {
            let d = path.join(dir);
            fs::create_dir_all(d.join("sub")).unwrap();
            fs::write(d.join("sub/item"), "start").unwrap();
            for i in 0..SLOTS {
                fs::write(d.join(format!("f{i}")), "start").unwrap();
            }
        }
    });
    let mounts = [rig.mount(1), rig.mount(2)];
    let own = [root(&mounts[0]).join("a"), root(&mounts[1]).join("b")];
    let peer = [root(&mounts[1]).join("a"), root(&mounts[0]).join("b")];
    let mut seed = 0xd1b5_4a32_d192_ed03;
    let stop = AtomicBool::new(false);
    let mut last = None;
    let mut merges = 0;
    thread::scope(|scope| {
        let left = scope.spawn(|| observe(&peer[0], &stop));
        let right = scope.spawn(|| observe(&peer[1], &stop));
        let guard = Stop(&stop);
        for round in 1..=ROUNDS {
            let slots = thread::scope(|writers| {
                let mut other = seed ^ 0x37fe_2473_689b_1431;
                let dir = &own[1];
                let b = writers.spawn(move || change(dir, round, &mut other));
                [change(&own[0], round, &mut seed), b.join().unwrap()]
            });
            let first = (seed >> 48) as usize & 1;
            for side in [first, 1 - first] {
                let token = mounts[side].token;
                let result = rig
                    .commit(token)
                    .unwrap_or_else(|e| panic!("round {round} side {side} {e:?}"));
                let Reply::Committed {
                    outcome: CommitOutcome::Committed { record, .. },
                    merged,
                    ..
                } = result.reply
                else {
                    panic!("round {round}: {:?}", result.reply)
                };
                if merged.is_some() {
                    merges += 1;
                }
                if side != first {
                    assert!(merged.is_some(), "round {round} must merge");
                    verify(&own[first], &peer[first], slots[first], round);
                    last = Some((side, record.root));
                }
                assert!(
                    rig.harness.status(token).broken.is_none(),
                    "round {round} side {side}"
                );
            }
            if round % 200 == 0 {
                println!("STRESS round={round} merges={merges}");
            }
        }
        drop(guard);
        for worker in [left, right] {
            let (reads, stale) = worker.join().unwrap();
            assert!(reads > 0);
            println!("READER reads={reads} stale={stale}");
        }
    });
    let (side, id) = last.unwrap();
    let expected = rig.published(id);
    let fresh = rig.mount(3);
    assert_same(&expected, &host(root(&mounts[side])), "live vs published");
    assert_same(&expected, &host(root(&fresh)), "fresh vs published");
    for mount in [&mounts[0], &mounts[1], &fresh] {
        assert!(rig.harness.status(mount.token).broken.is_none());
        rig.unmount(mount);
    }
    rig.finish();
}

/// A reader can be filling the listing while the second Commit installs
/// the first writer's rename. Every scan started after the install sees
/// the replacement, even on a warm directory.
#[test]
fn a_listing_in_flight_cannot_restore_the_names_before_a_merge() {
    let rig = Rig::built("merged-listing", |path| {
        fs::create_dir(path.join("names")).unwrap();
        fs::write(path.join("names/0"), b"").unwrap();
    });
    let writer = rig.mount(1);
    let reader = rig.mount(2);
    let from = root(&writer).join("names");
    let into = root(&reader).join("names");
    let list = || {
        fs::read_dir(&into)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>()
    };
    let stop = AtomicBool::new(false);
    assert_eq!(list(), ["0"]);
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                let _ = list();
                thread::yield_now();
            }
        });
        let guard = Stop(&stop);
        for round in 1..=16 {
            let next = round.to_string();
            fs::rename(from.join((round - 1).to_string()), from.join(&next)).unwrap();
            fs::write(root(&reader).join("local"), &next).unwrap();
            rig.commit(writer.token).unwrap();
            let result = rig.commit(reader.token).unwrap();
            assert!(matches!(
                result.reply,
                Reply::Committed {
                    merged: Some(_),
                    ..
                }
            ));
            for _ in 0..3 {
                assert_eq!(list(), [next.as_str()]);
            }
        }
        drop(guard);
        worker.join().unwrap();
    });
    rig.unmount(&writer);
    rig.unmount(&reader);
    rig.finish();
}

/// A scan primes lookups, then keeps a stream partway through a listing
/// while its peer changes the size and mode of every file. Neither the
/// cached prefix nor a continuation may revive the old attributes.
#[test]
fn a_detailed_listing_held_across_a_merge_sees_current_sizes_and_modes() {
    use layerfs_fuse::request::Opcode;
    use std::os::unix::fs::PermissionsExt;

    const FILES: usize = 256;
    let name = |i: usize| format!("{i:03}-{}", "x".repeat(160));
    let rig = Rig::built("merged-details", move |path| {
        for seed in ["one", "two"] {
            fs::write(path.join(seed), seed).unwrap();
        }
        fs::create_dir(path.join("files")).unwrap();
        for i in 0..FILES {
            let file = path.join("files").join(name(i));
            fs::write(&file, b"old").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
        }
    });
    let writer = rig.mount(1);
    let reader = rig.mount(2);
    let from = root(&writer).join("files");
    let into = root(&reader).join("files");
    let count = |opcode| {
        rig.harness
            .service
            .observed_kernel(reader.token)
            .unwrap()
            .unwrap()
            .facts()
            .opcodes
            .count(opcode)
    };
    let changed = b"new and longer";
    for i in 0..FILES {
        let file = from.join(name(i));
        fs::write(&file, changed).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fs::write(root(&reader).join("local"), b"local").unwrap();
    rig.commit(writer.token).unwrap();
    for seed in ["one", "two"] {
        assert_eq!(fs::read(root(&reader).join(seed)).unwrap(), seed.as_bytes());
    }
    let mut listing = fs::read_dir(&into).unwrap();
    let first = listing.next().unwrap().unwrap();
    let before = count(Opcode::Lookup);
    assert_eq!(fs::metadata(first.path()).unwrap().len(), 3);
    if count(Opcode::Readdirplus) != 0 {
        assert_eq!(count(Opcode::Lookup), before);
    }
    assert!(matches!(
        rig.commit(reader.token).unwrap().reply,
        Reply::Committed {
            merged: Some(_),
            ..
        }
    ));
    let mut seen = std::collections::BTreeSet::new();
    for entry in std::iter::once(first).chain(listing.map(Result::unwrap)) {
        assert!(seen.insert(entry.file_name()));
        let stat = fs::metadata(entry.path()).unwrap();
        assert_eq!(stat.len(), changed.len() as u64);
        assert_eq!(stat.mode() & 0o777, 0o600);
        assert_eq!(fs::read(entry.path()).unwrap(), changed);
    }
    assert_eq!(seen.len(), FILES);
    for i in 0..FILES {
        assert!(seen.contains(std::ffi::OsStr::new(&name(i))));
    }
    rig.unmount(&writer);
    rig.unmount(&reader);
    rig.finish();
}
