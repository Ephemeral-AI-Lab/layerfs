//! Acceptance checks for the upgraded daemon control wire magic and removal
//! of wire tags 13 and 16.
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{Answer, Call, HelloRequest, Reply, Request, WorkspaceToken};

fn prefix(magic: &[u8; 5], id: u64, tag: u8) -> Vec<u8> {
    let mut bytes = magic.to_vec();
    bytes.extend_from_slice(&id.to_be_bytes());
    bytes.push(tag);
    bytes
}

fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([0x22; 32]).unwrap(),
        namespace: 5,
    }
}

#[test]
fn control_magic_is_v5_request_and_v6_answer_and_rejects_old_versions() {
    let hello = Call {
        id: 11,
        request: Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }),
    };
    let encoded_call = hello.encode().unwrap();
    assert_eq!(&encoded_call[..5], b"LFSC\x05");
    assert_eq!(Call::decode(&encoded_call).unwrap(), hello);

    let mut old_call = encoded_call.clone();
    old_call[..5].copy_from_slice(b"LFSC\x04");
    assert!(
        Call::decode(&old_call).is_err(),
        "previous request magic LFSC\\x04 must be rejected"
    );

    let ended = Answer {
        id: 11,
        reply: Reply::SessionEnded,
    };
    let encoded_answer = ended.encode().unwrap();
    assert_eq!(&encoded_answer[..5], b"LFSA\x06");
    assert_eq!(Answer::decode(&encoded_answer).unwrap(), ended);

    let mut old_answer = encoded_answer.clone();
    old_answer[..5].copy_from_slice(b"LFSA\x05");
    assert!(
        Answer::decode(&old_answer).is_err(),
        "previous answer magic LFSA\\x05 must be rejected"
    );
}

#[test]
fn removed_cleanup_wire_tags_13_and_16_are_rejected() {
    let tok = token();
    for magic in [b"LFSC\x05", b"LFSC\x04", b"LFSC\x03"] {
        let mut call = prefix(magic, 1, 13);
        call.extend_from_slice(&tok.workspace.to_bytes());
        call.extend_from_slice(&tok.namespace.to_be_bytes());
        assert!(
            Call::decode(&call).is_err(),
            "wire request tag 13 must be rejected for {magic:?}"
        );
    }

    for magic in [b"LFSA\x06", b"LFSA\x05", b"LFSA\x04"] {
        for state in 1u8..=4 {
            let mut answer = prefix(magic, 1, 16);
            answer.extend_from_slice(&tok.workspace.to_bytes());
            answer.extend_from_slice(&tok.namespace.to_be_bytes());
            answer.push(state);
            assert!(
                Answer::decode(&answer).is_err(),
                "wire reply tag 16 (state {state}) must be rejected for {magic:?}"
            );
        }
    }
}

#[test]
fn destructive_unmount_requires_the_new_operation() {
    let call = Call {
        id: 1,
        request: Request::RevokeForUnmount(token()),
    };
    let mut encoded = call.encode().unwrap();
    assert_eq!(Call::decode(&encoded).unwrap(), call);
    assert_eq!(encoded[13], 30);
    for tag in [4, 11, 27] {
        encoded[13] = tag;
        assert!(Call::decode(&encoded).is_err());
    }
}

#[test]
fn revocation_and_pending_cleanup_have_distinct_receipts() {
    let call = Call {
        id: 1,
        request: Request::RevokeForUnmount(token()),
    };
    let mut bytes = call.encode().unwrap();
    assert_eq!(bytes[13], 30);
    let mut obsolete = bytes.clone();
    obsolete[13] = 28;
    assert!(Call::decode(&obsolete).is_err());
    // Retired request tags 1 (bind-only Mount), 9 (Attach), and 31 (ReleaseUnattached)
    // are never reused and are rejected on decode.
    for retired in [1u8, 9, 31] {
        let mut old = bytes.clone();
        old[13] = retired;
        assert!(
            Call::decode(&old).is_err(),
            "retired tag {retired} must be rejected"
        );
    }
    assert_eq!(Call::decode(&bytes).unwrap(), call);
    bytes.pop();
    assert!(Call::decode(&bytes).is_err());
    let detach = Call {
        id: 2,
        request: Request::DetachRevoked(token(), u64::MAX),
    };
    let mut encoded = detach.encode().unwrap();
    assert_eq!(Call::decode(&encoded).unwrap(), detach);
    encoded.pop();
    assert!(Call::decode(&encoded).is_err());
    for reply in [
        Reply::Revoked(token(), u64::MAX),
        Reply::UnmountPending(token(), layerfs_protocol::daemon::CommitKnowledge::Unknown),
    ] {
        let answer = Answer { id: 1, reply };
        let mut bytes = answer.encode().unwrap();
        assert_eq!(Answer::decode(&bytes).unwrap(), answer);
        bytes.pop();
        assert!(Answer::decode(&bytes).is_err());
    }
}

#[test]
fn commit_text_flags_and_field_order_are_stable() {
    use layerfs_protocol::daemon::CommitControl;

    let token = token();
    let call = Call {
        id: 42,
        request: Request::Commit(
            CommitControl {
                token,
                force: true,
                message: Some(String::new()),
                caller: Some("abc".into()),
                expected: None,
            },
            None,
        ),
    };
    let mut bytes = prefix(b"LFSC\x05", call.id, 2);
    bytes.push(0); // no attempt
    bytes.extend_from_slice(&token.workspace.to_bytes());
    bytes.extend_from_slice(&token.namespace.to_be_bytes());
    bytes.push(1); // force
    let message = bytes.len();
    bytes.extend_from_slice(b"\x01\x00\x00\x01\x00\x03abc\x00");
    assert_eq!(call.encode().unwrap(), bytes);
    assert_eq!(Call::decode(&bytes).unwrap(), call);
    for flag in [message, message + 3] {
        let mut invalid = bytes.clone();
        invalid[flag] = 2;
        assert!(Call::decode(&invalid).is_err());
    }
}
