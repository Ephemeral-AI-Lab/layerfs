//! A machine's worker gives back the memory its calls freed (#1458). The real
//! `layerfs worker` runs as a child under the glibc limits of its launchers,
//! with one arena per processor this test may use (that the launchers set
//! them is `layerfs-machine`'s `worker_log` test), and serves a burst of small
//! `file.write` calls from many callers at once. The test reads the child's
//! anonymous resident memory before the burst, after it, and until much of it
//! is gone.
//!
//! What this proves is the trim, not the limits. The memory must be gone well
//! before the Store closes unused (60 s), so it is the trim after the burst
//! that gives it back. Only where a trim gives memory back (Linux with glibc,
//! `layerfs_os::process::TRIMS`); it reads `/proc`.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[path = "../support/mod.rs"]
mod common;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[path = "../../../layerfs-api/tests/support/root.rs"]
mod root;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod linux {
    use crate::common::{tempdir, LAYERFS};
    use layerfs_home::disk::{self, paths};
    use layerfs_os::process::heap;
    use layerfs_protocol::sdk::SdkValue;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const CALLERS: usize = 32;
    const ROUND: usize = 160;
    const ROUNDS: usize = 5;
    const MIB: u64 = 1 << 20;
    /// What the burst must leave over the fresh worker before the test judges
    /// what is given back. A round leaves about 50 to 80 MiB, or less on a
    /// slow host; rounds do not add up.
    const LEFT: u64 = 48 * MIB;
    /// What may stay, as a share of what the burst left. Once trimmed at most
    /// 23 MiB stayed; without a trim all of it does. The wait ends at the first
    /// sample under this, which can fall inside the trim.
    const KEPT: (u64, u64) = (2, 3);
    /// The trim comes 2 s after the last call, and within 10 s of the first.
    const GIVEN_BACK: Duration = Duration::from_secs(20);

    /// The test's folders, removed also when it fails.
    struct Folders([PathBuf; 2]);

    impl Drop for Folders {
        fn drop(&mut self) {
            for folder in &self.0 {
                let _ = std::fs::remove_dir_all(folder);
            }
        }
    }

    struct Worker(Child);

    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Worker {
        /// Its anonymous resident bytes (`RssAnon`).
        fn anonymous(&self) -> u64 {
            let status = std::fs::read_to_string(format!("/proc/{}/status", self.0.id())).unwrap();
            let kib: u64 = status
                .lines()
                .find_map(|line| line.strip_prefix("RssAnon:"))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse().ok())
                .unwrap();
            kib * 1024
        }
    }

    fn t(text: &str) -> SdkValue {
        SdkValue::text(text)
    }

    fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) {
        let args = args
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        let args = SdkValue::Map(args);
        layerfs_api::call(Some(home), name, args, &mut |_| {})
            .unwrap_or_else(|refusal| panic!("{name}: {refusal:?}"));
    }

    /// The worker of machine `docker` in `home`, a child of this test.
    fn start(home: &Path, scratch: &Path) -> Worker {
        let secret = scratch.join("secret");
        std::fs::write(&secret, "s3cret\n").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let address = format!("127.0.0.1:{port}");
        let processors = std::thread::available_parallelism().map_or(1, |n| n.get());
        let arenas = processors.max(heap::ARENAS);
        let worker = Worker(
            Command::new(LAYERFS)
                .arg("worker")
                .env("LAYERFS_WORKER_LISTEN", &address)
                .env("LAYERFS_WORKER_SECRET", &secret)
                .env("LAYERFS_WORKER_ROOT", scratch.join("data"))
                .env("TMPDIR", scratch)
                .env("GLIBC_TUNABLES", heap::allocator_limits(arenas))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let endpoint = layerfs_api::worker::Endpoint {
            address: address.parse().unwrap(),
            secret: "s3cret".to_owned(),
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while layerfs_api::worker::ping(&endpoint).is_err() {
            assert!(Instant::now() < deadline, "the worker did not listen");
            std::thread::sleep(Duration::from_millis(20));
        }
        disk::write_record(
            &paths::machine_record(home, "docker"),
            &SdkValue::map([
                ("name", t("docker")),
                ("platform", t("docker")),
                ("vm_name", t("layerfs-00000000-docker")),
                ("state", t("running")),
            ]),
        )
        .unwrap();
        disk::write_record(
            &paths::worker_record(home, "docker"),
            &SdkValue::map([("address", t(&address)), ("secret", t("s3cret"))]),
        )
        .unwrap();
        worker
    }

    /// `ROUND` new 4 KB files, each on its caller's own Branch.
    fn burst(home: &Path, round: usize) {
        std::thread::scope(|scope| {
            for caller in 0..CALLERS {
                scope.spawn(move || {
                    for file in 0..ROUND / CALLERS {
                        call(
                            home,
                            "file.write",
                            &[
                                ("project", t("s/p")),
                                ("branch", t(&format!("b{caller}"))),
                                ("path", t(&format!("/n{round}-{file}.txt"))),
                                ("content", t(&"x".repeat(4000))),
                            ],
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn a_burst_of_calls_gives_its_memory_back() {
        std::env::set_var("LAYERFS_CALLER", "worker_memory");
        let home = tempdir("worker-memory-home");
        let scratch = tempdir("worker-memory-scratch");
        let _folders = Folders([home.clone(), scratch.clone()]);
        layerfs_api::home::ensure(&home).unwrap();
        let folder = scratch.join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("README.md"), "hello\n").unwrap();
        let worker = start(&home, &scratch);
        call(
            &home,
            "store.create",
            &[("name", t("s")), ("machine", t("docker"))],
        );
        let folder = t(&folder.display().to_string());
        call(
            &home,
            "project.init",
            &[("project", t("s/p")), ("folder", folder)],
        );
        for caller in 0..CALLERS {
            let name = t(&format!("b{caller}"));
            let args = [("project", t("s/p")), ("name", name), ("from", t("main"))];
            call(&home, "branch.fork", &args);
        }
        let fresh = worker.anonymous();
        let started = Instant::now();
        let mut rounds = 0;
        let left = loop {
            burst(&home, rounds);
            rounds += 1;
            let left = worker.anonymous().saturating_sub(fresh);
            if left >= LEFT || rounds == ROUNDS {
                break left;
            }
        };
        let took = started.elapsed();
        let mib = |bytes: u64| bytes / MIB;
        assert!(
            left >= LEFT,
            "{rounds} rounds left only {} MiB: the burst no longer shows the problem",
            mib(left)
        );
        let allowed = left * KEPT.0 / KEPT.1;
        let quiet = Instant::now();
        let mut kept = left;
        while kept > allowed && quiet.elapsed() < GIVEN_BACK {
            std::thread::sleep(Duration::from_millis(100));
            kept = worker.anonymous().saturating_sub(fresh);
        }
        println!(
            "WORKER_MEMORY fresh_mib={} rounds={rounds} burst_ms={} left_mib={} kept_mib={} after_ms={}",
            mib(fresh),
            took.as_millis(),
            mib(left),
            mib(kept),
            quiet.elapsed().as_millis(),
        );
        assert!(
            kept <= allowed,
            "the burst left {} MiB over the fresh worker and {} MiB stayed",
            mib(left),
            mib(kept)
        );
    }
}
