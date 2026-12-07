#[cfg(unix)]
mod imp {
    use layerfs_api::Stop;
    use nix::sys::signal::{SigSet, Signal};
    use std::panic::AssertUnwindSafe;
    use std::sync::Once;

    const THREAD: &str = "layerfs-signals";
    static HOOK: Once = Once::new();

    /// Blocks `SIGINT` and `SIGTERM` in the calling thread (and every thread
    /// it starts later) and hands them to a thread of their own: the first
    /// asks `stop` to stop the call, the second ends the process with
    /// `128 + signal`, whether or not the call has answered.
    pub fn stop_on_signal(stop: &Stop) -> std::io::Result<()> {
        let mut signals = SigSet::empty();
        signals.add(Signal::SIGINT);
        signals.add(Signal::SIGTERM);
        signals.thread_block().map_err(std::io::Error::from)?;
        HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if std::thread::current().name() != Some(THREAD) {
                    previous(info);
                }
            }));
        });
        let stop = stop.clone();
        std::thread::Builder::new()
            .name(THREAD.to_owned())
            .spawn(move || wait(signals, stop))?;
        Ok(())
    }

    /// The next of `signals`; `None` when the wait failed.
    fn next(signals: &SigSet) -> Option<Signal> {
        std::panic::catch_unwind(AssertUnwindSafe(|| signals.wait()))
            .ok()
            .and_then(Result::ok)
    }

    /// A failed wait ends the thread (the signals stay blocked) instead of
    /// waiting again at once.
    fn wait(signals: SigSet, stop: Stop) {
        if next(&signals).is_none() {
            return;
        }
        stop.request();
        if let Some(second) = next(&signals) {
            std::process::exit(128 + second as i32);
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use layerfs_api::Stop;

    pub fn stop_on_signal(_stop: &Stop) -> std::io::Result<()> {
        Ok(())
    }
}

pub use imp::stop_on_signal;
