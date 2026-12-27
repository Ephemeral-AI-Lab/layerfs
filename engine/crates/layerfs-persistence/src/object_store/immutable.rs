//! Synchronous, write-once objects shared by Hybrid and Cloudflare.
use super::{listing, operator, transport, valid_range};
use http::{header, Request, Response, StatusCode};
use opendal_core::{
    Buffer, Builder, Error, ErrorKind, HttpBody, HttpTransport, HttpTransporter, Operator,
};
use std::{
    error::Error as _,
    ops::Range,
    sync::LazyLock,
    time::{Duration, Instant},
};
use tokio::runtime::Runtime;

/// Redacted errors. Never include a signed URI or a provider response body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectStoreError {
    /// Invalid configuration or request.
    Invalid,
    /// A required operation is unavailable.
    Unsupported,
    /// No object was found at the requested key.
    Missing,
    /// Digest, size, range or immutable-key conflict.
    Integrity,
    /// HTTP 429. The request was not replayed.
    RateLimited,
    /// The caller's listing budget was exhausted.
    PageLimit,
    /// Transport, deadline or service failure. The write outcome may be unknown.
    Unavailable,
}

impl std::fmt::Display for ObjectStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "object store: {self:?}")
    }
}
impl std::error::Error for ObjectStoreError {}

impl ObjectStoreError {
    fn failure(self) -> Error {
        Error::new(ErrorKind::Unexpected, "object request failed").set_source(self)
    }
}

impl From<Error> for ObjectStoreError {
    fn from(error: Error) -> Self {
        let mut source = error.source();
        while let Some(cause) = source {
            if let Some(err) = cause.downcast_ref::<Self>() {
                return *err;
            }
            source = cause.source();
        }
        match error.kind() {
            ErrorKind::NotFound => Self::Missing,
            ErrorKind::RangeNotSatisfied | ErrorKind::ConditionNotMatch => Self::Integrity,
            ErrorKind::Unsupported => Self::Unsupported,
            ErrorKind::ConfigInvalid => Self::Invalid,
            _ => Self::Unavailable,
        }
    }
}

type Result<T> = std::result::Result<T, ObjectStoreError>;

struct Checked(HttpTransporter);
impl HttpTransport for Checked {
    async fn fetch(&self, req: Request<Buffer>) -> opendal_core::Result<Response<HttpBody>> {
        let response = self.0.fetch(req).await?;
        match response.status() {
            StatusCode::TOO_MANY_REQUESTS => Err(ObjectStoreError::RateLimited.failure()),
            StatusCode::PRECONDITION_FAILED => Err(Error::new(
                ErrorKind::ConditionNotMatch,
                "precondition failed",
            )),
            StatusCode::RANGE_NOT_SATISFIABLE => Err(ObjectStoreError::Integrity.failure()),
            status if status.is_redirection() => Err(ObjectStoreError::Unavailable.failure()),
            _ => Ok(response),
        }
    }
}

struct Ranged {
    inner: HttpTransporter,
    length: usize,
}
impl HttpTransport for Ranged {
    async fn fetch(&self, req: Request<Buffer>) -> opendal_core::Result<Response<HttpBody>> {
        let range = req
            .headers()
            .get(header::RANGE)
            .cloned()
            .ok_or_else(|| ObjectStoreError::Integrity.failure())?;
        let response = self.inner.fetch(req).await?;
        if response.status().is_success() && !valid_range(&range, &response, Some(self.length)) {
            return Err(ObjectStoreError::Integrity.failure());
        }
        Ok(response)
    }
}

static RUNTIME: LazyLock<std::io::Result<Runtime>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
});

pub(crate) struct ImmutableStore {
    op: Operator,
    runtime: &'static Runtime,
}

impl ImmutableStore {
    pub(crate) fn connect(builder: impl Builder) -> Result<Self> {
        let timeout = Duration::from_secs(30);
        Self::with_transport(
            builder,
            transport(Duration::from_secs(3), timeout, Some(timeout))?,
        )
    }
    pub(super) fn with_transport(builder: impl Builder, http: HttpTransporter) -> Result<Self> {
        let runtime = RUNTIME
            .as_ref()
            .map_err(|_| ObjectStoreError::Unavailable)?;
        let _guard = runtime.enter();
        let op = operator(builder, Checked(http))?;
        if !op.info().capability().write_with_if_not_exists() {
            return Err(ObjectStoreError::Unsupported);
        }
        Ok(Self { op, runtime })
    }

    pub(crate) fn put(&self, key: &str, bytes: &[u8], deadline: Instant) -> Result<()> {
        if Instant::now() >= deadline {
            return Err(ObjectStoreError::Unavailable);
        }
        self.runtime.block_on(async {
            tokio::time::timeout_at(deadline.into(), async {
                match self
                    .op
                    .write_with(key, bytes.to_vec())
                    .if_not_exists(true)
                    .await
                {
                    Ok(_) => Ok(()),
                    Err(e) if e.kind() == ErrorKind::ConditionNotMatch => {
                        // A previous publication may already have stored this key.
                        if self.op.read(key).await?.to_vec() != bytes {
                            return Err(ObjectStoreError::Integrity);
                        }
                        Ok(())
                    }
                    Err(e) => Err(e.into()),
                }
            })
            .await
            .map_err(|_| ObjectStoreError::Unavailable)?
        })
    }

    pub(crate) fn get(&self, key: &str) -> Result<Vec<u8>> {
        Ok(self.runtime.block_on(self.op.read(key))?.to_vec())
    }

    pub(crate) fn range(&self, key: &str, range: Range<usize>, length: usize) -> Result<Vec<u8>> {
        let checked = Ranged {
            inner: self.op.context().http_transport().clone(),
            length,
        };
        let op = self.op.clone().with_context(
            self.op
                .context()
                .with_http_transport(HttpTransporter::new(checked)),
        );
        let body = self.runtime.block_on(async {
            op.read_with(key)
                .range(range.start as u64..range.end as u64)
                .await
        })?;
        if body.len() != range.len() {
            return Err(ObjectStoreError::Integrity);
        }
        Ok(body.to_vec())
    }

    pub(crate) fn delete(&self, key: &str) -> Result<()> {
        match self.runtime.block_on(self.op.delete(key)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn list(&self, prefix: &str, pages: usize) -> Result<Vec<opendal_core::Entry>> {
        let cap = self.op.info().capability();
        if !(cap.list() && cap.list_with_recursive()) {
            return Err(ObjectStoreError::Unsupported);
        }
        let op = listing(&self.op, pages, || ObjectStoreError::PageLimit.failure());
        Ok(self
            .runtime
            .block_on(async { op.list_with(prefix).recursive(true).limit(1000).await })?)
    }
}
