use super::*;
use opendal_core::{Error, ErrorKind, HttpTransporter, Operator};
use opendal_http_transport_reqwest::ReqwestTransport;
use opendal_service_s3::{reqsign_aws_v4::StaticCredentialProvider, S3};
use std::sync::LazyLock;
use tokio::runtime::{Builder, Runtime};

static RUNTIME: LazyLock<std::io::Result<Runtime>> = LazyLock::new(|| {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
});

pub(super) struct OpenDalPackStore {
    op: Operator,
    runtime: &'static Runtime,
}
fn error(e: Error) -> PersistenceError {
    match e.kind() {
        ErrorKind::NotFound => PersistenceError::Missing,
        ErrorKind::RangeNotSatisfied | ErrorKind::ConditionNotMatch => PersistenceError::Malformed,
        _ => PersistenceError::BackendUnavailable,
    }
}
impl OpenDalPackStore {
    pub(super) fn connect(c: &HybridBlobConfig) -> std::result::Result<Self, BackendError> {
        let runtime = RUNTIME.as_ref().map_err(|_| BackendError::Rejected)?;
        let _guard = runtime.enter();
        let builder = S3::default()
            .root(&c.prefix)
            .bucket(&c.bucket)
            .region(&c.region)
            .endpoint(&c.endpoint)
            .disable_config_load()
            .disable_ec2_metadata()
            .credential_provider(StaticCredentialProvider::new(&c.access, &c.secret));
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .tls_backend_native()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| BackendError::Rejected)?;
        let op = Operator::new(builder).map_err(|_| BackendError::Rejected)?;
        let ctx = op
            .context()
            .with_http_transport(HttpTransporter::new(ReqwestTransport::new(client)));
        let op = op.with_context(ctx);
        let info = op.info();
        let cap = info.capability();
        if !(cap.read() && cap.write() && cap.write_with_if_not_exists() && cap.delete()) {
            return Err(BackendError::Rejected);
        }
        Ok(Self { op, runtime })
    }
}
impl ExternalPackStore for OpenDalPackStore {
    fn put(&self, key: &str, bytes: &[u8], deadline: Instant) -> Result<()> {
        if Instant::now() >= deadline {
            return Err(PersistenceError::BackendUnavailable);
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
                        // An aborted rebuild may have produced the same immutable key.
                        let stored = self.op.read(key).await.map_err(error)?;
                        if stored.to_vec() != bytes {
                            return Err(PersistenceError::Malformed);
                        }
                        Ok(())
                    }
                    Err(e) => Err(error(e)),
                }
            })
            .await
            .map_err(|_| PersistenceError::BackendUnavailable)?
        })
    }
    fn get(&self, key: &str, range: Option<Range<usize>>) -> Result<Vec<u8>> {
        self.runtime
            .block_on(async {
                match range {
                    None => self.op.read(key).await,
                    Some(r) => {
                        self.op
                            .read_with(key)
                            .range(r.start as u64..r.end as u64)
                            .await
                    }
                }
            })
            .map(|v| v.to_vec())
            .map_err(error)
    }
    fn delete(&self, key: &str) -> Result<()> {
        match self.runtime.block_on(self.op.delete(key)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(error(e)),
        }
    }
}
