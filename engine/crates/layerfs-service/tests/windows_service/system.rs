//! Opt-in Windows Client for NFS tests of layerfs-service. No drive mapping or credentials in argv.
//! Keep the capability out of panic output, status and log records.
use super::super::{client, fixture};
use super::{
    direct, fs, getport, publish, seed, test_daemon, Client, CommitOutcome, ControlCode, Path,
    PathBuf, PostgresSelection, Reply, Request, Running, WindowsNfsEndpoint, WindowsNfsStep,
    WorkspaceToken,
};
const ANON: u32 = u32::MAX - 1;
fn system_client(url: &str, schema: &str, dir: &Path) -> Running {
    let (process, connection) = fixture::launch_for(&test_daemon(), url, schema, dir, (ANON, ANON));
    Running::hello(process, connection)
}
fn offer_unc(
    app: &mut Running,
    token: WorkspaceToken,
    read_only: bool,
) -> (u64, PathBuf, WindowsNfsEndpoint) {
    let Reply::WindowsNfs(reply) = app.call(direct(token, WindowsNfsStep::Unc { read_only }))
    else {
        panic!("expected UNC endpoint")
    };
    assert_eq!(reply.token, token);
    let path = PathBuf::from(reply.unc_root().unwrap());
    let ep = reply.endpoint.unwrap();
    assert!(ep.unc && ep.letter.is_none() && ep.read_only == read_only);
    let host = WindowsNfsEndpoint::unc_host(token);
    for program in [client::MOUNT, client::NFS] {
        for tcp in [false, true] {
            assert_eq!(getport(host, program, tcp), ep.port);
        }
    }
    (reply.mount, path, ep)
}
fn release_unc(app: &mut Running, token: WorkspaceToken, mount: u64, witness: PathBuf) {
    let observe = || {
        let Reply::WindowsNfs(reply) = app.call(direct(token, WindowsNfsStep::ObserveUnc(mount)))
        else {
            panic!("missing UNC observation")
        };
        assert_eq!((reply.token, reply.mount), (token, mount));
        assert!(reply.endpoint.is_none());
        reply.unmount_replies.unwrap()
    };
    fixture::wait_for_late_umnt("service", &witness, observe);
    let closed = app.call(direct(token, WindowsNfsStep::ClosedUnc(mount)));
    assert!(
        matches!(closed,Reply::WindowsNfs(r)if r.endpoint.is_none()&&r.token==token&&r.mount==mount)
    );
    let host = WindowsNfsEndpoint::unc_host(token);
    let _tcp = std::net::TcpListener::bind((host, 111)).unwrap();
    let _udp = std::net::UdpSocket::bind((host, 111)).unwrap();
}

