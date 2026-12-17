//! Sandboxes on the docker machine and Sandboxes of PostgreSQL Stores (#533
//! step 12 deferral closed by the owner, 2026-11-02). Without settings the
//! refusals run: a PostgreSQL Store's Sandbox on a VM comes
//! later (O3), and a sqlite Store's Sandbox runs on its Store's machine.
//! With settings the live paths run, each through the call table:
//!
//! - a PostgreSQL Store's Sandboxes on `native` and on `docker`, each
//!   committing into the Store: LAYERFS_TEST_PG_URL (a server URL without a
//!   password, to a database with no `layerfs` schema; one is left behind),
//!   LAYERFS_TEST_PG_PASSWORD, LAYERFS_TEST_DAEMON (a host daemon built with
//!   `postgresql`); the docker half also LAYERFS_TEST_IMAGE (a local image
//!   digest, the worker container's) and LAYERFS_BUILD (a build folder
//!   whose sealed Linux bundle's daemon has `postgresql`). `native` and the docker machine
//!   are each attached to the Store first, like any machine. The URL is never rewritten: on Docker Desktop a
//!   loopback URL is refused for the docker machine, and the Store is then
//!   connected again with a URL naming `host.docker.internal`, which its
//!   Sandboxes resolve with the worker's resolver files; their Workspace
//!   and Commit never show those files.
//! - a sqlite Store pushed to the docker machine and its Sandbox, through the
//!   docker worker: LAYERFS_TEST_IMAGE and LAYERFS_BUILD. The Sandbox runs
//!   in namespaces inside the privileged worker container and shows
//!   `backend: "namespaces"` with `platform: "docker"` (D-8). The test
//!   removes its worker container and data volume.
//!
//! - a sqlite Store's Sandbox on each VM machine (`lima`,
//!   `apple-container`, ...) named in LAYERFS_TEST_MACHINES (comma
//!   separated), each created and started beforehand in the home
//!   LAYERFS_TEST_MACHINE_HOME: a machine's boot is setup, never part of
//!   this test. The Store is made here, pushed there and its project
//!   initialised through the worker; the test closes its Sandbox and
//!   removes its Store, and leaves the machines running.
//!
//! A test whose settings are missing says NOT_RUN and passes.
#![cfg(feature = "machine")]
use layerfs_api::home::{self, paths};
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-sbm-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

/// PostgreSQL Store `pg` as a 2.0 home records it: its address, its user
/// and the machines attached to it, its password saved in the home (a
/// test login; nothing is dialled with it here).
fn pg_record(home: &Path, attached: &[&str]) {
    layerfs_store::backend::postgresql::login::save(home, "pg", "not-a-real-password").unwrap();
    let mut fields = vec![
        ("name", t("pg")),
        ("kind", t("postgresql")),
        ("url", t("postgres://127.0.0.1:1/db")),
        ("user", t("u")),
    ];
    if !attached.is_empty() {
        let names = attached.iter().map(|m| t(m)).collect();
        fields.push(("attached", SdkValue::List(names)));
    }
    home::write_record(
        &paths::store_record(home, "pg"),
        &SdkValue::Map(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()),
    )
    .unwrap();
}

/// Sandbox `name` on machine `machine` as records layout 4 keeps it: an
/// environment running no daemon (nothing runs).
fn environment_on(home: &Path, name: &str, machine: &str) {
    home::write_record(
        &paths::sandbox_record(home, name),
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("layout", SdkValue::Int(4)),
            ("name", t(name)),
            ("machine", t(machine)),
            ("created", SdkValue::Int(1)),
            ("id", t(name)),
            ("daemons", SdkValue::List(Vec::new())),
        ]),
    )
    .unwrap();
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// A folder with one file, for Init.
fn source(tag: &str) -> PathBuf {
    let folder = tempdir(tag);
    std::fs::write(folder.join("readme.txt"), "hello\n").unwrap();
    folder
}

