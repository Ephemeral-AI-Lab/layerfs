//! A changed file that is stored whole before and after is built from its
//! complete runs over the version it had: no edit plan, no record, and still
//! the root and the objects that the plan gives. New small files are read
//! several to a job and give the objects, and the offers of delta bases, that
//! their own runs give.
use crate::common::{file, fixture_with};
use crate::harness::{resize, write, Bench, T1};
use crate::oracle::{assert_tree, value, Kind, Model, Stamp};
use crate::producer::{
    clean, construct, injected, release, slots, take, Call, Counting, Drive, Perturbed, Recording,
    Slot, Taken,
};
use layerfs_content::{
    ConstructionPolicy, ContentError, ContentResult, FinalizedConsumer, FinalizedObject, ObjectId,
    ObjectRole,
};
use layerfs_overlay::{ClaimedRange, IndexedOperationRecordScope, WriteClaims, READ_WINDOW};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{CapturedFileEdits, Operation, Position, WriteData};

const NOW: Stamp = (T1.seconds, T1.nanoseconds);
const CELL: u64 = 4096;
/// The changed file, and the length from which a file is kept in chunks.
const FILE: u64 = 8;
const PATH: &str = ".git/index";
const CHUNKED: u64 = 128 * 1024;

struct Random(u64);
impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) % limit
    }
    fn bytes(&mut self, length: u64) -> Vec<u8> {
        (0..length).map(|_| self.below(256) as u8).collect()
    }
}
/// One change of the file and of the model: a cut, growth, new bytes, the bytes
/// it has already, or committed content that is claimed as such.
fn change(b: &Bench, model: &mut Model, random: &mut Random, known: &[(ObjectId, Vec<u8>)]) {
    let size = model.bytes(PATH).len() as u64;
    let run = |operation| {
        b.run(operation, T1).unwrap();
    };
    match random.below(8) {
        0 | 1 => {
            let to = match random.below(8) {
                0 => 0,
                1 => CHUNKED + random.below(9_000),
                _ => random.below(60_000),
            };
            run(resize(FILE, to));
            model.resize(PATH, to, NOW);
        }
        2 | 3 => {
            let (root, content) = &known[random.below(known.len() as u64) as usize];
            let cells = content.len() as u64 / CELL;
            if cells == 0 {
                return;
            }
            let first = random.below(cells);
            let source_offset = CELL * first;
            let length = CELL * (1 + random.below(cells - first));
            let offset = CELL * random.below(12);
            let bytes = &content[source_offset as usize..][..length as usize];
            let claims = WriteClaims {
                source: root.to_bytes(),
                after: None,
                ranges: vec![ClaimedRange {
                    offset,
                    length,
                    source_offset,
                }],
            };
            run(Operation::Write {
                serial: FILE,
                position: Position::At(offset),
                data: WriteData::from(bytes).claimed(claims),
            });
            model.write(PATH, offset, bytes, NOW);
        }
        4 if size != 0 => {
            let at = random.below(size);
            let end = size.min(at + 1 + random.below(9_000));
            let bytes = model.bytes(PATH)[at as usize..end as usize].to_vec();
            run(write(FILE, at, &bytes));
            model.write(PATH, at, &bytes, NOW);
        }
        _ => {
            let at = random.below(size + 6_000);
            let length = 1 + random.below(9_000);
            let bytes = random.bytes(length);
            run(write(FILE, at, &bytes));
            model.write(PATH, at, &bytes, NOW);
        }
    }
}
/// The root the edit plan gives for the same capture.
fn planned(b: &Bench, taken: &Taken) -> ObjectId {
    let scope = IndexedOperationRecordScope {
        owner: taken.operation,
        file_scope: 10_000 + FILE,
    };
    let prepared = CapturedFileEdits::prepare(
        &b.workspace,
        &b.overlay,
        taken.reader,
        FILE,
        scope,
        crate::map_notes::standalone_notes(),
    )
    .unwrap();
    let policy = ConstructionPolicy::frozen_default();
    let attempt = Timing::disabled("plan", |timing| {
        Ok::<_, ContentError>(prepared.construct(
            policy,
            &policy.capacities(),
            &mut b.fixture.store.clone(),
            timing.child("construct"),
        ))
    });
    attempt.0.unwrap().result.unwrap().root
}

