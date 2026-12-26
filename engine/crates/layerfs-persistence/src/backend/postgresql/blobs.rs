//! Immutable payload objects. Only the non-secret namespace is recorded in SQL.
use crate::backend::error::BackendError;
use layerfs_storage::{
    location::{PackDomain, PackInfo},
    port::{GroupRead, GroupReadAnswer, PersistedPack, PersistenceError, Publication},
};
use std::{
    collections::HashSet,
    ops::Range,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

#[cfg(feature = "hybrid")]
mod opendal;
type Result<T> = std::result::Result<T, PersistenceError>;

/// Immutable bucket location and static credentials for a Hybrid Store.
#[derive(Clone, Eq, PartialEq)]
pub struct HybridBlobConfig {
    namespace: String,
    endpoint: String,
    bucket: String,
    prefix: String,
    region: String,
    access: String,
    secret: String,
    retention: Option<u32>,
}
impl std::fmt::Debug for HybridBlobConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridBlobConfig")
            .field("namespace", &self.namespace)
            .finish_non_exhaustive()
    }
}
impl HybridBlobConfig {
    /// Decode the private setup record shared by local and daemon opens.
    /// Each line is one field. No credentials are allowed in either URL.
    pub fn from_private_record(value: &str) -> Result<Self> {
        if value.len() > 4096 || value.contains('\0') {
            return Err(PersistenceError::Malformed);
        }
        let mut lines = value.lines();
        let mut field = || {
            lines
                .next()
                .filter(|s| !s.is_empty())
                .ok_or(PersistenceError::Malformed)
        };
        let mut config = Self::new(field()?, field()?, field()?, field()?, field()?)?;
        if let Some(retain) = lines.next() {
            config.retention = Some(retain.parse().map_err(|_| PersistenceError::Malformed)?);
        }
        if lines.next().is_some() {
            return Err(PersistenceError::Malformed);
        }
        Ok(config)
    }
    /// S3, MinIO or R2 bucket URL with an optional prefix. The endpoint
    /// (origin only) and signing region are explicit, non-secret settings.
    pub fn new(
        url: &str,
        endpoint: &str,
        region: &str,
        access: &str,
        secret: &str,
    ) -> Result<Self> {
        let (scheme, resource) = url.split_once("://").ok_or(PersistenceError::Malformed)?;
        let (bucket, prefix) = resource.split_once('/').unwrap_or((resource, ""));
        let valid = |s: &str| {
            !s.is_empty()
                && !matches!(s, "." | "..")
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        };
        let Some(host) = endpoint
            .strip_prefix("https://")
            .or_else(|| endpoint.strip_prefix("http://"))
        else {
            return Err(PersistenceError::Malformed);
        };
        if !matches!(scheme, "s3" | "minio" | "r2")
            || !valid(bucket)
            || !valid(region)
            || (!prefix.is_empty() && !prefix.split('/').all(valid))
            || host.is_empty()
            || !host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-:".contains(&c))
            || access.is_empty()
            || secret.is_empty()
        {
            return Err(PersistenceError::Malformed);
        }
        Ok(Self {
            namespace: format!("{scheme}://{bucket}/{prefix}?endpoint={endpoint}&region={region}"),
            endpoint: endpoint.into(),
            bucket: bucket.into(),
            prefix: prefix.into(),
            region: region.into(),
            access: access.into(),
            secret: secret.into(),
            retention: None,
        })
    }
    /// Opt in only when this covers the full backup/PITR horizon.
    pub fn with_retention_seconds(mut self, seconds: u32) -> Self {
        self.retention = Some(seconds);
        self
    }
    /// Credential-free identity pinned by the catalog.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
    pub(crate) fn retention(&self) -> i64 {
        self.retention.map(i64::from).unwrap_or(-1)
    }
}

pub(crate) trait ExternalPackStore: Send + Sync {
    fn put(&self, key: &str, bytes: &[u8], deadline: Instant) -> Result<()>;
    fn get(&self, key: &str, range: Option<Range<usize>>) -> Result<Vec<u8>>;
    fn delete(&self, key: &str) -> Result<()>;
}

#[derive(Clone)]
pub(crate) struct Blobs {
    pub config: HybridBlobConfig,
    driver: Arc<dyn ExternalPackStore>,
    instance: Arc<OnceLock<String>>,
    pub puts: Arc<std::sync::atomic::AtomicU64>,
    pub reads: Arc<std::sync::atomic::AtomicU64>,
}
impl std::fmt::Debug for Blobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.config.fmt(f)
    }
}

