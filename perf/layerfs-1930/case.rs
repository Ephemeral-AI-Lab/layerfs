//! Build against each side's release libraries as described in conflicts.py.
use layerfs_content::merge::{Conflict, ConflictKind};
use layerfs_protocol::daemon::{Answer, ConflictReport, Reply};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::route::daemon::workspace::CommitReply;
use layerfs_workspace::machine::values;
use std::{hint::black_box, time::Instant};

fn round_trip(conflicts: &[Conflict]) -> (usize, SdkRefusal) {
    // Mirror dispatch::committed, including the existing full copy in both arms.
    #[cfg(totals)]
    let (conflict_count, markers_written) = ConflictReport::totals(conflicts);
    let report = ConflictReport {
        head: None,
        base: None,
        markers: false,
        #[cfg(totals)]
        conflict_count,
        #[cfg(totals)]
        markers_written,
        conflicts: conflicts.to_vec(),
        lww: vec![],
        written: vec![],
        truncated: false,
    };
    let answer = Answer {
        id: 1,
        reply: Reply::Conflict(Box::new(report)),
    };
    let bytes = answer.encode().unwrap();
    let Reply::Conflict(report) = Answer::decode(&bytes).unwrap().reply else {
        panic!("lost conflict");
    };
    let refusal = values::commit(&CommitReply::Conflict(report)).unwrap_err();
    (bytes.len(), refusal)
}

fn main() {
    let mut args = std::env::args()
        .skip(1)
        .map(|s| s.parse::<usize>().unwrap());
    let size = args.next().unwrap();
    let repeats = args.next().unwrap();
    // One kind per short path, all headers fit. The SDK can still limit details.
    let input: Vec<_> = (0..size)
        .map(|i| Conflict {
            path: format!("/src/{i:06}"),
            kind: if i % 2 == 0 {
                ConflictKind::Content
            } else {
                ConflictKind::Binary
            },
            hunks: vec![],
        })
        .collect();
    let start = Instant::now();
    for _ in 0..repeats {
        black_box(round_trip(black_box(&input)));
    }
    let elapsed = start.elapsed().as_nanos();
    let (bytes, refusal) = round_trip(&input);
    let next = refusal.detail.get("next").unwrap();
    assert_eq!(refusal.code, "Conflict");
    assert_eq!(
        next.get_int("conflicts_count"),
        (size > 20).then_some(size as i64)
    );
    assert_eq!(
        refusal.detail.get_int("markersWritten"),
        Some(size.div_ceil(2) as i64)
    );
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let kb = |key: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
    };
    println!("{elapsed} {bytes} {} {}", kb("VmHWM:"), kb("VmRSS:"));
    println!("{refusal:?}");
}
