//! `ports::wait` runs a port's future on the thread that asked: ready at the
//! first poll, or parked until its waker unparks the thread.
use layerfs_vfs::ports::wait::wait;
use std::{
    future::poll_fn,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::Poll,
    thread,
};

#[test]
fn a_ready_future_answers_at_its_first_poll() {
    let mut polls = 0;
    let answer = wait(poll_fn(|_| {
        polls += 1;
        Poll::Ready(7)
    }));
    assert_eq!((answer, polls), (7, 1));
}

#[test]
fn a_future_that_is_not_ready_is_polled_again_on_the_same_thread() {
    let caller = thread::current().id();
    let done = Arc::new(AtomicBool::new(false));
    let mut started = false;
    let answer = wait(poll_fn(|context| {
        assert_eq!(thread::current().id(), caller);
        if done.load(Ordering::Acquire) {
            return Poll::Ready("woken");
        }
        if !started {
            started = true;
            let (waker, done) = (context.waker().clone(), done.clone());
            thread::spawn(move || {
                done.store(true, Ordering::Release);
                waker.wake();
            });
        }
        Poll::Pending
    }));
    assert_eq!(answer, "woken");
}
