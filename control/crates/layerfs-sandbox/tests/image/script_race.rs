//! A test-written script, or a test-copied program, runs while other
//! threads start processes (#1368). Written through a descriptor of this
//! process, it could still be open for writing in a child another thread
//! had forked, and Linux then refused to
//! run it with `ETXTBSY` ("Text file busy"). Linux only: macOS runs a file
//! open for writing, and its first run of each new script costs about half
//! a second, so there the test would prove nothing and outrun 120 s.
use crate::fixture::Scratch;
use std::io::ErrorKind;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many scripts are written and run, and how many copies.
const ROUNDS: usize = 32;

#[test]
fn a_written_script_runs_while_other_threads_start_processes() {
    race(ROUNDS);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn all_three_hundred_rounds() {
    race(300);
}

fn race(rounds: usize) {
    let stop = Arc::new(AtomicBool::new(false));
    let spawners: Vec<_> = (0..4)
        .map(|_| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                // bounded: the test stops it, and it stops itself after 60 s
                let until = Instant::now() + Duration::from_secs(60);
                while !stop.load(Ordering::Relaxed) && Instant::now() < until {
                    let _ = Command::new("true").status();
                }
            })
        })
        .collect();
    let scratch = Scratch::new("script-race");
    let mut busy = 0;
    // each file runs right after it is made: any other process started in
    // between gives a forked child time to exec and drop the descriptor,
    // and the race this test is for would no longer show
    let mut run = |path: &std::path::Path| match Command::new(path).status() {
        Ok(status) => assert!(status.success(), "{}: {status}", path.display()),
        Err(error) if error.kind() == ErrorKind::ExecutableFileBusy => busy += 1,
        Err(error) => panic!("{}: {error}", path.display()),
    };
    for round in 0..rounds {
        let path = scratch.base.join(format!("script{round}"));
        crate::script::write(&path, "#!/bin/sh\nexit 0\n", 0o755);
        run(&path);
        let copy = scratch.base.join(format!("true{round}"));
        crate::script::copy(std::path::Path::new("/bin/true"), &copy);
        run(&copy);
    }
    stop.store(true, Ordering::Relaxed);
    for spawner in spawners {
        spawner.join().unwrap();
    }
    assert_eq!(
        busy, 0,
        "{busy} of {rounds} scripts and {rounds} copies were refused as busy"
    );
}