#[test]
#[ignore = "requires opt-in, ordinary Windows session with Client for NFS, default anonymous IDs, PostgreSQL and local port 111"]
fn system_unc_writes_and_reopens_the_committed_version() {
    use std::io::Write;
    use std::os::windows::fs::MetadataExt;
    assert!(std::env::var("LAYERFS_TEST_WINDOWS_UNC").is_ok_and(|v| v == "default-ids"));
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let schema = format!("nfs_system_{pid}");
    let branch = seed(&PostgresSelection::new(&url, &schema));
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-system"));
    fs::create_dir(&home).unwrap();
    let first = home.join("first");
    let mut app = system_client(&url, &schema, &first);
    let before = app.process.0.id();
    let base = app.bind(branch, 85);
    let (direct_id, mut client, parent) = app.export(base, false);
    let marker = client.touch(&parent, b"marker", 0o644).unwrap().handle;
    client.write_all(&marker, 0, b"original", 8);
    client.commit(&marker).unwrap();
    drop(client);
    app.finish(base, direct_id);
    let Reply::Committed(CommitOutcome::Committed {
        record: original,
        displaced: None,
    }) = app.call(publish(base))
    else {
        panic!("seed failed")
    };
    app.close(base, &first);
    let x = app.bind(branch, 86);
    let (mount, root, ep) = offer_unc(&mut app, x, false);
    let names = |root: &Path| {
        let mut result = fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        result.sort();
        result
    };
    println!("CHECK first Windows access");
    assert_eq!(names(&root), ["marker"]);
    assert_eq!(fs::read(root.join("marker")).unwrap(), b"original");
    println!("CHECK write");
    let bytes: Vec<u8> = (0..70165).map(|n| ((n * 31 + 7) % 251) as u8).collect();
    let mut out = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(root.join("marker"))
        .unwrap();
    out.write_all(&bytes).unwrap();
    out.sync_all().unwrap();
    drop(out);
    let stage = root.join("stage");
    fs::create_dir(&stage).unwrap();
    fs::create_dir(stage.join("empty")).unwrap();
    fs::remove_dir(stage.join("empty")).unwrap();
    fs::write(stage.join("remove"), b"remove").unwrap();
    fs::remove_file(stage.join("remove")).unwrap();
    assert!(names(&stage).is_empty());
    assert_eq!(names(&root), ["marker", "stage"]);
    assert!(fs::read(root.join("marker")).unwrap() == bytes);
    println!("CHECK independent server read");
    let mut observer = Client::connect(
        (WindowsNfsEndpoint::unc_host(x), ep.port).into(),
        ANON,
        ANON,
    );
    let parent = observer.mnt(&ep.path);
    let file = observer.lookup(&parent, b"marker").unwrap().0;
    assert!(observer.read_all(&file, 32768) == bytes);
    let dir = observer.lookup(&parent, b"stage").unwrap().0;
    assert_eq!(observer.lookup(&dir, b"remove").unwrap_err(), 2);
    assert_eq!(observer.lookup(&dir, b"empty").unwrap_err(), 2);
    assert!(matches!(app.call(publish(x)),Reply::Refused(r)if r.code==ControlCode::Busy));
    drop(observer);
    release_unc(&mut app, x, mount, root.join("marker"));
    let Reply::Committed(CommitOutcome::Committed {
        record,
        displaced: None,
    }) = app.call(publish(x))
    else {
        panic!("expected UNC Commit")
    };
    assert_ne!(record.id, original.id);
    println!("CHECK Windows bytes {} Commit {:?}", bytes.len(), record.id);
    app.close(x, &first);
    app.process.terminate();
    drop(app);

    let second = home.join("restart");
    let mut app = system_client(&url, &schema, &second);
    assert_ne!(app.process.0.id(), before);
    let y = app.bind(branch, 87);
    assert!(
        matches!(app.call(Request::Status(y)),Reply::Status(s)if s.binding.branch.head_commit==Some(record.id))
    );
    let (mount, again, new) = offer_unc(&mut app, y, true);
    assert!(again != root && new.path != ep.path);
    println!("CHECK restart read-only");
    assert_eq!(names(&again), ["marker", "stage"]);
    assert!(names(&again.join("stage")).is_empty());
    let file = again.join("marker");
    assert!(fs::read(&file).unwrap() == bytes);
    assert_ne!(fs::metadata(&file).unwrap().file_attributes() & 1, 0);
    // A File's Debug text can contain the private UNC path.
    let Err(error) = fs::OpenOptions::new().write(true).open(&file) else {
        panic!("write access to read-only view");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(fs::read(&file).unwrap() == bytes);
    release_unc(&mut app, y, mount, file);
    app.close(y, &second);
    println!(
        "CHECK verified Windows readback {} PIDs {} {}",
        bytes.len(),
        before,
        app.process.0.id()
    );
    app.process.terminate();
}

fn publish_file(dir: &Path, bytes: &[u8]) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dir.join("shared"))
        .unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert!(fs::read(dir.join("shared")).unwrap() == bytes);
}
fn verify_file(token: WorkspaceToken, ep: &WindowsNfsEndpoint, expected: &[u8]) {
    let mut peer = Client::connect(
        (WindowsNfsEndpoint::unc_host(token), ep.port).into(),
        ANON,
        ANON,
    );
    let parent = peer.mnt(&ep.path);
    let file = peer.lookup(&parent, b"shared").unwrap().0;
    assert!(peer.read_all(&file, 32768) == expected);
}

