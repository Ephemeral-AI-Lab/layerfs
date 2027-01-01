//! A command that writes to the mount of a daemon that was killed: macOS ends
//! it only once the mount is gone, whatever signal it gets.
#![cfg(target_os = "macos")]
use crate::common::{finish, layerfs, remove_home, run, tempdir, text};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Longer than any wait here takes.
const SOON: Duration = Duration::from_secs(30);

/// A home whose Sandbox `box` has one Workspace; its daemon and its mount go
/// with it.
struct Place(PathBuf);

impl Place {
    /// How a path in it starts: the next home's name starts with this one's.
    fn within(&self) -> String {
        format!("{}/", self.0.display())
    }

    /// The id of each of its daemons.
    fn daemons(&self) -> Vec<String> {
        let list = run(Command::new("/bin/ps").args(["-axww", "-o", "pid=,command="]));
        let home = self.within();
        (text(&list.stdout).lines())
            .filter(|line| line.contains("layerfs-daemon") && line.contains(&home))
            .map(|line| line.split_whitespace().next().unwrap().to_owned())
            .collect()
    }

    fn mounts(&self) -> Vec<String> {
        let table = run(&mut Command::new("/sbin/mount"));
        let home = self.within();
        (text(&table.stdout).lines())
            .filter_map(|line| line.split_once(" on ")?.1.rsplit_once(" ("))
            .map(|(point, _)| point.to_owned())
            .filter(|point| point.contains(&home))
            .collect()
    }

    fn kill_daemons(&self) {
        for daemon in self.daemons() {
            let _ = Command::new("/bin/kill").args(["-9", &daemon]).status();
            // it is there until the kernel has taken it down
            let mut look = Command::new("/bin/ps");
            look.args(["-o", "pid=", "-p", &daemon]);
            let begun = Instant::now();
            while begun.elapsed() < SOON && !run(&mut look).stdout.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.kill_daemons();
        for point in self.mounts() {
            let _ = Command::new("/sbin/umount").args(["-f", &point]).status();
        }
        remove_home(&self.0);
    }
}

/// A Workspace and a command that writes to its mount.
fn writing() -> (Place, Child) {
    let place = Place(tempdir("dead-daemon"));
    let source = place.0.join("source");
    std::fs::create_dir(&source).unwrap();
    for words in [
        &["home", "init"][..],
        &["store", "create", "a"],
        &["project", "init", "a/p", source.to_str().unwrap()],
        &["branch", "fork", "a/p", "one", "main"],
        &["sandbox", "create", "box", "--machine", "macos-host"],
        &[
            "workspace",
            "mount",
            "a/p",
            "one",
            "--sandbox",
            "box",
            "--name",
            "w",
        ],
    ] {
        let done = run(&mut layerfs(&place.0, words));
        assert!(done.status.success(), "{words:?}: {}", text(&done.stderr));
    }
    let mounts = place.mounts();
    assert_eq!(mounts.len(), 1, "{mounts:?}");
    let write = "exec dd if=/dev/zero of=big bs=1m count=4000";
    let writer = layerfs(&place.0, &["workspace", "exec", "box:w", write])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let begun = Instant::now();
    let big = PathBuf::from(&mounts[0]).join("big");
    while !std::fs::metadata(&big).is_ok_and(|file| file.len() > 1 << 25) {
        assert!(begun.elapsed() < SOON, "nothing is written");
        std::thread::sleep(Duration::from_millis(5));
    }
    (place, writer)
}

/// Closes the Sandbox by `close` under the writer: what the writer exits with.
fn closed(place: &Place, writer: Child, close: &[&str]) -> Option<i32> {
    let closed = run(&mut layerfs(&place.0, close));
    assert!(
        closed.status.success(),
        "{close:?}: {}",
        text(&closed.stderr)
    );
    assert_eq!(place.mounts(), Vec::<String>::new());
    finish(writer).status.code()
}

const REMOVE: [&str; 4] = ["sandbox", "remove", "box", "--force"];

#[test]
fn a_writer_on_a_dead_daemons_mount_does_not_hold_a_forced_remove() {
    let (place, writer) = writing();
    place.kill_daemons();
    closed(&place, writer, &REMOVE);
}

#[test]
fn a_writer_on_a_dead_daemons_mount_does_not_hold_a_forced_stop() {
    let (place, writer) = writing();
    place.kill_daemons();
    let stop = ["machine", "stop", "macos-host", "--force"];
    closed(&place, writer, &stop);
}

/// Without its mount it would fail by itself, or work on in the bare folder.
#[test]
fn a_forced_remove_ends_a_command_before_it_takes_its_mount() {
    let (place, writer) = writing();
    assert_eq!(closed(&place, writer, &REMOVE), Some(143));
}

/// A record that cannot be read: no command is signalled.
#[test]
fn a_forced_remove_leaves_the_mount_to_a_command_it_did_not_kill() {
    let (place, writer) = writing();
    let mounts = place.mounts();
    let sandbox = PathBuf::from(&mounts[0])
        .ancestors()
        .nth(2)
        .unwrap()
        .join("workspace");
    let records = std::fs::read_dir(sandbox).unwrap();
    let unread = (records.map(|entry| entry.unwrap().path().join("exec")))
        .find(|folder| folder.is_dir())
        .unwrap()
        .join("exec-unread.json");
    std::fs::write(&unread, "{}").unwrap();
    place.kill_daemons();
    let refused = run(&mut layerfs(&place.0, &REMOVE));
    assert!(!refused.status.success(), "{}", text(&refused.stdout));
    assert_eq!(place.mounts(), mounts);
    std::fs::remove_file(unread).unwrap();
    closed(&place, writer, &REMOVE);
}