#[test]
fn a_small_changed_file_gets_the_plans_root_without_a_plan() {
    let (mut whole, mut planned_files, mut unchanged) = (0, 0, 0);
    for seed in 1..=120_u64 {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let length = 1 + random.below(50_000);
        let base = random.bytes(length);
        let b = Bench::over(
            &format!("sf-{seed}"),
            fixture_with(base.clone()),
            4 * 1024 * 1024,
        );
        let old = value(&b.fixture.store, b.fixture.root, FILE).content_root;
        let other = random.bytes(5 * CELL + 77);
        let known = [
            (old, base.clone()),
            (file(&b.fixture.store, &other), other.clone()),
        ];
        let mut model = Model::fixture(&base);
        for _ in 0..1 + random.below(5) {
            change(&b, &mut model, &mut random, &known);
        }
        let expected = model.bytes(PATH);
        let recording = Recording::new(&b.overlay);
        let taken = take(&b);
        let mut offered = Counting::new(&b.fixture.store, &recording);
        let attempt = construct(&b, &recording, &taken, &mut offered);
        let root = attempt.result.as_ref().unwrap().root;
        let what = format!("seed {seed}");
        clean(&attempt.custody, &what);
        assert_tree(&b.fixture.store, root, &model, &what);
        let new = value(&b.fixture.store, root, FILE).content_root;
        assert_eq!(new, planned(&b, &taken), "{what}: the plan's root");
        assert_eq!(new == old, expected == base, "{what}");
        let scoped = recording.log.borrow().scoped(FILE);
        if (1..CHUNKED).contains(&(expected.len() as u64)) {
            whole += 1;
            unchanged += u32::from(new == old);
            assert_eq!(scoped, 0, "{what}: a record was written");
            assert_eq!(
                offered.of(ObjectRole::WholeFile),
                usize::from(new != old),
                "{what}"
            );
        } else {
            planned_files += 1;
            assert!(scoped > 0, "{what}: an edit plan was expected");
        }
        release(&b, taken, attempt.custody);
    }
    assert!(
        whole > 80 && planned_files > 5 && unchanged > 1,
        "{whole} whole, {unchanged} of them unchanged, {planned_files} planned"
    );
}

#[test]
fn a_small_changed_file_is_read_once_and_a_failed_read_is_its_own_failure() {
    let base = Random(7).bytes(40_000);
    // Every tenth cell gets new bytes: the inherited ones come from the version
    // that is held, the others with one job for each window of payload.
    let changed = |tag: &str| {
        let b = Bench::over(tag, fixture_with(base.clone()), 4 * 1024 * 1024);
        for cell in [0, 4, 8] {
            b.applied(write(FILE, cell * CELL + 5, b"new"), T1);
        }
        b
    };
    let b = changed("sf-once");
    let taken = take(&b);
    let recording = Recording::new(&b.overlay);
    let attempt = construct(&b, &recording, &taken, &mut b.fixture.store.clone());
    clean(&attempt.custody, "one read");
    let steps = recording.log.borrow().count(Call::RunStep);
    assert_eq!(steps, 1, "its runs");
    assert_eq!(recording.log.borrow().file_calls(), steps);
    release(&b, taken, attempt.custody);

    for nth in 0..steps {
        let b = changed(&format!("sf-once-{nth}"));
        let taken = take(&b);
        let recording = Recording::failing(&b.overlay, Call::RunStep, nth);
        let attempt = construct(&b, &recording, &taken, &mut b.fixture.store.clone());
        assert!(attempt.result.is_err());
        assert_eq!(slots(&attempt.custody), vec![Slot::File], "call {nth}");
        let kept = attempt.custody.file.as_ref().unwrap();
        assert_eq!(kept.serial, FILE);
        assert_eq!(injected(&kept.failure), Some(Call::RunStep));
        assert_eq!(recording.log.borrow().after_failure, 0);
        release(&b, taken, attempt.custody);
    }
}

/// Every object in the order it was built, with what it was offered.
struct Built<'a>(
    &'a crate::common::Store,
    Vec<(ObjectId, ObjectRole, String)>,
);
impl FinalizedConsumer for Built<'_> {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        let offers = format!("{:?}", object.predecessors());
        self.1.push((object.id(), object.role(), offers));
        self.0.clone().accept(object)
    }
}

