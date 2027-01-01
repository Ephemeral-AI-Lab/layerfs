#![allow(dead_code)]
use layerfs_api::home::{paths, read_record};
use layerfs_protocol::sdk::SdkValue;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_MOUNT: AtomicU64 = AtomicU64::new(0);

/// Says that a case, or one of its checks, did not run, and why: one line
/// `NOT_RUN <case>: <reason>` on the process's own standard error, `<case>`
/// the test's name. The harness keeps a passing case's `eprintln!` output
/// to itself; this line it does not, so a run shows every skip beside the
/// case's result and a lane counts them by the `NOT_RUN ` prefix (E4,
/// layerfs-project#373 N5).
pub fn not_run(reason: &str) {
    let case = std::thread::current().name().unwrap_or("?").to_owned();
    let _ = writeln!(std::io::stderr(), "NOT_RUN {case}: {reason}");
}

pub type CallFn<'a> =
    &'a mut dyn FnMut(&Path, &str, &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)>;

#[derive(Clone, Copy, Debug)]
pub enum FileCheck<'a> {
    Read {
        project: &'a str,
        branch: &'a str,
        path: &'a str,
        expected_text: Option<&'a str>,
    },
    NotApplicable(&'a str),
}

#[derive(Clone, Copy, Debug)]
pub enum MountCheck<'a> {
    Host {
        project: &'a str,
        from_branch: &'a str,
        verify_path: Option<&'a str>,
        verify_text: Option<&'a str>,
    },
    HostExisting {
        project: &'a str,
        branch: &'a str,
        verify_path: Option<&'a str>,
        verify_text: Option<&'a str>,
    },
    NotApplicable(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorCheck {
    None,
    StoreOnly,
    All,
}

#[derive(Clone, Copy, Debug)]
pub struct LeftoverScope<'a> {
    pub other_root: Option<&'a Path>,
    pub doctor: DoctorCheck,
}

#[derive(Clone, Copy, Debug)]
pub struct SettledExpect<'a> {
    pub call: &'a str,
    pub phase: Option<&'a str>,
    pub committed: bool,
    pub machine: Option<&'a str>,
    pub retired: Option<bool>,
    pub format_status: Option<&'a str>,
    pub branch_heads: Option<(&'a str, &'a [(String, String)])>,
    pub file: Option<FileCheck<'a>>,
    pub mount: MountCheck<'a>,
    pub leftovers: Option<LeftoverScope<'a>>,
}

pub fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

