//! Memory a daemon keeps after large Commits, and what a trim gives back
//! (#1249, layerfs-project#352). Eight Workspaces each write 24 MiB of distinct
//! bytes and Commit at once through the daemon's control path, from eight
//! threads, as eight connections do; then every Workspace is unmounted;
//! three such rounds. The test reads the process's anonymous resident
//! memory before, after, and after `layerfs_os::process::trim` (what the
//! daemon's `layerfs-trim` watcher calls once quiet), and times the trim
//! and the Commits after it. Run it with the daemon's allocator settings,
//! `GLIBC_TUNABLES=glibc.malloc.arena_max=<CPUs, at least 8>` and
//! `:glibc.malloc.mmap_threshold=8388608`, to see the daemon's numbers; it
//! prints them in one `IDLE_MEMORY` line.
//!
//! It reads the whole process's memory, so it is its own test binary: no
//! other test runs beside it, whatever runs it (`cargo test` runs the tests
//! of one binary in parallel threads). Linux only: it reads `/proc`.
#[cfg(target_os = "linux")]
#[path = "../../../layerfs-store-service/tests/support"]
mod sdk {
    #[allow(dead_code)]
    #[path = "installed_store.rs"]
    pub mod installed;
    #[allow(dead_code)]
    #[path = "sdk.rs"]
    pub mod support;
}

#[cfg(target_os = "linux")]
mod linux {
    use super::sdk::support;

    use layerfs_content::filesystem::PathName;
    use layerfs_daemon::workspace::Service;
    use layerfs_history::{BranchId, HistoryName, LayerStackId, WorkspaceId};
    use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
    use layerfs_vfs::{Operation, Outcome, Position, Time};
    use std::{
        fs,
        sync::Barrier,
        time::{Duration, Instant},
    };

    const LANE: &str = "lane";
    const WORKSPACES: u8 = 8;
    const FILES: usize = 96;
    const FILE_BYTES: usize = 256 * 1024;
    const MIB: u64 = 1024 * 1024;

    /// Anonymous resident bytes of this process (`RssAnon`).
    fn anonymous() -> u64 {
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let kib: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap();
        kib * 1024
    }

    /// Bytes no compressor or deduplication shortens: each file its own stream.
    fn distinct(workspace: u8, file: usize) -> Vec<u8> {
        let mut state = ((u64::from(workspace) << 32) | file as u64) ^ 0x9e37_79b9_7f4a_7c15;
        let mut bytes = Vec::with_capacity(FILE_BYTES);
        while bytes.len() < FILE_BYTES {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            bytes.extend_from_slice(&state.to_le_bytes());
        }
        bytes
    }

