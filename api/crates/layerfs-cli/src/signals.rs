#[cfg(unix)]
mod imp {
    use layerfs_api::Stop;
    use nix::sys::signal::{SigSet, Signal};
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Once;

    const THREAD: &str = "layerfs-signals";
    static HOOK: Once = Once::new();
    /// Set once the command's answer is written in full.
    static ANSWERED: AtomicBool = AtomicBool::new(false);

    /// The command's answer is written in full: a signal from now on
    /// changes nothing.
    pub fn answered() {
        ANSWERED.store(true, Ordering::SeqCst);
    }

    /// Blocks `SIGINT` and `SIGTERM` in the calling thread (and every thread
    /// it starts later) and hands them to a thread of their own: the first
    /// asks `stop` to stop the call. A later one, while the answer is not
    /// written in full (the call running, `layerfs_api::close`, or the
    /// answer's write blocked or partial), ends the process at once with
    /// [`crate::run::UNKNOWN`], the outcome unknown; once it is written
    /// ([`answered`]) it changes nothing, and the process ends with the
    /// answer's own code (owner decision I2).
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
        while next(&signals).is_some() {
            if !ANSWERED.load(Ordering::SeqCst) {
                std::process::exit(i32::from(crate::run::UNKNOWN));
            }
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use layerfs_api::Stop;

    pub fn stop_on_signal(_stop: &Stop) -> std::io::Result<()> {
        Ok(())
    }

    pub fn answered() {}
}

pub use imp::stop_on_signal;

/// The command's answer, `code`, is written in full. With `store-fault`
/// (tests only) the process parks here at `layerfs:Answered` when a test
/// names that point (`layerfs-store` `admin/stage.rs`).
pub fn answered(code: std::process::ExitCode) -> std::process::ExitCode {
    imp::answered();
    #[cfg(feature = "store-fault")]
    layerfs_store::admin::stage::gate::reach("layerfs:Answered", &|| false);
    code
}
