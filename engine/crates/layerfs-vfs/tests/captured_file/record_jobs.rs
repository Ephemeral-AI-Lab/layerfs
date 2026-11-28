//! A large file with many scattered small edits keeps its edit records in the
//! construction's bounded memory: record jobs on the Workspace's connection
//! follow the edits, not the draft records the edit reads and rewrites.
use crate::captured_support::*;
use crate::common;
use layerfs_content::Edit;

const BLOCK: usize = 4096;

/// Pseudo-random bytes, so the base has many distinct chunks and pages.
fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x2545_F491_4F6C_DD1D_u64;
    let mut bytes = Vec::with_capacity(length + 8);
    while bytes.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(length);
    bytes
}

#[test]
fn scattered_edits_of_a_large_file_cost_a_few_record_jobs_each() {
    const EDITS: usize = 96;
    let base = noise(16 * 1024 * 1024);
    let case = Case::over(common::fixture_with(base.clone()));
    let mut expected = base;
    let mut edits = Vec::new();
    for index in 0..EDITS {
        let at = 11 * BLOCK + index * 41 * BLOCK;
        let block = vec![index as u8; BLOCK];
        case.write(8, at as u64, &block);
        expected[at..at + BLOCK].copy_from_slice(&block);
        edits.push(Edit::overwrite(at as u64, (at + BLOCK) as u64));
    }
    let (reader, scope) = case.captured(93);
    let attempt = case.construct(reader, scope, 8);
    let result = attempt.result.as_ref().unwrap();
    case.oracle(
        result.root,
        &expected,
        Some(&Model {
            root: attempt.custody.file.as_ref().unwrap().root(),
            base: expected.len() as u64,
            bytes: expected.clone(),
            edits,
        }),
    );
    assert_eq!(attempt.custody.work.normalized_edits, EDITS as u64);
    // Every record job: the plan's numbered edits and context, and the edit
    // engine's. A few per edit, however many draft records each edit visits.
    let jobs = attempt.custody.records.work.calls;
    println!("record jobs: {jobs} for {EDITS} edits");
    assert!(jobs <= 6 * EDITS as u64 + 32, "{jobs} record jobs");
    case.release(attempt.custody, false);
}
