//! Acceptance checks for `version_refusal`: readable `hello:version` refusal
//! frames emitted for mismatched control protocol versions.
use layerfs_protocol::daemon::{
    version_refusal, Answer, Call, ControlCode, HelloRequest, Reply, Request,
};

#[test]
fn version_refusal_answers_other_versions_with_readable_hello_version_refusal() {
    let mut old_hello = Call {
        id: 42,
        request: Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }),
    }
    .encode()
    .unwrap();
    old_hello[4] = 1;

    let bytes = version_refusal(&old_hello).expect("mismatched LFSC\\x01 frame gets a refusal");
    assert_eq!(&bytes[..5], b"LFSA\x03");
    let answer = Answer::decode(&bytes).unwrap();
    assert_eq!(answer.id, 42);
    let Reply::Refused(refusal) = answer.reply else {
        panic!("expected Reply::Refused, got {:?}", answer.reply);
    };
    assert_eq!(refusal.code, ControlCode::Failed);
    assert_eq!(refusal.phase, "hello:version");
    assert!(
        refusal.detail.contains("another LayerFS build") || refusal.detail.contains("protocol"),
        "expected readable version mismatch detail: {:?}",
        refusal.detail
    );

    let mut future_hello = old_hello.clone();
    future_hello[4] = 9;
    let future_bytes = version_refusal(&future_hello).expect("unknown LFSC version gets a refusal");
    let future_answer = Answer::decode(&future_bytes).unwrap();
    assert_eq!(future_answer.id, 42);
    assert!(matches!(
        future_answer.reply,
        Reply::Refused(ref r) if r.code == ControlCode::Failed && r.phase == "hello:version"
    ));
}

#[test]
fn version_refusal_ignores_current_protocol_and_non_control_frames() {
    let current = Call {
        id: 7,
        request: Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }),
    }
    .encode()
    .unwrap();
    assert_eq!(version_refusal(&current), None);
    assert_eq!(version_refusal(b"HTTP/1.1 200 OK"), None);
    assert_eq!(version_refusal(b"LFSC\x01"), None);
}
