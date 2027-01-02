//! Workspaces as a person meets them (layerfs-project#546): the `layerfs`
//! command, the real host daemon and real FUSE mounts, in a throwaway home.
//! Nothing of LayerFS's own code is called, so a test here holds whatever the
//! code behind the command looks like.
//!
//! - a call on a Workspace needs that Workspace's Store only;
//! - a command starts while another mount hangs, and none outlives its
//!   Workspace, however that is closed;
//! - a mount that fails, or whose answer is lost, leaves nothing.
//!
//! It runs as root with `/dev/fuse`, and calls `layerfs` as an ordinary user,
//! for a host mount is refused to root. The daemon mounts through
//! `fusermount3`, found on `PATH`: a test puts its own script there to make a
//! mount fail or wait.
#![cfg(target_os = "linux")]
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{chown, symlink, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The ordinary user that calls `layerfs`.
const USER: u32 = 1000;
/// Longer than any answer here takes; no test waits it out unless it fails.
const SOON: Duration = Duration::from_secs(30);

/// A home of its own with Stores `a` and `b`, each with project `p` and its
/// Branches `one` and `two`. Dropping it ends its daemons and mounts.
struct Place {
    folder: PathBuf,
}

impl Drop for Place {
    fn drop(&mut self) {
        for daemon in self.daemons() {
            kill(daemon);
        }
        for point in self.mounts() {
            let _ = Command::new("umount").arg("-l").arg(point).status();
        }
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

impl Place {
    fn new(tag: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("lfs-live-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let place = Self { folder };
        let bundle = format!("build/bundle/linux-{}", std::env::consts::ARCH);
        for folder in ["", "root", "user", "tmp", "path", "source", &bundle] {
            let folder = place.folder.join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            chown(&folder, Some(USER), Some(USER)).unwrap();
        }
        let cli = Path::new(env!("CARGO_BIN_EXE_layerfs"));
        let daemon = cli.with_file_name("layerfs-daemon");
        assert!(daemon.is_file(), "build layerfs-daemon first: {daemon:?}");
        symlink(daemon, place.folder.join(bundle).join("layerfs-daemon")).unwrap();
        for store in ["a", "b"] {
            std::fs::write(place.folder.join("source/name.txt"), format!("{store}\n")).unwrap();
            place.ok(&["store", "create", store]);
            let project = format!("{store}/p");
            let source = place.folder.join("source");
            place.ok(&["project", "init", &project, source.to_str().unwrap()]);
            for branch in ["one", "two"] {
                place.ok(&["branch", "fork", &project, branch, "main"]);
            }
        }
        place
    }

    fn command(&self, words: &[&str]) -> Command {
        let within = |name: &str| self.folder.join(name);
        let mut command = Command::new(env!("CARGO_BIN_EXE_layerfs"));
        command
            .args(words)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", within("path").display()),
            )
            .env("HOME", within("user"))
            .env("TMPDIR", within("tmp"))
            .env("LAYERFS_ROOT", within("root"))
            .env("LAYERFS_BUILD", within("build"))
            .env("LAYERFS_CALLER", "claude_code_live_workspace_test")
            .current_dir("/")
            .uid(USER)
            .gid(USER)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn start(&self, words: &[&str]) -> Child {
        self.command(words).spawn().unwrap()
    }

    fn call(&self, words: &[&str]) -> Output {
        self.command(words).output().unwrap()
    }

    /// What `layerfs <words>` prints; it must end well.
    fn ok(&self, words: &[&str]) -> String {
        let output = self.call(words);
        assert!(output.status.success(), "{words:?}: {}", said(&output));
        String::from_utf8(output.stdout).unwrap()
    }

    /// What it says when it is refused, which it must be.
    fn refused(&self, words: &[&str]) -> String {
        let output = self.call(words);
        assert!(!output.status.success(), "{words:?} was not refused");
        said(&output)
    }

    /// Branch `one` of `store` mounted as `host:<name>`; its folder.
    fn mount(&self, store: &str, branch: &str, name: &str) -> PathBuf {
        let project = format!("{store}/p");
        self.ok(&[
            "workspace",
            "mount",
            &project,
            branch,
            "--host",
            "--name",
            name,
        ]);
        self.workspaces().join(name)
    }

    fn head(&self, store: &str) -> String {
        let answer = self.ok(&["branch", "get", &format!("{store}/p"), "one", "--json"]);
        text_of(&answer, "commit")
    }

    fn sandbox(&self) -> PathBuf {
        self.folder.join("root/home/sandbox/host")
    }

    fn workspaces(&self) -> PathBuf {
        self.sandbox().join("workspaces")
    }

    /// `fusermount3` of this home's daemons, as a script. `$REAL` is the
    /// system's; an unmount always goes there.
    fn mount_helper(&self, script: &str) {
        let real = ["/usr/bin/fusermount3", "/bin/fusermount3"];
        let real = real.iter().find(|path| Path::new(path).is_file()).unwrap();
        let file = self.folder.join("path/fusermount3");
        let unmounts = r#"case " $* " in *" -u"*) exec "$REAL" "$@";; esac"#;
        let text = format!("#!/bin/sh\nREAL={real}\n{unmounts}\n{script}\nexec \"$REAL\" \"$@\"\n");
        std::fs::write(&file, text).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn mounts(&self) -> Vec<PathBuf> {
        let table = std::fs::read_to_string("/proc/self/mounts").unwrap();
        (table.lines())
            .filter_map(|line| line.split(' ').nth(1).map(PathBuf::from))
            .filter(|point| point.starts_with(&self.folder))
            .collect()
    }

    fn daemons(&self) -> Vec<u32> {
        let home = self.folder.display().to_string();
        (processes().into_iter())
            .filter(|(_, args, _)| args.contains("layerfs-daemon") && args.contains(&home))
            .map(|(pid, _, _)| pid)
            .collect()
    }

    /// What is there of Workspaces: records, mounts and mount folders. Not
    /// the receipt of an unmount, which stays until a next mount.
    fn left(&self) -> Vec<PathBuf> {
        let mut left = self.mounts();
        for folder in [self.sandbox().join("workspace"), self.workspaces()] {
            if let Ok(entries) = std::fs::read_dir(folder) {
                left.extend(entries.map(|entry| entry.unwrap().path()));
            }
        }
        left.retain(|path| !is_receipt(path));
        left
    }

    /// The receipts of unmounts that are there.
    fn receipts(&self) -> usize {
        let folder = std::fs::read_dir(self.sandbox().join("workspace")).unwrap();
        (folder.map(|entry| entry.unwrap().path()))
            .filter(|path| is_receipt(path))
            .count()
    }

    /// Kills this home's daemons and waits until they are gone.
    fn kill_daemons(&self) {
        let daemons = self.daemons();
        assert!(!daemons.is_empty());
        daemons.iter().for_each(|daemon| kill(*daemon));
        // also as a zombie: until it is reaped a mount finds its process there
        until("the daemon is gone", || {
            let there = |daemon: &u32| Path::new(&format!("/proc/{daemon}")).exists();
            !daemons.iter().any(there)
        });
    }
}

fn is_receipt(path: &Path) -> bool {
    path.extension().is_some_and(|kind| kind == "release")
}

fn said(output: &Output) -> String {
    let (out, err) = (&output.stdout, &output.stderr);
    format!(
        "{}{}",
        String::from_utf8_lossy(out),
        String::from_utf8_lossy(err)
    )
}

/// The text of field `name` in the JSON object `answer`.
fn text_of(answer: &str, name: &str) -> String {
    let (_, rest) = (answer.split_once(&format!("\"{name}\":\"")))
        .unwrap_or_else(|| panic!("no {name} in {answer}"));
    rest.split('"').next().unwrap().to_owned()
}

fn kill(pid: u32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
}

fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !holds() {
        assert!(begun.elapsed() < SOON, "waited too long until {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Every process that runs, a zombie left out: its id, arguments and environment.
fn processes() -> Vec<(u32, String, String)> {
    let pids = std::fs::read_dir("/proc").unwrap();
    let pids = pids.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok());
    pids.filter_map(|pid| {
        let of = |name: &str| std::fs::read(format!("/proc/{pid}/{name}")).ok();
        let stat = String::from_utf8_lossy(&of("stat")?).into_owned();
        let state = stat.rsplit_once(") ")?.1.chars().next()?;
        let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).replace('\0', " ");
        (!"ZX".contains(state)).then_some(())?;
        Some((pid, text(of("cmdline")?), text(of("environ")?)))
    })
    .collect()
}

/// The processes of the commands started with `LFS_MARK=<mark>`, whatever
/// LayerFS keeps of them.
fn marked(mark: &str) -> Vec<(u32, String)> {
    let mark = format!("LFS_MARK={mark} ");
    (processes().into_iter())
        .filter(|(_, _, environment)| format!("{environment} ").contains(&mark))
        .map(|(pid, args, _)| (pid, args))
        .collect()
}

/// Status, exec and each form of Commit in Workspace `host:b` of Store `b`,
/// whose head they read and check there. By AsperforMias's tests of
/// Ephemeral-AI-Lab/layerfs#1676, with a real daemon.
fn works_in_b(place: &Place, side: &str) {
    let exec = |command: &str| place.ok(&["workspace", "exec", "host:b", command]);
    let status = || place.ok(&["workspace", "status", "host:b", "--json", "--detail"]);
    assert_eq!(exec("cat name.txt").trim(), "b");
    let first = place.head("b");
    assert!(status().contains("\"branch_moved\":false"), "{}", status());
    // the head given whole, then as a prefix
    exec("echo 1 >> made.txt");
    place.ok(&["workspace", "commit", "host:b", "--expected", &first]);
    let second = place.head("b");
    assert_ne!(first, second);
    exec("echo 2 >> made.txt");
    place.ok(&["workspace", "commit", "host:b", "--expected", &second[..12]]);
    let third = place.head("b");
    assert_ne!(second, third);
    exec("echo 3 >> made.txt");
    for stale in [&first[..], &second[..12]] {
        let words = ["workspace", "commit", "host:b", "--expected", stale];
        let refusal = place.refused(&words);
        assert!(refusal.contains("Conflict"), "{refusal}");
    }
    assert_eq!(place.head("b"), third, "nothing was committed");
    place.ok(&["file", "write", "b/p", "one", side]);
    let (moved, head) = (status(), place.head("b"));
    assert!(moved.contains("\"branch_moved\":true"), "{moved}");
    assert_eq!(text_of(&moved, "branch_head"), head);
    exec("rm made.txt");
    place.ok(&["workspace", "commit", "host:b"]);
}

#[test]
fn a_workspace_needs_only_its_own_store() {
    let place = Place::new("own-store");
    place.mount("a", "one", "a");
    place.mount("b", "one", "b");
    works_in_b(&place, "/sound");
    // Store `a` comes first in the Sandbox. Now it cannot be read at all
    let store = place.folder.join("root/home/store/a");
    std::fs::rename(&store, store.with_file_name("a-away")).unwrap();
    let refusal = place.refused(&["branch", "list", "a/p"]);
    assert!(refusal.contains("no Store named a"), "{refusal}");
    works_in_b(&place, "/broken");
    place.ok(&["workspace", "cancel", "host:b"]);
    place.ok(&["workspace", "unmount", "host:b"]);
}

/// The Branch's head cannot be read: the rest of the status is answered, and
/// `branch_moved` says that it is not known.
#[test]
fn a_status_without_its_store_answers_what_the_daemon_knows() {
    let place = Place::new("no-head");
    place.mount("b", "one", "b");
    let change = "echo 1 > made.txt; echo more >> name.txt";
    place.ok(&["workspace", "exec", "host:b", change]);
    let store = place.folder.join("root/home/store/b");
    let away = store.with_file_name("b-away");
    std::fs::rename(&store, &away).unwrap();
    let status = place.ok(&["workspace", "status", "host:b", "--json", "--detail"]);
    std::fs::rename(&away, &store).unwrap();
    for path in ["made.txt", "name.txt"] {
        assert!(status.contains(path), "{status}");
    }
    assert!(status.contains("\"partial\":false"), "{status}");
    assert!(status.contains("\"branch_moved\":null"), "{status}");
    assert!(status.contains("branch_moved was not checked"), "{status}");
}

#[test]
fn a_store_is_in_use_while_a_command_runs() {
    let place = Place::new("in-use");
    place.mount("a", "one", "a");
    let waits = "until [ -e go ]; do sleep 0.05; done; cat name.txt";
    let running = place.start(&[
        "workspace",
        "exec",
        "host:a",
        waits,
        "--env",
        "LFS_MARK=in-use",
    ]);
    until("the command runs", || !marked("in-use").is_empty());
    for words in [
        &["store", "remove", "a"][..],
        &["store", "move", "a", "docker"],
    ] {
        let refusal = place.refused(words);
        assert!(refusal.contains("InUse"), "{refusal}");
    }
    std::fs::write(place.folder.join("tmp/go"), "").unwrap();
    place.ok(&["workspace", "exec", "host:a", "touch go"]);
    let ended = running.wait_with_output().unwrap();
    assert_eq!(said(&ended).trim(), "a");
}

/// A mount holds the Sandbox's folder until its helper answers. A command in
/// another Workspace does not wait for it.
#[test]
fn a_command_starts_while_another_mount_hangs() {
    let place = Place::new("hangs");
    place.mount("a", "one", "a");
    let (came, go) = (place.folder.join("tmp/came"), place.folder.join("tmp/go"));
    let script = format!(
        "case \"$*\" in *slow*) touch {}; until [ -e {} ]; do sleep 0.02; done;; esac",
        came.display(),
        go.display()
    );
    place.mount_helper(&script);
    let slow = [
        "workspace",
        "mount",
        "a/p",
        "two",
        "--host",
        "--name",
        "slow",
    ];
    let mut slow = place.start(&slow);
    until("the mount hangs", || came.exists());
    let commands: Vec<_> = (0..4)
        .map(|_| place.start(&["workspace", "exec", "host:a", "cat name.txt"]))
        .collect();
    for command in commands {
        let ended = command.wait_with_output().unwrap();
        assert_eq!(said(&ended).trim(), "a");
    }
    assert!(slow.try_wait().unwrap().is_none(), "the mount still hangs");
    std::fs::write(go, "").unwrap();
    let ended = slow.wait_with_output().unwrap();
    assert!(ended.status.success(), "{}", said(&ended));
}

/// Four callers start commands in a loop, short ones and ones that last, in
/// the foreground and behind. Once the Workspace is closed none of them runs.
fn none_outlives(tag: &str, close: impl Fn(&Place)) {
    let place = Arc::new(Place::new(tag));
    for round in 0..4 {
        place.mount("a", "one", "a");
        let mark = format!("{tag}-{round}-{}", std::process::id());
        let (ends, started) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        let callers: Vec<_> = (0..4)
            .map(|caller| {
                let (place, ends, started) = (place.clone(), ends.clone(), started.clone());
                let mark = format!("LFS_MARK={mark}");
                std::thread::spawn(move || {
                    let commands = ["true", "sleep 300 > /dev/null 2>&1 &", "sleep 300"];
                    let mut lasting = Vec::new();
                    for turn in caller.. {
                        if ends.load(Ordering::SeqCst) {
                            break;
                        }
                        let command = commands[turn % commands.len()];
                        let exec = ["workspace", "exec", "host:a", command, "--env", &mark];
                        let mut exec = place.start(&exec);
                        started.fetch_add(1, Ordering::SeqCst);
                        match command {
                            "sleep 300" => lasting.push(exec),
                            _ => drop(exec.wait().unwrap()),
                        }
                    }
                    // each is answered, for its command was ended or refused
                    for mut exec in lasting {
                        until("a command ends", || exec.try_wait().unwrap().is_some());
                    }
                })
            })
            .collect();
        until("commands run", || {
            started.load(Ordering::SeqCst) > 8 + round * 3
        });
        close(&place);
        ends.store(true, Ordering::SeqCst);
        for caller in callers {
            caller.join().unwrap();
        }
        assert_eq!(
            marked(&mark),
            [],
            "round {round}: a command outlived its Workspace"
        );
        let _ = place.call(&["workspace", "unmount", "host:a"]);
        assert_eq!(place.left(), Vec::<PathBuf>::new(), "round {round}");
    }
}

#[test]
fn no_command_outlives_an_unmount() {
    none_outlives("unmount", |place| {
        // refused while a command is being admitted, which this loop does all the time
        until("the unmount is admitted", || {
            let output = place.call(&["workspace", "unmount", "host:a"]);
            assert!(output.status.success() || said(&output).contains("Busy"));
            output.status.success()
        });
    });
}

/// Runs for as long as it can, for it takes no `SIGTERM`, and leaves `<at>/bare`
/// if its mount went before it. A dead mount refuses `opendir` in another way.
fn watching(at: &Path) -> String {
    let at = at.display();
    format!(
        r#"exec perl -MErrno=ENOENT -MCwd -e '$SIG{{TERM}} = "IGNORE"; $| = 1; my $at = getcwd;
        open my $runs, ">", "{at}/runs"; while (1) {{ next if -e "$at/name.txt";
        opendir(my $bare, $at) || $! == ENOENT or next; open my $seen, ">", "{at}/bare"; exit }}'"#
    )
}

fn ends_before_its_mount(tag: &str, killed: bool) {
    let place = Place::new(tag);
    place.mount("a", "one", "a");
    let at = place.folder.join("tmp");
    let watcher = place.start(&["workspace", "exec", "host:a", &watching(&at)]);
    until("the command runs", || at.join("runs").exists());
    if killed {
        place.kill_daemons();
    }
    place.ok(&["workspace", "unmount", "host:a"]);
    let ended = watcher.wait_with_output().unwrap();
    let bare = at.join("bare").exists();
    assert!(!bare, "it outlived its mount: {}", said(&ended));
}

#[test]
fn an_unmount_ends_a_command_before_it_takes_its_mount() {
    ends_before_its_mount("order", false);
}

#[test]
fn an_unmount_ends_a_command_before_it_takes_a_dead_daemons_mount() {
    ends_before_its_mount("dead-order", true);
}

/// The unmount is part of what it ends, and still takes the mount.
#[test]
fn a_command_can_unmount_its_own_workspace() {
    let place = Place::new("own");
    place.mount("a", "one", "a");
    let command = format!(
        "cd / && LAYERFS_ROOT={} LAYERFS_BUILD={} LAYERFS_CALLER=claude_code_live_workspace_test {} workspace unmount host:a",
        place.folder.join("root").display(),
        place.folder.join("build").display(),
        env!("CARGO_BIN_EXE_layerfs")
    );
    place.call(&["workspace", "exec", "host:a", &command]);
    assert_eq!(place.mounts(), Vec::<PathBuf>::new());
}

#[test]
fn no_command_outlives_a_killed_daemon_and_an_unmount() {
    none_outlives("kill-unmount", |place| {
        place.kill_daemons();
        place.ok(&["workspace", "unmount", "host:a"]);
    });
}

#[test]
fn no_command_outlives_a_killed_daemon_and_the_next_mount() {
    none_outlives("kill-mount", |place| {
        place.kill_daemons();
        // another name, so that the callers do not reach it
        place.mount("a", "two", "next");
        assert_eq!(place.mounts(), [place.workspaces().join("next")]);
        place.ok(&["workspace", "unmount", "host:next"]);
    });
}

/// The mount fails in the helper, and the daemon undoes all of it itself.
#[test]
fn a_mount_that_fails_leaves_nothing() {
    let place = Place::new("fails");
    let refuses = place.folder.join("tmp/refuses");
    let script = format!("[ -e {} ] && {{ echo no >&2; exit 1; }}", refuses.display());
    place.mount_helper(&script);
    place.mount("a", "two", "other");
    let before = place.left();
    for options in [&[][..], &["--writeback"], &["--allow-other"]] {
        let words = ["workspace", "mount", "a/p", "one", "--host", "--name", "a"];
        let words = [&words[..], options].concat();
        std::fs::write(&refuses, "").unwrap();
        place.refused(&words);
        let mut left = place.left();
        left.sort();
        let mut want = before.clone();
        want.sort();
        assert_eq!(left, want, "{options:?}");
        std::fs::remove_file(&refuses).unwrap();
        if options != ["--allow-other"] {
            place.ok(&words);
            place.ok(&["workspace", "unmount", "host:a"]);
        }
    }
}

/// Passes on what `client` and the daemon at `port` say to each other. Of all
/// that the daemon says in a mount its answer is the longest: `longest` keeps
/// that length, and once `cut`, both connections end in place of such an answer.
fn relay(client: TcpStream, port: u16, (cut, longest): (Arc<AtomicBool>, Arc<AtomicUsize>)) {
    let mut daemon = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let (mut from, mut to) = (client.try_clone().unwrap(), daemon.try_clone().unwrap());
    let there = std::thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Both);
    });
    let (mut client, mut bytes) = (client, [0; 65536]);
    while let Ok(read @ 1..) = daemon.read(&mut bytes) {
        if !cut.load(Ordering::SeqCst) {
            longest.fetch_max(read, Ordering::SeqCst);
        } else if read * 4 >= longest.load(Ordering::SeqCst) * 3 {
            break;
        }
        if client.write_all(&bytes[..read]).is_err() {
            break;
        }
    }
    for end in [&client, &daemon] {
        let _ = end.shutdown(Shutdown::Both);
    }
    there.join().unwrap();
}

/// The daemon mounts, and its answer does not arrive: `layerfs` reaches it
/// through a relay that cuts the connection when that answer comes.
fn lost_answer(tag: &str, dies: bool) -> Place {
    let place = Place::new(tag);
    place.mount("a", "two", "other");
    let file = place.sandbox().join("daemon/a/record.json");
    let record = std::fs::read_to_string(&file).unwrap();
    let port = record.split("\"port\":").nth(1).unwrap().trim_start();
    let port: u16 = port
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let here = listener.local_addr().unwrap().port();
    let cut = Arc::new(AtomicBool::new(false));
    let way = (cut.clone(), Arc::new(AtomicUsize::new(0)));
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let way = way.clone();
            std::thread::spawn(move || relay(client, port, way));
        }
    });
    let relayed = record.replacen(&port.to_string(), &here.to_string(), 1);
    assert_ne!(record, relayed);
    std::fs::write(&file, relayed).unwrap();

    // a whole mount, then the same one without its answer
    let before = place.left();
    place.mount("a", "one", "b");
    cut.store(true, Ordering::SeqCst);
    let mount = ["workspace", "mount", "a/p", "one", "--host", "--name", "a"];
    let lost = place.call(&mount);
    cut.store(false, Ordering::SeqCst);
    place.ok(&["workspace", "unmount", "host:b"]);
    let answer = said(&lost);
    assert!(!lost.status.success(), "{answer}");
    assert!(answer.contains("outcome is unknown"), "{answer}");
    assert!(
        place.mounts().contains(&place.workspaces().join("a")),
        "it did mount"
    );
    if dies {
        place.kill_daemons();
    }
    place.ok(&["workspace", "unmount", "host:a"]);
    if dies {
        // the daemon's other Workspace went with it
        assert_eq!(place.left(), Vec::<PathBuf>::new());
    } else {
        assert_eq!(place.left(), before);
    }
    place
}

