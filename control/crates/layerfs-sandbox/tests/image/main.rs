// Image deployment and its shell scripts require the Unix backend.
#![cfg(unix)]
mod candidates;
mod copy;
mod export;
#[allow(dead_code)]
#[path = "../support/image.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "../support/helper.rs"]
mod helper;
mod lock;
mod recovery;
#[path = "../support/script.rs"]
mod script;
// Linux refuses to run a file open for writing; macOS runs it (#1368)
#[cfg(target_os = "linux")]
mod script_race;
#[allow(dead_code)]
#[path = "../support/standin.rs"]
mod standin;
mod sweep;
mod tar;
#[path = "../../../layerfs-machine/tests/support/thread_limit.rs"]
mod thread_limit;
mod threads;
