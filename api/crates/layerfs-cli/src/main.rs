//! `layerfs`: the library's call table as a shell (S §2.1, #533 step 15).
//!
//! `layerfs <family> <call> <positionals> --options` makes exactly the
//! library's one call, once; the result is one line of JSON on stdout, a
//! refusal is JSON on stderr. Exit 0: the call succeeded; 2: the command
//! line is wrong and nothing was called; 125: LayerFS refused or failed the
//! call; 130: the call stopped (`Stopped`) on a `SIGINT` or `SIGTERM`; 3: a
//! second signal ended the process before its answer was written in full,
//! so the outcome is unknown. `workspace exec` exits with the command's
//! own code.
//! `layerfs worker` serves a machine's worker; `layerfs help` and
//! `layerfs --version` need no home.
#![forbid(unsafe_code)]

use layerfs_cli::run;

fn main() -> std::process::ExitCode {
    #[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
    layerfs_api::worker::set_host_build(concat!(
        env!("LAYERFS_BUILD_COMMIT"),
        "/",
        env!("LAYERFS_BUILD_DIRTY")
    ));
    let mut words = Vec::new();
    for (at, word) in std::env::args_os().enumerate().skip(1) {
        match word.into_string() {
            Ok(word) => words.push(word),
            // the calls take text; a word that is not UTF-8 is a wrong command line
            Err(word) => return run::wrong(format!("argument {at} is not valid UTF-8: {word:?}")),
        }
    }
    #[cfg(windows)]
    match words.as_slice() {
        [mode, id] if mode == layerfs_api::WindowsNfsSession::CLI_DRAIN => {
            return match layerfs_api::WindowsNfsSession::drain_cli_peer(id) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(_) => std::process::ExitCode::FAILURE,
            };
        }
        [mode, id] if mode == layerfs_api::WindowsNfsSession::CLI_OWNER => {
            return match layerfs_api::WindowsNfsSession::own_cli_service(id) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(_) => std::process::ExitCode::FAILURE,
            };
        }
        [family, name, ..] if family == "workspace" && name == "mount" => {
            layerfs_api::WindowsNfsSession::enable_cli_owner();
        }
        [family, name, ..] if family == "workspace" && name == "unmount" => {
            // Defer isolation until a proven loss needs an observer.
            layerfs_api::WindowsNfsSession::enable_cli_unmount(
                layerfs_os::process::isolate_cli_stdio,
            );
        }
        _ => {}
    }
    run::main(words)
}
