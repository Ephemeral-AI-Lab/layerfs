//! The one local writer: applies streamed records strictly into staging,
//! counts them and emits `prepare`, `export` and `finalize` progress, each
//! `{ phase, done, total }`: `done` the bytes written so far, `total` the
//! pinned node's recorded logical bytes (once per path for hard links),
//! raised to `done` when the export writes more, and the bytes written at
//! `finalize` (below the estimate when hidden paths were skipped).
use crate::data::project::init::staged;
use crate::data::project::init::tree::{Reader, Record};
use crate::Result;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, stopped};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;
use std::time::{Duration, Instant};

use super::destination::{check_entry_destination, StagingGuard, StagingOwner};
use super::walk::Counts;

/// The least time between two `export` progress events: at most five a
/// second however fast entries are written, so the event count follows
/// time, not bytes or entries.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// Local writer and throttled progress emitter for `prepare`, `export` and
/// `finalize`.
pub(super) struct LocalWriter {
    guard: StagingGuard,
    staged: staged::Writer,
    files: u64,
    directories: u64,
    symlinks: u64,
    bytes: u64,
    /// The estimate `total` starts from; `None` for a folder below the root,
    /// or from a worker that sent none, whose events then carry a null
    /// `total` until `finalize`.
    total: Option<u64>,
    /// The one file or symlink exported, by its name in staging; `None`
    /// when the staging folder itself becomes the destination.
    entry: Option<Vec<u8>>,
    last_emit: Instant,
    emitted_final_counts: bool,
}

impl LocalWriter {
    pub(super) fn start(
        context: &mut Events<'_>,
        owner: StagingOwner<'_>,
        dest: &Path,
        total: Option<u64>,
        entry: Option<Vec<u8>>,
    ) -> Result<Self> {
        if let Some(name) = &entry {
            // it may come from another machine, and is joined to the staging
            // folder's path
            if !staged::plain(name) {
                let name = String::from_utf8_lossy(name);
                return Err(failed(format_args!("an entry name {name:?} is not plain")));
            }
            check_entry_destination(dest)?;
        }
        let guard = StagingGuard::create(owner, dest)?;
        let staged = staged::Writer::open(guard.path(), true)?;
        let mut writer = Self {
            // one file or symlink leaves the staging folder on its own
            staged: match entry {
                Some(_) => staged,
                None => staged.renamed_to(dest),
            },
            guard,
            files: 0,
            directories: 0,
            symlinks: 0,
            bytes: 0,
            total,
            entry,
            last_emit: Instant::now(),
            emitted_final_counts: false,
        };
        writer.emit_phase(context, "prepare", SdkValue::Null);
        writer.emit_export(context);
        Ok(writer)
    }

    fn emit_phase(&self, context: &mut Events<'_>, phase: &str, done: SdkValue) {
        context.progress(self.phase_event(phase, done));
    }

    /// One progress event of the public shape, `{ phase, done, total }`:
    /// `done` is the bytes written so far (none while preparing); `total`
    /// is the estimate, never below `done`.
    fn phase_event(&self, phase: &str, done: SdkValue) -> SdkValue {
        let total = self.total.map_or(SdkValue::Null, |total| {
            SdkValue::Int(i64::try_from(total.max(self.bytes)).unwrap_or(i64::MAX))
        });
        SdkValue::map([
            ("phase", SdkValue::text(phase)),
            ("done", done),
            ("total", total),
        ])
    }

    fn emit_export(&mut self, context: &mut Events<'_>) {
        self.emit_phase(context, "export", SdkValue::Int(self.bytes as i64));
        self.last_emit = Instant::now();
        self.emitted_final_counts = true;
    }

    fn maybe_emit_export(&mut self, context: &mut Events<'_>) {
        self.emitted_final_counts = false;
        if self.last_emit.elapsed() >= PROGRESS_INTERVAL {
            self.emit_export(context);
        }
    }

    pub(super) fn write_part(&mut self, context: &mut Events<'_>, part: &[u8]) -> Result<()> {
        let mut reader = Reader::new(part);
        while let Some(record) = reader.next_record()? {
            self.staged.write(record)?;
            match record {
                Record::Directory { .. } => {
                    self.directories += 1;
                    self.maybe_emit_export(context);
                }
                Record::Write { offset, bytes, .. } => {
                    if offset == 0 {
                        self.files += 1;
                    }
                    self.bytes += bytes.len() as u64;
                    self.maybe_emit_export(context);
                }
                Record::Link { .. } => {
                    self.symlinks += 1;
                    self.maybe_emit_export(context);
                }
                Record::Meta { .. } => {}
            }
        }
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        context: &mut Events<'_>,
        dest: &Path,
        expected: Counts,
    ) -> Result<Counts> {
        if self.files != expected.files
            || self.directories != expected.directories
            || self.symlinks != expected.symlinks
            || self.bytes != expected.bytes
        {
            return Err(failed(format_args!(
                    "exported counts ({} files, {} directories, {} symlinks, {} bytes) do not match snapshot ({} files, {} directories, {} symlinks, {} bytes)",
                    self.files,
                    self.directories,
                    self.symlinks,
                    self.bytes,
                    expected.files,
                    expected.directories,
                    expected.symlinks,
                    expected.bytes,
                ),
            ));
        }
        if !self.emitted_final_counts {
            self.emit_export(context);
        }
        // `finalize` is the last event and means the folder is in place: a
        // publish that fails emits none
        if context.stopped() {
            return Err(stopped(Some("export"), false, None));
        }
        // the last event's total is exact: the bytes written
        self.total = Some(self.bytes);
        let finalize = self.phase_event("finalize", SdkValue::Int(self.bytes as i64));
        match self.entry.take() {
            Some(name) => self.guard.publish_entry(&name, dest)?,
            None => self.guard.publish(dest)?,
        }
        context.progress(finalize);
        Ok(expected)
    }
}
