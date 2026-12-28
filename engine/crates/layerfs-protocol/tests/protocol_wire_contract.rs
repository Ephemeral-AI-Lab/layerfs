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
fn control_magic_is_v2_request_and_v3_answer_and_rejects_old_versions() {
    let hello = Call {
        id: 11,
        request: Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }),
    };
    let encoded_call = hello.encode().unwrap();
    assert_eq!(&encoded_call[..5], b"LFSC\x02");
    assert_eq!(Call::decode(&encoded_call).unwrap(), hello);

    let mut old_call = encoded_call.clone();
    old_call[..5].copy_from_slice(b"LFSC\x01");
    assert!(
        Call::decode(&old_call).is_err(),
        "previous request magic LFSC\\x01 must be rejected"
    );

    let ended = Answer {
        id: 11,
        reply: Reply::SessionEnded,
    };
    let encoded_answer = ended.encode().unwrap();
    assert_eq!(&encoded_answer[..5], b"LFSA\x03");
    assert_eq!(Answer::decode(&encoded_answer).unwrap(), ended);

    let mut old_answer = encoded_answer.clone();
    old_answer[..5].copy_from_slice(b"LFSA\x02");
    assert!(
        Answer::decode(&old_answer).is_err(),
        "previous answer magic LFSA\\x02 must be rejected"
    );
}

#[test]
fn removed_cleanup_wire_tags_13_and_16_are_rejected() {
    let tok = token();
    for magic in [b"LFSC\x02", b"LFSC\x01"] {
        let mut call = prefix(magic, 1, 13);
        call.extend_from_slice(&tok.workspace.to_bytes());
        call.extend_from_slice(&tok.namespace.to_be_bytes());
        assert!(
            Call::decode(&call).is_err(),
            "wire request tag 13 must be rejected for {magic:?}"
        );
    }

    for magic in [b"LFSA\x03", b"LFSA\x02"] {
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
