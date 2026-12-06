//! A host command of the machine layer that the OS let start one stream
//! thread fewer than it needs (layerfs-project#213): the command is refused
//! before it runs, and the same command runs once threads are admitted.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use crate::standin::Scratch;
use crate::thread_limit;
use layerfs_machine::platform::{self as machine, Platform};

/// The image id the stand-in `docker load` answers.
const LOADED: &str = "sha256:abababababababababababababababababababababababababababababababab";

/// In the copy: the command refused under the limit, then the same once the
/// limit is gone.
fn command_copy(copy: &thread_limit::Copy) {
    let scratch = Scratch::new("docker-threads");
    scratch.tool(
        "docker",
        &format!(r#"[ -f "$5" ] && echo "Loaded image ID: {LOADED}""#),
    );
    let archive = scratch.path("sandbox-image.tar");
    std::fs::write(&archive, b"").unwrap();
    let spec = scratch.spec(Platform::Docker);
    copy.ready();
    let (descriptors, tasks) = (open_fds(), threads());
    let refused = match machine::load_image(&spec, &archive) {
        Ok(id) => format!("loaded {id}"),
        Err(error) => format!("code={:?} said={}", error.code, error.message),
    };
    // the reader admitted before the one refused ends with its sender
    let after = settled(tasks);
    copy.limited(format!(
        "{refused} | calls={} fds={descriptors}->{} tasks={tasks}->{after}",
        calls(&scratch).len(),
        open_fds(),
    ));
    let loaded = machine::load_image(&spec, &archive);
    copy.restored(format!(
        "loaded={} calls={}",
        loaded.as_deref().unwrap_or("none"),
        calls(&scratch).len()
    ));
}

#[test]
fn thread_limit_a_host_command_whose_stream_threads_did_not_start_runs_nothing() {
    if let Some(copy) = thread_limit::copy("machine-tool") {
        return command_copy(&copy);
    }
    let token = std::env::temp_dir().join(format!("layerfs-tool-threads-{}", std::process::id()));
    std::fs::create_dir_all(&token).unwrap();
    let Some(mut parent) = thread_limit::Parent::start(
        "machine-tool",
        "tool_threads::thread_limit_a_host_command_whose_stream_threads_did_not_start_runs_nothing",
        &token,
    ) else {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
        let _ = std::fs::remove_dir_all(&token);
        return;
    };
    // one task more than the user holds: on the parent commit the command
    // takes it and its first reader thread then panics; here a reader takes
    // it, the other is refused, and nothing is started
    parent.deny_all_but(1);
    let line = parent.limited();
    let (refused, left) = line.split_once(" | ").unwrap_or_else(|| panic!("{line}"));
    assert_eq!(
        refused,
        "code=Failed said=loading the bundle's Sandbox image: could not start: \
         Resource temporarily unavailable (os error 11)",
        "{line}"
    );
    let (calls, after) = left.split_once(" fds=").unwrap_or_else(|| panic!("{line}"));
    assert_eq!(calls, "calls=0", "the stand-in ran: {line}");
    // descriptors and threads: before the command -> after its refusal
    let (descriptors, tasks) = after
        .split_once(" tasks=")
        .unwrap_or_else(|| panic!("{line}"));
    for same in [descriptors, tasks] {
        let (before, after) = same.split_once("->").unwrap_or_else(|| panic!("{line}"));
        assert_eq!(
            before, after,
            "the refused command left something behind: {line}"
        );
    }
    let line = parent.restored();
    assert_eq!(
        line,
        format!("loaded={LOADED} calls=1"),
        "the command did not run once"
    );
    parent.finish();
    let _ = std::fs::remove_dir_all(&token);
}

/// This process's threads once they are `tasks` again (at most 2 s).
fn settled(tasks: usize) -> usize {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let now = threads();
        if now <= tasks || std::time::Instant::now() >= until {
            return now;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The stand-in calls so far, one line each.
fn calls(scratch: &Scratch) -> Vec<String> {
    scratch.log().lines().map(str::to_owned).collect()
}

/// The threads of this process (Linux's `/proc`; 0 elsewhere).
fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").map_or(0, |tasks| tasks.count())
}

/// The descriptors this process holds (Linux's `/proc`; 0 elsewhere).
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, |descriptors| descriptors.count())
}