#[test]
#[ignore = "requires opt-in, ordinary Windows session with Client for NFS, default anonymous IDs, PostgreSQL and local port 111"]
fn system_unc_parallel_commit_and_loss_of_the_dirty_peer() {
    assert!(std::env::var("LAYERFS_TEST_WINDOWS_UNC").is_ok_and(|v| v == "default-ids"));
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let schema = format!("nfs_unc_pair_{pid}");
    let branch = seed(&PostgresSelection::new(&url, &schema));
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-parallel"));
    fs::create_dir(&home).unwrap();
    let first = home.join("first");
    let mut app = system_client(&url, &schema, &first);
    let before = app.process.0.id();
    let x = app.bind(branch, 90);
    let y = app.bind(branch, 91);
    let (mount, left, le) = offer_unc(&mut app, x, false);
    let (_, right, re) = offer_unc(&mut app, y, false);
    assert!(left != right && le.path != re.path);
    assert_ne!(
        WindowsNfsEndpoint::unc_host(x),
        WindowsNfsEndpoint::unc_host(y)
    );
    println!("CHECK concurrent Windows writers");
    let a = vec![0xa5; 70167];
    let b = vec![0x5a; 70168];
    let (written, wait) = std::sync::mpsc::sync_channel(1);
    let other = right.clone();
    let payload = b.clone();
    let worker = std::thread::spawn(move || {
        publish_file(&other, &payload);
        let _ = written.send(());
    });
    publish_file(&left, &a);
    wait.recv_timeout(std::time::Duration::from_secs(15))
        .unwrap();
    worker.join().unwrap();
    verify_file(x, &le, &a);
    verify_file(y, &re, &b);
    assert!(fs::read(left.join("shared")).unwrap() == a);
    assert!(fs::read(right.join("shared")).unwrap() == b);
    println!("CHECK isolated server bytes {} {}", a.len(), b.len());
    release_unc(&mut app, x, mount, left.join("shared"));
    let Reply::Committed(CommitOutcome::Committed {
        record,
        displaced: None,
    }) = app.call(publish(x))
    else {
        panic!("missing concurrent Commit")
    };
    app.close(x, &first);
    assert!(fs::read(right.join("shared")).unwrap() == b);
    verify_file(y, &re, &b);
    println!("CHECK Windows peer survived Commit {:?}", record.id);
    app.process.terminate();
    let since = std::time::Instant::now();
    let lost = layerfs_nfs::LostUnc::after_exit(&mut app.process.0, &right, re.port).unwrap();
    drop(app);
    let kept = first.join(format!("{}.sqlite", y.namespace));
    let old = fs::read(&kept).unwrap();
    assert!(!old.is_empty());
    println!("NOT_CLEANED {}", kept.display());
    let second = home.join("restart");
    let mut fresh = system_client(&url, &schema, &second);
    let after = fresh.process.0.id();
    assert_ne!(before, after);
    let reader = fresh.bind(branch, 92);
    assert!(
        matches!(fresh.call(Request::Status(reader)),Reply::Status(s)if s.binding.branch.head_commit==Some(record.id))
    );
    let (id, path, ep) = offer_unc(&mut fresh, reader, true);
    assert!(path != left && path != right && ep.path != le.path && ep.path != re.path);
    assert!(fs::read(path.join("shared")).unwrap() == a);
    verify_file(reader, &ep, &a);
    assert!(fs::read(&kept).unwrap() == old);
    println!("CHECK committed bytes verified before recovery drain");
    release_unc(&mut fresh, reader, id, path.join("shared"));
    lost.wait().unwrap();
    let elapsed = since.elapsed();
    println!(
        "CHECK service old UMNT + UMNTALL and new drain in {} ms",
        elapsed.as_millis()
    );
    assert!(elapsed < std::time::Duration::from_secs(23));
    let _old_data =
        std::net::TcpListener::bind((WindowsNfsEndpoint::unc_host(y), re.port)).unwrap();
    fresh.close(reader, &second);
    fresh.process.terminate();
    assert!(fs::read(&kept).unwrap() == old);
    println!("CHECK recovered 70167 only, dirty overlay retained, PIDs {before} {after}");
}

