use crate::invariants::{
    assert_settled_invariants, branch_heads, DoctorCheck, FileCheck, LeftoverScope, MountCheck,
    SettledExpect,
};
use layerfs_api::home::{self, paths, write_record};
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn tempdir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("layerfs-backup-lost-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

type Objects = HashMap<String, (Vec<u8>, Vec<(String, String)>)>;

struct FakeUploadS3 {
    objects: Arc<Mutex<Objects>>,
    drop_before_commit: Arc<AtomicBool>,
    endpoint: String,
    addr: std::net::SocketAddr,
    puts: Arc<AtomicUsize>,
    done: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeUploadS3 {
    fn start(drop_put_replies: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://{addr}");
        let puts = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let put_count = Arc::clone(&puts);
        // Object key -> (body, headers).
        let drop_before_commit = Arc::new(AtomicBool::new(false));
        let dropping = drop_before_commit.clone();
        let objects: Arc<Mutex<Objects>> = Arc::new(Mutex::new(HashMap::new()));

        let stored_objects = objects.clone();
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let req = head.lines().next().unwrap_or("");
                let mut parts = req.split_ascii_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("/");
                let (key, query) = target.split_once('?').unwrap_or((target, ""));
                let mut len: u64 = 0;
                let mut expect_continue = false;
                let mut meta = Vec::new();
                for line in head.lines().skip(1) {
                    if let Some((name, val)) = line.split_once(':') {
                        let lower = name.trim().to_ascii_lowercase();
                        let val = val.trim();
                        if lower == "content-length" {
                            len = val.parse().unwrap_or(0);
                        } else if lower == "expect" && val.eq_ignore_ascii_case("100-continue") {
                            expect_continue = true;
                        } else if lower.starts_with("x-amz-meta-") {
                            meta.push((lower, val.to_owned()));
                        }
                    }
                }
                if expect_continue {
                    let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                let mut body = Vec::new();
                if std::io::copy(&mut reader.take(len), &mut body).ok() != Some(len) {
                    continue;
                }

                if method == "PUT" {
                    let seen = put_count.fetch_add(1, Ordering::SeqCst);
                    if dropping.swap(false, Ordering::SeqCst) {
                        continue;
                    }
                    objects.lock().unwrap().insert(key.to_owned(), (body, meta));
                    if seen < drop_put_replies {
                        let _ = stream.shutdown(Shutdown::Both);
                        continue;
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\netag: \"e\"\r\nconnection: close\r\n\r\n",
                    );
                } else if method == "HEAD" {
                    let stored = objects.lock().unwrap().get(key).cloned();
                    match stored {
                        Some((bytes, saved_meta)) => {
                            let mut headers = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\netag: \"e\"\r\naccept-ranges: bytes\r\n",
                                bytes.len()
                            );
                            for (k, v) in saved_meta {
                                headers.push_str(&format!("{k}: {v}\r\n"));
                            }
                            headers.push_str("connection: close\r\n\r\n");
                            let _ = stream.write_all(headers.as_bytes());
                        }
                        None => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                            );
                        }
                    }
                } else if method == "GET" && query.contains("list-type=2") {
                    let xml =
                        "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{xml}",
                        xml.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    );
                }
            }
        });
        Self {
            endpoint,
            objects: stored_objects,
            drop_before_commit,
            addr,
            puts,
            done,
            thread: Some(thread),
        }
    }
}

