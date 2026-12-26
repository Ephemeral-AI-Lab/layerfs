//! Synchronous bucket operations over one explicitly configured OpenDAL operator.
mod diagnostics;
use super::transport;

use crate::backup::bucket::driver::{self, check_metadata, check_name, open_span, MAX_LIST_PAGES};
use crate::backup::bucket::error::local;
use crate::backup::bucket::{progress, Driver, Limits, Listed, Metadata, RemoteError, Span, Stat};
use crate::backup::providers::s3::{MAX_PART, MAX_PARTS};
use futures_util::TryStreamExt;
use opendal_core::Operator;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::runtime::Runtime;
use transport::remote;

type Result<T> = std::result::Result<T, RemoteError>;

// block_on polls the operation on the transfer thread, preserving its progress
// and stop scopes. A diagnostic deadline must not wait for DNS workers to exit.
static RUNTIME: LazyLock<std::io::Result<Runtime>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
});

pub struct OpenDalDriver {
    op: Operator,
    runtime: &'static Runtime,
    limits: Limits,
    part_size: u64,
}

impl OpenDalDriver {
    pub(crate) fn new(
        builder: impl opendal_core::Builder,
        prefix: &str,
        limits: Limits,
        part_size: u64,
        connect: Duration,
        read: Duration,
    ) -> Result<Self> {
        if !prefix.is_empty() {
            check_name(prefix)?;
        }
        limits.validate()?;
        let op = transport::operator(builder, connect, read)?;
        let cap = op.info().capability();
        if !(cap.read()
            && cap.stat()
            && cap.write()
            && cap.write_can_empty()
            && cap.write_can_multi()
            && cap.write_with_user_metadata()
            && cap.delete()
            && cap.list()
            && cap.list_with_recursive())
        {
            return Err(RemoteError::Unsupported(
                "incomplete backup capabilities".into(),
            ));
        }
        let runtime = RUNTIME
            .as_ref()
            .map_err(|_| RemoteError::Local("bucket runtime".into()))?;
        Ok(Self {
            op,
            runtime,
            limits,
            part_size,
        })
    }

    // Azure requires identifier-like keys. Driver keys cannot contain '_'.
    fn wire_key(&self, key: &str) -> String {
        if self.op.info().scheme() == "azblob" {
            format!("lf_{}", key.replace('-', "_"))
        } else {
            key.to_owned()
        }
    }

    fn metadata(&self, meta: &opendal_core::Metadata) -> Metadata {
        let azure = self.op.info().scheme() == "azblob";
        meta.user_metadata()
            .into_iter()
            .flatten()
            .map(|(key, value)| {
                let key = match key.strip_prefix("lf_") {
                    Some(rest) if azure => rest.replace('_', "-"),
                    _ => key.to_owned(),
                };
                (key, value.to_owned())
            })
            .collect()
    }
}

fn modified(meta: &opendal_core::Metadata) -> Option<u64> {
    meta.last_modified()?
        .into_inner()
        .as_millisecond()
        .try_into()
        .ok()
}

impl driver::sealed::Sealed for OpenDalDriver {}

impl Driver for OpenDalDriver {
    fn limits(&self) -> Limits {
        self.limits
    }

    fn upload_file(
        &self,
        name: &str,
        path: &Path,
        span: Option<Span>,
        metadata: &Metadata,
    ) -> Result<()> {
        check_name(name)?;
        check_metadata(metadata)?;
        progress::check_stop()?;
        let (mut file, span) = open_span(path, span)?;
        let bytes = span.length;
        let max = self.limits.max_file;
        if bytes > max {
            return Err(RemoteError::TooLarge { bytes, max });
        }
        let size = self
            .part_size
            .max(bytes.div_ceil(MAX_PARTS).next_multiple_of(1 << 20));
        let chunk = usize::try_from(size)
            .ok()
            .filter(|_| size <= MAX_PART.min(self.limits.max_request))
            .ok_or_else(|| RemoteError::TooLarge { bytes, max })?;
        file.seek(SeekFrom::Start(span.offset))
            .map_err(|e| local("seek upload source", e))?;
        let mut writer = self.runtime.block_on(async {
            self.op
                .writer_with(name)
                .chunk(chunk)
                .user_metadata(metadata.iter().map(|(k, v)| (self.wire_key(k), v.clone())))
                .await
                .map_err(remote)
        })?;
        let result = self.runtime.block_on(async {
            let mut remaining = bytes;
            while remaining != 0 {
                progress::check_stop()?;
                let n = remaining.min(1 << 20);
                let mut buffer = vec![0; n as usize];
                file.read_exact(&mut buffer)
                    .map_err(|e| local("read upload source", e))?;
                progress::check_stop()?;
                writer.write(buffer).await.map_err(remote)?;
                remaining -= n;
                progress::add(n);
            }
            progress::check_stop()?;
            writer.close().await.map_err(remote)?;
            Ok(())
        });
        if result.is_err() {
            // Cleanup cannot establish whether a lost completion committed.
            progress::unstoppable(|| {
                let _ = self.runtime.block_on(writer.abort());
            });
        }
        result
    }

