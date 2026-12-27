//! Explicit credentials, request budgets and wire-level evidence.
use super::ObjectStoreError;
use http::{header, HeaderValue, Request, Response, StatusCode};
use opendal_core::{Buffer, Builder, Error, HttpBody, HttpTransport, HttpTransporter, Operator};
use opendal_http_transport_reqwest::ReqwestTransport;
use opendal_service_s3::{reqsign_aws_v4::StaticCredentialProvider, S3};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Path-style S3 or MinIO with no ambient credential sources.
pub fn s3(
    bucket: &str,
    prefix: &str,
    endpoint: &str,
    region: &str,
    access: &str,
    secret: &str,
) -> S3 {
    S3::default()
        .root(prefix)
        .bucket(bucket)
        .region(region)
        .endpoint(endpoint)
        .disable_config_load()
        .disable_ec2_metadata()
        .credential_provider(StaticCredentialProvider::new(access, secret))
}

/// One attempt per request. Streaming backups use an idle read timeout;
/// immutable objects also bound the entire request.
pub fn transport(
    connect: Duration,
    read: Duration,
    total: Option<Duration>,
) -> Result<HttpTransporter, ObjectStoreError> {
    if connect.is_zero() || read.is_zero() || total.is_some_and(|d| d.is_zero()) {
        return Err(ObjectStoreError::Invalid);
    }
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .tls_backend_native()
        .connect_timeout(connect)
        .read_timeout(read);
    if let Some(total) = total {
        builder = builder.timeout(total);
    }
    let client = builder.build().map_err(|_| ObjectStoreError::Invalid)?;
    Ok(HttpTransporter::new(ReqwestTransport::new(client)))
}

/// Install the caller's transport without a retry layer. Check the common
/// capabilities here and the workload-specific ones at the point of use.
pub fn operator(
    builder: impl Builder,
    transport: impl HttpTransport,
) -> Result<Operator, ObjectStoreError> {
    let op = Operator::new(builder).map_err(|_| ObjectStoreError::Invalid)?;
    let ctx = op
        .context()
        .with_http_transport(HttpTransporter::new(transport));
    let op = op.with_context(ctx);
    let cap = op.info().capability();
    if !(cap.read() && cap.write() && cap.delete()) {
        return Err(ObjectStoreError::Unsupported);
    }
    Ok(op)
}

/// Check a closed byte range before the service can accept a full response
/// or discard its headers. A known pack length must match the reported total.
pub fn valid_range(
    request: &HeaderValue,
    response: &Response<HttpBody>,
    length: Option<usize>,
) -> bool {
    let Some(requested) = request.to_str().ok().and_then(|s| s.strip_prefix("bytes=")) else {
        return false;
    };
    let Some((span, total)) = response
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok()?.strip_prefix("bytes ")?.split_once('/'))
    else {
        return false;
    };
    let Some((start, end)) = span.split_once('-') else {
        return false;
    };
    let (Ok(start), Ok(end), Ok(total)) = (
        start.parse::<u64>(),
        end.parse::<u64>(),
        total.parse::<u64>(),
    ) else {
        return false;
    };
    response.status() == StatusCode::PARTIAL_CONTENT
        && span == requested
        && start <= end
        && end < total
        && length.is_none_or(|n| n as u64 == total)
        && response
            .headers()
            .get(header::CONTENT_LENGTH)
            .is_none_or(|v| {
                v.to_str().ok().and_then(|s| s.parse::<u64>().ok()) == Some(end - start + 1)
            })
}

struct Pages {
    inner: HttpTransporter,
    remaining: AtomicUsize,
    exhausted: fn() -> Error,
}

impl HttpTransport for Pages {
    async fn fetch(&self, req: Request<Buffer>) -> opendal_core::Result<Response<HttpBody>> {
        self.remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .map_err(|_| (self.exhausted)())?;
        self.inner.fetch(req).await
    }
}

/// Scope a page budget to one listing, including empty continuation pages.
/// The caller supplies the error for its own persistence boundary.
pub fn listing(op: &Operator, pages: usize, exhausted: fn() -> Error) -> Operator {
    let transport = Pages {
        inner: op.context().http_transport().clone(),
        remaining: AtomicUsize::new(pages),
        exhausted,
    };
    op.clone().with_context(
        op.context()
            .with_http_transport(HttpTransporter::new(transport)),
    )
}