pub fn api_call(
    home: &Path,
    name: &str,
    args: &[(&str, SdkValue)],
) -> Result<SdkValue, (String, String)> {
    let map = SdkValue::Map(
        args.iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, map, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

pub fn branch_heads_with(home: &Path, project: &str, call: CallFn<'_>) -> Vec<(String, String)> {
    let listed = call(home, "branch.list", &[("project", t(project))])
        .unwrap_or_else(|e| panic!("branch.list {project}: {e:?}"));
    let Some(SdkValue::List(items)) = listed.get("items") else {
        panic!("branch.list {project}: {listed:?}");
    };
    let mut heads: Vec<(String, String)> = items
        .iter()
        .map(|item| {
            (
                item.get_text("branch").expect("branch").to_owned(),
                item.get_text("commit").expect("commit").to_owned(),
            )
        })
        .collect();
    heads.sort();
    heads
}

pub fn branch_heads(home: &Path, project: &str) -> Vec<(String, String)> {
    branch_heads_with(home, project, &mut api_call)
}

pub fn assert_settled_invariants(home: &Path, store: &str, expect: &SettledExpect<'_>) {
    assert_settled_invariants_with(home, store, expect, &mut api_call);
}

pub fn assert_settled_invariants_with(
    home: &Path,
    store: &str,
    expect: &SettledExpect<'_>,
    call: CallFn<'_>,
) {
    let mut get_args = vec![("store", t(store)), ("detail", SdkValue::Bool(true))];
    if expect.format_status.is_some() {
        get_args.push(("with", SdkValue::List(vec![t("format")])));
    }
    let before = call(home, "store.get", &get_args)
        .unwrap_or_else(|e| panic!("I1 store.get {store}: {e:?}"));
    assert_store_ready(&before, store);
    assert_record_matches_expect(&before, expect, false);

    // I1: ordinary reads leave pending recovery evidence untouched.
    let evidence = || {
        let record = read_record(&paths::store_record(home, store))
            .unwrap()
            .unwrap();
        ["op", "last_op", "leftovers", "incoming_on"].map(|key| record.get(key).cloned())
    };
    let pending = evidence();
    let listed = call(home, "project.list", &[("store", t(store))]);
    assert_ne!(
        listed.as_ref().err().map(|(c, _)| c.as_str()),
        Some("Unresolved"),
        "I1 project.list refused Unresolved: {listed:?}"
    );
    assert!(listed.is_ok(), "I1 project.list {store} failed: {listed:?}");

    if let Some(file_check) = expect.file {
        check_file(home, store, file_check, call);
    }

    assert_eq!(evidence(), pending, "ordinary read changed recovery state");
    if pending[0].is_some() {
        layerfs_store::admin::record::settle::settle_dead(home, store).unwrap();
    }
    let got = call(home, "store.get", &get_args)
        .unwrap_or_else(|e| panic!("I1/I3 store.get {store}: {e:?}"));
    assert_store_ready(&got, store);
    assert!(
        matches!(got.get("op"), None | Some(SdkValue::Null)),
        "I1/I3 store.get op not cleared: {got:?}"
    );
    assert_record_matches_expect(&got, expect, true);

    let record = read_record(&paths::store_record(home, store))
        .unwrap_or_else(|e| panic!("read store record {store}: {e:?}"))
        .unwrap_or_else(|| panic!("missing store record {store}"));
    assert_eq!(record.get("op"), None, "record still holds op: {record:?}");
    if let Some(machine) = expect.machine {
        assert_eq!(
            record.get_text("machine"),
            Some(machine),
            "I2 record machine mismatch (committed={}): {record:?}",
            expect.committed
        );
    }
    if let Some(retired) = expect.retired {
        assert_eq!(transfer_retired(&record), retired, "{record:?}");
    }

    assert_last_op(&got, &record, expect);

    if let Some((project, want_heads)) = expect.branch_heads {
        let mut sorted_want = want_heads.to_vec();
        sorted_want.sort();
        let have_heads = branch_heads_with(home, project, call);
        assert_eq!(
            have_heads, sorted_want,
            "I2 branch heads mismatch for {project} (committed={})",
            expect.committed
        );
    }

    if let Some(scope) = expect.leftovers {
        assert_leftovers(home, store, &got, &record, scope, call);
    }

    check_mount(home, store, expect.mount, call);
}

/// Check the raw move evidence independently of the status projection.
pub fn transfer_retired(record: &SdkValue) -> bool {
    let last = record.get("last_transfer").expect("transfer history");
    let id = last.get_text("by").expect("move identity");
    assert!(!id.is_empty());
    let from = last.get_text("from").expect("source machine");
    let retired = match record.get("leftovers") {
        Some(SdkValue::List(items)) => !items.iter().any(|item| {
            item.get_text("kind") == Some("store_copy")
                && item.get_text("on") == Some(from)
                && item.get_text("by") == Some(id)
        }),
        None => true,
        _ => panic!("invalid move evidence: {record:?}"),
    };
    assert_eq!(last.get("retired"), Some(&SdkValue::Bool(retired)));
    retired
}

fn assert_store_ready(got: &SdkValue, store: &str) {
    assert_eq!(
        got.get_text("state"),
        Some("ready"),
        "I1 store {store} not ready: {got:?}"
    );
    assert!(
        matches!(got.get("reason"), None | Some(SdkValue::Null)),
        "I1 store {store} has reason: {got:?}"
    );
    assert!(
        matches!(got.get("fix"), None | Some(SdkValue::Null)),
        "I1 store {store} has fix: {got:?}"
    );
}

fn assert_record_matches_expect(got: &SdkValue, expect: &SettledExpect<'_>, after_settle: bool) {
    if let Some(machine) = expect.machine {
        assert_eq!(
            got.get_text("machine"),
            Some(machine),
            "I2 store.get machine mismatch (committed={}, after_settle={after_settle}): {got:?}",
            expect.committed
        );
    }
    if let Some(retired) = expect.retired {
        let got_retired = got.get("last_transfer").and_then(|lt| lt.get("retired"));
        assert_eq!(
            got_retired,
            Some(&SdkValue::Bool(retired)),
            "I2 store.get last_transfer.retired mismatch: {got:?}"
        );
    }
    if let Some(status) = expect.format_status {
        assert_eq!(
            got.get("format").and_then(|f| f.get_text("status")),
            Some(status),
            "I2 format.status mismatch (committed={}): {got:?}",
            expect.committed
        );
    }
}

fn check_file(home: &Path, store: &str, check: FileCheck<'_>, call: CallFn<'_>) {
    match check {
        FileCheck::Read {
            project,
            branch,
            path,
            expected_text,
        } => {
            let res = call(
                home,
                "file.read",
                &[
                    ("project", t(project)),
                    ("branch", t(branch)),
                    ("path", t(path)),
                ],
            )
            .unwrap_or_else(|e| panic!("I1 file.read {project} {branch} {path}: {e:?}"));
            if let Some(want) = expected_text {
                assert_eq!(
                    res.get_text("text"),
                    Some(want),
                    "I1/I2 file.read text mismatch for {project} {branch} {path}: {res:?}"
                );
            }
        }
        FileCheck::NotApplicable(reason) => {
            eprintln!("NOT_RUN: file.read skipped for {store} ({reason})");
        }
    }
}

fn assert_last_op(got: &SdkValue, record: &SdkValue, expect: &SettledExpect<'_>) {
    match expect.phase {
        Some(want_phase) => {
            let got_last = got
                .get("last_op")
                .filter(|v| !matches!(v, SdkValue::Null))
                .unwrap_or_else(|| {
                    panic!(
                        "I3 expected store.get last_op for {}@{} (committed={}), got: {got:?}",
                        expect.call, want_phase, expect.committed
                    )
                });
            assert_eq!(got_last.get_text("name"), Some(expect.call), "{got_last:?}");
            assert_eq!(got_last.get_text("phase"), Some(want_phase), "{got_last:?}");
            assert_eq!(
                got_last.get_text("outcome"),
                Some("stopped"),
                "{got_last:?}"
            );
            assert!(
                !matches!(got_last.get("at"), None | Some(SdkValue::Null)),
                "I3 store.get last_op.at missing: {got_last:?}"
            );

            let rec_last = record.get("last_op").unwrap_or_else(|| {
                panic!(
                    "I3 expected record last_op for {}@{}, got: {record:?}",
                    expect.call, want_phase
                )
            });
            assert_eq!(rec_last.get_text("name"), Some(expect.call), "{rec_last:?}");
            assert_eq!(rec_last.get_text("phase"), Some(want_phase), "{rec_last:?}");
            assert_eq!(
                rec_last.get_text("outcome"),
                Some("stopped"),
                "{rec_last:?}"
            );
            assert!(
                rec_last.get_int("at").is_some(),
                "I3 record last_op.at missing: {rec_last:?}"
            );
        }
        None => {
            assert!(
                matches!(got.get("last_op"), None | Some(SdkValue::Null)),
                "I3 expected cleared store.get last_op, got: {got:?}"
            );
            assert_eq!(
                record.get("last_op"),
                None,
                "I3 expected cleared record last_op, got: {record:?}"
            );
        }
    }
}

fn assert_leftovers(
    home: &Path,
    store: &str,
    got: &SdkValue,
    record: &SdkValue,
    scope: LeftoverScope<'_>,
    call: CallFn<'_>,
) {
    assert!(
        matches!(got.get("leftovers"), Some(SdkValue::List(items)) if items.is_empty()),
        "I5 leftovers not empty in store.get: {got:?}"
    );
    assert!(
        matches!(
            got.get("leftover_bytes"),
            None | Some(SdkValue::Null) | Some(SdkValue::Int(0))
        ),
        "I5 leftover_bytes non-zero in store.get: {got:?}"
    );
    assert!(
        record.get("leftovers").is_none()
            || matches!(record.get("leftovers"), Some(SdkValue::List(items)) if items.is_empty()),
        "I5 record leftovers not empty: {record:?}"
    );

    assert_no_disk_leftovers(home, store);
    if let Some(other) = scope.other_root {
        assert_no_disk_leftovers(other, store);
    }

    if scope.doctor != DoctorCheck::None {
        let doctor = call(
            home,
            "store.doctor",
            &[("store", t(store)), ("detail", SdkValue::Bool(true))],
        )
        .unwrap_or_else(|e| panic!("I5 store.doctor {store}: {e:?}"));
        let status = doctor
            .get_text("status")
            .unwrap_or_else(|| panic!("I5 store.doctor missing status: {doctor:?}"));
        let blocked_without_machine = cfg!(not(feature = "machine"))
            && status == "not_checked"
            && doctor
                .get("blocked_by")
                .and_then(|b| b.get("machine"))
                .is_some()
            && doctor.get("blocked_by").and_then(|b| b.get_text("status")) == Some("error");
        if blocked_without_machine {
            not_run(&format!(
                "store.doctor for {store} (built without feature \"machine\")"
            ));
        } else {
            assert_eq!(
                status, "ok",
                "I5 unexpected store.doctor status {status}: {doctor:?}"
            );
            if scope.doctor == DoctorCheck::All {
                if let Some(rollup) = doctor.get("rollup").and_then(|r| r.get_text("status")) {
                    assert_eq!(
                        rollup, "ok",
                        "I5 unexpected store.doctor rollup {rollup}: {doctor:?}"
                    );
                }
                if let Some(SdkValue::List(projects)) = doctor.get("projects") {
                    for project in projects {
                        let p_status = project.get_text("status").unwrap_or("ok");
                        assert_eq!(
                            p_status, "ok",
                            "I5 unexpected project doctor status {p_status}: {project:?}"
                        );
                    }
                }
            }
        }
    }
}

fn assert_no_disk_leftovers(root: &Path, store: &str) {
    let dir = paths::store_dir(root, store);
    if let Some(stores_dir) = dir.parent() {
        if let Ok(entries) = std::fs::read_dir(stores_dir) {
            for entry in entries.flatten() {
                let s = entry.file_name();
                let s = s.to_string_lossy();
                assert!(
                    !s.starts_with(".restore-"),
                    "I5 restore staging entry remained: {}",
                    entry.path().display()
                );
            }
        }
    }
    if !dir.exists() {
        return;
    }
    let exact = [
        "store.sqlite.incoming",
        "store.sqlite.backup",
        "backup.staging",
        "store.sqlite.compact",
        "store.sqlite.compact-journal",
        "store.sqlite.compact-wal",
        "store.sqlite.compact-shm",
        "store.sqlite.compact-visited",
        "store.sqlite.compact-visited-journal",
        "store.sqlite.compact-op",
        "store.sqlite.compact-op.tmp",
    ];
    for name in exact {
        assert!(
            !dir.join(name).exists(),
            "I5 leftover artifact remained: {}",
            dir.join(name).display()
        );
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            assert!(
                !s.starts_with(".restore-")
                    && !s.ends_with(".uploading")
                    && !s.starts_with(".lfs-rebuild-"),
                "I5 staging entry remained: {}",
                entry.path().display()
            );
        }
    }
    let incoming = dir.join("incoming");
    if let Ok(entries) = std::fs::read_dir(&incoming) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            assert!(
                !s.starts_with("init-"),
                "I5 init staging entry remained: {}",
                entry.path().display()
            );
        }
    }
}

