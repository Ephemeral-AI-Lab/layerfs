//! A large file with many scattered small edits holds its changed mapping pages
//! in the construction's memory: jobs on the Workspace's connection are those of
//! the captured runs and of the edit plan, many rows to a job.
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
fn scattered_edits_of_a_large_file_share_their_jobs() {
    // Whole cells, whose units start where the edit does, and a few bytes, which
    // lie inside the unit of their cell.
    for (shift, length) in [(0, BLOCK), (1_000, 100)] {
        scattered(shift, length);
    }
}
fn scattered(shift: usize, length: usize) {
    const EDITS: usize = 96;
    let base = noise(16 * 1024 * 1024);
    let case = Case::over(common::fixture_with(base.clone()));
    let mut expected = base;
    let mut edits = Vec::new();
    for index in 0..EDITS {
        let at = 11 * BLOCK + index * 41 * BLOCK + shift;
        let block = vec![index as u8; length];
        case.write(8, at as u64, &block);
        expected[at..at + length].copy_from_slice(&block);
        edits.push(Edit::overwrite(at as u64, (at + length) as u64));
    }
    let reader = case.captured();
    let scope = &Scope::default();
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
    let work = attempt.custody.work;
    assert_eq!(work.normalized_edits, EDITS as u64);
    // One pass finds the runs, 64 rows to a job; the other reads their bytes
    // until a job's 128 KiB have no room for one more row of 32 KiB. The first
    // one reads the bytes of a partly written cell too, with its mask.
    println!("run jobs: {work:?}");
    let blocks = (96 * 1024 / BLOCK) as u64;
    let rows = if length == BLOCK { 64 } else { blocks };
    assert!(
        work.normalization_steps <= EDITS as u64 / rows + 2,
        "{work:?}"
    );
    assert!(work.source_steps <= EDITS as u64 / blocks + 2, "{work:?}");
    // Every record job is the plan's: its context and its numbered edits, 64 to
    // a job, written once and read once. The edit itself has none.
    let jobs = scope.borrow().calls;
    println!("record jobs: {jobs} for {EDITS} edits");
    assert!(jobs <= 16, "{jobs} record jobs");
    case.release(attempt.custody, false);
}
