use super::*;
use http::{header, Request, Response};
use opendal_core::{Buffer, Error, ErrorKind, HttpBody, HttpTransport, HttpTransporter};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread,
};

fn config(endpoint: Option<&str>) -> CloudflareR2Config<'_> {
    CloudflareR2Config {
        account_id: "0123456789abcdef0123456789abcdef",
        jurisdiction: "",
        endpoint,
        bucket: "sample",
        prefix: "store",
        access_key: "example-access",
        secret_key: "example-secret",
    }
}

struct Inspect(&'static str);
impl HttpTransport for Inspect {
    async fn fetch(&self, req: Request<Buffer>) -> opendal_core::Result<Response<HttpBody>> {
        assert_eq!(req.uri().host().unwrap(), self.0);
        assert_eq!(req.uri().scheme_str(), Some("https"));
        assert_eq!(
            req.uri().path(),
            "/sample/store/snapshots/00000000000000000042"
        );
        let auth = req.headers()[header::AUTHORIZATION].to_str().unwrap();
        assert!(
            auth.contains("Credential=example-access/") && auth.contains("/auto/s3/aws4_request")
        );
        Err(Error::new(ErrorKind::NotFound, "observed signed request"))
    }
}

#[test]
fn r2_preset_signs_for_the_selected_jurisdiction() {
    for (jurisdiction, host) in [
        (
            "",
            "0123456789abcdef0123456789abcdef.r2.cloudflarestorage.com",
        ),
        (
            "eu",
            "0123456789abcdef0123456789abcdef.eu.r2.cloudflarestorage.com",
        ),
        (
            "fedramp",
            "0123456789abcdef0123456789abcdef.fedramp.r2.cloudflarestorage.com",
        ),
    ] {
        let cfg = CloudflareR2Config {
            jurisdiction,
            ..config(None)
        };
        let debug = format!("{cfg:?}");
        assert!(!debug.contains(cfg.access_key) && !debug.contains(cfg.secret_key));
        let store =
            CloudflareObjectStore::with_transport(&cfg, HttpTransporter::new(Inspect(host)))
                .unwrap();
        assert_eq!(store.get_snapshot(42), Err(ObjectStoreError::Missing));
    }
}

// Keep serving until the synchronous operation finishes. A second request
// (including a redirected PUT) gets a response and is counted, never a hang.
fn serve(
    status: &str,
    headers: &str,
    body: &str,
    run: impl FnOnce(&CloudflareObjectStore),
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let store = CloudflareObjectStore::connect(&config(Some(&url))).unwrap();
    let reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\nLocation: {url}/redirect\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len());
    thread::scope(|scope| {
        let (stop, done) = std::sync::mpsc::channel();
        let server = scope.spawn(move || {
            let mut requests = Vec::new();
            loop {
                let (mut socket, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        match done.recv_timeout(Duration::from_millis(5)) {
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                            _ => return requests,
                        }
                    }
                    Err(e) => panic!("{e}"),
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut input = BufReader::new(&socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert_ne!(input.read_line(&mut request).unwrap(), 0);
                }
                let request = request.to_ascii_lowercase();
                let len = request
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .map(|n| n.parse::<usize>().unwrap())
                    .unwrap_or_default();
                input.read_exact(&mut vec![0; len]).unwrap();
                requests.push(request);
                socket.write_all(reply.as_bytes()).unwrap();
            }
        });
        run(&store);
        stop.send(()).unwrap();
        let mut seen = server.join().unwrap();
        assert_eq!(seen.len(), 1);
        seen.pop().unwrap()
    })
}

#[test]
fn rate_limit_and_redirects_do_not_replay_conditional_puts() {
    for (status, expected) in [
        ("429 Too Many Requests", ObjectStoreError::RateLimited),
        ("307 Temporary Redirect", ObjectStoreError::Unavailable),
        ("308 Permanent Redirect", ObjectStoreError::Unavailable),
    ] {
        let req = serve(status, "Retry-After: 1\r\n", "", |store| {
            let pack = PublishedPack::seal(1, PackDomain::Payload, vec![1; 64].into());
            assert_eq!(store.put_pack(&pack, deadline()), Err(expected));
        });
        assert!(req.starts_with("put /sample/store/packs/"));
        assert!(req.contains("\r\nif-none-match: *\r\n"));
    }
}

#[test]
fn range_requires_exact_partial_content_even_when_the_body_would_fit() {
    for (status, header, body) in [
        ("200 OK", "", "abcdef"),
        ("200 OK", "Content-Range: bytes 1-2/6\r\n", "bc"),
        ("206 Partial Content", "", "bc"),
        (
            "206 Partial Content",
            "Content-Range: bytes 2-3/6\r\n",
            "cd",
        ),
        (
            "206 Partial Content",
            "Content-Range: bytes 1-2/7\r\n",
            "bc",
        ),
    ] {
        let req = serve(status, header, body, |store| {
            let pack = PublishedPack::seal(1, PackDomain::Payload, b"abcdef".to_vec().into());
            let range = PackRange {
                offset: 1,
                length: 2,
            };
            assert_eq!(
                store.get_pack_ranges(&pack.info(), &[range], false),
                Err(ObjectStoreError::Integrity)
            );
        });
        assert!(req.contains("\r\nrange: bytes=1-2\r\n"));
    }
}

#[test]
fn missing_pack_delete_is_idempotent() {
    let request = serve(
        "404 Not Found",
        "",
        "<Error><Code>NoSuchKey</Code></Error>",
        |store| {
            let digest = layerfs_storage::port::ObjectKey::for_bytes(b"absent");
            store.delete_pack(digest).unwrap();
        },
    );
    assert!(request.starts_with("delete /sample/store/packs/"));
}

#[test]
fn empty_continuation_page_consumes_the_budget() {
    let body = "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>next</NextContinuationToken></ListBucketResult>";
    serve(
        "200 OK",
        "Content-Type: application/xml\r\n",
        body,
        |store| {
            assert_eq!(store.list_packs(1), Err(ObjectStoreError::PageLimit));
        },
    );
}