    /// Mounts a Workspace on the lane and writes `FILES` new files into it,
    /// without committing.
    fn mounted_files(service: &Service, id: u8) -> WorkspaceToken {
        let bound = service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
                branch: BranchId::named(
                    LayerStackId::from_authority([23; 16]),
                    &HistoryName::new(LANE).unwrap(),
                ),
            })
            .unwrap();
        let Reply::Bound { token, .. } = bound.reply else {
            panic!("binding: {:?}", bound.reply);
        };
        let operation = service.operation(token).unwrap();
        let route = operation.workspace().route();
        let source = operation
            .overlay()
            .acquire_base_source(route, 9000 + u64::from(id))
            .unwrap();
        let view = operation.workspace().view_for_source(source).unwrap();
        let now = Time {
            seconds: 123,
            nanoseconds: 0,
        };
        let apply = |op| {
            let outcome = operation
                .workspace()
                .mutate(operation.overlay(), operation.ports(), &view, op, now)
                .unwrap();
            let Outcome::Applied { publication, stat } = outcome else {
                panic!("mutation: {outcome:?}");
            };
            operation.overlay().reply_attempted(publication).unwrap();
            stat
        };
        for file in 0..FILES {
            let created = apply(Operation::Create {
                parent: view.root_serial(),
                name: PathName::new(&format!("w{id}-{file:03}.bin")).unwrap(),
                mode: 0o644,
            })
            .expect("created inode");
            apply(Operation::Write {
                serial: created.serial,
                position: Position::At(0),
                data: distinct(id, file).into(),
            });
        }
        drop(view);
        operation
            .overlay()
            .release_base_source(route, source)
            .unwrap();
        token
    }

    /// Commits every Workspace at once from its own thread, then unmounts them:
    /// the Commits' wall time.
    fn commit_round(service: &Service, tokens: &[WorkspaceToken]) -> Duration {
        let barrier = Barrier::new(tokens.len());
        let started = Instant::now();
        let replies: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = tokens
                .iter()
                .map(|token| {
                    let (barrier, token) = (&barrier, *token);
                    scope.spawn(move || {
                        barrier.wait();
                        service
                            .execute_control(&Request::Commit(CommitControl {
                                caller: None,
                                token,
                                force: false,
                                message: None,
                                expected: None,
                            }))
                            .map(|done| done.reply)
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        let took = started.elapsed();
        for reply in &replies {
            assert!(
                matches!(reply, Ok(Reply::Committed(_) | Reply::MergeCommitted(_))),
                "{reply:?}"
            );
        }
        for token in tokens {
            service
                .execute_control(&Request::Unmount(UnmountControl {
                    token: *token,
                    discard: true,
                }))
                .unwrap();
        }
        took
    }

    /// Trims and answers how long the trim took.
    fn timed_trim() -> Duration {
        let started = Instant::now();
        layerfs_os::process::trim();
        started.elapsed()
    }

    /// Three rounds of eight Commits: the first measures what a trim gives
    /// back; the second starts after a trim, the third without one, so their
    /// times show what the pages given back cost the next Commits.
    #[test]
    fn freed_commit_memory_goes_back_with_a_trim() {
        let sdk = support::Fixture::new("idle-memory", |source| {
            fs::write(source.join("seed.txt"), b"seed\n").unwrap();
            1
        });
        sdk.fork(LANE);
        let service = Service::new(sdk.service.store.clone(), &sdk.owner);
        let mib = |bytes: u64| bytes / MIB;
        let ms = |took: Duration| took.as_millis();
        layerfs_os::process::trim();
        let fresh = anonymous();
        let mount = |first: u8| -> Vec<_> {
            (0..WORKSPACES)
                .map(|i| mounted_files(&service, first + i))
                .collect()
        };
        let tokens = mount(80);
        let first = commit_round(&service, &tokens);
        let kept = anonymous();
        let trim_took = timed_trim();
        let trimmed = anonymous();
        let tokens = mount(100);
        let after_trim = commit_round(&service, &tokens);
        let kept_again = anonymous();
        let tokens = mount(120);
        let untrimmed = commit_round(&service, &tokens);
        let kept_last = anonymous();
        let last_trim = timed_trim();
        let trimmed_last = anonymous();
        println!(
            "IDLE_MEMORY workspaces={WORKSPACES} round_mib={} fresh_mib={} \
             round1_ms={} kept_mib={} trim_ms={} trimmed_mib={} \
             round2_after_trim_ms={} kept2_mib={} round3_untrimmed_ms={} kept3_mib={} \
             trim3_ms={} trimmed3_mib={} trims={}",
            u64::from(WORKSPACES) * (FILES * FILE_BYTES) as u64 / MIB,
            mib(fresh),
            ms(first),
            mib(kept),
            ms(trim_took),
            mib(trimmed),
            ms(after_trim),
            mib(kept_again),
            ms(untrimmed),
            mib(kept_last),
            ms(last_trim),
            mib(trimmed_last),
            layerfs_os::process::TRIMS,
        );
        drop(service);
        sdk.cleanup();
        if layerfs_os::process::TRIMS {
            // What the Commits left resident beyond the fresh process: a trim
            // gives back at least half of it (or all but 16 MiB of it).
            for (kept, trimmed) in [(kept, trimmed), (kept_last, trimmed_last)] {
                let grown = kept.saturating_sub(fresh);
                let left = trimmed.saturating_sub(fresh);
                assert!(
                    left <= (grown / 2).max(16 * MIB),
                    "kept {} MiB over fresh, {} MiB after the trim",
                    mib(grown),
                    mib(left)
                );
            }
        }
    }
}
