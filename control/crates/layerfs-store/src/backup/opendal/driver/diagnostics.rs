//! Each diagnostic step spends one absolute budget, including body I/O.
use super::{remote, transport, OpenDalDriver, RemoteError, Result};
use futures_util::TryStreamExt;
use std::future::Future;
use std::time::Instant;

impl OpenDalDriver {
    fn within<T>(&self, until: Instant, task: impl Future<Output = Result<T>>) -> Result<T> {
        if Instant::now() >= until {
            return Err(RemoteError::Cancelled);
        }
        self.runtime.block_on(async {
            tokio::time::timeout_at(until.into(), task)
                .await
                .map_err(|_| RemoteError::Uncertain("bucket deadline expired".into()))?
        })
    }

    pub fn diagnostic_list(&self, until: Instant) -> Result<()> {
        self.within(until, async {
            let op = transport::listing(&self.op, 1);
            let mut page = op.lister_with("").limit(1).await.map_err(remote)?;
            page.try_next().await.map_err(remote)?;
            Ok(())
        })
    }

    pub(crate) fn full_key(&self, name: &str) -> String {
        format!("{}{name}", self.op.info().root().trim_start_matches('/'))
    }

    fn version(&self, meta: &opendal_core::Metadata) -> Option<String> {
        let cap = self.op.info().capability();
        meta.version()
            .filter(|v| {
                !v.is_empty()
                    && *v != "null"
                    && cap.read_with_version()
                    && cap.delete_with_version()
            })
            .map(str::to_owned)
    }

    pub(crate) fn create_probe(
        &self,
        name: &str,
        token: &str,
        until: Instant,
    ) -> Result<Option<String>> {
        if !self.op.info().capability().write_with_if_not_exists() {
            return Err(RemoteError::Unsupported("conditional creation".into()));
        }
        self.within(until, async {
            let meta = self
                .op
                .write_with(name, token.to_owned())
                .if_not_exists(true)
                .user_metadata([(self.wire_key("layerfs-doctor"), token.to_owned())])
                .await
                .map_err(remote)?;
            Ok(self.version(&meta))
        })
    }

    pub(crate) fn verify_probe(
        &self,
        name: &str,
        token: &str,
        version: Option<&str>,
        until: Instant,
    ) -> Result<Option<String>> {
        self.within(until, async {
            let mut request = self.op.reader_with(name);
            if let Some(v) = version {
                request = request.version(v);
            }
            let reader = request.await.map_err(remote)?;
            let mut stream = reader.clone().into_stream(..).await.map_err(remote)?;
            let mut expected = token.as_bytes();
            let mismatch =
                || RemoteError::Integrity("diagnostic bytes, metadata or version differ".into());
            while let Some(buf) = stream.try_next().await.map_err(remote)? {
                for part in buf {
                    expected = expected.strip_prefix(part.as_ref()).ok_or_else(mismatch)?;
                }
            }
            if !expected.is_empty() {
                return Err(mismatch());
            }
            let meta = match reader.metadata() {
                Some(meta) if meta.user_metadata().is_some() => meta.clone(),
                _ => {
                    let mut stat = self.op.stat_with(name);
                    if let Some(v) = version {
                        stat = stat.version(v);
                    }
                    stat.await.map_err(remote)?
                }
            };
            if self
                .metadata(&meta)
                .get("layerfs-doctor")
                .map(String::as_str)
                != Some(token)
                || version.zip(meta.version()).is_some_and(|(a, b)| a != b)
            {
                return Err(mismatch());
            }
            Ok(self.version(&meta))
        })
    }

    pub(crate) fn delete_probe(
        &self,
        name: &str,
        version: Option<&str>,
        until: Instant,
    ) -> Result<()> {
        self.within(until, async {
            let mut delete = self.op.delete_with(name);
            if let Some(v) = version {
                delete = delete.version(v);
            }
            delete.await.map_err(remote)
        })
    }
}