    fn download_file(&self, name: &str, span: Option<Span>, out: &mut dyn Write) -> Result<u64> {
        check_name(name)?;
        progress::check_stop()?;
        self.runtime.block_on(async {
            let reader = self.op.reader(name).await.map_err(remote)?;
            let mut stream = match span {
                Some(Span { offset, length }) => {
                    let end = offset
                        .checked_add(length)
                        .filter(|_| length != 0)
                        .ok_or_else(|| RemoteError::Invalid("empty or overflowing range".into()))?;
                    reader.into_stream(offset..end).await
                }
                None => reader.into_stream(..).await,
            }
            .map_err(remote)?;
            let mut written = 0;
            loop {
                progress::check_stop()?;
                let Some(buffer) = stream.try_next().await.map_err(remote)? else {
                    break;
                };
                for bytes in buffer {
                    progress::check_stop()?;
                    written += bytes.len() as u64;
                    if span.is_some_and(|s| written > s.length) {
                        return Err(RemoteError::Integrity("oversized range".into()));
                    }
                    out.write_all(&bytes)
                        .map_err(|e| local("write download", e))?;
                    // pieces::Hashing counts each byte accepted by the destination.
                }
            }
            if span.is_some_and(|s| written != s.length) {
                return Err(RemoteError::Integrity("short range".into()));
            }
            Ok(written)
        })
    }

    fn stat(&self, name: &str) -> Result<Option<Stat>> {
        check_name(name)?;
        progress::check_stop()?;
        match self.runtime.block_on(self.op.stat(name)).map_err(remote) {
            Ok(meta) => Ok(Some(Stat {
                bytes: meta.content_length(),
                metadata: self.metadata(&meta),
                modified: modified(&meta),
            })),
            Err(RemoteError::Missing) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn delete(&self, name: &str) -> Result<()> {
        check_name(name)?;
        progress::check_stop()?;
        match self.runtime.block_on(self.op.delete(name)).map_err(remote) {
            Err(RemoteError::Missing) => Ok(()),
            result => result,
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<Listed>> {
        if !prefix.is_empty() {
            check_name(prefix.trim_end_matches('/'))?;
        }
        progress::check_stop()?;
        self.runtime.block_on(async {
            let op = transport::listing(&self.op, MAX_LIST_PAGES);
            let mut entries = op
                .lister_with(prefix)
                .recursive(true)
                .limit(1000)
                .await
                .map_err(remote)?;
            let mut files = Vec::new();
            while let Some(entry) = entries.try_next().await.map_err(remote)? {
                progress::check_stop()?;
                let meta = entry.metadata();
                if meta.is_dir() {
                    continue;
                }
                if !entry.path().starts_with(prefix) {
                    return Err(RemoteError::Integrity("listing outside prefix".into()));
                }
                if files.len() == MAX_LIST_PAGES * 1000 {
                    return Err(RemoteError::Invalid("too many files in bucket".into()));
                }
                files.push(Listed {
                    name: entry.path().to_owned(),
                    bytes: meta.content_length(),
                    modified: modified(meta),
                    metadata: meta.user_metadata().map(|_| self.metadata(meta)),
                });
            }
            files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            Ok(files)
        })
    }
}
