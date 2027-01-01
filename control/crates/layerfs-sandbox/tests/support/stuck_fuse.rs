//! A stand-in daemon that cannot die by itself, in the shape a real one
//! has when it is killed while the kernel makes it wait for a reply only it
//! could give. A shell script mounts a FUSE filesystem, answers its INIT,
//! and starts `ls` on a name in it, whose lookup it reads and never answers.
//! `ls` holds `/dev/fuse` open too (it inherits it), so once everything is
//! killed `ls` waits for a reply on a connection that it keeps open itself.
use layerfs_os::process::LocalProcess;
use layerfs_sandbox::namespaces::linux::mounts::fuse_under;
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

/// The script's body: `at` and `requests` are shell words, the mount point
/// (made here) and a file for what the kernel asks. It prints the listener
/// line once the lookup was read, then stays.
pub(crate) fn script(at: &str, requests: &str) -> String {
    // the looks at `requests` before the script gives up, some 5 s
    let limit = "x".repeat(250);
    // fuse_out_header (80 bytes, no error, the first request's id 2), then
    // fuse_init_out: 7.31, the smallest sizes, no option
    let zeros = "\\000".repeat(36);
    let init = [
        r"\120\000\000\000\000\000\000\000\002\000\000\000\000\000\000\000",
        r"\007\000\000\000\037\000\000\000\000\000\002\000\000\000\000\000",
        r"\014\000\011\000\000\020\000\000\001\000\000\000",
        &zeros,
    ]
    .concat();
    format!(
        "at={at}; requests={requests}; n=; limit={limit}
mkdir -p $at || exit 3
exec 3<>/dev/fuse
mount -i -t fuse -o fd=3,rootmode=40000,user_id=0,group_id=0,allow_other layerfs $at || exit 4
/bin/cat <&3 > $requests &
until test -s $requests; do n=${{n}}x; test $n != $limit || exit 5; /bin/sleep 0.02; done
printf '{init}' >&3
/bin/ls $at/never-answered > /dev/null 2>&1 &
until /bin/grep -q never-answered $requests; do n=${{n}}x; test $n != $limit || exit 6; /bin/sleep 0.02; done
echo LAYERFS_DAEMON_LISTEN 127.0.0.1:40404
wait
"
    )
}

/// The stand-in's `ls`, a child of its shell `daemon`.
pub(crate) fn waiting(daemon: LocalProcess) -> LocalProcess {
    let children = format!("/proc/{0}/task/{0}/children", daemon.pid);
    (fs::read_to_string(children).unwrap().split_whitespace())
        .map(|pid| pid.parse().unwrap())
        .find(|pid: &u32| fs::read_to_string(format!("/proc/{pid}/comm")).unwrap() == "ls\n")
        .map(|pid| LocalProcess::observe(pid).unwrap())
        .expect("the stand-in's ls")
}

/// Waits up to `wait` for `process` to have ended.
pub(crate) fn ended(process: LocalProcess, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    while process.alive() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// The abort controls of the FUSE mounts `process` sees below `home`,
/// opened while it runs and used when dropped: a failed test leaves no
/// process that nothing can end.
pub(crate) struct Freed(Vec<File>);

impl Freed {
    pub(crate) fn later(process: LocalProcess, home: &Path) -> Self {
        let table = fs::read_to_string(format!("/proc/{}/mountinfo", process.pid)).unwrap();
        let mounts = fuse_under(&table, home);
        assert!(!mounts.is_empty(), "no FUSE mount below {}", home.display());
        control_files();
        let open = |number: u32| {
            let control = format!("/sys/fs/fuse/connections/{number}/abort");
            (File::options().write(true).open(&control))
                .unwrap_or_else(|error| panic!("{control}: {error}"))
        };
        Self(
            mounts
                .into_iter()
                .map(|(_, _, number)| open(number))
                .collect(),
        )
    }
}

impl Drop for Freed {
    fn drop(&mut self) {
        for control in &mut self.0 {
            let _ = control.write_all(b"1");
        }
    }
}

/// Mounts the kernel's FUSE control files where a host has them, if this
/// container does not.
pub(crate) fn control_files() {
    // the tests of one program run side by side
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let there = || {
        let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
        table.contains(" - fusectl ")
    };
    if !there() {
        let mounted = Command::new("mount")
            .args(["-t", "fusectl", "fusectl", "/sys/fs/fuse/connections"])
            .status()
            .unwrap();
        // another test program can have mounted it meanwhile
        assert!(mounted.success() || there(), "mounting fusectl: {mounted}");
    }
}