/// Exercise one filesystem call per independent name. A negative result
/// does not authorize a second attempt or a copy/remove operation.
#[test]
#[ignore = "requires opt-in, ordinary Windows session with Client for NFS, default anonymous IDs, PostgreSQL and local port 111"]
fn system_unc_nested_renames_keep_handles_and_survive_restart() {
    assert!(std::env::var("LAYERFS_TEST_WINDOWS_UNC").is_ok_and(|v| v == "default-ids"));
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let schema = format!("nfs_names_{pid}");
    let branch = seed(&PostgresSelection::new(&url, &schema));
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-names"));
    fs::create_dir(&home).unwrap();
    let first = home.join("first");
    let mut app = system_client(&url, &schema, &first);
    let before = app.process.0.id();
    let token = app.bind(branch, 96);
    let (id, root, ep) = offer_unc(&mut app, token, false);
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join("dst")).unwrap();
    let mut peer = Client::connect(
        (WindowsNfsEndpoint::unc_host(token), ep.port).into(),
        ANON,
        ANON,
    );
    let top = peer.mnt(&ep.path);
    let src = peer.lookup(&top, b"src").unwrap().0;
    let dst = peer.lookup(&top, b"dst").unwrap().0;
    let mut checks = Vec::new();
    let mut failures = Vec::new();
    for (key, folder, cross) in [
        ("same-file", false, false),
        ("same-dir", true, false),
        ("cross-file", false, true),
        ("cross-dir", true, true),
    ] {
        let name = format!("before-{key}");
        let renamed = format!("after-{key}");
        let dest = if cross { "dst" } else { "src" };
        let to = if cross { &dst } else { &src };
        let old = root.join("src").join(&name);
        let new = root.join(dest).join(&renamed);
        if folder {
            fs::create_dir(&old).unwrap();
            publish_file(&old, key.as_bytes());
        } else {
            let mut output = fs::File::create_new(&old).unwrap();
            std::io::Write::write_all(&mut output, key.as_bytes()).unwrap();
            output.sync_all().unwrap();
        }
        let handle = peer.lookup(&src, name.as_bytes()).unwrap().0;
        let attempt = fs::rename(&old, &new);
        let succeeded = attempt.is_ok();
        let code = attempt.err().map_or(0, |e| e.raw_os_error().unwrap_or(-1));
        println!("CHECK Windows rename {key} {code}");
        let (kept, gone, visible, missing) = if succeeded {
            (
                (to, &renamed),
                (&src, &name),
                PathBuf::from(dest).join(&renamed),
                PathBuf::from("src").join(&name),
            )
        } else {
            failures.push((key, code));
            (
                (&src, &name),
                (to, &renamed),
                PathBuf::from("src").join(&name),
                PathBuf::from(dest).join(&renamed),
            )
        };
        assert!(peer.lookup(kept.0, kept.1.as_bytes()).unwrap().0 == handle);
        assert_eq!(
            peer.lookup(gone.0, gone.1.as_bytes()).unwrap_err(),
            client::NOENT
        );
        let file = if folder {
            peer.lookup(&handle, b"shared").unwrap().0
        } else {
            handle
        };
        assert_eq!(peer.read_all(&file, 32), key.as_bytes());
        checks.push((
            if folder {
                visible.join("shared")
            } else {
                visible
            },
            missing,
            key,
        ));
    }
    drop(peer);
    release_unc(&mut app, token, id, root.join(&checks[0].0));
    let Reply::Committed(CommitOutcome::Committed {
        record,
        displaced: None,
    }) = app.call(publish(token))
    else {
        panic!("missing Commit after namespace check")
    };
    app.close(token, &first);
    app.process.terminate();
    drop(app);
    let second = home.join("restart");
    let mut app = system_client(&url, &schema, &second);
    assert_ne!(app.process.0.id(), before);
    let token = app.bind(branch, 97);
    assert!(
        matches!(app.call(Request::Status(token)),Reply::Status(s)if s.binding.branch.head_commit==Some(record.id))
    );
    let (id, root, _) = offer_unc(&mut app, token, true);
    for (present, absent, key) in &checks {
        assert_eq!(fs::read(root.join(present)).unwrap(), key.as_bytes());
        assert!(!root.join(absent).try_exists().unwrap());
    }
    println!("CHECK verified namespace after restart {:?}", record.id);
    release_unc(&mut app, token, id, root.join(&checks[0].0));
    app.close(token, &second);
    app.process.terminate();
    assert!(failures.is_empty(), "Windows rename failures {failures:?}");
}

