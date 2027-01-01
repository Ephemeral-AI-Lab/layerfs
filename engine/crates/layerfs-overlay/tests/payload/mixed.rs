//! Files changed at random in every way at once: writes from one byte to a
//! whole window at any alignment, cuts to nothing, to a cell, a slot or any
//! byte, holes, pieces of committed content; as kernel visits, plain jobs or
//! through a descriptor, also of an unlinked file. Between any two of them
//! runs one cleanup step, or a capture is taken, fails or is installed. After
//! each change the file reads like a plain one with the same history, and a
//! job a full overlay refuses leaves every byte as it was.
use crate::{pieces::walk, support::fixture as payload_support};
use layerfs_overlay::*;
use payload_support::*;
use std::sync::Arc;

const CELL: u64 = CELL_BYTES as u64;
const RUN: u64 = RUN_BYTES as u64;
const WINDOW: u64 = WRITE_WINDOW as u64;
const MOST: u64 = 400_000;
/// Rows one captured step looks at: 64 of a run of dense rows, and for each
/// of four layers one cell and two pieces.
const STEP: u64 = 64 + 4 * 3;

struct Subject<'a> {
    file: File<'a>,
    open: Option<OpenFile>,
    unlinked: bool,
    /// Changed since the capture in flight was taken.
    since: bool,
    /// Nearly always written at its end.
    log: bool,
}
/// The files a capture sealed, and their bytes.
type Sealed = Vec<(u64, Vec<u8>)>;
struct Mixed<'a> {
    db: &'a Overlay,
    mount: KernelMount,
    random: Random,
    source: BaseSource,
    next: u64,
    subjects: Vec<Subject<'a>>,
    /// The capture in flight and the bytes it sealed.
    capture: Option<(Capture, Sealed)>,
    cursor: MaintenanceCursor,
    content: Vec<u8>,
    full: bool,
    refused: u32,
}
/// The outcome of a job, `None` when the overlay had no room for it.
fn fits<T>(result: OverlayResult<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) if error.is_no_space() => None,
        Err(error) => panic!("{error:?}"),
    }
}

