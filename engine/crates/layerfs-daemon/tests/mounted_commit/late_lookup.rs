//! Real kernel mounts: a LOOKUP under way while a merge is installed never
//! leaves the old mode, size or time in the kernel.
//!
//! Two moments matter. The kernel makes the inode an answer names when the
//! program that asked runs again: until then an invalidation of that inode
//! finds nothing, and the answer then brings the old facts, valid for the
//! whole attribute lifetime. To hold the answers there, the programs share
//! one CPU and a real-time thread takes that CPU while their questions are
//! under way: the daemon, which runs on the others, answers and installs the
//! merge meanwhile. And a LOOKUP may still be reading the old base when the
//! merge is installed: it is held in its Store read.
#![cfg(target_os = "linux")]
use crate::installed;
use crate::mounted::{fusectl, until, COMMAND};
use crate::rig::{bash_in, passed, root, Rig};
use crate::store_gate::{Gate, Gated};
use layerfs_daemon::store::{ReaderFactory, Store, StoreReader};
use layerfs_persistence::SqliteHandles;
use layerfs_storage::{ReservationBlocks, Storage};
use nix::{
    sched::{sched_getaffinity, sched_setaffinity, CpuSet},
    unistd::Pid,
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

/// Programs, each with a folder of its own: the kernel sends one LOOKUP at a
/// time in a folder.
const PROGRAMS: usize = 7;
const FILES: usize = 400;
/// The longest the CPU is taken: below what the kernel leaves to a real-time
/// thread in a second, and far above this merge.
const TAKEN: Duration = Duration::from_millis(800);
/// Per folder: new content of another size (0, 5, and 6, whose files are those
/// of 5), a new mode (1), new content of the same size (2), new content under a
/// new name in folder 4 (3), new content and a new mode (4).
const CHANGE: &str = r#"set -e
for d in d0 d4 d5; do for f in $d/f*; do echo 'a new and longer text' > $f; done; done
chmod 600 d1/f* d4/f*
for f in d2/f*; do echo 'THE NEW TEXT' > $f; done
for f in d3/f*; do echo 'moved, and longer' > $f; mv $f d4/r${f#d3/f}; done"#;

/// The files of folder 5 have a second name in folder 6, and their programs
/// ask for the two at about the same time. Every other file is asked for once:
/// a later answer would put its old facts right.
fn files(source: &Path) {
    for folder in 0..PROGRAMS {
        fs::create_dir(source.join(format!("d{folder}"))).unwrap();
        for file in 0..FILES {
            let path = source.join(format!("d{folder}/f{file:04}"));
            if folder == 6 {
                fs::hard_link(source.join(format!("d5/f{file:04}")), path).unwrap();
                continue;
            }
            fs::write(&path, "the old text\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
}
/// The facts a `stat` gives: inode, links, mode, size, time; none without
/// the name.
type Facts = Option<(u64, u64, u32, u64, i64, i64)>;
fn facts(path: &Path) -> Facts {
    let seen = match fs::symlink_metadata(path) {
        Ok(seen) => seen,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("{}: {error}", path.display()),
    };
    let time = (seen.mtime(), seen.mtime_nsec());
    let (links, mode) = (seen.nlink(), seen.mode());
    Some((seen.ino(), links, mode, seen.size(), time.0, time.1))
}
fn all_facts(root: &Path) -> Vec<(String, Facts)> {
    let names = (0..PROGRAMS).flat_map(|folder| {
        (0..FILES).flat_map(move |file| ["f", "r"].map(|kind| format!("d{folder}/{kind}{file:04}")))
    });
    names
        .map(|name| {
            let seen = facts(&root.join(&name));
            (name, seen)
        })
        .collect()
}
/// A process that says when it is `ready` and waits for one line before it
/// starts, killed and reaped at the end.
struct Waiting(Child);
impl Waiting {
    fn spawn(identity: u32, directory: &Path, ready: &str, script: &str) -> Self {
        let script = format!("{ready}; echo ready; read -r go; {script}");
        let mut command = Command::new("bash");
        command
            .args(["-c", &script])
            .uid(identity)
            .gid(identity)
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut said = String::new();
        let output = child.stdout.as_mut().unwrap();
        BufReader::new(output).read_line(&mut said).unwrap();
        assert_eq!(said, "ready\n", "precondition: {script}");
        Self(child)
    }
    fn go(&mut self) {
        let mut input = self.0.stdin.take().unwrap();
        input.write_all(b"go\n").unwrap();
    }
    fn running(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}
impl Drop for Waiting {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn an_answer_taken_in_after_a_sync_does_not_bring_the_old_facts() {
    taken_in_after("late-lookup-sync", false);
}
#[test]
fn an_answer_taken_in_after_a_merge_does_not_bring_the_old_facts() {
    taken_in_after("late-lookup-merge", true);
}
/// With `own`, the Workspace has a change of its own, so that its Commit
/// merges; without one it takes the Branch's head in.
fn taken_in_after(label: &str, own: bool) {
    fusectl::mount();
    // One CPU for the programs, the others for this thread and its daemon:
    // the threads started from here on inherit them.
    let all = sched_getaffinity(Pid::from_raw(0)).unwrap();
    let mut others = all;
    let mut cpus = (0..CpuSet::count()).filter(|cpu| all.is_set(*cpu).unwrap());
    let cpu = cpus.next_back().unwrap();
    assert!(cpus.next().is_some(), "precondition: two CPUs");
    others.unset(cpu).unwrap();
    sched_setaffinity(Pid::from_raw(0), &others).unwrap();

    let rig = Rig::built(label, files);
    let (a, b) = (rig.mount(1), rig.mount(2));
    passed(&bash_in(COMMAND, root(&b), CHANGE), "the change");
    rig.commit(b.token).unwrap();
    if own {
        passed(&bash_in(COMMAND, root(&a), "echo own > own"), "its own");
    }

    let connection = fusectl::own(&a);
    // Each has the names of its folder and asks for nothing but the files.
    let mut programs: Vec<Waiting> = (0..PROGRAMS)
        .map(|folder| {
            let ready = format!("taskset -cp {cpu} $$ > /dev/null; set -- d{folder}/*");
            let stat = "exec stat -c %s \"$@\" > /dev/null";
            Waiting::spawn(COMMAND, root(&a), &ready, stat)
        })
        .collect();
    let mut taker = Waiting::spawn(0, Path::new("/"), ":", "while :; do :; done");
    let pid = taker.0.id().to_string();
    for (tool, words) in [
        ("taskset", vec!["-cp", &cpu.to_string(), &pid]),
        ("chrt", vec!["-f", "-p", "1", &pid]),
    ] {
        let set = Command::new(tool).args(words).output().unwrap();
        assert!(set.status.success(), "precondition: {tool}: {set:?}");
    }
    programs.iter_mut().for_each(Waiting::go);
    until("a question of every other program", || {
        connection.waiting() >= PROGRAMS as u64 / 2
    });
    let taken = Instant::now();
    taker.go();
    // The daemon answers what it was asked; the programs cannot take it in.
    thread::sleep(Duration::from_millis(50));
    let late = connection.waiting();
    let running = programs
        .iter_mut()
        .map(|program| usize::from(program.running()))
        .sum::<usize>();
    assert!(late > 0 && running > 0, "precondition: {late} late answers");

    let done = AtomicBool::new(false);
    let committed = thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) && taken.elapsed() < TAKEN {
                thread::sleep(Duration::from_millis(1));
            }
            drop(taker);
        });
        let committed = rig.commit(a.token);
        done.store(true, Ordering::SeqCst);
        committed
    });
    println!(
        "LATE_LOOKUP late={late} running={running} committed_ms={}",
        taken.elapsed().as_millis()
    );
    committed.unwrap();
    for program in &mut programs {
        until("the program's end", || !program.running());
    }
    let shown = all_facts(root(&a));
    let fresh = rig.mount(3);
    let expected = all_facts(root(&fresh));
    for ready in [&a, &b, &fresh] {
        rig.unmount(ready);
    }
    rig.finish();
    let wrong: Vec<_> = (shown.iter().zip(&expected))
        .filter(|(shown, expected)| shown != expected)
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {} names show old facts: {:#?}",
        wrong.len(),
        shown.len(),
        &wrong[..wrong.len().min(6)]
    );
}

/// The Store of `fixture`, whose pool readers stop at `gate` while it is
/// armed.
fn gated(fixture: &installed::Fixture, gate: &Arc<Gate>) -> Arc<Store> {
    let config = fixture.config.clone();
    let writer =
        SqliteHandles::open_writable(config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let read = move || {
        SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap()
    };
    let control = read();
    let control = StoreReader::new(
        Storage::new(control.storage).unwrap(),
        Arc::new(control.history),
    );
    let gate = gate.clone();
    let factory: ReaderFactory = Arc::new(move |_| {
        let read = read();
        let inner = read.storage;
        let gate = gate.clone();
        Ok(StoreReader::new(
            Storage::new(Arc::new(Gated { inner, gate })).unwrap(),
            Arc::new(read.history),
        ))
    });
    let (storage, history) = (writer.storage.clone(), Arc::new(writer.history));
    let blocks = ReservationBlocks::default();
    Arc::new(Store::new(storage, history, control, factory, 0, blocks, 16).unwrap())
}

/// The LOOKUP of `docs/guide.md` reads the old base in the Store while a
/// Commit that changed the file is installed and its notifications are sent.
/// The kernel references nothing it could be told about, and nothing waits:
/// the LOOKUP is decided after the install, so it answers the new facts.
#[test]
fn a_lookup_still_reading_the_old_base_answers_from_the_new_one() {
    let gate = Gate::new();
    let rig = Rig::over("held-lookup", |fixture| gated(fixture, &gate));
    let a = rig.mount(1);
    let held = root(&a).join("docs/guide.md");
    facts(&root(&a).join("docs")).unwrap();
    gate.arm_first();
    let asking = thread::spawn(move || facts(&held));
    until("the LOOKUP is in its Store read", || {
        gate.observe().holding == 1
    });

    let b = rig.mount(2);
    let change = "echo new > docs/guide.md && chmod 600 docs/guide.md";
    passed(&bash_in(COMMAND, root(&b), change), "the change");
    rig.commit(b.token).unwrap();
    rig.commit(a.token).unwrap();
    assert_eq!(gate.observe().holding, 1, "the Commit waited for no LOOKUP");
    assert!(!asking.is_finished());
    gate.release();
    let answered = asking.join().unwrap();

    let fresh = rig.mount(3);
    let expected = facts(&root(&fresh).join("docs/guide.md"));
    assert_eq!(expected.map(|facts| facts.3), Some(4));
    assert_eq!(answered, expected, "what the held LOOKUP answered");
    let shown = facts(&root(&a).join("docs/guide.md"));
    assert_eq!(shown, expected, "what the Workspace shows after it");
    assert_eq!(gate.observe().expired, 0);
    for ready in [&a, &b, &fresh] {
        rig.unmount(ready);
    }
    rig.finish();
}

/// Stop the first PLUS page after the directory is open, before the
/// publishing visit can take any lookups. Installation must not wait for
/// this reader, and the old page must not install its child's attributes.
#[test]
fn a_plus_page_reading_the_old_base_cannot_cache_it_after_install() {
    use layerfs_fuse::request::Opcode;

    let gate = Gate::new();
    let rig = Rig::over("held-plus", |fixture| gated(fixture, &gate));
    let a = rig.mount(1);
    let b = rig.mount(2);
    let into = root(&a).to_owned();
    let pause = gate.clone();
    let asking = thread::spawn(move || {
        let mut listing = fs::read_dir(into.join("docs")).unwrap();
        // Two distinct reads predict demand for the next listing's facts.
        for seed in ["debug.log", ".gitignore"] {
            assert!(!fs::read(into.join(seed)).unwrap().is_empty());
        }
        pause.arm_first();
        listing.any(|entry| entry.unwrap().file_name() == "guide.md")
    });
    until("the listing is in its Store read", || {
        gate.observe().holding == 1
    });
    let change = "echo new > docs/guide.md && chmod 600 docs/guide.md";
    passed(&bash_in(COMMAND, root(&b), change), "the change");
    rig.commit(b.token).unwrap();
    rig.commit(a.token).unwrap();
    assert_eq!(gate.observe().holding, 1);
    gate.release();
    assert!(asking.join().unwrap());
    assert_eq!(gate.observe().expired, 0);

    let count = |op| {
        rig.harness
            .service
            .observed_kernel(a.token)
            .unwrap()
            .unwrap()
            .facts()
            .opcodes
            .count(op)
    };
    if a.receipt.selected & (1 << 13) != 0 {
        assert!(count(Opcode::Readdirplus) > 0);
    }
    let before = count(Opcode::Lookup);
    let guide = root(&a).join("docs/guide.md");
    let shown = facts(&guide).unwrap();
    assert_eq!(count(Opcode::Lookup), before + 1);
    assert_eq!(shown.2 & 0o777, 0o600);
    assert_eq!(shown.3, 4);
    assert_eq!(fs::read(guide).unwrap(), b"new\n");
    rig.unmount(&a);
    rig.unmount(&b);
    rig.finish();
}

/// A names-only walk crosses directories without reading file bodies. A
/// cached listing must expose a rename and writes through the other alias.
#[test]
fn find_preserves_both_paths_of_a_link_across_a_merge() {
    let rig = Rig::built("find-alias", |source| {
        fs::create_dir_all(source.join("one/deep")).unwrap();
        fs::create_dir(source.join("two")).unwrap();
        fs::write(source.join("one/deep/match"), b"old").unwrap();
        fs::hard_link(source.join("one/deep/match"), source.join("two/match")).unwrap();
    });
    let a = rig.mount(1);
    let b = rig.mount(2);
    let find = || {
        let output = Command::new("find")
            .current_dir(root(&a))
            .args([".", "-name", "match*", "-print"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut paths: Vec<_> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        paths.sort();
        paths
    };
    assert_eq!(find(), ["./one/deep/match", "./two/match"]);
    let path = root(&a).join("one/deep/match");
    let link = root(&a).join("two/match");
    assert_eq!(facts(&path), facts(&link));
    assert_eq!(facts(&path).unwrap().1, 2);
    fs::write(root(&a).join("local"), b"local").unwrap();
    fs::write(root(&b).join("two/match"), b"new and longer").unwrap();
    fs::rename(root(&b).join("two/match"), root(&b).join("two/match2")).unwrap();
    rig.commit(b.token).unwrap();
    rig.commit(a.token).unwrap();
    assert_eq!(find(), ["./one/deep/match", "./two/match2"]);
    assert!(facts(&link).is_none());
    assert_eq!(facts(&path), facts(&root(&a).join("two/match2")));
    assert_eq!(facts(&path).unwrap().1, 2);
    assert_eq!(fs::read(path).unwrap(), b"new and longer");
    rig.unmount(&a);
    rig.unmount(&b);
    rig.finish();
}
