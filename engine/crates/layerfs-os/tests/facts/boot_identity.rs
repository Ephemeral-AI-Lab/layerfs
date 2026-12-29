//! Exercise the public decisions with both kinds of recorded boot id.
//! On macOS run once with a session UUID and once with the fallback forced.
use layerfs_os::process::{self, LocalProcess};
use nix::sys::signal::Signal;
use std::io;

#[test]
fn stop_accepts_proven_absence_but_never_signals_an_incomparable_process() {
    let me = LocalProcess::observe(std::process::id()).unwrap();
    let now = me.boot.unwrap();
    let fallback = (now ^ 1) & u128::from(u64::MAX);
    let session = (now ^ 1) | (1 << 127);
    for boot in [fallback, session] {
        let recorded = LocalProcess {
            boot: Some(boot),
            ..me
        };
        let absent = LocalProcess {
            pid: 999_999_999,
            ..recorded
        };
        assert!(absent.gone());
        absent.signal(Signal::SIGTERM).unwrap();

        if process::boots_comparable(boot, now) {
            assert!(recorded.gone());
            assert!(!recorded.alive());
            recorded.signal(Signal::SIGCONT).unwrap();
        } else {
            assert!(!recorded.gone());
            assert!(recorded.alive());
            assert_eq!(
                recorded.signal(Signal::SIGCONT).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }
}