impl Drop for FakeUploadS3 {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn connected(home: &std::path::Path, drop_put_replies: usize) -> FakeUploadS3 {
    let s3 = FakeUploadS3::start(drop_put_replies);
    write_record(
        &paths::bucket_record(home, "b1"),
        &SdkValue::map([
            ("name", t("b1")),
            ("provider", t("minio")),
            ("endpoint", t(&s3.endpoint)),
            ("bucket", t("bucket")),
            ("prefix", t("prefix")),
            ("region", t("us-east-1")),
            ("access_key", t("k")),
        ]),
    )
    .unwrap();
    layerfs_api::home::secrets::save_secret(
        home,
        "bucket",
        "b1",
        &SdkValue::map([("secret", t("s3cret"))]),
    )
    .unwrap();
    s3
}

#[test]
fn worker_snapshot_changed_at_hash_is_never_announced_or_uploaded() {
    let home = tempdir("staged");
    let guest = tempdir("worker");
    home::open(&home).unwrap();
    let s3 = connected(&home, 0);
    write_record(
        &paths::machine_record(&home, "box"),
        &SdkValue::map([
            ("name", t("box")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-test-box")),
        ]),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let root = guest.clone();
    std::thread::spawn(move || layerfs_api::worker::serve(listener, "k".to_owned(), root));
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&address)), ("secret", t("k"))]),
    )
    .unwrap();
    let root = Some(crate::root::root_of(&home));
    layerfs_api::call(
        root,
        "store.create",
        SdkValue::map([("name", t("shop")), ("machine", t("box"))]),
        &mut |_| {},
    )
    .unwrap();

    let args = SdkValue::map([("store", t("shop")), ("bucket", t("b1"))]);
    let staging = paths::store_dir(&home, "shop").join("backup.staging");
    let source = paths::store_dir(&guest, "shop").join("store.sqlite.backup");
    let mut sending = false;
    let mut changed = false;
    let error = layerfs_api::call(root, "backup.create", args.clone(), &mut |event| {
        let phase = event.get("progress").and_then(|p| p.get_text("phase"));
        if phase == Some("send") {
            assert!(source.is_file());
            sending = true;
        }
        if !changed && phase == Some("hash") {
            assert!(sending);
            // The transfer waits for the progress callback before reading the file.
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(&staging)
                .unwrap();
            file.write_all(b"X").unwrap();
            changed = true;
        }
    })
    .unwrap_err();
    assert!(changed);
    assert_eq!(error.code, "Failed");
    assert_eq!(
        error.message,
        "the staged copy is not the snapshot the worker made"
    );
    assert_eq!(s3.puts.load(Ordering::SeqCst), 0);
    assert!(!staging.exists() && !source.exists());
    let record = home::read_record(&paths::store_record(&home, "shop"))
        .unwrap()
        .unwrap();
    assert!(record.get("op").is_none());
    let link = record.get("backups").unwrap().get("b1").unwrap();
    assert!(link.get("sending").is_none() && link.get("last").is_none());
    reject_changed_snapshot(&home, &staging, &s3, "upload");
    assert!(!source.exists());
    let mut announced = false;
    layerfs_api::call(root, "backup.create", args.clone(), &mut |event| {
        if event.get("progress").and_then(|p| p.get_text("phase")) == Some("upload") {
            let record = home::read_record(&paths::store_record(&home, "shop"))
                .unwrap()
                .unwrap();
            let link = record.get("backups").unwrap().get("b1").unwrap();
            assert!(staging.is_file());
            let marker = link.get("sending").unwrap();
            assert_eq!(marker.get_text("file"), Some("shop"));
            assert_eq!(marker.get_text("sha256").unwrap().len(), 64);
            assert!(marker.get("at").is_none() && marker.get("bytes").is_none());
            assert!(record.get("op").unwrap().get_bool("uncertain"));
            announced = true;
        }
    })
    .unwrap();
    assert!(announced);
    assert!(!staging.exists() && !source.exists());
    let again = layerfs_api::call(root, "backup.create", args, &mut |_| {}).unwrap();
    assert_eq!(again.get("unchanged"), Some(&SdkValue::Bool(true)));
    assert_eq!(s3.puts.load(Ordering::SeqCst), 1);
    for dir in [home, guest] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_lost_put_reply_keeps_only_the_target_and_digest_until_explicit_create() {
    let home = tempdir("compact-marker");
    home::open(&home).unwrap();
    let s3 = connected(&home, 1);
    let root = Some(crate::root::root_of(&home));
    let args = SdkValue::map([
        ("store", t("shop")),
        ("bucket", t("b1")),
        ("file", t("copy")),
    ]);
    let create = || layerfs_api::call(root, "backup.create", args.clone(), &mut |_| {});
    layerfs_api::call(
        root,
        "store.create",
        SdkValue::map([("name", t("shop"))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(create().unwrap_err().code, "Unknown");
    assert_eq!(s3.puts.load(Ordering::SeqCst), 1);
    let record = home::read_record(&paths::store_record(&home, "shop"))
        .unwrap()
        .unwrap();
    let link = record.get("backups").unwrap().get("b1").unwrap();
    assert!(link.get("last").is_none());
    let marker = link.get("sending").unwrap();
    assert_eq!(marker.get_text("file"), Some("copy"));
    assert_eq!(marker.get_text("sha256").unwrap().len(), 64);
    assert!(marker.get("at").is_none() && marker.get("bytes").is_none());
    assert_eq!(create().unwrap().get_text("file"), Some("copy"));
    assert_eq!(s3.puts.load(Ordering::SeqCst), 2);
    assert!(create().unwrap().get_bool("unchanged"));
    assert_eq!(s3.puts.load(Ordering::SeqCst), 2);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn backup_create_lost_reply_after_upload_returns_unknown_and_settles() {
    let home = tempdir("home");
    let src = tempdir("src");
    home::open(&home).unwrap();
    std::fs::write(src.join("a.txt"), b"backup lost reply\n").unwrap();

    let call = |name: &str, args: &[(&str, SdkValue)]| {
        let map = SdkValue::Map(
            args.iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        );
        layerfs_api::call(Some(crate::root::root_of(&home)), name, map, &mut |_| {})
            .map_err(|r| (r.code, r.message))
    };

    call("store.create", &[("name", t("shop"))]).unwrap();
    call(
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&src.display().to_string())),
        ],
    )
    .unwrap();
    let heads = branch_heads(&home, "shop/api");

    let s3 = connected(&home, 1);

    let lost = call(
        "backup.create",
        &[("store", t("shop")), ("bucket", t("b1"))],
    )
    .unwrap_err();
    assert_eq!(lost.0, "Unknown", "{lost:?}");
    assert_eq!(s3.puts.load(Ordering::SeqCst), 1);

    // I1-I3: Store is ready, reads/mounts work, op settles to last_op without redoing upload.
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "backup.create",
            phase: Some("upload"),
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("shop/api", &heads)),
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("backup lost reply\n"),
            }),
            mount: MountCheck::Host {
                project: "shop/api",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("backup lost reply\n"),
            },
            leftovers: None,
        },
    );
    assert_eq!(
        s3.puts.load(Ordering::SeqCst),
        1,
        "I6: settle must not redo upload"
    );

    // I5: maintenance call (`store.compact`) does not redo upload and leaves zero leftovers.
    call("store.compact", &[("store", t("shop"))]).unwrap();
    assert_eq!(s3.puts.load(Ordering::SeqCst), 1);

    // I4: running backup.create again succeeds and replaces the uploaded copy.
    let next = call(
        "backup.create",
        &[
            ("store", t("shop")),
            ("bucket", t("b1")),
            ("detail", SdkValue::Bool(true)),
        ],
    )
    .unwrap();
    assert_eq!(next.get_text("outcome"), Some("created"), "{next:?}");
    assert_eq!(s3.puts.load(Ordering::SeqCst), 2);
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "backup.create",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: Some(("shop/api", &heads)),
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a.txt",
                expected_text: Some("backup lost reply\n"),
            }),
            mount: MountCheck::Host {
                project: "shop/api",
                from_branch: "main",
                verify_path: Some("/a.txt"),
                verify_text: Some("backup lost reply\n"),
            },
            leftovers: Some(LeftoverScope {
                other_root: None,
                doctor: DoctorCheck::All,
            }),
        },
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&src);
}