/// The next mount takes the receipt of that unmount away, as it does with
/// the receipt of every other one.
#[test]
fn a_receipt_of_a_lost_mount_goes_with_the_next_mount() {
    let place = lost_answer("lost-receipt", false);
    until("the daemon let go of it", || {
        place.mount("a", "one", "a");
        let left = place.receipts();
        place.ok(&["workspace", "unmount", "host:a"]);
        left == 0
    });
}

#[test]
fn an_unmount_clears_a_mount_whose_answer_was_lost() {
    let place = lost_answer("lost", false);
    place.mount("a", "one", "a");
}

#[test]
fn an_unmount_clears_a_mount_whose_answer_was_lost_and_whose_daemon_died() {
    let place = lost_answer("lost-dies", true);
    place.mount("a", "one", "a");
}

/// The mount is made, its device is lost and it cannot be taken off again:
/// the daemon never undoes such an attach, so the unmount is refused. What the
/// refused mount says to do then is what ends it.
#[test]
fn an_attach_that_was_cut_off_ends_as_its_refusal_says() {
    let place = Place::new("cut-off");
    let broken = place.folder.join("tmp/broken");
    let loses = place.folder.join("tmp/loses.py");
    let lines = [
        "import os, socket, sys",
        "kept, given = socket.socketpair()",
        "os.dup2(given.fileno(), 0)",
        "os.spawnv(os.P_WAIT, sys.argv[1], sys.argv[1:])",
        "os._exit(1)",
    ];
    std::fs::write(&loses, lines.join("\n")).unwrap();
    place.mount_helper(&format!(
        "[ -e {} ] && exec python3 {} \"$REAL\" \"$@\"",
        broken.display(),
        loses.display()
    ));
    // while it is broken its unmounts fail too
    let helper = place.folder.join("path/fusermount3");
    let script = std::fs::read_to_string(&helper).unwrap();
    let refuses = format!(") [ -e {} ] && exit 1; exec", broken.display());
    let script = script.replacen(") exec", &refuses, 1);
    assert!(script.contains(&refuses));
    std::fs::write(&helper, script).unwrap();

    std::fs::write(&broken, "").unwrap();
    let mount = ["workspace", "mount", "a/p", "one", "--host", "--name", "a"];
    let refusal = place.refused(&mount);
    std::fs::remove_file(&broken).unwrap();
    assert!(refusal.contains("Unknown"), "{refusal}");
    assert_eq!(place.mounts(), [place.workspaces().join("a")]);
    let unmount = ["workspace", "unmount", "host:a"];
    for _ in 0..2 {
        let again = place.refused(&unmount);
        assert!(again.contains("Unknown"), "{again}");
    }
    let (_, pid) = refusal.split_once("`kill ").expect("what ends it");
    let pid = pid.split_once('`').unwrap().0;
    let ended = Command::new("kill").arg(pid).status().unwrap();
    assert!(ended.success());
    until("the daemon ends", || {
        !Path::new(&format!("/proc/{pid}")).exists()
    });
    place.ok(&unmount);
    assert_eq!(place.left(), Vec::<PathBuf>::new());
    place.mount("a", "one", "a");
}
