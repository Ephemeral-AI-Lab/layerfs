//! A live exec's tee (#1193): when its caller falls behind (the bounded
//! queue fills) every byte still reaches it once and in order, the rest
//! read back from the spool once the command's streams closed, whether the
//! stream stayed inline or spilled to its file; a caller that went away
//! gets nothing more, and the spool keeps the whole stream for the answer.
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::exec::live::{Tee, DEPTH};
use layerfs_sandbox::exec::output::{fields, Spool, INLINE};
use std::io::Write;
use std::sync::mpsc::sync_channel;

/// The backend's read window: what one tee write carries at most.
const WINDOW: usize = 8 * 1024;

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Writes `data` through a live tee whose caller reads nothing while the
/// command runs, so the queue fills and the stream falls behind; then the
/// caller reads while the tee sends the rest. Answers what the caller got.
fn behind(data: &[u8]) -> Vec<u8> {
    assert!(data.len() > DEPTH * WINDOW, "the queue must fill");
    let (queue, received) = sync_channel(DEPTH);
    let mut tee = Tee::new(Spool::new(None), "stdout", Some(queue));
    for piece in data.chunks(WINDOW) {
        tee.write_all(piece).unwrap();
    }
    // the receiving side ends once every sender is gone: the tee drops its
    // queue when it has sent the rest
    let caller = std::thread::spawn(move || {
        let mut got = Vec::new();
        for event in received {
            assert_eq!(event.get_text("stream"), Some("stdout"));
            match event.get("bytes") {
                Some(SdkValue::Bytes(bytes)) => got.extend_from_slice(bytes),
                other => panic!("an output event carries bytes: {other:?}"),
            }
        }
        got
    });
    tee.finish().unwrap();
    caller.join().unwrap()
}

#[test]
fn a_caller_that_fell_behind_gets_every_byte_once_from_an_inline_stream() {
    let data = pattern(INLINE * 3 / 4);
    assert_eq!(behind(&data), data);
}

#[test]
fn a_caller_that_fell_behind_gets_every_byte_once_from_a_spilled_stream() {
    let data = pattern(3 * INLINE + 12_345);
    assert_eq!(behind(&data), data);
}

#[test]
fn a_caller_that_went_away_leaves_the_whole_stream_in_the_spool() {
    let data = pattern(100_000);
    let (queue, received) = sync_channel(DEPTH);
    drop(received);
    let mut stdout = Tee::new(Spool::new(None), "stdout", Some(queue));
    for piece in data.chunks(WINDOW) {
        stdout.write_all(piece).unwrap();
    }
    let stdout = stdout.finish().unwrap();
    let answer = fields(stdout, Spool::new(None)).unwrap();
    let field = |name: &str| answer.iter().find(|(n, _)| *n == name).map(|(_, v)| v);
    assert_eq!(field("stdout"), Some(&SdkValue::Bytes(data.clone())));
    assert_eq!(
        field("stdoutBytes"),
        Some(&SdkValue::Int(data.len() as i64))
    );
}
