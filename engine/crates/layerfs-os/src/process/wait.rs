//! Fixed-interval process observation. The caller owns cleanup and errors.
use std::time::{Duration, Instant};

/// Look first, including after the last sleep. A completed check wins over
/// the deadline. Only an unfinished check can cause another sleep.
pub fn wait<T, E>(
    deadline: Instant,
    pause: Duration,
    mut check: impl FnMut() -> Result<Option<T>, E>,
) -> Result<Option<T>, E> {
    loop {
        let result = check()?;
        if result.is_some() || Instant::now() >= deadline {
            return Ok(result);
        }
        std::thread::sleep(pause);
    }
}

/// Wait until the process is gone or the caller must decide how to proceed.
pub fn wait_while(deadline: Instant, pause: Duration, mut alive: impl FnMut() -> bool) {
    let _: Result<_, std::convert::Infallible> =
        wait(deadline, pause, || Ok((!alive()).then_some(())));
}