/// A direct NFSv3 RENAME on distinct names is deliberately separate from
/// File Explorer or a filesystem rename. Never issue it after a failed move.
#[test]
#[ignore = "requires opt-in, ordinary Windows session with Client for NFS, default anonymous IDs, PostgreSQL and local port 111"]
fn system_unc_reads_back_an_explicit_nfs_rename() {
    assert!(std::env::var("LAYERFS_TEST_WINDOWS_UNC").is_ok_and(|v| v == "default-ids"));
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let schema = format!("nfs_explicit_{pid}");
    let branch = seed(&PostgresSelection::new(&url, &schema));
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-explicit"));
    fs::create_dir(&home).unwrap();
    let first = home.join("first");
    let mut app = system_client(&url, &schema, &first);
    let before = app.process.0.id();
    let token = app.bind(branch, 98);
    let (id, root, ep) = offer_unc(&mut app, token, false);
    println!("CHECK explicit export ready");
    fs::create_dir(root.join("source")).unwrap();
    println!("CHECK explicit directory created");
    publish_file(&root.join("source"), b"explicit");
    let mut peer = Client::connect(
        (WindowsNfsEndpoint::unc_host(token), ep.port).into(),
        ANON,
        ANON,
    );
    let top = peer.mnt(&ep.path);
    println!("CHECK explicit server lookup");
    let dir = peer.lookup(&top, b"source").unwrap().0;
    let file = peer.lookup(&dir, b"shared").unwrap().0;
    assert_eq!(peer.read_all(&file, 32), b"explicit");
    // Windows UNC clients can use both Unix temporary-name patterns as
    // ordinary filenames. A collision must not unlink the source.
    let special = b".nfs.12345678.abcd";
    let existing = peer.touch(&dir, special, 0o644).unwrap().handle;
    peer.write_all(&existing, 0, b"original", 8);
    assert!(matches!(
        peer.rename(&dir, b"shared", &dir, special),
        Err(client::EXIST)
    ));
    assert_eq!(peer.lookup(&dir, b"shared").unwrap().0, file);
    assert_eq!(peer.lookup(&dir, special).unwrap().0, existing);
    assert_eq!(peer.read_all(&existing, 32), b"original");
    let kept = peer.touch(&dir, b"ordinary", 0o644).unwrap().handle;
    peer.write_all(&kept, 0, b"kept", 4);
    let target = b".nfs1234567890abcdef00000001";
    peer.rename(&dir, b"ordinary", &dir, target).unwrap();
    assert_eq!(peer.lookup(&dir, target).unwrap().0, kept);
    assert_eq!(peer.lookup(&dir, b"ordinary").unwrap_err(), client::NOENT);
    println!("CHECK explicit file move");
    peer.rename(&dir, b"shared", &dir, b"changed").unwrap();
    println!("CHECK explicit directory move");
    peer.rename(&top, b"source", &top, b"saved").unwrap();
    assert_eq!(peer.lookup(&top, b"source").unwrap_err(), client::NOENT);
    let saved = peer.lookup(&top, b"saved").unwrap().0;
    assert!(saved == dir);
    assert_eq!(peer.lookup(&saved, b"shared").unwrap_err(), client::NOENT);
    assert!(peer.lookup(&saved, b"changed").unwrap().0 == file);
    assert_eq!(peer.read_all(&file, 32), b"explicit");
    println!("CHECK explicit NFS file and folder RENAME kept both handles");
    drop(peer);
    release_unc(&mut app, token, id, root.join("saved").join("changed"));
    let Reply::Committed(CommitOutcome::Committed {
        record,
        displaced: None,
    }) = app.call(publish(token))
    else {
        panic!("missing Commit after NFS rename")
    };
    app.close(token, &first);
    app.process.terminate();
    drop(app);
    let second = home.join("restart");
    let mut app = system_client(&url, &schema, &second);
    assert_ne!(app.process.0.id(), before);
    let token = app.bind(branch, 99);
    assert!(
        matches!(app.call(Request::Status(token)),Reply::Status(s)if s.binding.branch.head_commit==Some(record.id))
    );
    let (id, root, _) = offer_unc(&mut app, token, true);
    assert_eq!(
        fs::read(root.join("saved").join("changed")).unwrap(),
        b"explicit"
    );
    assert!(!root.join("source").try_exists().unwrap());
    assert!(!root.join("saved").join("shared").try_exists().unwrap());
    for (name, expected) in [
        (special.as_slice(), b"original".as_slice()),
        (target.as_slice(), b"kept".as_slice()),
    ] {
        let path = root.join("saved").join(std::str::from_utf8(name).unwrap());
        assert_eq!(fs::read(path).unwrap(), expected);
    }
    assert!(!root.join("saved").join("ordinary").try_exists().unwrap());
    println!("CHECK Windows kept both .nfs names after restart");
    println!(
        "CHECK verified explicit RENAME after restart {:?}",
        record.id
    );
    release_unc(&mut app, token, id, root.join("saved").join("changed"));
    app.close(token, &second);
    app.process.terminate();
}

