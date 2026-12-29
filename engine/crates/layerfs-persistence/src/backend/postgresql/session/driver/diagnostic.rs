//! Cancellation and the bounded rollback of a diagnostic SQL operation.
use super::{Diagnostic, Error, Tls};
use std::{
    future::Future,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub(super) struct Release {
    pub(super) rollback: bool,
    pub(super) cancel_sent: bool,
}

impl Diagnostic {
    pub(super) fn run<T>(
        &self,
        future: impl Future<Output = Result<T, postgres::Error>>,
    ) -> Result<T, Error> {
        self.run_with_flag(&self.cancelled, future)
    }

    pub(super) fn run_with_flag<T>(
        &self,
        cancelled: &std::sync::atomic::AtomicBool,
        future: impl Future<Output = Result<T, postgres::Error>>,
    ) -> Result<T, Error> {
        let result = self.runtime.block_on(async {
            let mut future = std::pin::pin!(future);
            let mut polled = false;
            loop {
                if cancelled.load(std::sync::atomic::Ordering::Relaxed)
                    || self
                        .stopped
                        .as_ref()
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
                    || self.deadline.is_some_and(|d| Instant::now() >= d)
                {
                    break Err(polled);
                }
                let wait = self.deadline.map_or(Duration::from_millis(20), |d| {
                    d.saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(20))
                });
                polled = true;
                if let Ok(result) = tokio::time::timeout(wait, future.as_mut()).await {
                    break Ok(result);
                }
            }
        });
        match result {
            Ok(result) => result.map_err(Into::into),
            Err(polled) => {
                if let Some(released) = self.released.get() {
                    return Err(Error::Deadline {
                        released: released.rollback,
                    });
                }
                let released = self.runtime.block_on(async {
                    let until = *self
                        .cleanup_until
                        .get_or_init(|| Instant::now() + Duration::from_millis(750));
                    tokio::time::timeout_at(until.into(), async {
                        if polled {
                            self.client.cancel_token().cancel_query(Tls).await?;
                        }
                        self.client.batch_execute("ROLLBACK").await
                    })
                    .await
                    .is_ok_and(|r| r.is_ok())
                });
                self.released.set(Some(Release {
                    rollback: released,
                    cancel_sent: polled,
                }));
                Err(Error::Deadline { released })
            }
        }
    }
}
impl Drop for Diagnostic {
    fn drop(&mut self) {
        self.connection.abort();
    }
}
