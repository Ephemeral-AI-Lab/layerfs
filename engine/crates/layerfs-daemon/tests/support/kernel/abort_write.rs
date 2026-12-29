//! Kernel-denied writes to this test's own, already-bound abort descriptor.
//! The filter belongs only to the calling thread, which exits after Unmount.
//! No descriptor is replaced and no test code writes a fusectl file.
use layerfs_protocol::daemon::ReadyMount;
use nix::libc;
use std::{fs, io, path::PathBuf};

pub fn descriptor(ready: &ReadyMount) -> u32 {
    let own = super::fusectl::own(ready);
    let path = PathBuf::from(super::fusectl::CONNECTIONS)
        .join(own.minor.to_string())
        .join("abort");
    let descriptors: Vec<_> = fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| fs::read_link(entry.path()).is_ok_and(|target| target == path))
        .map(|entry| entry.file_name().to_string_lossy().parse().unwrap())
        .collect();
    assert_eq!(descriptors.len(), 1, "one bound control for this mount");
    descriptors[0]
}

/// errno=0 makes write return zero bytes; EIO preserves a concrete failure.
pub fn deny_write(fd: u32, errno: u32) {
    let instruction = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let load = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    let equal = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    let ret = (libc::BPF_RET | libc::BPF_K) as u16;
    let mut instructions = [
        instruction(
            load,
            0,
            0,
            std::mem::offset_of!(libc::seccomp_data, nr) as u32,
        ),
        instruction(equal, 0, 3, libc::SYS_write as u32),
        instruction(
            load,
            0,
            0,
            std::mem::offset_of!(libc::seccomp_data, args) as u32,
        ),
        instruction(equal, 0, 1, fd),
        instruction(ret, 0, 0, libc::SECCOMP_RET_ERRNO | errno),
        instruction(ret, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: instructions.len() as u16,
        filter: instructions.as_mut_ptr(),
    };
    // SAFETY: the kernel reads the live, correctly sized filter in this call.
    // No TSYNC: other test/product threads retain their syscall permissions.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        let result = libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &program,
        );
        assert_eq!(result, 0, "install filter: {}", io::Error::last_os_error());
    }
}
