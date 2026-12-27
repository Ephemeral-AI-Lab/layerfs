//! The immutable R2 side of a Cloudflare Store. Catalog ownership stays
//! with the caller, including publication order and deletion eligibility.
use super::{ImmutableStore, ObjectStoreError};
use layerfs_storage::{
    location::PackInfo,
    port::{ObjectKey, PackRange, PersistedPack, PublishedPack},
};
use opendal_core::HttpTransporter;
use opendal_service_s3::R2;
use std::{fmt, time::Instant};

type Result<T> = std::result::Result<T, ObjectStoreError>;

/// Borrowed static credentials and bucket settings for the OpenDAL R2 preset.
pub struct CloudflareR2Config<'a> {
    /// Cloudflare account ID (32 lowercase hex digits), unused with an endpoint.
    pub account_id: &'a str,
    /// Empty for the default jurisdiction, otherwise `eu` or `fedramp`.
    pub jurisdiction: &'a str,
    /// Explicit origin for local S3-compatible services, overriding account routing.
    pub endpoint: Option<&'a str>,
    /// Bucket name.
    pub bucket: &'a str,
    /// Optional namespace inside the bucket.
    pub prefix: &'a str,
    /// Static access key ID.
    pub access_key: &'a str,
    /// Static secret access key.
    pub secret_key: &'a str,
}
impl fmt::Debug for CloudflareR2Config<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudflareR2Config")
            .field("bucket", &self.bucket)
            .finish_non_exhaustive()
    }
}

impl CloudflareR2Config<'_> {
    /// Build the same R2 preset for immutable objects and streaming backups.
    /// OpenDAL pins region `auto` and disables EC2 metadata for this preset.
    pub fn builder(&self) -> Result<R2> {
        if self.bucket.contains('/') || self.prefix.split('/').any(|p| matches!(p, "." | "..")) {
            return Err(ObjectStoreError::Invalid);
        }
        let builder = R2::default()
            .bucket(self.bucket)
            .root(self.prefix)
            .access_key_id(self.access_key)
            .secret_access_key(self.secret_key)
            .disable_config_load();
        if let Some(endpoint) = self.endpoint {
            return Ok(builder.endpoint(endpoint));
        }
        if self.account_id.len() != 32
            || !self
                .account_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ObjectStoreError::Invalid);
        }
        let builder = builder.account_id(self.account_id);
        match self.jurisdiction {
            "" => Ok(builder),
            "eu" | "fedramp" => Ok(builder.jurisdiction(self.jurisdiction)),
            _ => Err(ObjectStoreError::Invalid),
        }
    }
}

/// Synchronous engine-side R2 adapter. Call from a blocking thread.
pub struct CloudflareObjectStore(ImmutableStore);

fn key(prefix: &str, digest: ObjectKey) -> String {
    let mut path = format!("{prefix}/");
    for byte in digest.as_bytes() {
        use fmt::Write;
        write!(path, "{byte:02x}").expect("writing to a String");
    }
    path
}

impl CloudflareObjectStore {
    /// Configure a single-attempt client without sending a request.
    pub fn connect(config: &CloudflareR2Config<'_>) -> Result<Self> {
        ImmutableStore::connect(config.builder()?).map(Self)
    }

    /// Use a host-supplied transport. It must not follow redirects or retry.
    pub fn with_transport(
        config: &CloudflareR2Config<'_>,
        transport: HttpTransporter,
    ) -> Result<Self> {
        ImmutableStore::with_transport(config.builder()?, transport).map(Self)
    }

    /// Publish a sealed pack from any lane before publishing its catalog row.
    pub fn put_pack(&self, pack: &PublishedPack, deadline: Instant) -> Result<()> {
        self.0
            .put(&key("packs", pack.info().key), pack.body(), deadline)
    }

    /// Authenticate the complete pack against the catalog descriptor.
    pub fn get_pack(&self, info: &PackInfo) -> Result<PersistedPack> {
        let body = self.0.get(&key("packs", info.key))?;
        PersistedPack::authenticate(*info, body).map_err(|_| ObjectStoreError::Integrity)
    }

    /// Read sorted disjoint Chunk extents, one GET per nonempty span. With
    /// `short`, clamp at EOF. Callers must authenticate reconstructed objects.
    pub fn get_pack_ranges(
        &self,
        info: &PackInfo,
        ranges: &[PackRange],
        short: bool,
    ) -> Result<Vec<Vec<u8>>> {
        let path = key("packs", info.key);
        let mut end = 0;
        for r in ranges {
            if r.length == 0 || r.offset < end {
                return Err(ObjectStoreError::Invalid);
            }
            end = r
                .offset
                .checked_add(r.length)
                .ok_or(ObjectStoreError::Invalid)?;
            if !short && end > info.length {
                return Err(ObjectStoreError::Invalid);
            }
        }
        ranges
            .iter()
            .map(|r| {
                if r.offset >= info.length {
                    return Ok(Vec::new());
                }
                let end = (r.offset + r.length).min(info.length);
                self.0.range(&path, r.offset..end, info.length)
            })
            .collect()
    }

    /// Delete a retired pack. Absence is success.
    pub fn delete_pack(&self, digest: ObjectKey) -> Result<()> {
        self.0.delete(&key("packs", digest))
    }

    /// Return all canonical pack digests or fail without a partial audit.
    pub fn list_packs(&self, max_pages: usize) -> Result<Vec<ObjectKey>> {
        let mut keys = Vec::new();
        for entry in self.0.list("packs/", max_pages)? {
            if entry.metadata().is_dir() {
                continue;
            }
            let hex = entry
                .path()
                .strip_prefix("packs/")
                .ok_or(ObjectStoreError::Integrity)?;
            if hex.len() != 64
                || !hex
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err(ObjectStoreError::Integrity);
            }
            let mut bytes = [0; 32];
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                    .map_err(|_| ObjectStoreError::Integrity)?;
            }
            keys.push(ObjectKey::from_bytes(bytes));
        }
        Ok(keys)
    }

    /// Publish a write-once catalog image at its sequence.
    pub fn put_snapshot(&self, seq: u64, bytes: &[u8], deadline: Instant) -> Result<()> {
        self.0.put(&format!("snapshots/{seq:020}"), bytes, deadline)
    }
    /// Fetch a catalog image. Its format and sequence are checked by the caller.
    pub fn get_snapshot(&self, seq: u64) -> Result<Vec<u8>> {
        self.0.get(&format!("snapshots/{seq:020}"))
    }
    /// Remove a retired snapshot if present.
    pub fn delete_snapshot(&self, seq: u64) -> Result<()> {
        self.0.delete(&format!("snapshots/{seq:020}"))
    }

    /// Publish concatenated packs under their aggregate SHA-256.
    pub fn put_transfer(&self, digest: ObjectKey, bytes: &[u8], deadline: Instant) -> Result<()> {
        if ObjectKey::for_bytes(bytes) != digest {
            return Err(ObjectStoreError::Integrity);
        }
        self.0.put(&key("transfer", digest), bytes, deadline)
    }
    /// Fetch and verify a transfer object.
    pub fn get_transfer(&self, digest: ObjectKey) -> Result<Vec<u8>> {
        let bytes = self.0.get(&key("transfer", digest))?;
        if ObjectKey::for_bytes(&bytes) != digest {
            return Err(ObjectStoreError::Integrity);
        }
        Ok(bytes)
    }
    /// Remove a transfer object if present.
    pub fn delete_transfer(&self, digest: ObjectKey) -> Result<()> {
        self.0.delete(&key("transfer", digest))
    }
}
