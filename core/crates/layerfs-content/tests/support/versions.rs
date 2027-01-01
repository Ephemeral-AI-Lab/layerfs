//! A new version of a stored file from its complete bytes.

#![allow(dead_code)]

use layerfs_content::{
    construct_runs_with_predecessor, ConstructedFile, ConstructionCapacities, ConstructionPolicy,
    ContentResult, FileRun, FileRuns, FinalizedConsumer, PredecessorBase,
};
use layerfs_telemetry::timer::TimingScope;

/// Bytes as the run source the product's constructor reads.
struct Bytes<'a>(&'a [u8]);
impl FileRuns for Bytes<'_> {
    fn read_run(&mut self, output: &mut [u8]) -> ContentResult<FileRun> {
        let count = self.0.len().min(output.len());
        output[..count].copy_from_slice(&self.0[..count]);
        self.0 = &self.0[count..];
        Ok(match count {
            0 => FileRun::End,
            count => FileRun::Data(count),
        })
    }
}

/// Constructs `bytes` with the earlier version `base` offered to its chunks, as
/// a Commit of a fresh file does.
pub fn construct_version(
    policy: ConstructionPolicy,
    capacities: &ConstructionCapacities,
    bytes: &[u8],
    base: Option<PredecessorBase<'_>>,
    consumer: &mut dyn FinalizedConsumer,
    scope: TimingScope<'_>,
) -> ContentResult<ConstructedFile> {
    let source = &mut Bytes(bytes);
    construct_runs_with_predecessor(policy, capacities, source, base, consumer, scope)
        .map(|built| built.file)
}