/// Forks `branch` from main in `project` and mounts it in Sandbox `sandbox`;
/// checks that `workspace.list` (long form only) and `sandbox.get` answer
/// the mount's `id`, unmounts, mounts again under the same name and checks a
/// new `id`. Then runs one command that writes `file`, commits and unmounts,
/// and reads `file` back from the Store.
fn work(home: &Path, project: &str, sandbox: &str, branch: &str, file: &str) {
    ok(
        home,
        "branch.fork",
        &[
            ("project", t(project)),
            ("name", t(branch)),
            ("from", t("main")),
        ],
    );
    // Runs both where the home keeps the records and through a machine worker.
    let mount = || {
        let mounted = ok(
            home,
            "workspace.mount",
            &[
                ("project", t(project)),
                ("branch", t(branch)),
                ("sandbox", t(sandbox)),
                ("detail", SdkValue::Bool(true)),
            ],
        );
        let ws = mounted.get_text("workspace").unwrap();
        let id = mounted.get_text("id").unwrap();
        let scope = [("sandbox", t(sandbox))];
        let detail = [("sandbox", t(sandbox)), ("detail", SdkValue::Bool(true))];
        for (call, field, args, expected) in [
            ("workspace.list", "items", &scope[..], None),
            ("workspace.list", "items", &detail[..], Some(t(id))),
            ("sandbox.get", "workspaces", &detail[..], Some(t(id))),
        ] {
            let answer = ok(home, call, args);
            let Some(SdkValue::List(rows)) = answer.get(field) else {
                panic!("{call}: {answer:?}");
            };
            let row = rows
                .iter()
                .find(|r| r.get_text("workspace") == Some(ws))
                .unwrap_or_else(|| panic!("{call}: no row for {ws}: {answer:?}"));
            assert_eq!(row.get("id"), expected.as_ref(), "{call}: {row:?}");
        }
        (ws.to_owned(), id.to_owned())
    };
    let (ws, id) = mount();
    ok(home, "workspace.unmount", &[("workspace", t(&ws))]);
    let (again, next) = mount();
    assert_eq!(ws, again);
    assert_ne!(id, next);
    let ran = ok(
        home,
        "workspace.exec",
        &[
            ("workspace", t(&ws)),
            (
                "command",
                t(&format!("cat readme.txt && echo {file} > {file}")),
            ),
        ],
    );
    assert_eq!(ran.get_int("exit_code"), Some(0), "{ran:?}");
    let committed = ok(
        home,
        "workspace.commit",
        &[("workspace", t(&ws)), ("message", t(file))],
    );
    // a new Commit: its id, and no `unchanged`
    assert!(committed.get_text("commit").is_some(), "{committed:?}");
    assert!(committed.get("unchanged").is_none(), "{committed:?}");
    ok(home, "workspace.unmount", &[("workspace", t(&ws))]);
    let read = ok(
        home,
        "file.read",
        &[
            ("project", t(project)),
            ("branch", t(branch)),
            ("path", t(&format!("/{file}"))),
        ],
    );
    assert_eq!(read.get_text("text"), Some(format!("{file}\n").as_str()));
}