fn check_mount(home: &Path, store: &str, check: MountCheck<'_>, call: CallFn<'_>) {
    let (project, source_branch, fork_temp, verify_path, verify_text) = match check {
        MountCheck::NotApplicable(reason) => {
            eprintln!("NOT_RUN: workspace mount skipped for {store} ({reason})");
            return;
        }
        MountCheck::Host {
            project,
            from_branch,
            verify_path,
            verify_text,
        } => (project, from_branch, true, verify_path, verify_text),
        MountCheck::HostExisting {
            project,
            branch,
            verify_path,
            verify_text,
        } => (project, branch, false, verify_path, verify_text),
    };
    #[cfg(unix)]
    if layerfs_home::lock::flock::euid() == 0 {
        not_run(&format!(
            "workspace mount --host skipped for {store} (refused as root; uid 0)"
        ));
        return;
    }
    let Ok(_build) = std::env::var("LAYERFS_BUILD") else {
        not_run(&format!(
            "workspace mount skipped for {store} (LAYERFS_BUILD unset; it needs a daemon)"
        ));
        return;
    };
    if std::env::var_os("LAYERFS_TEST_HOST_IDLE_MS").is_none() {
        std::env::set_var("LAYERFS_TEST_HOST_IDLE_MS", "50");
    }

    let seq = NEXT_MOUNT.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ws_name = format!("inv-ws-{pid}-{seq}");
    let mount_branch = if fork_temp {
        let tmp = format!("inv-br-{pid}-{seq}");
        call(
            home,
            "branch.fork",
            &[
                ("project", t(project)),
                ("name", t(&tmp)),
                ("from", t(source_branch)),
            ],
        )
        .unwrap_or_else(|e| panic!("I1 branch.fork {project}/{tmp}: {e:?}"));
        tmp
    } else {
        source_branch.to_owned()
    };

    type Call<'b> =
        dyn FnMut(&Path, &str, &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> + 'b;
    struct Cleanup<'a, 'b> {
        home: &'a Path,
        store: &'a str,
        project: &'a str,
        branch: Option<String>,
        ws: Option<String>,
        call: &'b mut Call<'b>,
    }
    impl Drop for Cleanup<'_, '_> {
        fn drop(&mut self) {
            if let Some(ws) = self.ws.take() {
                let _ = (self.call)(self.home, "workspace.unmount", &[("workspace", t(&ws))]);
                wait_host_daemon_exit(self.home, self.store);
            }
            if let Some(branch) = self.branch.take() {
                let _ = (self.call)(
                    self.home,
                    "branch.remove",
                    &[("project", t(self.project)), ("branch", t(&branch))],
                );
            }
        }
    }

    let mounted = call(
        home,
        "workspace.mount",
        &[
            ("project", t(project)),
            ("branch", t(&mount_branch)),
            ("host", SdkValue::Bool(true)),
            ("name", t(&ws_name)),
        ],
    );
    let mut guard = Cleanup {
        home,
        store,
        project,
        branch: fork_temp.then(|| mount_branch.clone()),
        ws: None,
        call,
    };
    let mounted =
        mounted.unwrap_or_else(|e| panic!("I1 workspace.mount {project}/{mount_branch}: {e:?}"));
    let ws_handle = mounted
        .get_text("workspace")
        .map(str::to_owned)
        .unwrap_or_else(|| format!("host:{ws_name}"));
    guard.ws = Some(ws_handle.clone());
    let mount_path = mounted
        .get_text("path")
        .unwrap_or_else(|| panic!("I1 workspace.mount missing path: {mounted:?}"));
    assert!(
        Path::new(mount_path).is_dir(),
        "I1 mounted path is not a directory: {mount_path}"
    );
    if let Some(rel) = verify_path {
        let full = Path::new(mount_path).join(rel.trim_start_matches('/'));
        let content = std::fs::read_to_string(&full)
            .unwrap_or_else(|e| panic!("I1 read mounted {}: {e}", full.display()));
        if let Some(want) = verify_text {
            assert_eq!(content, want, "I1 mounted file content mismatch");
        }
    }
    guard.ws = None;
    (guard.call)(home, "workspace.unmount", &[("workspace", t(&ws_handle))])
        .unwrap_or_else(|e| panic!("I1 workspace.unmount {ws_handle}: {e:?}"));
    wait_host_daemon_exit(home, store);
    if let Some(tmp) = guard.branch.take() {
        (guard.call)(
            home,
            "branch.remove",
            &[("project", t(project)), ("branch", t(&tmp))],
        )
        .unwrap_or_else(|e| panic!("I1 branch.remove {project}/{tmp}: {e:?}"));
    }
}

fn wait_host_daemon_exit(home: &Path, store: &str) {
    let record = paths::sandbox_dir(home, "host")
        .join("daemon")
        .join(store)
        .join("record.json");
    let Some(pid) = read_record(&record)
        .ok()
        .flatten()
        .and_then(|v| v.get_int("pid"))
        .and_then(|p| u32::try_from(p).ok())
    else {
        return;
    };
    let Ok(process) = layerfs_os::process::LocalProcess::observe(pid) else {
        return;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while process.alive() && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
}