fn reject_changed_snapshot(
    home: &std::path::Path,
    staging: &std::path::Path,
    s3: &FakeUploadS3,
    phase: &str,
) {
    let mut changed = false;
    let args = SdkValue::map([("store", t("shop")), ("bucket", t("b1"))]);
    let error = layerfs_api::call(
        Some(crate::root::root_of(home)),
        "backup.create",
        args,
        &mut |event| {
            if !changed && event.get("progress").and_then(|p| p.get_text("phase")) == Some(phase) {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(staging)
                    .unwrap()
                    .write_all(b"X")
                    .unwrap();
                changed = true;
            }
        },
    )
    .unwrap_err();
    assert!(changed);
    assert_eq!(error.code, "Failed", "{error:?}");
    assert_eq!(s3.puts.load(Ordering::SeqCst), 0);
    assert!(s3.objects.lock().unwrap().is_empty());
    assert!(!staging.exists());
    let record = home::read_record(&paths::store_record(home, "shop"))
        .unwrap()
        .unwrap();
    let link = record.get("backups").unwrap().get("b1").unwrap();
    assert!(link.get("last").is_none());
    assert!(link.get("attempt").is_some());
}

#[test]
fn staged_sqlite_changes_never_become_an_unchanged_backup() {
    use layerfs_store::backup::bucket::pieces::{hex, sha256};
    let home = tempdir("changed");
    home::open(&home).unwrap();
    let s3 = connected(&home, 0);
    let root = Some(crate::root::root_of(&home));
    layerfs_api::call(
        root,
        "store.create",
        SdkValue::map([("name", t("shop"))]),
        &mut |_| {},
    )
    .unwrap();
    let staging = paths::store_dir(&home, "shop").join("store.sqlite.backup");
    for phase in ["upload", "hash"] {
        reject_changed_snapshot(&home, &staging, &s3, phase);
    }
    let args = SdkValue::map([("store", t("shop")), ("bucket", t("b1"))]);
    let create = || layerfs_api::call(root, "backup.create", args.clone(), &mut |_| {});
    let good = create().unwrap();
    assert!(!good.get_bool("unchanged"));
    {
        let held = s3.objects.lock().unwrap();
        let (body, meta) = held.values().next().unwrap();
        assert!(body.starts_with(b"SQLite format 3"));
        assert!(meta.contains(&("x-amz-meta-layerfs-sha256".to_owned(), hex(&sha256(body)))));
    }
    assert!(create().unwrap().get_bool("unchanged"));
    assert_eq!(s3.puts.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn two_ambiguous_uploads_preserve_the_copy_that_actually_committed() {
    twice("twice", false);
}

#[test]
fn pending_legacy_copy_can_be_replaced_without_inventing_transfer_details() {
    twice("legacy", true);
}

fn twice(tag: &str, legacy: bool) {
    let home = tempdir(tag);
    let src = tempdir(&format!("{tag}-src"));
    std::fs::write(src.join("a"), b"new history").unwrap();
    home::open(&home).unwrap();
    let s3 = connected(&home, 1);
    let root = Some(crate::root::root_of(&home));
    layerfs_api::call(
        root,
        "store.create",
        SdkValue::map([("name", t("shop"))]),
        &mut |_| {},
    )
    .unwrap();
    let args = SdkValue::map([("store", t("shop")), ("bucket", t("b1"))]);
    let create = || layerfs_api::call(root, "backup.create", args.clone(), &mut |_| {});
    assert_eq!(create().unwrap_err().code, "Unknown");
    layerfs_api::call(
        root,
        "project.init",
        SdkValue::map([
            ("project", t("shop/p")),
            ("folder", t(&src.to_string_lossy())),
        ]),
        &mut |_| {},
    )
    .unwrap();
    let path = paths::store_record(&home, "shop");
    let record = home::read_record(&path).unwrap().unwrap();
    let link = record.get("backups").unwrap().get("b1").unwrap();
    let first = link
        .get("sending")
        .unwrap()
        .get_text("sha256")
        .unwrap()
        .to_owned();
    let link = home::with_field(link.clone(), "extension", t("retain"));
    write_record(
        &path,
        &home::with_field(record, "backups", SdkValue::map([("b1", link)])),
    )
    .unwrap();
    {
        let mut held = s3.objects.lock().unwrap();
        let (_, meta) = held.values_mut().next().unwrap();
        if legacy {
            meta.retain(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "x-amz-meta-layerfs-heads" | "x-amz-meta-layerfs-bytes"
                )
            });
        } else {
            meta.push((
                "last-modified".into(),
                "Wed, 21 Oct 2015 07:28:00 GMT".into(),
            ));
        }
    }
    let original = s3.objects.lock().unwrap().clone();
    s3.drop_before_commit.store(true, Ordering::SeqCst);
    assert_eq!(create().unwrap_err().code, "Unknown");
    assert_eq!(s3.puts.load(Ordering::SeqCst), 2);
    let record = home::read_record(&path).unwrap().unwrap();
    let link = record.get("backups").unwrap().get("b1").unwrap();
    assert_eq!(link.get_text("extension"), Some("retain"));
    let last = link.get("last").unwrap();
    if legacy {
        assert_eq!(last.get("at"), Some(&SdkValue::Null));
        assert_eq!(last.get("bytes"), Some(&SdkValue::Null));
        assert_eq!(link.get("heads"), Some(&SdkValue::Null));
    } else {
        assert_eq!(last.get_int("at"), Some(1_445_412_480_000));
        assert!(last.get_int("bytes").is_some());
        assert!(link.get_text("heads").is_some());
    }
    assert_eq!(
        link.get("last").unwrap().get_text("sha256"),
        Some(first.as_str())
    );
    assert_ne!(
        link.get("sending").unwrap().get_text("sha256"),
        Some(first.as_str())
    );
    let made = create().unwrap();
    assert!(!made.get_bool("unchanged"));
    assert!(create().unwrap().get_bool("unchanged"));
    assert_eq!(s3.puts.load(Ordering::SeqCst), 3);
    // A confirmed replacement retires both earlier candidates. Putting
    // the old object back, including all its metadata, cannot authorize a PUT.
    *s3.objects.lock().unwrap() = original;
    assert_eq!(create().unwrap_err().code, "Conflict");
    assert_eq!(s3.puts.load(Ordering::SeqCst), 3);
    for dir in [home, src] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn unchanged_needs_matching_layout_size_and_authority() {
    let home = tempdir("evidence");
    home::open(&home).unwrap();
    let s3 = connected(&home, 0);
    let root = Some(crate::root::root_of(&home));
    layerfs_api::call(
        root,
        "store.create",
        SdkValue::map([("name", t("shop"))]),
        &mut |_| {},
    )
    .unwrap();
    let args = SdkValue::map([("store", t("shop")), ("bucket", t("b1"))]);
    let create = || layerfs_api::call(root, "backup.create", args.clone(), &mut |_| {});
    create().unwrap();
    for key in ["bytes", "layout", "heads", "physical"] {
        assert!(create().unwrap().get_bool("unchanged"));
        {
            let mut held = s3.objects.lock().unwrap();
            let (body, meta) = held.values_mut().next().unwrap();
            match key {
                "physical" => {
                    body.pop();
                }
                "layout" => {
                    meta.iter_mut()
                        .find(|(k, _)| k == "x-amz-meta-layerfs-layout")
                        .unwrap()
                        .1 = "pieces".to_owned()
                }
                // Older objects without heads or logical length can be replaced
                // by their known digest, but do not prove unchanged.
                _ => meta.retain(|(k, _)| k != &format!("x-amz-meta-layerfs-{key}")),
            }
        }
        assert!(!create().unwrap().get_bool("unchanged"), "{key}");
    }
    assert_eq!(s3.puts.load(Ordering::SeqCst), 5);
    let valid = s3.objects.lock().unwrap().clone();
    for (key, value, code) in [
        ("binding", "foreign", "Conflict"),
        ("exported-from", "other/host", "Exists"),
        ("sha256", &"a".repeat(64), "Conflict"),
    ] {
        {
            let mut held = s3.objects.lock().unwrap();
            *held = valid.clone();
            let (_, meta) = held.values_mut().next().unwrap();
            meta.iter_mut()
                .find(|(k, _)| k == &format!("x-amz-meta-layerfs-{key}"))
                .unwrap()
                .1 = value.to_owned();
        }
        assert_eq!(create().unwrap_err().code, code, "{key}");
        assert_eq!(s3.puts.load(Ordering::SeqCst), 5);
    }
    std::fs::remove_dir_all(home).unwrap();
}