impl<'a> Mixed<'a> {
    fn new(db: &'a Overlay, seed: u64, full: bool) -> Self {
        db.open_workspace([(seed % 255) as u8 + 1; 32]).unwrap();
        let mount = db.create_kernel_mount_named(1, false).unwrap();
        let source = db.acquire_base_source(1).unwrap();
        let mut mixed = Self {
            db,
            mount,
            random: Random(seed),
            source,
            next: 10,
            subjects: Vec::new(),
            capture: None,
            cursor: MaintenanceCursor::default(),
            content: noise(300_000, seed + 1_000),
            full,
            refused: 0,
        };
        for base in [noise(9_001, seed), mixed.content.clone()] {
            let mut file = File::new(db, source, mixed.id(), base);
            file.sources.push((ROOT, mixed.content.clone()));
            mixed.adopt(file);
        }
        mixed
    }
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
    /// The kernel looks the file up, so visits of it may run.
    fn adopt(&mut self, file: File<'a>) {
        let seen = self
            .db
            .observe_kernel_visit(self.mount, 1, None, Some(b"f"), |_, _| {
                Ok(KernelDecision::Finished {
                    inode: Some(file.inode(file.expect.len() as u64)),
                    value: (),
                })
            });
        assert!(seen.result.is_ok());
        self.subjects.push(Subject {
            since: file.touched,
            file,
            open: None,
            unlinked: false,
            log: self.random.next(2) == 0,
        });
    }
    /// A new file whose first bytes come with it, or an empty one.
    fn create(&mut self) {
        let serial = self.id();
        let mut file = File::new(self.db, self.source, serial, Vec::new());
        let length = [0, 100, 5_000, 40_000, WINDOW][self.random.next(5) as usize];
        let data = noise(length as usize, serial);
        let changes = Changes {
            created: Some(serial),
            inodes: vec![file.inode(length)],
            write: (length != 0).then(|| PayloadWrite {
                serial,
                offset: 0,
                data: Arc::from(&data[..]),
            }),
            ..Changes::default()
        };
        let Some(publication) = fits(self.db.apply(self.source, &changes)) else {
            self.refused += 1;
            return;
        };
        self.db.reply_attempted(publication).unwrap();
        (file.expect, file.touched) = (data, true);
        file.check();
        self.adopt(file);
    }
    /// One size change or write, by any of the ways a file is changed.
    fn job(&mut self, at: usize, size: u64, write: Option<(u64, Vec<u8>)>) {
        let subject = &mut self.subjects[at];
        let file = &mut subject.file;
        let open = subject
            .open
            .filter(|_| subject.unlinked || self.random.next(2) == 0);
        let mut inode = file.inode(size);
        if subject.unlinked {
            inode = self
                .db
                .source_inode(self.source, file.serial)
                .unwrap()
                .unwrap();
            inode.size = size;
        }
        let changes = Changes {
            open,
            inodes: vec![inode],
            write: write.as_ref().map(|(offset, data)| PayloadWrite {
                serial: file.serial,
                offset: *offset,
                data: Arc::from(&data[..]),
            }),
            ..Changes::default()
        };
        let published = if open.is_none() && self.random.next(3) != 0 {
            let serial = file.serial;
            self.db
                .mutate_kernel_visit(self.mount, 1, serial, None, |rows, _| {
                    rows.inode(serial)?;
                    Ok(Some((changes, KernelEffect::None)))
                })
                .map(|applied| applied.unwrap().publication)
        } else {
            self.db.apply(self.source, &changes)
        };
        let published = fits(published);
        println!(
            "file {} {} to {size}: write {:?}, open {}, unlinked {}, {}",
            file.serial,
            file.expect.len(),
            write.as_ref().map(|(offset, data)| (*offset, data.len())),
            open.is_some(),
            subject.unlinked,
            ["done", "refused"][usize::from(published.is_none())]
        );
        match published {
            Some(publication) => {
                file.revision = publication.revision();
                self.db.reply_attempted(publication).unwrap();
                (file.touched, subject.since) = (true, true);
                file.expect.resize(size as usize, 0);
                if let Some((offset, data)) = write {
                    file.expect[offset as usize..][..data.len()].copy_from_slice(&data);
                }
            }
            None => self.refused += 1,
        }
        self.check(at);
    }
    /// The file reads like its copy: by its inode, or through its descriptor
    /// once it has no name.
    fn check(&mut self, at: usize) {
        let subject = &self.subjects[at];
        let file = &subject.file;
        let Some(open) = subject.open.filter(|_| subject.unlinked) else {
            return file.check();
        };
        let mut got = Vec::new();
        while got.len() < file.expect.len() {
            let (_, plan) = self
                .db
                .read_kernel_visit(
                    self.mount,
                    open.serial(),
                    Some(open.owner_id()),
                    got.len() as u64,
                    READ_WINDOW as u32,
                )
                .unwrap();
            let plan = plan.unwrap();
            assert_eq!(plan.size, file.expect.len() as u64);
            got.extend(file.compose(&plan, &file.base));
        }
        assert!(got == file.expect, "open file {} differs", file.serial);
    }
    fn change(&mut self, at: usize) {
        let size = self.subjects[at].file.expect.len() as u64;
        let log = self.subjects[at].log && self.random.next(12) != 0;
        let random = &mut self.random;
        let kind = random.next(10);
        if size > MOST || (!log && kind < 3 && size != 0) {
            let to = match random.next(7) {
                0..=2 => 0,
                3 => random.next(size / CELL + 1) * CELL,
                4 => random.next(size / RUN + 1) * RUN,
                5 => random.next(size),
                _ => size + random.next(100_000),
            };
            return self.job(at, to, None);
        }
        let length = match random.next(7) {
            0 | 1 => 1 + random.next(300),
            2 => 1 + random.next(9_000),
            3 => CELL * (1 + random.next(8)),
            4 => RUN * (1 + random.next(WINDOW / RUN)),
            5 => 1 + random.next(WINDOW),
            _ => WINDOW - CELL * random.next(3),
        };
        let offset = match random.next(8) {
            _ if log => size,
            0..=2 => size,
            3 => 0,
            4 => random.next(size / CELL + 2) * CELL,
            5 => random.next(size / RUN + 2) * RUN,
            6 => random.next(size + 1),
            _ => size + random.next(9_000),
        };
        let seed = self.id();
        let data = noise(length as usize, seed);
        self.job(at, size.max(offset + length), Some((offset, data)));
    }
    /// Bytes equal to committed content, as pieces beside the rows.
    fn claim(&mut self, at: usize) {
        let subject = &mut self.subjects[at];
        if self.full || subject.unlinked || subject.file.sources.is_empty() {
            return;
        }
        println!("file {} claims", subject.file.serial);
        match self.random.next(2) {
            0 => scattered(&mut subject.file, &self.content, &mut self.random),
            _ => run(&mut subject.file, &self.content, &mut self.random),
        }
        subject.since = true;
        subject.file.check();
    }
    fn windows(&mut self, at: usize) {
        if self.subjects[at].unlinked {
            return self.check(at);
        }
        let file = &self.subjects[at].file;
        let size = file.expect.len() as u64;
        for _ in 0..3 {
            let from = self.random.next(size + 1);
            let length = 1 + self.random.next(READ_WINDOW as u64);
            let to = size.min(from + length);
            let got = file.read(from, length as u32);
            assert!(
                got == file.expect[from as usize..to as usize],
                "file {} differs in {from}..{to}",
                file.serial
            );
        }
    }
    fn swap(&mut self, settle: impl FnOnce(&mut Self)) {
        self.db.release_base_source(self.source).unwrap();
        settle(self);
        let request = self.id();
        self.source = self.db.acquire_base_source(request).unwrap();
        for subject in &mut self.subjects {
            subject.file.source = self.source;
        }
    }
    /// Seals the generation: what a Commit reads of it is what was there.
    fn seal(&mut self) {
        if self.capture.is_some() || !self.db.capture_ready().unwrap() {
            return;
        }
        self.swap(|mixed| {
            let Some(capture) = fits(mixed.db.capture()) else {
                mixed.refused += 1;
                return;
            };
            println!("captured");
            let reader = mixed.db.acquire_captured_reader(capture, 1).unwrap();
            let mut sealed = Vec::new();
            for subject in mixed.subjects.iter_mut().filter(|each| !each.unlinked) {
                let file = &subject.file;
                subject.since = false;
                let size = file.expect.len() as u64;
                if file.touched && size != 0 {
                    let cursor = CapturedRunCursor::new(reader, file.serial, 0, size).unwrap();
                    let (bytes, classes, _) = walk(mixed.db, file, &file.base, cursor, STEP);
                    assert!(bytes == file.expect, "sealed steps of {}", file.serial);
                    let shapes = walk(mixed.db, file, &file.base, cursor.shapes_only(), STEP).1;
                    assert!(shapes == classes, "sealed shapes of {}", file.serial);
                }
                sealed.push((file.serial, file.expect.clone()));
            }
            mixed.db.release_captured_reader(reader).unwrap();
            mixed.capture = Some((capture, sealed));
        });
    }
    /// The Commit fails or lands, after its sealed bytes were read again.
    fn settle(&mut self) {
        let Some((capture, sealed)) = self.capture.take() else {
            return;
        };
        for (serial, bytes) in &sealed {
            let linked = |each: &&Subject| each.file.serial == *serial && !each.unlinked;
            let Some(subject) = self.subjects.iter().find(linked) else {
                continue;
            };
            let mut at = 0;
            while at < bytes.len() {
                let read = self
                    .db
                    .captured_read(capture, *serial, at as u64, READ_WINDOW as u32)
                    .unwrap();
                let Some(read) = read else {
                    break;
                };
                let got = subject.file.compose(&read, &subject.file.base);
                assert!(!got.is_empty() && got == bytes[at..at + got.len()]);
                at += got.len();
            }
        }
        let lands = self.random.next(2) == 0;
        println!("the capture {}", ["fails", "lands"][usize::from(lands)]);
        self.swap(|mixed| {
            if !lands {
                if fits(mixed.db.resolve_failed_capture(capture)).is_none() {
                    mixed.capture = Some((capture, sealed));
                }
                return;
            }
            let root = [(mixed.id() % 255) as u8 + 1; 32];
            if fits(mixed.db.install(capture, root)).is_none() {
                mixed.capture = Some((capture, sealed));
                return;
            }
            for (serial, bytes) in sealed {
                let linked = |each: &&mut Subject| each.file.serial == serial && !each.unlinked;
                if let Some(subject) = mixed.subjects.iter_mut().find(linked) {
                    subject.file.base = bytes;
                    subject.file.touched = subject.since;
                }
            }
        });
    }
    /// Opens the file, or takes its name away, or closes it for good.
    fn hold(&mut self, at: usize) {
        let request = self.id();
        let subject = &mut self.subjects[at];
        let size = subject.file.expect.len() as u64;
        match (subject.open, subject.unlinked) {
            (None, _) if self.random.next(4) != 0 => {
                let inode = subject.file.inode(size);
                let obs =
                    self.db
                        .open_kernel_visit(self.mount, request, inode.serial, true, |_, _| {
                            Ok(KernelDecision::Finished {
                                inode: Some(inode.clone()),
                                value: (),
                            })
                        });
                subject.open = fits(obs.result).and(obs.open_candidate);
            }
            (Some(open), false) if self.random.next(2) == 0 => {
                println!("file {} closed", subject.file.serial);
                if fits(
                    self.db
                        .kernel_close_file(self.mount, open.serial(), open.owner_id()),
                )
                .is_some()
                {
                    subject.open = None;
                }
            }
            (open, unlinked) => {
                if !unlinked {
                    let mut inode = subject.file.inode(size);
                    inode.nlink = 0;
                    let changes = Changes {
                        inodes: vec![inode],
                        ..Changes::default()
                    };
                    let Some(publication) = fits(self.db.apply(self.source, &changes)) else {
                        self.refused += 1;
                        return;
                    };
                    self.db.reply_attempted(publication).unwrap();
                    (subject.unlinked, subject.file.touched) = (true, true);
                    println!("file {} unlinked", subject.file.serial);
                    if open.is_some() {
                        return;
                    }
                }
                self.drop_file(at);
            }
        }
        if at < self.subjects.len() {
            self.check(at);
        }
    }
    /// The last descriptor and the kernel let go of an unlinked file.
    fn drop_file(&mut self, at: usize) {
        let subject = self.subjects.swap_remove(at);
        let serial = subject.file.serial;
        println!("file {serial} dropped");
        if let Some(open) = subject.open {
            self.insist(|mixed| {
                mixed
                    .db
                    .kernel_close_file(mixed.mount, open.serial(), open.owner_id())
            });
        }
        self.insist(|mixed| mixed.db.kernel_forget_owner(mixed.mount, serial, 1, None));
    }
    /// A release a full overlay has no row for is asked for again.
    fn insist(&mut self, job: impl Fn(&Self) -> OverlayResult<()>) {
        for _ in 0..20 {
            if fits(job(self)).is_some() {
                return;
            }
            self.clean();
            self.settle();
        }
        panic!("never released");
    }
    /// One cleanup step, or none when all are done or one does not fit.
    fn maintain(&mut self) -> bool {
        let step = fits(self.db.maintain(self.cursor)).flatten();
        self.cursor = step.as_ref().map(|step| step.cursor).unwrap_or_default();
        step.is_some()
    }
    fn clean(&mut self) {
        for _ in 0..100_000 {
            if !self.maintain() {
                return;
            }
        }
        panic!("maintenance deadline");
    }
    fn step(&mut self) {
        if self.subjects.len() < 4 {
            self.create();
        }
        if self.subjects.is_empty() {
            self.maintain();
            return;
        }
        let at = self.random.next(self.subjects.len() as u64) as usize;
        match self.random.next(30) {
            0..=4 => {
                self.maintain();
            }
            5 => match self.capture {
                None => self.seal(),
                Some(_) => self.settle(),
            },
            6 => self.hold(at),
            7 => self.claim(at),
            _ => self.change(at),
        }
        if at < self.subjects.len() {
            self.windows(at);
        }
    }
    /// Nothing is left once every file is committed and read from there.
    fn finish(mut self) {
        let mut turns = 0;
        while self.capture.is_some() {
            self.settle();
            turns += 1;
            assert!(turns < 100, "the capture never settles");
        }
        self.clean();
        while let Some(at) = self.subjects.iter().position(|each| each.unlinked) {
            self.drop_file(at);
        }
        self.clean();
        for subject in &mut self.subjects {
            subject.file.check();
            if let Some(open) = subject.open.take() {
                self.db
                    .kernel_close_file(self.mount, open.serial(), open.owner_id())
                    .unwrap();
            }
        }
        self.seal();
        let Some((capture, sealed)) = self.capture.take() else {
            assert!(self.full, "the last capture is refused");
            return;
        };
        self.swap(|mixed| {
            mixed.db.install(capture, [9; 32]).unwrap();
            for ((_, bytes), subject) in sealed.into_iter().zip(&mut mixed.subjects) {
                subject.file.base = bytes;
                subject.file.touched = false;
            }
        });
        self.clean();
        for subject in &self.subjects {
            subject.file.check();
        }
        let counts = self.db.resources().unwrap().counts;
        assert_eq!(
            (
                counts.payload_cells,
                counts.payload_bytes,
                counts.reference_rows
            ),
            (0, 0, 0)
        );
        self.db.release_base_source(self.source).unwrap();
        self.db.close().unwrap();
    }
}

