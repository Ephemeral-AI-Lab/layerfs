//! #1426: high-concurrency `remove_dir_all` of a hardlink-heavy
//! `node_modules/.pnpm` on a real kernel mount. One failed kernel request
//! used to stop its mount for good, every later one refused `EIO`, while the
//! daemon's activity still read `Idle`. No schedule has made such a request
//! on this tree; the guard is that the removal completes, nothing is
//! retained and the mount serves on.
#![cfg(target_os = "linux")]
use crate::installed;
use crate::mounted::{until, Harness};
use crate::rig::{root, stamp_tree};
use layerfs_daemon::bootstrap::open_store;
use layerfs_fuse::mount::Mounting;
use layerfs_protocol::daemon::{Reply, Request, WorkspaceToken};
use layerfs_storage::ReservationBlocks;
use nix::unistd::{Gid, Uid};
use std::{
    fmt::Debug,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};

/// The first 303 package directories under `.pnpm` share one inode
/// as their `LICENSE`, as pnpm links one stored file into many packages;
/// `shared0` to `shared2` are linked in groups across packages.
const POPULAR: usize = 303;
const GROUPS: usize = 700;
/// `remove_dir_all` at once, each on the next package directory.
const REMOVERS: usize = 32;

/// One pnpm-shaped `.pnpm`. Every hard link is inside `.pnpm`, so the
/// removal takes last links of shared inodes while sibling names go.
fn pnpm_tree(source: &Path, count: usize) {
    let pnpm = source.join("node_modules/.pnpm");
    let mut popular = None;
    let mut groups: Vec<Option<PathBuf>> = vec![None; GROUPS];
    for package in 0..count {
        let version = package / 400;
        let (scope, name) = (package / 8 % 50, package % 8);
        let scoped = package % 4 != 0;
        let (folder, inner) = if scoped {
            (
                format!("@s{scope}+n{name}@1.{version}.0"),
                format!("@s{scope}/n{name}"),
            )
        } else {
            (format!("n{package}@1.{version}.0"), format!("n{package}"))
        };
        let home = pnpm.join(format!("{folder}/node_modules"));
        let directory = home.join(&inner);
        fs::create_dir_all(directory.join("lib")).unwrap();
        fs::create_dir_all(directory.join("docs")).unwrap();
        fs::write(
            directory.join("package.json"),
            format!("{{\"name\":\"n{name}\"}}\n"),
        )
        .unwrap();
        fs::write(
            directory.join("index.js"),
            format!("module.exports = {package};\n"),
        )
        .unwrap();
        for extra in ["README.md", "CHANGELOG.md", ".npmignore", "bin.js"] {
            fs::write(directory.join(extra), format!("{extra} {package}\n")).unwrap();
        }
        for index in 0..3 {
            fs::write(
                directory.join(format!("lib/{index}.js")),
                format!("export const {index} = {package};\n"),
            )
            .unwrap();
        }
        let license = directory.join("LICENSE");
        if package < POPULAR {
            match &popular {
                None => {
                    fs::write(&license, b"MIT\n").unwrap();
                    popular = Some(license.clone());
                }
                Some(first) => fs::hard_link(first, &license).unwrap(),
            }
        } else {
            fs::write(&license, format!("License of {package}\n")).unwrap();
        }
        for index in 0..3 {
            let group = (package * 3 + index) % GROUPS;
            let path = directory.join(format!("shared{index}"));
            match &groups[group] {
                None => {
                    fs::write(&path, format!("group {group}\n")).unwrap();
                    groups[group] = Some(path);
                }
                Some(first) => fs::hard_link(first, &path).unwrap(),
            }
        }
        let other = if scoped {
            PathBuf::from(format!(
                "../../n{}@1.0.0/node_modules/n{}",
                (name + 1) % 8,
                (name + 1) % 8
            ))
        } else {
            PathBuf::from(format!(
                "../@s{scope}+n{name}@1.0.0/node_modules/@s{scope}/n{name}"
            ))
        };
        std::os::unix::fs::symlink(other, home.join("dep")).unwrap();
        if package % 5 == 0 {
            std::os::unix::fs::symlink("gone/nowhere", directory.join("missing-link")).unwrap();
        }
    }
    stamp_tree(source);
}

/// Why `token`'s mount stopped, as its row for the doctor says.
fn stopped_by(harness: &Harness, token: WorkspaceToken) -> Option<String> {
    let call = Request::Sdk(layerfs_protocol::sdk::SdkCall {
        method: "sandbox.doctor_workspaces".into(),
        args: layerfs_protocol::sdk::SdkValue::map([]),
    });
    let Reply::Sdk(page) = harness.service.execute_control(&call).unwrap().reply else {
        panic!("the doctor's page")
    };
    let id = layerfs_store_service::lookup::hex(&token.workspace.to_bytes());
    let Some(layerfs_protocol::sdk::SdkValue::List(rows)) = page.get("workspaces") else {
        panic!("{page:?}")
    };
    rows.iter()
        .find(|row| row.get_text("workspace") == Some(&id))
        .expect("the Workspace's row")
        .get_text("broken")
        .map(str::to_owned)
}