/// New files of every kind: empty, small, with a hole, cut and grown, claimed
/// from committed content, chunked, linked twice, put in place of a base file or
/// of a new one, removed again; with directories, symlinks and changed base
/// files among them.
fn new_files(d: &mut Drive<'_>, random: &mut Random, count: u64) {
    for at in 0..count {
        let path = format!("n{at:03}");
        match random.below(60) {
            0 => {
                d.mkdir(&path, 0o755);
                continue;
            }
            1 => {
                d.symlink(&path, b"target");
                continue;
            }
            2 => d.chmod("output", 0o700 + random.below(64) as u32),
            _ => {}
        }
        d.create(&path, 0o644);
        let length = match random.below(40) {
            0..3 => 0,
            3 => CHUNKED - 1 + random.below(3),
            4 | 5 => 30_000 + random.below(6_000),
            _ => 1 + random.below(9_000),
        };
        let start = if random.below(40) == 0 {
            1 + random.below(9_000)
        } else {
            0
        };
        if length != 0 {
            let bytes = random.bytes(length);
            d.write(&path, start, &bytes);
        }
        match random.below(60) {
            0 => d.resize(&path, random.below(12_000)),
            1 => {
                let to = random.below(3_000);
                d.resize(&path, to);
                let bytes = random.bytes(100);
                d.write(&path, to + random.below(2) * 5_000, &bytes);
            }
            2 => d.link(&path, &format!("{path}-link")),
            3 => d.rename(&path, "output/result"),
            4 if at != 0 => {
                let before = format!("n{:03}", at - 1);
                if d.model.exists(&before) && d.model.kind(&before) == Kind::File {
                    d.rename(&path, &before);
                }
            }
            5 => d.remove(&path),
            6 => {
                let bytes = random.bytes(500);
                d.append(&path, &bytes);
            }
            _ => {}
        }
    }
}

#[test]
fn new_small_files_read_together_give_what_their_own_runs_give() {
    let (mut asked, mut given, mut jobs) = (0, 0, 0);
    for seed in 1..=40_u64 {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let b = Bench::new(&format!("sf-new-{seed}"));
        let mut d = Drive::new(&b);
        new_files(&mut d, &mut random, 90);
        let taken = take(&b);
        // What is written after the capture is the next Commit's.
        new_files_after(&b, &mut random);
        // This provider reads no files together.
        let single = Perturbed::new(&b.overlay, Vec::new());
        let mut one_by_one = Built(&b.fixture.store, Vec::new());
        let first = construct(&b, &single, &taken, &mut one_by_one);
        let what = format!("seed {seed}");
        clean(&first.custody, &what);
        let root = first.result.as_ref().unwrap().root;
        assert_tree(&b.fixture.store, root, &d.model, &what);

        let second = Taken {
            operation: b.overlay.acquire_operation(1 << 40).unwrap(),
            operation_request: 1 << 40,
            ..taken
        };
        let recording = Recording::new(&b.overlay);
        let mut together = Built(&b.fixture.store, Vec::new());
        let attempt = construct(&b, &recording, &second, &mut together);
        clean(&attempt.custody, &what);
        assert_eq!(attempt.result.as_ref().unwrap().root, root, "{what}");
        assert_eq!(together.1, one_by_one.1, "{what}: objects and offers");
        assert_eq!(
            attempt.custody.work.files_constructed,
            first.custody.work.files_constructed
        );
        for (files, read) in &recording.log.borrow().small_files {
            assert!(files.len() <= 32, "{what}");
            assert!(files.iter().map(|file| file.1).sum::<u64>() <= READ_WINDOW as u64);
            assert!(files.windows(2).all(|two| two[0].0 < two[1].0));
            (asked, given, jobs) = (asked + files.len(), given + read, jobs + 1);
        }
        drop(attempt);
        b.overlay.release_operation(second.operation).unwrap();
        release(&b, taken, first.custody);
    }
    assert!(
        given * 10 > asked * 8 && given < asked && jobs * 5 < asked,
        "{given} of {asked} files in {jobs} jobs"
    );
}
/// Changes a few files that a capture has sealed.
fn new_files_after(b: &Bench, random: &mut Random) {
    for _ in 0..12 {
        let name = format!("n{:03}", random.below(90));
        let Some(stat) = b.lookup(1, &name) else {
            continue;
        };
        if stat.kind == layerfs_content::object::inode_leaf::InodeKind::RegularFile {
            let at = random.below(5_000);
            b.applied(write(stat.serial, at, b"after the capture"), T1);
        }
    }
}