type Confirmed = HashSet<(i64, [u8; 32])>;
thread_local! {
    // PreparedTail::publish re-enters the synchronous PackPersistence port.
    // A lexical receipt bridges that call without changing the core port.
    static RECEIPT:std::cell::RefCell<Option<(String,Confirmed)>>=const{std::cell::RefCell::new(None)};
}
// A synchronous fused attempt and its fallback run on the same thread.
// Never leak confirmations into a later call or drop this guard on a peer.
pub(crate) struct Receipt(
    Option<(String, Confirmed)>,
    std::marker::PhantomData<std::rc::Rc<()>>,
);
impl Drop for Receipt {
    fn drop(&mut self) {
        RECEIPT.replace(self.0.take());
    }
}
impl Blobs {
    pub fn connect(config: &HybridBlobConfig) -> std::result::Result<Self, BackendError> {
        #[cfg(feature = "hybrid")]
        {
            Ok(Self {
                config: config.clone(),
                driver: Arc::new(opendal::OpenDalPackStore::connect(config)?),
                instance: Arc::default(),
                puts: Arc::default(),
                reads: Arc::default(),
            })
        }
        #[cfg(not(feature = "hybrid"))]
        {
            let _ = config;
            Err(BackendError::Rejected)
        }
    }
    pub fn bind(&self, instance: &str) -> Result<()> {
        if instance.len() != 32
            || !instance.bytes().all(|b| b.is_ascii_hexdigit())
            || self.instance.get_or_init(|| instance.into()) != instance
        {
            return Err(PersistenceError::Malformed);
        }
        Ok(())
    }
    fn instance(&self) -> Result<&str> {
        self.instance
            .get()
            .map(String::as_str)
            .ok_or(PersistenceError::Malformed)
    }
    pub fn receipt(&self) -> Receipt {
        Receipt(
            RECEIPT.replace(Some((
                self.instance.get().cloned().unwrap_or_default(),
                HashSet::new(),
            ))),
            std::marker::PhantomData,
        )
    }
    fn key(&self, id: i64, digest: &[u8]) -> Result<String> {
        if id <= 0 || digest.len() != 32 {
            return Err(PersistenceError::Malformed);
        }
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Ok(format!("{}/{id:016x}-{hex}.lfpack", self.instance()?))
    }
    pub fn stage(&self, batch: &Publication, held: bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(if held { 3 } else { 120 });
        let instance = self.instance()?;
        for pack in &batch.packs {
            let info = pack.info();
            if info.domain != PackDomain::Payload {
                continue;
            }
            let key = (info.pack_id, *info.key.as_bytes());
            if RECEIPT.with_borrow(|v| {
                v.as_ref()
                    .is_some_and(|(owner, set)| owner == instance && set.contains(&key))
            }) {
                continue;
            }
            self.puts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.driver
                .put(&self.key(key.0, &key.1)?, pack.body(), deadline)?;
            RECEIPT.with_borrow_mut(|v| {
                if let Some((owner, set)) = v {
                    if owner == instance {
                        set.insert(key);
                    }
                }
            });
        }
        Ok(())
    }
    pub fn repack(&self, id: i64, digest: &[u8], body: &[u8]) -> Result<()> {
        self.driver.put(
            &self.key(id, digest)?,
            body,
            Instant::now() + Duration::from_secs(30),
        )
    }
    pub fn delete(&self, id: i64, digest: &[u8]) -> Result<()> {
        self.driver.delete(&self.key(id, digest)?)
    }
    pub fn whole(&self, p: PackInfo) -> Result<PersistedPack> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        PersistedPack::authenticate(
            p,
            self.driver
                .get(&self.key(p.pack_id, p.key.as_bytes())?, None)?,
        )
    }
    pub fn range(&self, p: PackInfo, start: usize, len: usize, short: bool) -> Result<Vec<u8>> {
        let end = start.checked_add(len).ok_or(PersistenceError::Malformed)?;
        if len == 0 || (!short && end > p.length) {
            return Err(PersistenceError::Malformed);
        }
        if start >= p.length {
            return Ok(Vec::new());
        }
        let end = end.min(p.length);
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bytes = self
            .driver
            .get(&self.key(p.pack_id, p.key.as_bytes())?, Some(start..end))?;
        if bytes.len() != end - start {
            return Err(PersistenceError::Malformed);
        }
        Ok(bytes)
    }
    pub fn group(&self, r: &GroupRead, classified: bool) -> Result<GroupReadAnswer> {
        if r.ranges.is_empty() {
            return self.whole(r.pack).map(GroupReadAnswer::Whole);
        }
        let mut previous = 0;
        for range in &r.ranges {
            if range.length == 0 || range.offset < previous {
                return Err(PersistenceError::Malformed);
            }
            previous = range
                .offset
                .checked_add(range.length)
                .ok_or(PersistenceError::Malformed)?;
        }
        // Never fetch gap bytes. Classified replies must be complete even for speculative reads.
        let mut out = Vec::with_capacity(r.ranges.len());
        for span in r.ranges.chunk_by(|a, b| a.offset + a.length == b.offset) {
            let start = span[0].offset;
            let length = span.iter().map(|x| x.length).sum();
            let bytes = self.range(r.pack, start, length, r.short && !classified)?;
            let mut rest = bytes.as_slice();
            for extent in span {
                let (part, tail) = rest.split_at(extent.length.min(rest.len()));
                out.push(part.to_vec());
                rest = tail;
            }
        }
        Ok(GroupReadAnswer::Ranges(out))
    }
}
