#[cfg(unix)]
mod imp {
    use layerfs_api::Stop;
    use nix::sys::signal::{SigSet, Signal};
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Once};

    const THREAD: &str = "layerfs-signals";
    static HOOK: Once = Once::new();

    /// Marks the call answered when dropped so subsequent signals do not abort output.
    pub struct SignalGuard(Arc<AtomicBool>);

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    pub fn stop_on_signal(stop: &Stop) -> std::io::Result<SignalGuard> {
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
        let answered = Arc::new(AtomicBool::new(false));
        let guard = SignalGuard(Arc::clone(&answered));
        let stop = stop.clone();
        std::thread::Builder::new()
            .name(THREAD.to_owned())
            .spawn(move || wait(signals, stop, answered))?;
        Ok(guard)
    }

    fn next(signals: &SigSet) -> Option<Signal> {
        std::panic::catch_unwind(AssertUnwindSafe(|| signals.wait()))
            .ok()
            .and_then(Result::ok)
    }

    fn wait(signals: SigSet, stop: Stop, answered: Arc<AtomicBool>) {
        let mut seen = 0u8;
        let mut first_sig = Signal::SIGTERM as i32;
        loop {
            let sig = next(&signals);
            if answered.load(Ordering::SeqCst) {
                continue;
            }
            seen = seen.saturating_add(1);
            if seen == 1 {
                if let Some(s) = sig {
                    first_sig = s as i32;
                }
                stop.request();
                continue;
            }
            if answered.load(Ordering::SeqCst) {
                continue;
            }
            std::process::exit(128 + sig.map_or(first_sig, |s| s as i32));
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use layerfs_api::Stop;

    pub struct SignalGuard;

    pub fn stop_on_signal(_stop: &Stop) -> std::io::Result<SignalGuard> {
        Ok(SignalGuard)
    }
}

pub use imp::stop_on_signal;
