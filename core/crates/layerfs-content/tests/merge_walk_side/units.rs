//! Work and diagnostic bounds for unit reversion.
use super::{roots, Model, Pool, Records, POLICY};
use layerfs_content::merge::{
    classify_units, revert_units_with_peer, MergeUnit, RevertInput, RevertPeer, Side, UnitChecks,
    Units,
};
use layerfs_telemetry::timer::Timing;

fn unit(path: &str) -> MergeUnit {
    MergeUnit {
        name: path.into(),
        patterns: vec![path.into()],
    }
}

#[test]
fn malformed_unit_decisions_are_refused_before_any_shortcut_or_walk() {
    let base = Model::new();
    let mut left = base.fork(10_000, 2_000_000);
    let mut right = base.fork(20_000, 2_000_000);
    left.write("/a", "left");
    right.write("/a", "right");
    let pool = Pool::default();
    let [base, side, peer] = roots(&pool, &base, &left, &right);
    let units = Units::new(&[unit("/a")]).unwrap();
    for (lost, peer_lost) in [
        (&[true][..], &[][..]),
        (&[], &[false]),
        (&[false, false], &[false]),
        (&[false], &[true, true]),
    ] {
        let input = RevertInput {
            base,
            side,
            units: &units,
            lost,
            hints: None,
            policy: POLICY,
            capacities: &POLICY.capacities(),
        };
        let mut shared = Records::default();
        let mut checks = UnitChecks::new(&mut shared, 0);
        let opposite = RevertPeer {
            side: Side::Ours,
            checks: &mut checks,
            root: peer,
            directories: Default::default(),
            local: Default::default(),
            lost: peer_lost,
        };
        let mut sink = pool.clone();
        let result = Timing::disabled("masks", |timing| {
            revert_units_with_peer(
                &pool,
                &mut sink,
                &input,
                opposite,
                &mut || panic!("unexpected allocation"),
                None,
                timing,
            )
        })
        .0;
        assert!(matches!(result, Err(super::ContentError::InvalidRecord(_))));
    }
}

// Count only reversion, excluding setup, classification and reading the result.
fn run(
    base: &Model,
    left: &Model,
    right: &Model,
    patterns: [&str; 2],
    lost: [bool; 2],
    peer_lost: [bool; 2],
) -> (u64, usize, usize) {
    let pool = Pool::default();
    let [base, side, peer] = roots(&pool, base, left, right);
    // A child unit has priority over the pattern for its parent.
    let units = Units::new(&[unit(patterns[0]), unit(patterns[1])]).unwrap();
    let local = classify_units(&pool, None, base, side, &units).unwrap().1;
    let directories = classify_units(&pool, None, base, peer, &units).unwrap().1;
    let input = RevertInput {
        base,
        side,
        units: &units,
        lost: &lost,
        hints: None,
        policy: POLICY,
        capacities: &POLICY.capacities(),
    };
    let mut shared = Records::default();
    let mut checks = UnitChecks::new(&mut shared, 64);
    let opposite = RevertPeer {
        side: Side::Ours,
        checks: &mut checks,
        root: peer,
        directories,
        local,
        lost: &peer_lost,
    };
    let mut next = 1_000_000;
    let mut records = Records::default();
    let mut sink = pool.clone();
    pool.1.set(0);
    Timing::disabled("units", |timing| {
        revert_units_with_peer(
            &pool,
            &mut sink,
            &input,
            opposite,
            &mut || {
                next += 1;
                Ok(next)
            },
            Some(&mut records),
            timing,
        )
    })
    .0
    .unwrap();
    let (total, conflicts) = checks.finish();
    (pool.1.get(), total, conflicts.len())
}

#[test]
fn moving_an_unrelated_chain_does_not_rescan_each_suffix() {
    let count = |depth: usize| {
        let mut base = Model::new();
        let mut path = String::from("/old");
        base.mkdir(&path);
        for _ in 1..depth {
            path.push_str("/d");
            base.mkdir(&path);
        }
        let mut left = base.fork(10_000, 2_000_000);
        let mut right = base.fork(20_000, 2_000_000);
        left.mv("/old", "/new").write("/y", "l").write("/x", "l");
        right.write("/x", "r").write("/y", "r");
        let (reads, total, _) = run(
            &base,
            &left,
            &right,
            ["/y", "/x"],
            [true, false],
            [false, true],
        );
        assert_eq!(total, 0);
        reads
    };
    let small = count(32);
    let large = count(128);
    println!("canonical read batches for 32 and 128 levels: {small}, {large}");
    assert!(
        large <= 6 * small,
        "four times the depth: {small} -> {large}"
    );
}

#[test]
fn moving_a_chain_into_a_lost_unit_does_not_rescan_each_suffix() {
    let count = |depth: usize| {
        let mut base = Model::new();
        let mut path = String::from("/old");
        base.mkdir(&path);
        for _ in 1..depth {
            path.push_str("/d");
            base.mkdir(&path);
        }
        let mut left = base.fork(10_000, 2_000_000);
        let mut right = base.fork(20_000, 2_000_000);
        left.mv("/old", "/pkg");
        right.mkdir("/pkg").write("/pkg/latest", "r");
        let (reads, total, _) = run(
            &base,
            &left,
            &right,
            ["/pkg/keep", "/pkg"],
            [false, true],
            [false, false],
        );
        assert_eq!(total, 0);
        reads
    };
    let small = count(32);
    let large = count(128);
    println!("losing move read batches for 32 and 128 levels: {small}, {large}");
    assert!(
        large <= 6 * small,
        "four times the depth: {small} -> {large}"
    );
}

#[test]
fn the_same_move_on_both_sides_does_not_rescan_each_suffix() {
    let count = |depth: usize| {
        let mut base = Model::new();
        let mut path = String::from("/old");
        base.mkdir(&path);
        for _ in 1..depth {
            path.push_str("/d");
            base.mkdir(&path);
        }
        let mut left = base.fork(10_000, 2_000_000);
        let mut right = base.fork(20_000, 2_000_000);
        left.mv("/old", "/new");
        right.mv("/old", "/new");
        let (reads, total, _) = run(
            &base,
            &left,
            &right,
            ["/never", "/new"],
            [false, false],
            [false, true],
        );
        assert_eq!(total, 0);
        reads
    };
    let small = count(32);
    let large = count(128);
    println!("identical moves read batches for 32 and 128 levels: {small}, {large}");
    assert!(
        large <= 6 * small,
        "four times the depth: {small} -> {large}"
    );
}

#[test]
fn unit_conflicts_keep_a_bounded_prefix_and_the_exact_total() {
    let base = Model::new();
    let mut left = base.fork(10_000, 2_000_000);
    let mut right = base.fork(20_000, 2_000_000);
    left.write("/child", "early");
    left.clock += 1000;
    for i in 0..256 {
        let path = format!("/item{i:04}");
        left.write(&path, "file");
        right.mkdir(&path).write(&format!("{path}/child"), "child");
    }
    right.clock += 2000;
    right.write("/child", "late");
    let (_, total, held) = run(
        &base,
        &left,
        &right,
        ["child", "/item*"],
        [true, false],
        [false, true],
    );
    println!("distinct conflicts: {total}, retained entries: {held}");
    assert_eq!(total, 256);
    assert!(held <= 64, "retained {held} paths");
}
