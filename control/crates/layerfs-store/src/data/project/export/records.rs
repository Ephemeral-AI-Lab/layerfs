//! The export's `tree::Record` parts: what the walk and its readers emit,
//! each part at most `2 MiB`, for the writer (here or in a worker).
use crate::data::project::init::tree::{header, Record};
use layerfs_content::{ContentError, ContentResult};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_store_service::lookup;
use std::io::Write;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Maximum size of one streamed `tree::Record` part (`2 MiB`).
pub(super) const PART_LIMIT: usize = 2 << 20;

/// Maximum size of one `Record::Write` piece (`256 KiB`).
const PIECE_LIMIT: usize = 256 << 10;

/// Smallest room left in a part worth filling before flushing (`64 KiB`).
const MIN_ROOM: usize = 64 << 10;

/// Where a finished part goes: its records, then the jobs whose last record
/// it holds.
pub(super) type Sink<'a> = dyn FnMut(Vec<u8>, &[u64]) -> Result<()> + 'a;

/// One producer's records, encoded into parts of at most [`PART_LIMIT`].
pub(super) struct Parts<'a, 'b> {
    bytes: Vec<u8>,
    /// The jobs whose last record is in the part being built.
    finished: Vec<u64>,
    /// The file streamed piece by piece, and the offset of its next piece.
    streamed: Option<(Vec<u8>, u64)>,
    /// A sink failure met while a file's stream wrote its pieces.
    error: Option<SdkRefusal>,
    sink: &'a mut Sink<'b>,
}

impl<'a, 'b> Parts<'a, 'b> {
    pub(super) fn new(sink: &'a mut Sink<'b>) -> Self {
        Self {
            bytes: Vec::new(),
            finished: Vec::new(),
            streamed: None,
            error: None,
            sink,
        }
    }

    pub(super) fn push(&mut self, record: Record<'_>) -> Result<()> {
        if !self.bytes.is_empty() && self.bytes.len() + record.size() > PART_LIMIT {
            self.flush_part()?;
        }
        record.encode(&mut self.bytes);
        if self.bytes.len() >= PART_LIMIT {
            self.flush_part()?;
        }
        Ok(())
    }

    /// `bytes` of the file at `rel`, from `offset`, as pieces in order.
    pub(super) fn write(&mut self, rel: &[u8], mut offset: u64, mut bytes: &[u8]) -> Result<()> {
        let fixed = header(rel) + 8 + 4;
        while !bytes.is_empty() {
            let mut room = PART_LIMIT.saturating_sub(self.bytes.len() + fixed);
            if room < MIN_ROOM.min(bytes.len()) {
                self.flush_part()?;
                room = PART_LIMIT.saturating_sub(fixed);
            }
            let take = bytes.len().min(PIECE_LIMIT).min(room.max(1));
            let (piece, rest) = bytes.split_at(take);
            self.push(Record::Write {
                path: rel,
                offset,
                bytes: piece,
            })?;
            offset += take as u64;
            bytes = rest;
        }
        Ok(())
    }

    /// Says the job of folder `folder` ends with the records emitted so far.
    pub(super) fn finished(&mut self, folder: u64) {
        self.finished.push(folder);
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        self.flush_part()
    }

    /// Writes the file at `rel` through `stream`, which writes its pieces
    /// into this buffer as it reads them.
    pub(super) fn stream(
        &mut self,
        rel: &[u8],
        stream: impl FnOnce(&mut Self) -> ContentResult<()>,
    ) -> Result<()> {
        self.streamed = Some((rel.to_vec(), 0));
        let read = stream(self);
        self.streamed = None;
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        read.map_err(|error| match error {
            ContentError::Io => refused("Failed", "writing exported file stream failed"),
            other => lookup::content(other),
        })
    }

    fn flush_part(&mut self) -> Result<()> {
        if !self.bytes.is_empty() || !self.finished.is_empty() {
            let part = std::mem::take(&mut self.bytes);
            (self.sink)(part, &self.finished)?;
            self.finished.clear();
        }
        Ok(())
    }
}

impl Write for Parts<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Some((rel, offset)) = self.streamed.take() else {
            return Err(std::io::Error::other("no exported file is being streamed"));
        };
        match self.write(&rel, offset, buf) {
            Ok(()) => {
                self.streamed = Some((rel, offset + buf.len() as u64));
                Ok(buf.len())
            }
            Err(error) => {
                self.error = Some(error);
                Err(std::io::Error::other("export sink failed"))
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
