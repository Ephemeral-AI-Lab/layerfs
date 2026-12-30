//! Fixed-interval process observation. The caller owns cleanup and errors.
use std::time::{Duration, Instant};

/// Look first, including after the last sleep. A completed check wins over
/// the deadline. Only an unfinished check can cause another sleep.
pub fn wait<T, E>(
    deadline: Instant,
    pause: Duration,
    check: impl FnMut() -> Result<Option<T>, E>,
) -> Result<Option<T>, E> {
    observe(deadline, |_| pause, check)
}

/// As [`wait`], but cap each pause by the remaining budget. Callers
/// sharing one deadline across several stages cannot spend a full poll
/// interval on each of them. The final observation still wins.
pub fn wait_bounded<T, E>(
    deadline: Instant,
    pause: Duration,
    check: impl FnMut() -> Result<Option<T>, E>,
) -> Result<Option<T>, E> {
    observe(deadline, |left| pause.min(left), check)
}

fn observe<T, E>(
    deadline: Instant,
    pause: impl Fn(Duration) -> Duration,
    mut check: impl FnMut() -> Result<Option<T>, E>,
) -> Result<Option<T>, E> {
    loop {
        if let Some(value) = check()? {
            return Ok(Some(value));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(pause(left));
    }
}

/// Wait until the process is gone or the caller must decide how to proceed.
pub fn wait_while(deadline: Instant, pause: Duration, mut alive: impl FnMut() -> bool) {
    let _: Result<_, std::convert::Infallible> =
        wait(deadline, pause, || Ok((!alive()).then_some(())));
}
