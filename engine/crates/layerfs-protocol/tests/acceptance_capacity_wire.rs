//! Independent acceptance checks for the trimmed capacity model and phase wire.
use layerfs_protocol::daemon::{Answer, CapacityModel, DaemonBuild, DaemonPhase, StoreSession};
use layerfs_protocol::sdk::SdkValue;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn build() -> DaemonBuild {
    DaemonBuild {
        stamp: format!("{COMMIT}:clean"),
        sha256: std::array::from_fn(|i| i as u8),
    }
}

fn blob(text: &str) -> Vec<u8> {
    let mut bytes = (text.len() as u16).to_be_bytes().to_vec();
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

fn hello_answer_with_phase(phase: u8) -> Vec<u8> {
    let mut bytes = b"LFSA\x04".to_vec();
    bytes.extend_from_slice(&5u64.to_be_bytes());
    bytes.push(8);
    bytes.extend_from_slice(&[9; 32]);
    bytes.push(phase);
    for text in ["3.50.4", "postgresql/17.6"] {
        bytes.extend_from_slice(&blob(text));
    }
    bytes.push(StoreSession::Open as u8);
    bytes.extend_from_slice(&blob(&build().to_text()));
    bytes
}

#[test]
fn capacity_model_round_trips_only_open_and_limit() {
    let current = SdkValue::map([("open", SdkValue::Int(7)), ("limit", SdkValue::Int(32))]);
    let model = CapacityModel::parse(&current);
    let encoded = model.to_sdk();
    let SdkValue::Map(fields) = &encoded else {
        panic!("capacity is not a map: {encoded:?}");
    };
    let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, vec!["open", "limit"], "{encoded:?}");
    assert_eq!(encoded.get_int("open"), Some(7), "{encoded:?}");
    assert_eq!(encoded.get_int("limit"), Some(32), "{encoded:?}");
    assert_eq!(encoded, current);
    for gone in [
        "admission",
        "retained",
        "pool_vacant",
        "pool_running",
        "reserved_vacant",
        "reserved_running",
    ] {
        assert!(
            encoded.get(gone).is_none(),
            "{gone} still present in {encoded:?}"
        );
    }

    let empty = CapacityModel::default().to_sdk();
    let SdkValue::Map(fields) = &empty else {
        panic!("capacity is not a map: {empty:?}");
    };
    let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, vec!["open", "limit"], "{empty:?}");
    assert_eq!(empty.get_int("open"), Some(0));
    assert_eq!(empty.get_int("limit"), Some(0));

    let legacy = SdkValue::map([
        (
            "admission",
            SdkValue::map([
                ("pool_vacant", SdkValue::Int(0)),
                ("pool_running", SdkValue::Int(8)),
                ("reserved_vacant", SdkValue::Int(1)),
                ("reserved_running", SdkValue::Int(0)),
            ]),
        ),
        (
            "retained",
            SdkValue::map([
                ("limit", SdkValue::Int(64)),
                ("ttl_ms", SdkValue::Int(300_000)),
                ("count", SdkValue::Int(2)),
                ("failures", SdkValue::List(vec![])),
            ]),
        ),
    ]);
    let parsed = CapacityModel::parse(&legacy);
    let reencoded = parsed.to_sdk();
    let SdkValue::Map(fields) = &reencoded else {
        panic!("capacity is not a map: {reencoded:?}");
    };
    let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, vec!["open", "limit"], "{reencoded:?}");
    assert_eq!(reencoded.get_int("open"), Some(0));
    assert_eq!(reencoded.get_int("limit"), Some(0));
}

#[test]
fn reserved_recovery_is_recognized_and_unknown_phases_are_rejected() {
    let valid = hello_answer_with_phase(DaemonPhase::ControlReady as u8);
    let decoded = Answer::decode(&valid).unwrap();
    match decoded.reply {
        layerfs_protocol::daemon::Reply::Hello(status) => {
            assert_eq!(status.phase, DaemonPhase::ControlReady);
        }
        other => panic!("unexpected reply: {other:?}"),
    }
    let recovery = hello_answer_with_phase(5);
    assert!(matches!(
        Answer::decode(&recovery).unwrap().reply,
        layerfs_protocol::daemon::Reply::Hello(status) if status.phase == DaemonPhase::Recovery
    ));
    for byte in [6u8, 255] {
        let bytes = hello_answer_with_phase(byte);
        assert!(
            Answer::decode(&bytes).is_err(),
            "phase byte {byte} was accepted"
        );
    }
}
