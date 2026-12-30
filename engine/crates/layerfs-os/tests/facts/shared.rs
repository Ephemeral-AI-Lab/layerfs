use layerfs_os::{accept, clock, process, random};
use std::io;
use std::time::{Duration, Instant};

#[test]
fn a_finished_check_or_error_wins_even_at_the_deadline() {
    let now = Instant::now();
    let pause = Duration::ZERO;
    let mut calls = 0;
    let unfinished = process::wait(now, pause, || {
        calls += 1;
        Ok::<_, ()>(None::<u8>)
    });
    assert_eq!(unfinished, Ok(None));
    assert_eq!(calls, 1);
    assert_eq!(
        process::wait(now, pause, || Ok::<_, ()>(Some(3))),
        Ok(Some(3))
    );
    assert_eq!(process::wait::<u8, _>(now, pause, || Err(4)), Err(4));
}

#[test]
fn bounded_wait_observes_once_even_when_no_time_remains() {
    let deadline = Instant::now();
    let pause = Duration::from_secs(1);
    let mut calls = 0;
    let result = process::wait_bounded(deadline, pause, || {
        calls += 1;
        Ok::<_, ()>(None::<u8>)
    });
    assert_eq!(result, Ok(None));
    assert_eq!(calls, 1);
    assert_eq!(
        process::wait_bounded(deadline, pause, || Ok::<_, ()>(Some(3))),
        Ok(Some(3))
    );
    assert_eq!(
        process::wait_bounded::<u8, _>(deadline, pause, || Err(4)),
        Err(4)
    );
}

#[cfg(windows)]
#[test]
fn winsock_accept_errors_keep_their_log_names() {
    for (errno, name) in [(10024, "WSAEMFILE"), (10055, "WSAENOBUFS")] {
        assert_eq!(
            accept::passing(&io::Error::from_raw_os_error(errno)),
            Some(name)
        );
    }
    for (kind, name) in [
        (io::ErrorKind::ConnectionReset, "ConnectionReset"),
        (io::ErrorKind::ConnectionAborted, "ConnectionAborted"),
        (io::ErrorKind::Interrupted, "Interrupted"),
    ] {
        assert_eq!(accept::passing(&io::Error::from(kind)), Some(name));
    }
    for kind in [
        io::ErrorKind::InvalidInput,
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::AddrInUse,
    ] {
        assert_eq!(accept::passing(&io::Error::from(kind)), None);
    }
}

#[cfg(unix)]
#[test]
fn transient_accept_errors_keep_their_log_names() {
    use nix::libc;
    for (errno, name) in [
        (libc::EMFILE, "EMFILE"),
        (libc::ENFILE, "ENFILE"),
        (libc::ENOBUFS, "ENOBUFS"),
        (libc::ENOMEM, "ENOMEM"),
        (libc::ECONNABORTED, "ECONNABORTED"),
        (libc::EINTR, "EINTR"),
    ] {
        assert_eq!(
            accept::passing(&io::Error::from_raw_os_error(errno)),
            Some(name)
        );
    }
    for errno in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK] {
        assert_eq!(accept::passing(&io::Error::from_raw_os_error(errno)), None);
    }
}

#[test]
fn local_os_facts() {
    assert!(clock::now_ms() > 0);
    random::fill(&mut [0; 32]).unwrap();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(namespace) = std::fs::metadata("/proc/self/ns/pid") {
            assert_eq!(process::pid_namespace(), Some(namespace.ino()));
        }
    }
    #[cfg(target_os = "macos")]
    assert_eq!(process::pid_namespace(), None);
}
