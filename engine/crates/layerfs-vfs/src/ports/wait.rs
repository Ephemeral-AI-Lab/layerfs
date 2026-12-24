//! Runs one future to completion on the thread that asked for it.
//!
//! The service ports return futures; the daemon's implementations run their
//! owner job on the calling thread and are ready on first poll. A future that
//! is not ready parks this thread until its waker, or the forced stop of the
//! mount that serves the request, unparks it; it is then polled again.
use std::{
    future::Future,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
};

struct Unpark(Thread);
impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}
// A stale waker of this thread can only cause an extra poll.
thread_local! {
    static WAKER: Waker = Waker::from(Arc::new(Unpark(thread::current())));
}
pub fn wait<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    WAKER.with(|waker| {
        let mut context = Context::from_waker(waker);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(value) => return value,
                Poll::Pending => thread::park(),
            }
        }
    })
}
