//! Measure client-side memcpy using a synthetic worker and actual transport.
use layerfs_machine::route::{call, diagnostic_connect, read_frame, write_frame, Endpoint, Hello};
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::time::{Duration, Instant};

fn main() {
    let fixture = std::env::var("COPY_INPUT").unwrap();
    let body = std::fs::read(&fixture).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = Endpoint {
        address: listener.local_addr().unwrap(),
        secret: "fixture".to_string(),
    };
    let server = std::thread::spawn(move || {
        for i in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            let hello = read_frame(&mut socket).unwrap().unwrap();
            assert_eq!(hello.get_text("secret"), Some("fixture"));
            write_frame(&mut socket, &Hello::this_build().to_frame()).unwrap();
            let _request = read_frame(&mut socket).unwrap().unwrap();
            for key in if i == 2 {
                &["value"][..]
            } else {
                &["event", "value"][..]
            } {
                let data = SdkValue::Bytes(std::fs::read(&fixture).unwrap());
                write_frame(&mut socket, &SdkValue::map([(*key, data)])).unwrap();
            }
        }
    });
    let check = |value: SdkValue| match value {
        SdkValue::Bytes(b) => assert_eq!(b, body),
        _ => panic!("unexpected payload"),
    };
    let mut seen = 0;
    let answer = call(&endpoint, "store.call", SdkValue::Null, &mut |event| {
        check(event);
        seen += 1;
    })
    .unwrap();
    check(answer);
    assert_eq!(seen, 1);
    let connect =
        || diagnostic_connect(&endpoint, Instant::now() + Duration::from_secs(5)).unwrap();
    let answer = connect()
        .diagnose_store(
            SdkValue::Null,
            Some(Instant::now() + Duration::from_secs(5)),
            &mut |event| {
                check(event);
                seen += 1;
                Ok(())
            },
        )
        .unwrap();
    check(answer);
    assert_eq!(seen, 2);
    check(connect().ping().unwrap());
    server.join().unwrap();
}