// Independent NFS regression for upstream #1682. The recognizer test cases
// use this deterministic data and these request boundaries. TCP lets this
// harness choose one NFS WRITE per operation, independent of the OS cache.
// A fresh Windows UNC mount later checks the committed files after restart.
mod carried_write {
    use super::*;
    use layerfs_content::file::cdc::{FastCdc, MINIMUM_CHUNK_BYTES};

    const KIB: usize = 1024;
    const CELL: usize = 4096;
    const NAMES: [&str; 2] = ["forward.bin", "backward.bin"];
    type Write = (usize, Vec<u8>);

    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        let mut data = Vec::with_capacity(len + 8);
        while data.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            data.extend_from_slice(&state.to_le_bytes());
        }
        data.truncate(len);
        data
    }

    fn sequences(bytes: &[u8]) -> [Vec<Write>; 2] {
        let mut bounds = vec![0usize];
        FastCdc::new()
            .scan(bytes, |chunk| {
                bounds.push(bounds.last().unwrap() + chunk.len());
                Ok(())
            })
            .unwrap();
        let (b, length) = (2..bounds.len() - 2)
            .map(|k| (bounds[k], bounds[k + 1] - bounds[k]))
            .find(|&(b, n)| {
                b % CELL >= 1024 && b % CELL + n / 2 >= MINIMUM_CHUNK_BYTES && b > 64 * KIB
            })
            .unwrap();
        let (p, at) = (b - b % CELL, b + length / 2);
        let mut edit = noise(b - p, 97);
        edit.extend_from_slice(&bytes[b..at]);
        let forward = vec![
            (0, bytes[..b].to_vec()),
            (p, edit),
            (at, bytes[at..at + 64 * KIB].to_vec()),
        ];
        let j = (3..bounds.len() - 4)
            .find(|&j| (1..CELL - 1).contains(&(bounds[j] % CELL)))
            .unwrap();
        let r2 = bounds[j] + 1;
        let r4 = r2 - MINIMUM_CHUNK_BYTES;
        let back = vec![
            (r2, bytes[r2..bounds[j + 3]].to_vec()),
            (r2, vec![bytes[r2] ^ 0xff]),
            (r4, bytes[r4..r2].to_vec()),
            (bounds[j - 2], bytes[bounds[j - 2]..r4].to_vec()),
        ];
        [forward, back]
    }

    fn different(actual: &[u8], expected: &[u8]) -> usize {
        assert_eq!(actual.len(), expected.len());
        actual.iter().zip(expected).filter(|(a, b)| a != b).count()
    }

    fn data() -> (Vec<u8>, [Vec<Write>; 2]) {
        let data = noise(1024 * KIB, 61);
        let seq = sequences(&data);
        for series in &seq {
            for (off, val) in series {
                assert!(!val.is_empty() && val.len() <= layerfs_nfs::TRANSFER_WINDOW as usize);
                assert!(off + val.len() <= data.len());
            }
        }
        (data, seq)
    }

    #[test]
    fn sequences_fit_individual_nfs_requests() {
        let (data, seq) = data();
        for (i, series) in seq.into_iter().enumerate() {
            let mut reference = data.clone();
            for (off, val) in series {
                println!("CHECK fixture {i} offset {off} len {}", val.len());
                reference[off..off + val.len()].copy_from_slice(&val);
            }
            let changed = different(&reference, &data);
            println!("CHECK fixture {i} changed {changed}");
            if i == 0 {
                assert!(changed > 900 && changed < CELL)
            } else {
                assert_eq!(changed, 1)
            }
        }
    }

    fn one(client: &mut Client, file: &[u8], offset: usize, bytes: &[u8]) {
        let (n, sync, _, _) = client.write(file, offset as u64, bytes).unwrap();
        assert_eq!(n as usize, bytes.len());
        assert_eq!(sync, 2);
    }

    #[test]
    #[ignore = "private NTFS or PostgreSQL Store and Windows Client for NFS on a test host"]
    fn nfs_write_boundary_survives_commit() {
        assert!(std::env::var("LAYERFS_TEST_WINDOWS_UNC").is_ok_and(|v| v == "default-ids"));
        let pid = std::process::id();
        let (store, branch) = crate::test_store::seed("nfs_boundary", "main");
        let start = |dir: &Path| {
            let (process, [connection]) =
                fixture::launch_store(&test_daemon(), store.clone(), dir, (ANON, ANON));
            Running::hello(process, connection)
        };
        let dir = std::env::temp_dir().join(format!("win-nfs-{pid}-boundary"));
        fs::create_dir(&dir).unwrap();
        let (initial, seq) = data();
        let first = dir.join("first");
        let mut app = start(&first);
        let before = app.process.0.id();
        let base = app.bind(branch, 155);
        let (mid, mut c, root) = app.export(base, false);
        for name in NAMES {
            let fh = c.touch(&root, name.as_bytes(), 0o644).unwrap().handle;
            for (i, part) in initial.chunks(64 * KIB).enumerate() {
                one(&mut c, &fh, i * 64 * KIB, part);
            }
            c.commit(&fh).unwrap();
            assert_eq!(different(&c.read_all(&fh, 65536), &initial), 0);
        }
        drop(c);
        app.finish(base, mid);
        let Reply::Committed(CommitOutcome::Committed {
            record: original,
            displaced: None,
        }) = app.call(publish(base))
        else {
            panic!("seed commit failed")
        };
        println!(
            "CHECK boundary seed 2 x {} Commit {:?}",
            initial.len(),
            original.id
        );
        app.close(base, &first);
        let x = app.bind(branch, 156);
        let (mid, mut c, root) = app.export(x, false);
        let mut expected = [initial.clone(), initial.clone()];
        let mut errors = [0; 2];
        for (i, name) in NAMES.iter().enumerate() {
            let fh = c.lookup(&root, name.as_bytes()).unwrap().0;
            assert_eq!(different(&c.read_all(&fh, 65536), &initial), 0);
            for (n, (off, data)) in seq[i].iter().enumerate() {
                one(&mut c, &fh, *off, data);
                expected[i][*off..*off + data.len()].copy_from_slice(data);
                let got = c.read_all(&fh, 65536);
                let wrong = different(&got, &expected[i]);
                println!(
                    "CHECK {name} request {} offset {off} length {} differing {wrong}",
                    n + 1,
                    data.len()
                );
                if wrong > 0 {
                    assert_eq!(n + 1, seq[i].len());
                    errors[i] = wrong;
                    break;
                }
            }
        }
        drop(c);
        app.finish(x, mid);
        println!(
            "CHECK boundary final differences {} {}",
            errors[0], errors[1]
        );
        if errors != [0, 0] {
            app.process.terminate();
            panic!("readback differed before Commit, data retained without replay");
        }
        let Reply::Committed(CommitOutcome::Committed {
            record,
            displaced: None,
        }) = app.call(publish(x))
        else {
            panic!("edit commit failed")
        };
        assert_ne!(record.id, original.id);
        app.close(x, &first);
        app.process.terminate();
        drop(app);
        let second = dir.join("second");
        let mut app = start(&second);
        assert_ne!(before, app.process.0.id());
        let y = app.bind(branch, 161);
        assert!(
            matches!(app.call(Request::Status(y)),Reply::Status(s)if s.binding.branch.head_commit==Some(record.id))
        );
        println!(
            "CHECK boundary new process {before} -> {} exact Commit {:?}",
            app.process.0.id(),
            record.id
        );
        let (mounted, root, ep) = offer_unc(&mut app, y, true);
        let mut rpc = Client::connect(
            (WindowsNfsEndpoint::unc_host(y), ep.port).into(),
            ANON,
            ANON,
        );
        let parent = rpc.mnt(&ep.path);
        for (i, name) in NAMES.iter().enumerate() {
            let fh = rpc.lookup(&parent, name.as_bytes()).unwrap().0;
            assert_eq!(different(&rpc.read_all(&fh, 65536), &expected[i]), 0);
            println!("CHECK boundary verifying Windows {name}");
            let bytes = fs::read(root.join(name)).unwrap();
            assert_eq!(different(&bytes, &expected[i]), 0);
            println!(
                "CHECK boundary Windows and NFS {name} {} exact",
                bytes.len()
            );
        }
        drop(rpc);
        release_unc(&mut app, y, mounted, root.join(NAMES[0]));
        app.close(y, &second);
        app.process.terminate();
    }
}