fn overlay(temp: &Temp, pager_kib: u32, max_pages: Option<u32>) -> Overlay {
    let config = ProfileConfig {
        pager_kib,
        max_pages,
    };
    Overlay::create(&temp.0.join("overlay.sqlite"), config).unwrap()
}

/// Half of the runs with a page cache smaller than one write.
fn everything(seeds: std::ops::Range<u64>) {
    for seed in seeds {
        println!("== seed {seed}");
        let temp = Temp::new();
        let db = overlay(&temp, [4_096, 64][seed as usize % 2], None);
        let mut mixed = Mixed::new(&db, seed, false);
        for _ in 0..160 {
            mixed.step();
        }
        assert_eq!(mixed.refused, 0);
        mixed.finish();
    }
}
#[test]
fn everything_at_once_reads_like_plain_files() {
    everything(0..8);
}

fn full(seeds: std::ops::Range<u64>) {
    let (mut refused, mut jobs) = (0, 0);
    for seed in seeds {
        println!("== seed {seed}");
        let temp = Temp::new();
        let pages = 300 + 40 * (seed as u32 % 16);
        let db = overlay(&temp, [4_096, 64][seed as usize % 2], Some(pages));
        let mut mixed = Mixed::new(&db, seed, true);
        for _ in 0..160 {
            mixed.step();
            jobs += 1;
        }
        refused += mixed.refused;
        mixed.finish();
    }
    println!("{refused} of {jobs} refused");
    assert!(refused > 20 && refused < jobs * 2 / 3);
}
#[test]
fn a_job_a_full_overlay_refuses_changes_no_byte() {
    full(100..108);
}
