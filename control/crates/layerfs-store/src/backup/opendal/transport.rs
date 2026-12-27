//! Keep HTTP evidence that service error kinds alone cannot distinguish.
//! Never render an SDK error, which can contain signed URLs or response bodies.
use crate::backup::bucket::RemoteError;
use http::{header, Request, Response, StatusCode};
use layerfs_persistence::object_store::{self, ObjectStoreError};
use opendal_core::{Buffer, Error, ErrorKind, HttpBody, HttpTransport, HttpTransporter, Operator};
use std::error::Error as _;
use std::time::Duration;

pub(super) fn operator(
    builder: impl opendal_core::Builder,
    connect: Duration,
    read: Duration,
) -> Result<Operator, RemoteError> {
    if connect.is_zero() || read.is_zero() {
        return Err(RemoteError::Invalid("zero HTTP timeout".into()));
    }
    let transport = object_store::transport(connect, read, None)
        .map_err(|_| RemoteError::Invalid("cannot build bucket HTTP client".into()))?;
    object_store::operator(builder, Checked(transport)).map_err(|e| match e {
        ObjectStoreError::Unsupported => RemoteError::Unsupported("bucket capability".into()),
        _ => RemoteError::Invalid("bucket configuration".into()),
    })
}

struct Checked(HttpTransporter);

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
            if !object_store::valid_range(&requested, &response, None) {
                return Err(failure(RemoteError::Integrity(
                    "wrong ranged GET response".into(),
                )));
            }
        }
        Ok(response)
    }
}

pub(super) fn listing(op: &Operator, pages: usize) -> Operator {
    object_store::listing(op, pages, || {
        failure(RemoteError::Invalid(
            "bucket listing exceeds page limit".into(),
        ))
    })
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