// No direct NFS MNT here. A direct reader could accidentally satisfy the
// grant needed to close the system client, hiding a broken Windows LOOKUP.
#[test]
#[ignore = "private PostgreSQL, ordinary Windows Client for NFS, default IDs, two loopback port 111 slots"]
fn system_unc_root_renames_without_a_direct_mount() {
    assert!(std::env::var("LAYERFS_TEST_WINDOWS_UNC").is_ok_and(|v| v == "default-ids"));
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let pid = std::process::id();
    let schema = format!("unc_root_{pid}");
    let branch = seed(&PostgresSelection::new(&url, &schema));
    let home = std::env::temp_dir().join(format!("win-nfs-{pid}-root"));
    fs::create_dir(&home).unwrap();
    let first = home.join("first");
    let mut app = system_client(&url, &schema, &first);
    let before = app.process.0.id();
    let token = app.bind(branch, 120);
    let (id, root, _) = offer_unc(&mut app, token, false);

    publish_file(&root, b"at the root");
    let dir = root.join("before");
    fs::create_dir(&dir).unwrap();
    publish_file(&dir, b"nonempty");
    let mut failed = Vec::new();
    let mut paths = Vec::new();
    for (old, new, folder, bytes) in [
        ("shared", "finished.txt", false, b"at the root".as_slice()),
        ("before", "after", true, b"nonempty".as_slice()),
    ] {
        let attempt = fs::rename(root.join(old), root.join(new));
        let (present, missing, code) = match attempt {
            Ok(()) => (new, old, 0),
            Err(error) => {
                failed.push((old, error.raw_os_error()));
                (old, new, error.raw_os_error().unwrap_or(-1))
            }
        };
        println!("CHECK root rename {old} {code}");
        let file = if folder {
            PathBuf::from(present).join("shared")
        } else {
            PathBuf::from(present)
        };
        assert_eq!(fs::read(root.join(&file)).unwrap(), bytes);
        assert!(!root.join(missing).try_exists().unwrap());
        paths.push((file, missing, bytes));
    }
    release_unc(&mut app, token, id, root.join(&paths[0].0));
    let Reply::Committed(CommitOutcome::Committed {
        record,
        displaced: None,
    }) = app.call(publish(token))
    else {
        panic!("missing root rename Commit")
    };
    app.close(token, &first);
    app.process.terminate();
    drop(app);
    let next = home.join("restart");
    let mut app = system_client(&url, &schema, &next);
    assert_ne!(app.process.0.id(), before);
    let token = app.bind(branch, 121);
    assert!(
        matches!(app.call(Request::Status(token)),Reply::Status(s) if s.binding.branch.head_commit==Some(record.id))
    );
    let (id, root, _) = offer_unc(&mut app, token, true);
    for (file, missing, bytes) in &paths {
        assert_eq!(fs::read(root.join(file)).unwrap(), *bytes);
        assert!(!root.join(missing).try_exists().unwrap());
    }
    release_unc(&mut app, token, id, root.join(&paths[0].0));
    app.close(token, &next);
    app.process.terminate();
    println!("CHECK root namespace after restart {:?}", record.id);
    assert!(
        failed.is_empty(),
        "ordinary Windows root rename failures {failed:?}"
    );
}
