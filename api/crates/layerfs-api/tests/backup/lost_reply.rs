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

struct FakeUploadS3 {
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
        type Objects = HashMap<String, (Vec<u8>, Vec<(String, String)>)>;
        let objects: Arc<Mutex<Objects>> = Arc::new(Mutex::new(HashMap::new()));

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
                let _ = std::io::copy(&mut reader.take(len), &mut body);

                if method == "PUT" {
                    objects.lock().unwrap().insert(key.to_owned(), (body, meta));
                    let seen = put_count.fetch_add(1, Ordering::SeqCst);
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

    let s3 = FakeUploadS3::start(1);
    write_record(
        &paths::bucket_record(&home, "b1"),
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
        &home,
        "bucket",
        "b1",
        &SdkValue::map([("secret", t("s3cret"))]),
    )
    .unwrap();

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
