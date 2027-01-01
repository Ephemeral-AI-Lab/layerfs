//! Giving freed heap memory back to the kernel (layerfs-project#352). glibc
//! keeps what a thread freed in the arena that held it, and a daemon's
//! connection and Commit threads spread a large Commit's buffers over every
//! arena (`arena_max` is the CPU count), so an idle daemon stayed at the
//! peak of its largest Commit. This crate's fourth audited `unsafe` file:
//! glibc's `malloc_trim`, on Linux with glibc only; elsewhere [`trim`] does
//! nothing and [`TRIMS`] is false. Owner approved 2026-12-14 ("Approve it").
//! And its `mallopt`, for the one process that starts without the limits a
//! launcher gives its children (`heap::limit`, layerfs-project#544). Owner
//! approved 2027-01-01 ("Yes, I confirm").
//!
//! `malloc_trim` is in every glibc since 2.8. Nothing newer (`mallinfo2`
//! needs 2.33) is linked: the daemon binary must still load on an older host.

/// Whether [`trim`] gives memory back on this platform.
pub const TRIMS: bool = cfg!(all(target_os = "linux", target_env = "gnu"));

/// Gives every whole free page of every arena back to the kernel and
/// answers whether any was given. It never fails. It takes each arena's own
/// lock in turn for that arena's walk, so an allocation in another thread
/// waits at most for one arena's walk; the walk costs time in proportion to
/// the free memory (the whole trim took 11 to 21 ms after eight 24 MiB
/// Commits, as printed by the daemon's `idle_memory` test on 14 processors
/// with the daemon's allocator settings).
/// A page given back is a page fault the next time it is used.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub fn trim() -> bool {
    // SAFETY: `malloc_trim` takes no pointer and reads and changes only the
    // allocator's own state, under each arena's lock in turn. glibc marks it
    // MT-Safe, so it may run while other threads allocate and free. It is
    // not async-signal-safe: only the `layerfs-trim` thread (`heap.rs`) calls
    // it, never a signal handler or a child between fork and exec. Its
    // argument (0) asks to keep no padding at the top of the heap.
    unsafe { nix::libc::malloc_trim(0) != 0 }
}

/// Sets the most arenas, and the sizes from which a block is mapped on its own
/// and an arena's free end goes back. glibc keeps its own value for one it
/// refuses.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub(super) fn limit(arenas: usize, mapped: usize, trimmed: usize) {
    use nix::libc::{mallopt, M_ARENA_MAX, M_MMAP_THRESHOLD, M_TRIM_THRESHOLD};
    let set = |name, value: usize| {
        let value = i32::try_from(value).unwrap_or(i32::MAX);
        // SAFETY: `mallopt` takes no pointer and changes only the allocator's
        // own settings. glibc marks it unsafe beside another first use of the
        // allocator and beside another thread that allocates (MT-Unsafe init,
        // const:mallopt), and in signal handlers: `heap::limit` is called
        // first in `main`, where one thread runs and has allocated already.
        unsafe { mallopt(name, value) }
    };
    set(M_ARENA_MAX, arenas);
    set(M_MMAP_THRESHOLD, mapped);
    set(M_TRIM_THRESHOLD, trimmed);
}

/// Nothing to set where the allocator is not glibc's.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub(super) fn limit(_: usize, _: usize, _: usize) {}

/// Nothing to give back where the allocator is not glibc's.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn trim() -> bool {
    false
}
