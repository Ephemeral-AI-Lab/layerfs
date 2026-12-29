//! A count of the threads this process may still start, kept by the kernel's
//! refusal of its own `clone`. `RLIMIT_NPROC` counts every task of the user,
//! so another program's threads move the point at which a copy meets it;
//! this counts the copy alone.
//!
//! [`admit`] puts a seccomp filter on the calling thread, which every thread
//! it starts from then on inherits. The filter passes each `clone` that
//! makes a thread to a supervising thread outside it, which lets the kernel
//! go on with it or answers `EAGAIN`, the errno of a reached task limit. A
//! `clone` that makes a process is never counted. `clone3`, whose flags a
//! filter cannot read, answers `ENOSYS`, at which libc uses `clone`. A call
//! of another architecture (a 32-bit program's) passes uncounted: its number
//! means something else.
//!
//! The kernel must offer a seccomp listener and take the answer "continue"
//! (Linux 5.5). Some containers inherit a listener, so the kernel refuses a
//! second with EBUSY. Only then, on dynamically linked glibc, count starts
//! in this test binary at pthread_create and return the same EAGAIN there.
//! Other filter errors still fail the test, as does a failed "continue".
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(target_os = "linux")]
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

/// The thread starts still admitted.
static LEFT: AtomicUsize = AtomicUsize::new(UNLIMITED);
const UNLIMITED: usize = usize::MAX;

/// From here this thread, and the threads it starts, start `more` threads
/// between them; each further start is refused until [`lift`].
pub fn admit(more: usize) {
    LEFT.store(more, Ordering::SeqCst);
    supervised();
}

/// Admits every thread again.
pub fn lift() {
    LEFT.store(UNLIMITED, Ordering::SeqCst);
}

/// Whether one more thread may start, which takes its place.
#[cfg(target_os = "linux")]
fn admitted() -> bool {
    LEFT.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| match left {
        UNLIMITED => Some(UNLIMITED),
        left => left.checked_sub(1),
    })
    .is_ok()
}

#[cfg(not(target_os = "linux"))]
fn supervised() {
    unreachable!("only Linux starts a copy");
}

/// Starts the supervising thread, then filters the calling thread.
#[cfg(target_os = "linux")]
fn supervised() {
    let (sent, listener) = std::sync::mpsc::channel();
    let supervisor = std::thread::spawn(move || {
        if let Ok(listener) = listener.recv() {
            supervise(listener);
        }
    });
    match filter() {
        Ok(listener) => {
            sent.send(listener).expect("the supervising thread");
            drop(supervisor);
        }
        #[cfg(all(target_env = "gnu", not(target_feature = "crt-static")))]
        Err(error) if error.raw_os_error() == Some(libc::EBUSY) => {
            drop(sent);
            supervisor.join().expect("the unused supervisor");
            eprintln!("seccomp listener busy, counting pthread_create in the test copy");
            pthread::COUNT.store(true, Ordering::SeqCst);
        }
        Err(error) => panic!("the thread filter: {error}"),
    }
}

/// Only the isolated test copy switches this on. The stand-in commands it
/// executes are separate programs and start no threads of their own.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    not(target_feature = "crt-static")
))]
mod pthread {
    use libc::{c_int, c_void, pthread_attr_t, pthread_t};
    use std::sync::atomic::{AtomicBool, Ordering};

    pub(super) static COUNT: AtomicBool = AtomicBool::new(false);
    type Start = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type Create =
        unsafe extern "C" fn(*mut pthread_t, *const pthread_attr_t, Start, *mut c_void) -> c_int;

    #[no_mangle]
    unsafe extern "C" fn pthread_create(
        thread: *mut pthread_t,
        attr: *const pthread_attr_t,
        start: Start,
        arg: *mut c_void,
    ) -> c_int {
        if COUNT.load(Ordering::SeqCst) && !super::admitted() {
            return libc::EAGAIN;
        }
        // SAFETY: the next pthread_create has this ABI and receives the
        // caller's unmodified arguments. Never unwind across the C boundary.
        unsafe {
            let function = libc::dlsym(libc::RTLD_NEXT, c"pthread_create".as_ptr());
            if function.is_null() {
                std::process::abort();
            }
            std::mem::transmute::<*mut c_void, Create>(function)(thread, attr, start, arg)
        }
    }
}

/// This program's `AUDIT_ARCH_*`: a 64-bit little-endian machine.
#[cfg(target_os = "linux")]
const ARCH: u32 = 0xC000_0000
    | if cfg!(target_arch = "aarch64") {
        libc::EM_AARCH64 as u32
    } else {
        libc::EM_X86_64 as u32
    };

