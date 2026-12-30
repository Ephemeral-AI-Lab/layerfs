//! End-to-end native client over a project created by the public CLI.
use super::super::local::{new_root, provision};
use super::{directory, Daemon, Offered};
use layerfs_api::WindowsNfsSession;
use std::{net::Ipv4Addr, path::Path, time::Duration};

fn reject(root: &Path, state: &Path) {
    let refusal = WindowsNfsSession::start(root, "store/windows", state)
        .err()
        .expect("invalid path");
    assert_eq!(refusal.code, "InvalidInput");
}

#[test]
#[ignore = "fresh private NTFS root, ordinary Client for NFS, two discovery slots"]
fn public_store_restart() {
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let temp = new_root();
    let (root, original) = provision(&temp);
    let runtime = directory();
    let retained = runtime.join("existing.guard");
    std::fs::write(&retained, b"already there").unwrap();
    reject(&root, &runtime.join("existing"));
    assert_eq!(std::fs::read(retained).unwrap(), b"already there");
    assert!(!runtime.join("existing").exists());
    for bad in [
        r"child\..\first",
        "NUL",
        "unused-mounts",
        "first:alt",
        "first.",
        "first ",
    ] {
        reject(&root, &runtime.join(bad));
    }
    reject(&root, &root.join("home").join("bad"));
    assert!(!root.join("home").join("bad").exists());
    let home = layerfs_home::disk::root::home(Some(&root)).unwrap();
    let records = [
        layerfs_home::disk::paths::store_record(&home, "store"),
        layerfs_home::disk::paths::project_record(&home, "store", "windows"),
    ];
    let bytes_before = records.each_ref().map(|path| std::fs::read(path).unwrap());
    let writable = |path: &Path| std::fs::OpenOptions::new().write(true).open(path);
    let mut first = Daemon::local(&root, runtime.join("first"), 188);
    for record in &records {
        assert_eq!(writable(record).unwrap_err().raw_os_error(), Some(32));
    }
    for bad in [
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::new(192, 0, 2, 1),
        Ipv4Addr::new(127, 0, 1, 255),
    ] {
        assert_eq!(
            first.process.controller(bad).unwrap_err().code,
            "InvalidInput"
        );
    }
    let instance = first.config.get_text("instance").unwrap().to_owned();
    // The idle watcher must not close between controller calls.
    std::thread::sleep(Duration::from_millis(1250));
    let writer = Offered::with_controller(&first, 188, true, first.config.clone());
    assert_eq!(writer.head, original);
    let bytes: Vec<u8> = (0..70169).map(|i| ((i * 31 + 73) % 251) as u8).collect();
    writer.write("receipt.txt", &bytes);
    writer.verify(&bytes);
    let names = std::fs::read_dir(&writer.root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(names, vec![std::ffi::OsString::from("receipt.txt")]);
    writer.drain(&first, "receipt.txt");
    let head = writer.publish(&first);
    assert_ne!(head, original);
    writer.end(&first);
    first.process.finish().unwrap();
    assert_eq!(first.process.finish().unwrap_err().code, "InvalidInput");
    for (record, before) in records.iter().zip(&bytes_before) {
        drop(writable(record).unwrap());
        assert!(&std::fs::read(record).unwrap() == before);
    }
    println!(
        "CHECK SDK held both NTFS records until confirmed idle close and released them unchanged"
    );
    assert!(first.process.controller(super::address(188)).is_err());
    assert!(!writer.backing(&first).try_exists().unwrap());
    reject(&root, &first.state);
    println!("CHECK public project committed CLI bytes and closed the first service");
    let mut second = Daemon::local(&root, runtime.join("restart"), 189);
    assert_ne!(second.config.get_text("instance").unwrap(), instance);
    let reader = Offered::with_controller(&second, 189, false, second.config.clone());
    assert_eq!(reader.head, head);
    reader.verify(&bytes);
    readonly_policy(&reader, &bytes);
    reader.status(&second);
    reader.drain(&second, "receipt.txt");
    reader.end(&second);
    second.process.finish().unwrap();
    assert!(!reader.backing(&second).try_exists().unwrap());
    println!("CHECK public SDK started and confirmed two guarded service exits");
    println!("CHECK project authority rechecked, new daemon observed committed 70169 bytes");
}

/// Withhold an actual authenticated reply. Never send a second unmount,
/// infer a discard, or infer the answer from a later idle process exit.
#[test]
#[ignore = "private NTFS root, Windows NFS, two loopback slots"]
fn missing_terminal_reply() {
    use layerfs_protocol::daemon::{Call, Reply, Request};
    use layerfs_sandbox::{route::daemon::refusal::failure, WorkspaceApi};
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let (root, original) = provision(&new_root());
    let runtime = directory();
    let mut first = Daemon::local(&root, runtime.join("first"), 190);
    let mut writer = Offered::with_controller(&first, 190, true, first.config.clone());
    assert_eq!(writer.head, original);
    let registration = mounts(&root, &[&writer]);
    let file = "receipt.txt";
    writer.write(file, b"initial");
    let (mut channel, token) = writer.control();
    let error = WorkspaceApi::from_control(&mut channel)
        .revoke_for_unmount(token)
        .unwrap_err();
    assert_eq!(failure(error).code, "Busy");
    assert!(matches!(
        channel.call(Request::EndSession),
        Ok(Reply::SessionEnded)
    ));
    assert_eq!(mounts(&root, &[&writer]), registration);
    writer.check(file, Some(b"initial"));
    let data = b"survived forced refusal and missing terminal reply";
    {
        use std::io::Write;
        let mut handle = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(writer.root.join(file))
            .unwrap();
        handle.write_all(data).unwrap();
        handle.sync_all().unwrap();
    }
    writer.verify(data);
    let head = writer.online(&first, &[file], "one terminal attempt");
    println!("CHECK force refused Busy, same Windows export wrote and committed");
    assert_eq!(mounts(&root, &[&writer]), registration);
    writer.drain(&first, file);
    assert_eq!(mounts(&root, &[&writer]), registration);
    println!("CHECK same GC mount registration after Busy, live Commit and export close");
    let (channel, token) = writer.control();
    let mut connection = channel.into_connection();
    let record = Call {
        id: 2,
        request: Request::ReleaseUnattached(token),
    }
    .encode()
    .unwrap();
    connection.send.send(&record).unwrap();
    drop(connection);
    println!("CHECK terminal reply missing, outcome unknown, no replay");
    first.process.finish().unwrap();
    assert!(!writer.backing(&first).try_exists().unwrap());
    mounts(&root, &[]);
    println!("CHECK idle exit and file absence independently confirmed despite lost reply");
    let mut other = Daemon::local(&root, runtime.join("restart"), 191);
    let reader = Offered::with_controller(&other, 191, false, other.config.clone());
    assert_eq!(reader.head, head);
    reader.verify(data);
    reader.drain(&other, file);
    reader.end(&other);
    other.process.finish().unwrap();
    mounts(&root, &[]);
    println!("CHECK independent catalog reader observed release after both closes");
    println!("CHECK new process read published bytes after lost unmount answer");
}

// Exercise all changing procedures on an installed read-only Branch,
// with real handles issued by the server. The terminal unmount above
// is a second check that no change reached the Workspace.
fn readonly_policy(reader: &Offered, bytes: &[u8]) {
    use super::client::{self, Client, How, Set, ROFS};
    use super::ANON;
    let mut rpc = Client::connect((reader.host, reader.port).into(), ANON, ANON);
    for op in [2, 5] {
        assert_eq!(rpc.call(client::MOUNT, op, &[]), (0, vec![0; 4]));
    }
    assert!(matches!(rpc.try_mnt("/not-shared"), Err(client::NOENT)));
    let parent = rpc.mnt(&format!("/{}", reader.share));
    let name = b"receipt.txt";
    let file = rpc.lookup(&parent, name).unwrap().0;
    let initial = rpc.getattr(&file).unwrap();
    let original = rpc.getattr(&parent).unwrap();
    assert_eq!(initial.size, bytes.len() as u64);
    for (handle, attrs) in [(&parent, &original), (&file, &initial)] {
        assert_eq!(attrs.mode & 0o222, 0);
        assert_eq!(rpc.access(handle, 0x3f).unwrap() & 0x1c, 0);
    }
    println!("CHECK private read-only share omitted by MOUNT DUMP and EXPORT, no writable ACCESS");
    let attrs = Set {
        size: Some(0),
        ..Set::default()
    };
    assert!(matches!(rpc.setattr(&file, attrs, None), Err((ROFS, _))));
    assert!(matches!(rpc.write(&file, 0, b"blocked"), Err(ROFS)));
    assert!(matches!(
        rpc.create(&parent, b"file", How::Guarded(Set::default())),
        Err(ROFS)
    ));
    assert!(matches!(rpc.mkdir(&parent, b"sub", 0o755), Err(ROFS)));
    assert!(matches!(rpc.symlink(&parent, b"symbolic", name), Err(ROFS)));
    assert_eq!(rpc.mknod_fifo(&parent, b"fifo"), ROFS);
    assert!(matches!(rpc.remove(&parent, name), Err(ROFS)));
    assert!(matches!(rpc.rmdir(&parent, b"sub"), Err(ROFS)));
    assert!(matches!(
        rpc.rename(&parent, name, &parent, b"new"),
        Err(ROFS)
    ));
    assert!(matches!(rpc.link(&file, &parent, b"other"), Err(ROFS)));
    assert!(matches!(rpc.commit(&file), Err(ROFS)));
    for absent in [
        b"file".as_slice(),
        b"sub",
        b"symbolic",
        b"fifo",
        b"new",
        b"other",
    ] {
        assert!(matches!(rpc.lookup(&parent, absent), Err(client::NOENT)));
    }
    assert_eq!(rpc.getattr(&file).unwrap(), initial);
    assert_eq!(rpc.getattr(&parent).unwrap(), original);
    assert!(rpc.read_all(&file, 8192) == bytes);
    drop(rpc);
    println!("CHECK eleven NFSv3 changes refused ROFS, same names, attributes and bytes");
    let path = reader.root.join("receipt.txt");
    assert!(std::fs::metadata(&path).unwrap().permissions().readonly());
    let error = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap_err();
    assert!(
        matches!(error.raw_os_error(), Some(5 | 19)),
        "Windows write open {error}"
    );
    assert!(std::fs::read(path).unwrap() == bytes);
    println!("CHECK Windows Client for NFS refused write-open on read-only mount");
}

/// Observe the Branch's actual GC registrations through a separate,
/// read-only catalog session. No sweeping or reclamation is requested.
pub(crate) fn registrations(root: &Path) -> Vec<layerfs_history::GcIntent> {
    use layerfs_history::{GcIntentKind, GcScopeKind, HistoryCatalog, HistoryName, NamedSnapshot};
    use layerfs_home::{disk, names::ProjectRef};
    use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
    use layerfs_protocol::DaemonStore;
    use layerfs_store::backend::sqlite::installed;
    let home = disk::root::home(Some(root)).unwrap();
    let project = ProjectRef::parse("store/windows").unwrap();
    let DaemonStore::Sqlite {
        locator,
        install: Some(manifest),
    } = installed(&home, &project).unwrap()
    else {
        panic!("NTFS selection")
    };
    let handles = SqliteHandles::open_read_only(
        PersistenceConfig::sqlite(Path::new(&locator))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &manifest.binding,
        manifest.cursor_key,
    )
    .unwrap();
    let catalog = &handles.history;
    let NamedSnapshot::Found(snapshot) = catalog
        .branch_snapshot_named(
            &HistoryName::new("windows").unwrap(),
            &HistoryName::new("work").unwrap(),
        )
        .unwrap()
    else {
        panic!("task branch")
    };
    let scope = snapshot.branch.id.as_slice();
    let entries = catalog.gc_intents(GcScopeKind::Branch, scope).unwrap();
    for entry in &entries {
        assert_eq!(entry.kind, GcIntentKind::Mount);
        assert_eq!(entry.scope_id, scope);
        assert_eq!(entry.scope_kind, GcScopeKind::Branch);
    }
    entries
}

pub(super) fn mounts(root: &Path, views: &[&Offered]) -> Vec<[u8; 16]> {
    use layerfs_protocol::sdk::hex;
    let entries = registrations(root);
    assert_eq!(entries.len(), views.len());
    views
        .iter()
        .map(|view| {
            let entry = entries
                .iter()
                .find(|row| {
                    row.workspace.is_some_and(|key| {
                        view.receipt.get_text("workspace") == Some(hex(&key).as_str())
                    })
                })
                .expect("Workspace must own a GC registration");
            entry.op_id
        })
        .collect()
}

#[test]
#[ignore = "private NTFS root, Windows NFS, abnormal exit of the test's own service"]
fn public_service_loss() {
    use std::{
        fs,
        net::{TcpListener, UdpSocket},
        time::Instant,
    };
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let (root, initial) = provision(&new_root());
    let runtime = directory();
    use layerfs_home::{disk, names::ProjectRef};
    use layerfs_protocol::sdk::unhex;
    let (mut service, driver) = Daemon::local(&root, runtime.join("first"), 192).separate();
    let home = disk::root::home(Some(&root)).unwrap();
    let project = ProjectRef::parse("store/windows").unwrap();
    let (_, pins) =
        layerfs_store::backend::sqlite::installed_with_custody(&home, &project).unwrap();
    let identity: [u8; 32] = unhex(driver.config.get_text("instance").unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let mut live = Offered::with_controller(&driver, 192, true, driver.config.clone());
    assert_eq!(live.head, initial);
    let registration = mounts(&root, &[&live]);
    live.write("receipt.txt", b"published");
    let head = live.online(&driver, &["receipt.txt"], "saved");
    assert_ne!(head, initial);
    live.write("private.bin", b"lost");
    live.check("private.bin", Some(b"lost"));

    assert_eq!(
        service
            .release_lost_mount("work", &live.ws)
            .unwrap_err()
            .code,
        "Busy"
    );
    assert_eq!(mounts(&root, &[&live]), registration);
    let owner = service.process_id();
    let mut failed = super::fixture::Process(service.into_service_process());
    assert_eq!(failed.0.id(), owner);
    // Releasing the idle guard alone cannot terminate a live Workspace.
    std::thread::sleep(Duration::from_millis(1300));
    assert!(matches!(
        layerfs_nfs::LostUnc::after_exit(&mut failed.0, &live.root, live.port),
        Err(e) if e.kind() == std::io::ErrorKind::Other
    ));
    live.check("private.bin", Some(b"lost"));
    live.status(&driver);
    println!("CHECK SDK transfer retained original child and refused live recovery");
    failed.terminate();
    let since = Instant::now();
    let lost = layerfs_nfs::LostUnc::after_exit(&mut failed.0, &live.root, live.port).unwrap();
    {
        let _tcp = TcpListener::bind((live.host, 111)).unwrap();
        let _udp = UdpSocket::bind((live.host, 111)).unwrap();
    }
    driver.run(&live.receipt, &["status", &live.ws], Some("Unavailable"));
    let path = live.backing(&driver);
    let original = fs::read(&path).unwrap();
    assert!(!original.is_empty());
    assert_eq!(mounts(&root, &[&live]), registration);
    println!("CHECK SDK NOT_CLEANED lost overlay, original registration retained");

    let mut fresh = Daemon::local(&root, runtime.join("restart"), 193);
    let read = Offered::with_controller(&fresh, 193, false, fresh.config.clone());
    assert_eq!(read.head, head);
    read.check("receipt.txt", Some(b"published"));
    read.check("private.bin", None);
    assert_eq!(mounts(&root, &[&live, &read])[0], registration[0]);
    let both = mounts(&root, &[&live, &read]);
    let mut foreign = identity;
    foreign[1] ^= 1;
    for handle in [
        live.ws.strip_prefix("host:").unwrap().to_owned(),
        live.ws.replacen("host:", "other:", 1),
    ] {
        assert_eq!(
            pins.release_after_exit(&mut failed.0, &identity, "work", &handle)
                .unwrap_err()
                .code,
            "InvalidInput"
        );
        assert_eq!(mounts(&root, &[&live, &read]), both);
    }
    for (instance, ws) in [(&foreign, &live.ws), (&identity, &read.ws)] {
        assert_eq!(
            pins.release_after_exit(&mut failed.0, instance, "work", ws)
                .unwrap_err()
                .code,
            "Unresolved"
        );
        assert_eq!(mounts(&root, &[&live, &read]), both);
    }
    assert_eq!(
        fresh
            .process
            .release_lost_mount("work", &live.ws)
            .unwrap_err()
            .code,
        "Busy"
    );
    read.status(&fresh);
    println!("CHECK SDK refused foreign service identity and other live registration");
    println!("CHECK SDK new service saw only committed bytes before old drain");
    read.drain(&fresh, "receipt.txt");
    lost.wait().unwrap();
    let elapsed = since.elapsed();
    println!(
        "CHECK SDK old UMNT and UMNTALL with new drain in {} ms",
        elapsed.as_millis()
    );
    assert!(elapsed < Duration::from_secs(23));
    let _old_data = TcpListener::bind((live.host, live.port)).unwrap();
    read.end(&fresh);
    fresh.process.finish().unwrap();
    assert!(fs::read(&path).unwrap() == original);
    assert_eq!(mounts(&root, &[&live]), registration);
    println!("CHECK SDK new registration released, lost registration and overlay preserved");
    assert_eq!(
        fresh
            .process
            .release_lost_mount("work", &live.ws)
            .unwrap_err()
            .code,
        "InvalidInput"
    );
    pins.release_after_exit(&mut failed.0, &identity, "work", &live.ws)
        .unwrap();
    assert!(mounts(&root, &[]).is_empty());
    assert!(fs::read(&path).unwrap() == original);
    println!("CHECK SDK original abnormal child settled only its own registration without deleting files");
}

#[test]
#[ignore = "one unused discovery slot and a new private NTFS Store"]
fn lookup_by_attempt_and_id() {
    use super::super::local::cli;
    let temp = new_root();
    let (root, base) = provision(&temp);
    let other = temp.join("other-source");
    std::fs::create_dir(&other).unwrap();
    cli(
        &root,
        &["project", "init", "store/other", other.to_str().unwrap()],
        None,
    );
    let lookup = |args: &[&str], error| {
        let mut command = vec!["commit", "get", "store/windows"];
        command.extend_from_slice(args);
        cli(&root, &command, error)
    };
    let attempt = "00112233445566778899aabbccddeeff";
    lookup(&[], Some("InvalidInput"));
    lookup(&["--attempt", "invalid"], Some("InvalidInput"));
    lookup(&[&base, "--attempt", attempt], Some("InvalidInput"));
    lookup(&["--attempt", attempt], Some("NotFound"));
    let mut daemon = Daemon::local(&root, directory().join("writer"), 204);
    let mut view = Offered::with_controller(&daemon, 204, true, daemon.config.clone());
    assert_eq!(view.head, base);
    view.write("a.bin", b"original");
    let control = view.writers(&["a.bin"]);
    daemon.run(
        &control,
        &["commit", &view.ws, "--attempt", "not-hex"],
        Some("InvalidInput"),
    );
    let answer = daemon.run(
        &control,
        &[
            "commit",
            &view.ws,
            "--attempt",
            attempt,
            "--message",
            "one live publication",
        ],
        None,
    );
    assert_eq!(answer.get_text("attempt"), Some(attempt));
    let id = answer.get_text("commit").unwrap();
    assert_ne!(id, base);
    let result = lookup(&["--attempt", attempt, "--branch", "work"], None);
    assert_eq!(result.get_text("commit"), Some(id));
    assert_eq!(result.get_text("message"), Some("one live publication"));
    assert_eq!(result.get_text("branch"), Some("work"));
    assert!(result.get_text("created_at").is_some());
    assert!(answer.get_text("root").is_some());
    assert_eq!(result.get_text("root"), answer.get_text("root"));
    assert_eq!(lookup(&[id], None), result);
    assert_eq!(lookup(&[&id[..16]], None), result);
    lookup(
        &["--attempt", attempt, "--branch", "main"],
        Some("NotFound"),
    );
    cli(
        &root,
        &["commit", "get", "store/other", "--attempt", attempt],
        Some("NotFound"),
    );
    println!("CHECK live attempt matched id, prefix and root, wrong branch and project refused");
    view.head = id.into();
    view.write("b.bin", b"after");
    view.drain(&daemon, "b.bin");
    let detached = daemon.run(&view.receipt, &["commit", &view.ws], None);
    let second = detached.get_text("commit").unwrap();
    assert_ne!(second, id);
    let next = detached.get_text("attempt").unwrap();
    assert_ne!(next, attempt);
    assert!(layerfs_protocol::sdk::commit_attempt(next).is_some());
    let empty = daemon.run(&view.receipt, &["commit", &view.ws], None);
    assert!(empty.get_bool("unchanged"));
    assert_eq!(empty.get_text("commit"), Some(second));
    assert_ne!(empty.get_text("attempt"), Some(next));
    view.end(&daemon);
    daemon.process.finish().unwrap();
    let later = lookup(&["--attempt", next], None);
    assert_eq!(later.get_text("commit"), Some(second));
    assert_eq!(later.get_text("parent"), Some(id));
    assert_eq!(lookup(&["--attempt", attempt], None), result);
    lookup(
        &["--attempt", empty.get_text("attempt").unwrap()],
        Some("NotFound"),
    );
    println!(
        "CHECK generated attempt and its parent after service exit, unchanged made no publication"
    );
}
