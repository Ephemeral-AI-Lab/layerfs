//! Keep HTTP evidence that service error kinds alone cannot distinguish.
//! Never render an SDK error, which can contain signed URLs or response bodies.
use crate::backup::bucket::RemoteError;
use http::{header, Request, Response, StatusCode};
use opendal_core::{Buffer, Error, ErrorKind, HttpBody, HttpTransport, HttpTransporter, Operator};
use opendal_http_transport_reqwest::ReqwestTransport;
use std::error::Error as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub(super) fn operator(
    builder: impl opendal_core::Builder,
    connect: Duration,
    read: Duration,
) -> Result<Operator, RemoteError> {
    if connect.is_zero() || read.is_zero() {
        return Err(RemoteError::Invalid("zero HTTP timeout".into()));
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .tls_backend_native()
        .connect_timeout(connect)
        .read_timeout(read)
        .build()
        .map_err(|_| RemoteError::Invalid("cannot build bucket HTTP client".into()))?;
    let op =
        Operator::new(builder).map_err(|_| RemoteError::Invalid("bucket configuration".into()))?;
    let transport = Checked(ReqwestTransport::new(client));
    let ctx = op
        .context()
        .with_http_transport(HttpTransporter::new(transport));
    Ok(op.with_context(ctx))
}

struct Checked(ReqwestTransport);

fn failure(error: RemoteError) -> Error {
    Error::new(ErrorKind::Unexpected, "bucket request failed").set_source(error)
}

impl HttpTransport for Checked {
    async fn fetch(&self, req: Request<Buffer>) -> opendal_core::Result<Response<HttpBody>> {
        // A close may flush buffered parts before sending completion. Check
        // again at each request, including that final publication boundary.
        crate::backup::bucket::progress::check_stop().map_err(failure)?;
        let range = req.headers().get(header::RANGE).cloned();
        let mut response = self.0.fetch(req).await?;
        let status = response.status();
        if status.is_server_error() {
            return Err(failure(RemoteError::Uncertain(format!("HTTP {status}"))));
        }
        if status.is_client_error() {
            // Preserve only known diagnostic codes from small S3 error documents.
            let mut code = String::new();
            let small = response
                .headers()
                .get(header::CONTENT_LENGTH)
                .map_or(true, |v| {
                    v.to_str()
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .is_some_and(|n| n <= 16384)
                });
            if small {
                if let Ok(body) = response.body_mut().to_buffer().await {
                    let bytes = body.to_bytes();
                    if bytes.len() <= 16384 {
                        if let Some(known) = std::str::from_utf8(&bytes)
                            .ok()
                            .and_then(|s| s.split_once("<Code>"))
                            .and_then(|(_, s)| s.split_once("</Code>"))
                            .map(|(value, _)| value)
                            .filter(|v| crate::backup::bucket::probe::KNOWN.contains(v))
                        {
                            code = known.to_owned();
                        }
                    }
                }
            }
            if status == StatusCode::NOT_FOUND && code != "NoSuchBucket" {
                return Err(failure(RemoteError::Missing));
            }
            return Err(failure(RemoteError::Refused {
                status: status.as_u16(),
                code,
            }));
        }
        if let Some(requested) = range.filter(|_| status.is_success()) {
            let requested = requested
                .to_str()
                .ok()
                .and_then(|s| s.strip_prefix("bytes="));
            let returned = response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|h| h.to_str().ok()?.strip_prefix("bytes ")?.split_once('/'));
            if status != StatusCode::PARTIAL_CONTENT
                || returned.is_none()
                || returned.map(|(span, _)| span) != requested
            {
                return Err(failure(RemoteError::Integrity(
                    "wrong ranged GET response".into(),
                )));
            }
        }
        Ok(response)
    }
}

// Bound actual pages, including empty pages with a continuation token.
struct Pages {
    inner: HttpTransporter,
    remaining: AtomicUsize,
}

impl HttpTransport for Pages {
    async fn fetch(&self, req: Request<Buffer>) -> opendal_core::Result<Response<HttpBody>> {
        if self
            .remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_err()
        {
            return Err(failure(RemoteError::Invalid(
                "bucket listing exceeds page limit".into(),
            )));
        }
        self.inner.fetch(req).await
    }
}

pub(super) fn listing(op: &Operator, pages: usize) -> Operator {
    let transport = Pages {
        inner: op.context().http_transport().clone(),
        remaining: AtomicUsize::new(pages),
    };
    op.clone().with_context(
        op.context()
            .with_http_transport(HttpTransporter::new(transport)),
    )
}

pub(super) fn remote(error: Error) -> RemoteError {
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(err) = cause.downcast_ref::<RemoteError>() {
            return err.clone();
        }
        if cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_connect)
        {
            return RemoteError::Unavailable("bucket connection failed".into());
        }
        source = cause.source();
    }
    match error.kind() {
        ErrorKind::NotFound => RemoteError::Missing,
        ErrorKind::ConfigInvalid => RemoteError::Invalid("invalid bucket configuration".into()),
        ErrorKind::Unsupported => RemoteError::Unsupported("bucket capability".into()),
        kind => RemoteError::Uncertain(format!("OpenDAL {kind:?}")),
    }
}