/// Every refusal a mount gives for a platform and Store kind is the
/// support table's reason (#535 §7.3, D10; records layout 4: the mount
/// that would start the Store's daemon in the Sandbox checks it): one
/// machine record per platform with a Sandbox on it, a sqlite Store on
/// each and one PostgreSQL Store, all records.
#[test]
fn every_platform_refusal_is_the_support_table_s() {
    use layerfs_machine::platform::{sandbox_allowed, HostOs, Platform, StoreKind};
    let home = tempdir("support");
    home::open(&home).unwrap();
    ok(&home, "machine.list", &[]);
    pg_record(&home, &[]);
    home::write_record(
        &paths::project_record(&home, "pg", "app"),
        &SdkValue::map([("name", t("app"))]),
    )
    .unwrap();
    for platform in Platform::ALL {
        let machine = match platform {
            Platform::Host | Platform::Docker => platform.name().to_owned(),
            _ => format!("m-{}", platform.name()),
        };
        if !platform.built_in() {
            home::write_record(
                &paths::machine_record(&home, &machine),
                &SdkValue::map([("name", t(&machine)), ("platform", t(platform.name()))]),
            )
            .unwrap();
        }
        let store = format!("s-{}", platform.name());
        home::write_record(
            &paths::store_record(&home, &store),
            &SdkValue::map([
                ("name", t(&store)),
                ("kind", t("sqlite")),
                ("machine", t(&machine)),
            ]),
        )
        .unwrap();
        home::write_record(
            &paths::project_record(&home, &store, "app"),
            &SdkValue::map([("name", t("app"))]),
        )
        .unwrap();
        for (kind, project) in [
            (StoreKind::Sqlite, format!("{store}/app")),
            (StoreKind::Postgresql, "pg/app".to_owned()),
        ] {
            // an allowed pair would start a real Sandbox; only refusals run
            let Err(reason) = sandbox_allowed(platform, HostOs::current(), kind) else {
                continue;
            };
            let sandbox = format!("t-{}", platform.name());
            environment_on(&home, &sandbox, &machine);
            let (code, message) = call(
                &home,
                "workspace.mount",
                &[
                    ("project", t(&project)),
                    ("branch", t("dev")),
                    ("sandbox", t(&sandbox)),
                ],
            )
            .unwrap_err();
            assert_eq!(code, "Unsupported", "{message}");
            assert!(
                message.ends_with(reason),
                "{platform:?} {kind:?}: {message}"
            );
        }
    }
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_postgresql_store_s_sandboxes_on_native_and_docker() {
    let (Some(url), Some(_), Some(daemon)) = (
        env("LAYERFS_TEST_PG_URL"),
        env("LAYERFS_TEST_PG_PASSWORD"),
        env("LAYERFS_TEST_DAEMON"),
    ) else {
        eprintln!(
            "NOT_RUN: LAYERFS_TEST_PG_URL / LAYERFS_TEST_PG_PASSWORD / LAYERFS_TEST_DAEMON unset"
        );
        return;
    };
    let home = tempdir("pg");
    let folder = source("pg-src");
    let id = home::open(&home).unwrap().id;
    // the host daemon: no record names one, LayerFS takes the one of the
    // build folder LAYERFS_BUILD names
    let build = std::env::temp_dir().join(format!("lfs-pg-build-{}", std::process::id()));
    let at = crate::daemon_in(&build);
    let _ = std::fs::remove_dir_all(&build);
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&daemon, &at).unwrap();
    std::env::set_var("LAYERFS_BUILD", &build);
    let (scheme, rest) = url.split_once("://").unwrap();
    let (user, address) = rest.split_once('@').unwrap();
    let password = std::env::var("LAYERFS_TEST_PG_PASSWORD").unwrap();
    let login = [("user", t(user)), ("password", t(&password))];
    let connect = |address: &str| {
        let mut args = vec![
            ("store", t("pg")),
            ("url", t(&format!("{scheme}://{address}"))),
        ];
        args.extend(login.iter().cloned());
        ok(&home, "store.connect", &args)
    };
    connect(address);
    // `native` is attached like any machine, checked from it
    ok(
        &home,
        "store.attach",
        &[
            ("store", t("pg")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    );
    ok(
        &home,
        "project.init",
        &[
            ("project", t("pg/app")),
            ("folder", t(&folder.display().to_string())),
        ],
    );
    ok(
        &home,
        "sandbox.create",
        &[
            ("name", t("n")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    );
    work(&home, "pg/app", "n", "on-native", "native.txt");
    // the mount that started the Store's daemon proved `native` reaches
    // the Store (records layout 4): its own row's reach
    let got = ok(
        &home,
        "store.get",
        &[("store", t("pg")), ("detail", SdkValue::Bool(true))],
    );
    let Some(SdkValue::List(rows)) = got.get("machines") else {
        panic!("{got:?}");
    };
    assert_eq!(rows.len(), 1, "{got:?}");
    assert_eq!(
        rows[0].get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE),
        "{got:?}"
    );
    assert_eq!(rows[0].get_text("reached"), Some("ok"), "{got:?}");
    ok(&home, "sandbox.remove", &[("sandbox", t("n"))]);
    if let (Some(image), Some(_)) = (env("LAYERFS_TEST_IMAGE"), env("LAYERFS_BUILD")) {
        ok(
            &home,
            "machine.update",
            &[("machine", t("docker")), ("image", t(&image))],
        );
        let outcome = std::panic::catch_unwind(|| {
            // only `machine.start` starts a machine (D11)
            ok(&home, "machine.start", &[("machine", t("docker"))]);
            // records layout 4: the Sandbox names no Store; the mount
            // that would start the Store's daemon in it is what an
            // unattached machine refuses, with the attach as its fix
            ok(
                &home,
                "sandbox.create",
                &[("name", t("d")), ("machine", t("docker"))],
            );
            let mount = [
                ("project", t("pg/app")),
                ("branch", t("unforked")),
                ("sandbox", t("d")),
            ];
            let (code, message) = call(&home, "workspace.mount", &mount).unwrap_err();
            assert_eq!(code, "InvalidInput", "{message}");
            assert!(message.contains("not attached"), "{message}");
            let attach = || {
                call(
                    &home,
                    "store.attach",
                    &[("store", t("pg")), ("machine", t("docker"))],
                )
            };
            // Docker Desktop's worker does not share this host's loopback:
            // a loopback URL is refused, naming the host's name there, and
            // the Store is connected again with that name (nothing is
            // rewritten; this computer dials it too)
            let loopback = ["127.0.0.1", "localhost", "[::1]"]
                .iter()
                .find(|host| address.starts_with(*host));
            if let (Some(host), false) = (loopback, cfg!(target_os = "linux")) {
                let (code, message) = attach().unwrap_err();
                assert_eq!(code, "Unsupported", "{message}");
                assert!(message.contains("host.docker.internal"), "{message}");
                assert!(
                    message.contains("`layerfs store connect pg <url>`"),
                    "{message}"
                );
                connect(&address.replacen(host, "host.docker.internal", 1));
            }
            let attached = attach().unwrap();
            assert_eq!(attached.get_text("outcome"), Some("attached"));
            // the mount's reach check dials from the worker container
            resolves_as_the_worker(&home, "pg/app", "d");
            work(&home, "pg/app", "d", "on-docker", "docker.txt");
            ok(&home, "sandbox.remove", &[("sandbox", t("d"))]);
        });
        remove_worker(&id);
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    } else {
        eprintln!("NOT_RUN (docker half): LAYERFS_TEST_IMAGE / LAYERFS_BUILD unset");
    }
    // the password is in the home's secret folder only
    let password = std::env::var("LAYERFS_TEST_PG_PASSWORD").unwrap();
    for entry in walk(&home)
        .into_iter()
        .filter(|e| !e.starts_with(home.join("secret")))
    {
        let bytes = std::fs::read(&entry).unwrap_or_default();
        assert!(
            !bytes
                .windows(password.len())
                .any(|w| w == password.as_bytes()),
            "{}",
            entry.display()
        );
    }
    std::fs::remove_dir_all(&home).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A Sandbox resolves names as its machine's worker does: the worker's
/// `/etc/resolv.conf` and `/etc/hosts` are bound over its root's, so
/// `host.docker.internal` resolves in it on Docker Desktop. Reading them
/// changes nothing a Workspace shows: no change, an UpToDate Commit, and
/// neither file in the Workspace's tree.
fn resolves_as_the_worker(home: &Path, project: &str, sandbox: &str) {
    ok(
        home,
        "branch.fork",
        &[
            ("project", t(project)),
            ("name", t("resolver")),
            ("from", t("main")),
        ],
    );
    let mounted = ok(
        home,
        "workspace.mount",
        &[
            ("project", t(project)),
            ("branch", t("resolver")),
            ("sandbox", t(sandbox)),
        ],
    );
    let ws = mounted.get_text("workspace").unwrap().to_owned();
    let name = if cfg!(target_os = "linux") {
        "localhost"
    } else {
        "host.docker.internal"
    };
    let ran = ok(
        home,
        "workspace.exec",
        &[
            ("workspace", t(&ws)),
            (
                "command",
                t(&format!(
                    "test -s /etc/resolv.conf && test -s /etc/hosts && getent hosts {name} && ls -a"
                )),
            ),
        ],
    );
    assert_eq!(ran.get_int("exit_code"), Some(0), "{ran:?}");
    let listed = ran.get_text("stdout").unwrap_or_default().to_owned();
    for line in listed.lines() {
        assert!(!matches!(line, "etc" | "resolv.conf" | "hosts"), "{listed}");
    }
    let status = ok(home, "workspace.status", &[("workspace", t(&ws))]);
    assert_eq!(
        status.get("changes"),
        Some(&SdkValue::List(Vec::new())),
        "{status:?}"
    );
    let committed = ok(home, "workspace.commit", &[("workspace", t(&ws))]);
    assert!(committed.get("unchanged").is_some(), "{committed:?}");
    ok(home, "workspace.unmount", &[("workspace", t(&ws))]);
}

/// Removes the docker worker container and data volume of the home `id`,
/// whatever its test did.
fn remove_worker(id: &str) {
    let worker = format!("layerfs-{}-docker", &id[..8]);
    let volume = format!("{worker}-data");
    for args in [
        ["rm", "-f", worker.as_str()],
        ["volume", "rm", volume.as_str()],
    ] {
        let _ = std::process::Command::new("docker").args(args).output();
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => files.extend(walk(&path)),
            Ok(kind) if kind.is_file() => files.push(path),
            _ => {}
        }
    }
    files
}

#[test]
fn a_sqlite_store_s_sandbox_on_the_docker_machine() {
    let (Some(image), Some(_)) = (env("LAYERFS_TEST_IMAGE"), env("LAYERFS_BUILD")) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_IMAGE / LAYERFS_BUILD unset");
        return;
    };
    let home = tempdir("docker");
    let folder = source("docker-src");
    let id = home::open(&home).unwrap().id;
    ok(
        &home,
        "machine.update",
        &[("machine", t("docker")), ("image", t(&image))],
    );
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&folder.display().to_string())),
        ],
    );
    let outcome = std::panic::catch_unwind(|| {
        // only `machine.start` starts a machine (D11)
        ok(&home, "machine.start", &[("machine", t("docker"))]);
        let moved = ok(
            &home,
            "store.move",
            &[("store", t("shop")), ("machine", t("docker"))],
        );
        assert_eq!(moved.get_text("to"), Some("docker"), "{moved:?}");
        let created = ok(
            &home,
            "sandbox.create",
            &[("name", t("t")), ("machine", t("docker"))],
        );
        // namespaces in the docker machine's worker container, which keeps
        // showing the docker platform (D-8)
        assert_eq!(
            created.get_text("runtime"),
            Some("namespaces"),
            "{created:?}"
        );
        assert_eq!(
            created.get_text("backend"),
            Some("namespaces"),
            "{created:?}"
        );
        assert_eq!(created.get_text("platform"), Some("docker"), "{created:?}");
        work(&home, "shop/app", "t", "on-docker", "docker.txt");
        ok(&home, "sandbox.remove", &[("sandbox", t("t"))]);
    });
    remove_worker(&id);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&folder);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn a_sqlite_store_s_sandbox_on_each_running_vm_machine() {
    let (Some(home), Some(machines)) = (
        env("LAYERFS_TEST_MACHINE_HOME"),
        env("LAYERFS_TEST_MACHINES"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_MACHINE_HOME / LAYERFS_TEST_MACHINES unset");
        return;
    };
    let home = PathBuf::from(home);
    for machine in machines.split(',') {
        let live = SdkValue::List(vec![t("live")]);
        let status = ok(
            &home,
            "machine.get",
            &[("machine", t(machine)), ("with", live)],
        );
        assert_eq!(
            status.get_text("state"),
            Some("running"),
            "start {machine} before this test: {status:?}"
        );
        let store = format!("vm{machine}{}", std::process::id());
        let project = format!("{store}/app");
        let folder = source(&format!("vm-{machine}"));
        ok(&home, "store.create", &[("name", t(&store))]);
        let moved = ok(
            &home,
            "store.move",
            &[("store", t(&store)), ("machine", t(machine))],
        );
        assert_eq!(moved.get_text("to"), Some(machine), "{moved:?}");
        // Init through the machine's worker, where the Store now is
        let made = ok(
            &home,
            "project.init",
            &[
                ("project", t(&project)),
                ("folder", t(&folder.display().to_string())),
                ("detail", SdkValue::Bool(true)),
            ],
        );
        assert_eq!(made.get_text("machine"), Some(machine), "{made:?}");
        let created = ok(
            &home,
            "sandbox.create",
            &[("name", t(&store)), ("machine", t(machine))],
        );
        assert_eq!(
            created.get_text("backend"),
            Some("namespaces"),
            "{created:?}"
        );
        assert_eq!(created.get_text("machine"), Some(machine), "{created:?}");
        work(&home, &project, &store, "on-vm", "vm.txt");
        ok(&home, "sandbox.remove", &[("sandbox", t(&store))]);
        ok(&home, "store.remove", &[("store", t(&store))]);
        std::fs::remove_dir_all(&folder).unwrap();
        eprintln!("RAN on {machine}: {created:?}");
    }
}