/// A bounded description of an original value for an evidence line.
fn brief(value: &impl Debug, max: usize) -> String {
    let mut text = format!("{value:?}");
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

#[test]
fn concurrent_remove_dir_all_of_a_hardlink_tree_keeps_the_mount_serving() {
    // At 750 packages each of the 700 groups still has at least three names,
    // and all 303 popular links race the same 32 removers.
    let all = std::env::var("LAYERFS_TEST_TURN").as_deref() == Ok("all");
    remove_packages(if all { 1_750 } else { 750 });
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn concurrent_remove_dir_all_of_3500_packages() {
    remove_packages(3_500);
}

fn remove_packages(count: usize) {
    // Reclaim by a test beside this one slows the import past its deadline.
    let _kept = crate::reclaim::kept();
    let fixture = installed::Fixture::built("remove-dir-all", |source| {
        pnpm_tree(source, count);
        crate::model::Model::host(source).1
    });
    let store = open_store(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        4,
        2 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let command = (Uid::effective().as_raw(), Gid::effective().as_raw());
    let mounting = if Uid::effective().is_root() {
        Mounting::Direct
    } else {
        Mounting::User
    };
    let harness = Harness::with_mounting(
        store.clone(),
        &fixture.directory,
        fixture.branch,
        command,
        mounting,
    );
    let ready = harness.mount(2);
    let token = ready.token;
    let pnpm = root(&ready).join("node_modules/.pnpm");
    let license = fs::symlink_metadata(pnpm.join("n0@1.0.0/node_modules/n0/LICENSE")).unwrap();
    assert_eq!(
        license.nlink(),
        POPULAR as u64,
        "one inode under many names"
    );
    let mut packages: Vec<PathBuf> = (fs::read_dir(&pnpm).unwrap())
        .map(|entry| entry.unwrap().path())
        .collect();
    packages.sort();
    assert_eq!(packages.len(), count);

    let queue = Arc::new(Mutex::new(packages));
    let failures = Arc::new(Mutex::new(Vec::<(PathBuf, io::Error)>::new()));
    let started = Instant::now();
    thread::scope(|scope| {
        for _ in 0..REMOVERS {
            let (queue, failures) = (queue.clone(), failures.clone());
            scope.spawn(move || {
                loop {
                    // A while-let scrutinee would hold the guard through the
                    // removal, serializing all 32 callers on the queue.
                    let next = queue.lock().unwrap().pop();
                    let Some(path) = next else { break };
                    if let Err(error) = fs::remove_dir_all(&path) {
                        failures.lock().unwrap().push((path, error));
                    }
                }
            });
        }
    });
    let removed = started.elapsed();
    let failures = std::mem::take(&mut *failures.lock().unwrap());
    until("connection quiescent", || {
        harness
            .status(ready.token)
            .kernel
            .unwrap()
            .work
            .unwrap()
            .active
            == 0
    });
    let work = harness.status(token).kernel.unwrap().work.unwrap();
    let stopped = stopped_by(&harness, token);
    println!(
        "#1426 mounting={mounting:?} packages={count} removers={REMOVERS} removed_in={removed:?} failures={} work={work:?} stopped={stopped:?} custody={:?}",
        failures.len(),
        harness.engine_resources(token).open
    );
    if !failures.is_empty() || work.retained != 0 || stopped.is_some() {
        if let Err(failure) = harness.try_unmount(token) {
            println!("#1426 unmount: {}", brief(&failure, 700));
        }
        harness.stop_retained();
        drop(store);
        fixture.cleanup();
        panic!("#1426: a request stopped the mount: {failures:?}");
    }
    assert_eq!((work.retained, work.terminal), (0, 0), "{work:?}");
    assert!(work.completed > 0, "the mount served requests: {work:?}");
    // The mount serves on: `.pnpm` is empty, and its parent still lists it.
    assert_eq!(fs::read_dir(&pnpm).unwrap().count(), 0);
    assert_eq!(
        fs::read_dir(root(&ready).join("node_modules"))
            .unwrap()
            .count(),
        1
    );
    until("connection quiescent after check", || {
        harness
            .status(ready.token)
            .kernel
            .unwrap()
            .work
            .unwrap()
            .active
            == 0
    });
    harness.unmount(&ready);
    harness.stop();
    drop(store);
    fixture.cleanup();
}
