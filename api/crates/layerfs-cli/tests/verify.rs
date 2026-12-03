//! The public CLI returns a partial answer on its first signal.
#![cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "../../layerfs-api/tests/support/root.rs"]
mod root;
mod support;

use layerfs_api::json;
use layerfs_protocol::sdk::SdkValue;
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new(tag: &str, files: u32) -> Self {
        let home = support::tempdir(tag);
        root::made(&home);
        let source = home.join("source");
        std::fs::create_dir(&source).unwrap();
        for i in 0..files {
            std::fs::write(
                source.join(format!("f-{i:06}")),
                format!("fixture data {i}"),
            )
            .unwrap();
        }
        std::fs::create_dir(home.join("scratch")).unwrap();
        Self(home)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = support::layerfs(&self.0, args);
        cmd.env("SQLITE_TMPDIR", self.0.join("scratch"));
        cmd
    }

    fn run(&self, args: &[&str]) {
        let out = support::run(&mut self.command(args));
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    fn init(&self) {
        self.run(&[
            "project",
            "init",
            "shop/app",
            self.0.join("source").to_str().unwrap(),
        ]);
    }

    fn leftovers(&self) -> usize {
        std::fs::read_dir(self.0.join("scratch")).unwrap().count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn interrupted(
    f: &Fixture,
    (family, name): (&str, &str),
    phase: &str,
    min_done: i64,
    wait_for_read: impl FnOnce(),
) -> SdkValue {
    let child = f
        .command(&[family, "verify", name, "--json", "--progress"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut running = Running(child);
    let stderr = running.0.stderr.take().unwrap();
    let (send, events) = mpsc::channel();
    let drain = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        let line = events
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| panic!("no {phase} progress: {e}"));
        let event = json::parse(&line).unwrap();
        if event.get_text("phase") == Some(phase) && event.get_int("done").unwrap_or(0) >= min_done
        {
            break;
        }
    }
    wait_for_read();
    let start = Instant::now();
    kill(Pid::from_raw(running.0.id() as i32), Signal::SIGINT).unwrap();
    let status = loop {
        if let Some(status) = running.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{phase} did not return within 1 s"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    let took = start.elapsed();
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut running.0.stdout.take().unwrap(), &mut stdout).unwrap();
    drain.join().unwrap();
    assert!(status.success(), "{phase}: {status:?}, {stdout}");
    let report = json::parse(stdout.trim()).unwrap();
    assert_eq!(report.get_text("status"), Some("not_checked"), "{report:?}");
    let Some(SdkValue::List(layers)) = report.get("layers") else {
        panic!("{report:?}")
    };
    assert!(
        layers.iter().any(
            |l| l.get_text("layer") == Some(phase) && l.get_text("reason") == Some("cancelled")
        ),
        "{report:?}"
    );
    assert_eq!(f.leftovers(), 0, "{phase} left scratch files");
    eprintln!(
        "{} {phase} SIGINT to process exit: {} ms",
        report.get_text("engine").unwrap(),
        took.as_millis()
    );
    report
}

fn add_payloads(f: &Fixture, files: usize, bytes_per_file: usize) {
    let mut word = 1u32;
    let mut bytes = vec![0u8; bytes_per_file];
    for index in 0..files {
        for chunk in bytes.chunks_exact_mut(4) {
            word ^= word << 13;
            word ^= word >> 17;
            word ^= word << 5;
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        std::fs::write(f.0.join("source").join(format!("pack-{index}")), &bytes).unwrap();
    }
}

#[test]
fn sqlite_sigint_returns_a_partial_report_in_each_phase() {
    let f = Fixture::new("verify-sigint-sqlite", 4096);
    // Fill enough real pack pages that the signal meets integrity_check
    // while it is stepping, even on a warm local SQLite file.
    add_payloads(&f, 64, 1024 * 1024);
    f.run(&["store", "create", "shop"]);
    f.init();
    for phase in ["physical", "structural", "content"] {
        interrupted(&f, ("store", "shop"), phase, 0, || {
            std::thread::sleep(Duration::from_millis(2));
        });
    }
    interrupted(&f, ("project", "shop/app"), "content", 257, || {});
    let out = support::run(&mut f.command(&["project", "verify", "shop/app", "--text"]));
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("physical  not_checked (project_scope)") && text.contains("content  ok"),
        "{text}"
    );
}

/// The test-only database can be inspected independently of the verifier.
/// A held row or query must disappear before the child exits.
#[test]
fn postgres_sigint_cancels_a_server_query_in_each_phase() {
    let Ok(url) = std::env::var("LAYERFS_VERIFY_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: no isolated PostgreSQL test database");
        return;
    };
    let password = std::env::var("LAYERFS_VERIFY_TEST_POSTGRES_PASSWORD").unwrap();
    let f = Fixture::new("verify-sigint-postgres", 4096);
    add_payloads(&f, 64, 2 * 1024 * 1024);
    let mut config = postgres::Config::from_str(&url).unwrap();
    config.user("postgres").password(&password);
    let mut admin = config.connect(postgres::NoTls).unwrap();
    admin
        .batch_execute("CREATE EXTENSION IF NOT EXISTS amcheck")
        .unwrap();
    let mut connect = f.command(&[
        "store",
        "connect",
        "shop",
        &url,
        "--user",
        "postgres",
        "--password-stdin",
        "--synchronous-commit",
        "off",
        "--json",
    ]);
    let mut child = connect
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(password.as_bytes())
        .unwrap();
    let output = support::finish(child);
    assert!(
        output.status.success(),
        "connect failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    f.init();
    let schema: String = admin
        .query_one(
            "SELECT schemaname FROM pg_tables WHERE tablename='history_meta'",
            &[],
        )
        .unwrap()
        .get(0);
    for (phase, family, name, table) in [
        ("physical", "store", "shop", "object_location"),
        ("structural", "project", "shop/app", "branch"),
    ] {
        let mut lock = admin.transaction().unwrap();
        lock.batch_execute(&format!(
            "LOCK TABLE \"{schema}\".{table} IN ACCESS EXCLUSIVE MODE"
        ))
        .unwrap();
        let waiter = |admin: &mut postgres::Transaction<'_>| -> i64 {
            admin
                .query_one(
                    "SELECT count(*) FROM pg_locks WHERE locktype='relation'
                AND relation=$1::text::regclass AND NOT granted AND pid<>pg_backend_pid()",
                    &[&format!("\"{schema}\".{table}")],
                )
                .unwrap()
                .get(0)
        };
        interrupted(&f, (family, name), phase, 0, || {
            let until = Instant::now() + Duration::from_secs(3);
            while waiter(&mut lock) == 0 {
                assert!(
                    Instant::now() < until,
                    "{phase}: no verified server-side lock wait"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        assert_eq!(
            waiter(&mut lock),
            0,
            "{phase}: server query survived the call"
        );
        lock.rollback().unwrap();
        let active: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database()
                AND backend_type='client backend' AND pid<>pg_backend_pid() AND (state='active' OR backend_xmin IS NOT NULL)",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(active, 0, "{phase}: backend query or snapshot left running");
    }

    for (family, name) in [("project", "shop/app"), ("store", "shop")] {
        let mut barrier = None;
        interrupted(&f, (family, name), "content", 0, || {
            if family == "project" {
                // Poll inside PostgreSQL to observe overlap even when both
                // queries finish between two client/server round trips.
                admin.batch_execute(
                    "DO $observe$
                     DECLARE until timestamptz := clock_timestamp() + interval '20 seconds';
                     BEGIN
                        LOOP
                            PERFORM pg_stat_clear_snapshot();
                            IF (SELECT count(*) FROM pg_stat_activity WHERE datname=current_database()
                                AND application_name='layerfs verify reader' AND state='active'
                                AND query LIKE 'SELECT%') >= 2 THEN
                                RETURN;
                            END IF;
                            IF clock_timestamp() >= until THEN
                                RAISE EXCEPTION 'no overlapping project reader queries';
                            END IF;
                            PERFORM pg_sleep(0.001);
                        END LOOP;
                     END
                     $observe$"
                ).unwrap();
                return;
            }
            {
                let endpoint = config.clone();
                let schema = schema.clone();
                // The exporter already holds a read lock on pack. Queue
                // an exclusive request behind it so new reader queries
                // queue in turn, while the exporter can finish planning.
                barrier = Some(std::thread::spawn(move || {
                    endpoint.connect(postgres::NoTls).unwrap().batch_execute(&format!(
                        "BEGIN; SET LOCAL statement_timeout='8s'; LOCK TABLE \"{schema}\".pack IN ACCESS EXCLUSIVE MODE; ROLLBACK"
                    )).unwrap();
                }));
            }
            let until = Instant::now() + Duration::from_secs(12);
            loop {
                let parallel: bool = admin
                    .query_one(
                        "SELECT count(*) FILTER (WHERE backend_xmin IS NOT NULL)>=2
                         AND count(*) FILTER (WHERE state='active' AND query LIKE 'SELECT%'
                             AND wait_event_type='Lock')>=2
                         FROM pg_stat_activity WHERE datname=current_database()
                         AND application_name='layerfs verify reader'",
                        &[],
                    )
                    .unwrap()
                    .get(0);
                if parallel {
                    break;
                }
                assert!(
                    Instant::now() < until,
                    "{family}: no overlapping imported reader queries observed"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        if let Some(barrier) = barrier {
            barrier.join().unwrap();
        }
        let active: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database()
             AND backend_type='client backend' AND pid<>pg_backend_pid() AND (state='active' OR backend_xmin IS NOT NULL)",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(active, 0, "{family}: query or snapshot survived the audit");
    }
}

use std::str::FromStr;
