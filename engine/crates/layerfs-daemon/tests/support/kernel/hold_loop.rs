//! Keep a receive loop alive across a real abort and both Join deadlines.
use nix::libc;
use std::{
    fs,
    sync::atomic::{AtomicBool, Ordering},
};

static ENTERED: AtomicBool = AtomicBool::new(false);
static RELEASE: AtomicBool = AtomicBool::new(false);

extern "C" fn wait(_: libc::c_int) {
    ENTERED.store(true, Ordering::Release);
    let delay = libc::timespec {
        tv_sec: 0,
        tv_nsec: 1_000_000,
    };
    for _ in 0..20_000 {
        if RELEASE.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: nanosleep is async-signal-safe. No remaining time needed.
        unsafe { libc::nanosleep(&delay, std::ptr::null_mut()) };
    }
}

pub struct Hold(libc::sigaction);

impl Drop for Hold {
    fn drop(&mut self) {
        RELEASE.store(true, Ordering::Release);
        // A late signal after a readiness timeout must still hit wait(),
        // which now returns immediately, never the default disposition.
        if ENTERED.load(Ordering::Acquire) {
            // SAFETY: the sole signal was delivered. Restore the full action.
            unsafe { libc::sigaction(libc::SIGUSR2, &self.0, std::ptr::null_mut()) };
        }
    }
}

/// Caller holds MOUNTS exclusively. The pinned fuser names its receive
/// threads fuser-<index>, so every such thread belongs to this mount.
pub fn pause() -> Hold {
    let tid: libc::pid_t = fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .find(|task| {
            fs::read_to_string(task.path().join("comm"))
                .is_ok_and(|name| name.starts_with("fuser-"))
        })
        .expect("live receive loop")
        .file_name()
        .to_string_lossy()
        .parse()
        .unwrap();
    // SAFETY: a single test owns the handler and targets only its own thread.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        let mut old = std::mem::zeroed();
        action.sa_sigaction = wait as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGUSR2, &action, &mut old), 0);
        let hold = Hold(old);
        assert_eq!(
            libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, libc::SIGUSR2),
            0
        );
        super::until("receiver paused", || ENTERED.load(Ordering::Acquire));
        hold
    }
}
