//! A stand-in tool runs while other threads start processes (#1365). A
//! script written through a descriptor of this process could still be open
//! for writing in a child another thread had forked, and Linux then refused
//! to run it with `ETXTBSY` ("Text file busy"). Linux only: macOS runs a
//! script open for writing, and its first run of each new script costs
//! about half a second, so there the test would prove nothing and outrun
//! the 120 s limit.
use crate::standin::Scratch;
use std::io::ErrorKind;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many stand-ins are written and run.
const ROUNDS: usize = 32;

#[test]
fn a_stand_in_runs_while_other_threads_start_processes() {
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
    let scratch = Scratch::new("standin-race");
    let mut busy = 0;
    for round in 0..rounds {
        let name = format!("tool{round}");
        scratch.tool(&name, "exit 0");
        match Command::new(scratch.bin().join(&name)).status() {
            Ok(status) => assert!(status.success(), "{name}: {status}"),
            Err(error) if error.kind() == ErrorKind::ExecutableFileBusy => busy += 1,
            Err(error) => panic!("{name}: {error}"),
        }
    }
    stop.store(true, Ordering::Relaxed);
    for spawner in spawners {
        spawner.join().unwrap();
    }
    assert_eq!(busy, 0, "{busy} of {rounds} stand-ins were refused as busy");
}