/// Filters the calling thread; the descriptor its thread starts arrive at.
#[cfg(target_os = "linux")]
fn filter() -> io::Result<OwnedFd> {
    use libc::{
        BPF_ABS, BPF_JEQ, BPF_JMP, BPF_JSET, BPF_JUMP, BPF_K, BPF_LD, BPF_RET, BPF_STMT, BPF_W,
    };
    let arch = std::mem::offset_of!(libc::seccomp_data, arch) as u32;
    let call = std::mem::offset_of!(libc::seccomp_data, nr) as u32;
    // the low half of the first argument, `clone`'s flags
    let flags = std::mem::offset_of!(libc::seccomp_data, args) as u32;
    let load = (BPF_LD | BPF_W | BPF_ABS) as u16;
    let equal = (BPF_JMP | BPF_JEQ | BPF_K) as u16;
    let holds = (BPF_JMP | BPF_JSET | BPF_K) as u16;
    let answer = (BPF_RET | BPF_K) as u16;
    // SAFETY: both only build an instruction from their arguments.
    let mut program = unsafe {
        [
            BPF_STMT(load, arch),
            BPF_JUMP(equal, ARCH, 1, 0),
            BPF_STMT(answer, libc::SECCOMP_RET_ALLOW),
            BPF_STMT(load, call),
            BPF_JUMP(equal, libc::SYS_clone3 as u32, 0, 1),
            BPF_STMT(answer, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32),
            BPF_JUMP(equal, libc::SYS_clone as u32, 0, 3),
            BPF_STMT(load, flags),
            BPF_JUMP(holds, libc::CLONE_THREAD as u32, 0, 1),
            BPF_STMT(answer, libc::SECCOMP_RET_USER_NOTIF),
            BPF_STMT(answer, libc::SECCOMP_RET_ALLOW),
        ]
    };
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: `program` and its instructions outlive both calls, which read
    // them and change only the calling thread.
    let listener = unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &program,
        )
    };
    if listener < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel just made this descriptor, and nothing else has it.
    Ok(unsafe { OwnedFd::from_raw_fd(listener as libc::c_int) })
}

/// Answers each thread start that arrives at `listener`, until no filtered
/// thread is left. An error that would last is said and ends this too: with
/// `listener` closed the kernel answers `ENOSYS` to every start, so the
/// copy's step fails at once instead of waiting for an answer.
#[cfg(target_os = "linux")]
fn supervise(listener: OwnedFd) {
    while let Some(asked) = next(&listener) {
        if let Err(error) = asked.and_then(|asked| answer(&listener, asked)) {
            eprintln!("the thread count ends: {error}");
            return;
        }
    }
}

/// The next thread start to answer, by its id; `None` once no filtered
/// thread is left.
#[cfg(target_os = "linux")]
fn next(listener: &OwnedFd) -> Option<io::Result<u64>> {
    loop {
        let mut ready = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `ready` is one entry and outlives the call.
        let polled = unsafe { libc::poll(&mut ready, 1, -1) };
        if polled >= 0 {
            if ready.revents & libc::POLLHUP != 0 {
                return None;
            }
            if ready.revents & libc::POLLIN == 0 {
                continue;
            }
            // SAFETY: all-zero is a valid value of this plain struct, and
            // the kernel asks for it; it outlives the call.
            let (received, asked) = unsafe {
                let mut asked: libc::seccomp_notif = std::mem::zeroed();
                let fd = listener.as_raw_fd();
                let received = libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_RECV, &mut asked);
                (received, asked)
            };
            if received == 0 {
                return Some(Ok(asked.id));
            }
        }
        let error = io::Error::last_os_error();
        // a signal came, or the thread that asked is gone
        if !matches!(error.raw_os_error(), Some(libc::EINTR | libc::ENOENT)) {
            return Some(Err(error));
        }
    }
}

/// Lets the thread start `asked` go on, or refuses it.
#[cfg(target_os = "linux")]
fn answer(listener: &OwnedFd, asked: u64) -> io::Result<()> {
    // SAFETY: all-zero is a valid value of this plain struct.
    let mut answer: libc::seccomp_notif_resp = unsafe { std::mem::zeroed() };
    answer.id = asked;
    if admitted() {
        answer.flags = libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32;
    } else {
        answer.error = -libc::EAGAIN;
    }
    loop {
        let fd = listener.as_raw_fd();
        // SAFETY: `answer` outlives the call, which only reads it.
        if unsafe { libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_SEND, &mut answer) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            // the thread that asked is gone
            Some(libc::ENOENT) => return Ok(()),
            _ => return Err(error),
        }
    }
}
