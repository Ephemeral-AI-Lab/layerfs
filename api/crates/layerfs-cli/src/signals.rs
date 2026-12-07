#[cfg(unix)]
mod imp {
    use layerfs_api::Stop;
    use nix::sys::signal::{SigSet, Signal};
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Once;

    const THREAD: &str = "layerfs-signals";
    static HOOK: Once = Once::new();
    /// Set once the command's answer is written in full: right after its
    /// last write returns, before anything is dropped.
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
    /// answer's own code (owner decision I2). A wait that fails is
    /// reported on stderr and not retried: the signals are unblocked on
    /// their thread, so either one then ends the process at once by its
    /// default action ([`failed`]).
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

    /// The next of `signals`, or why the wait failed.
    fn next(signals: &SigSet) -> Result<Signal, String> {
        #[cfg(feature = "store-fault")]
        if super::made_to_fail() {
            // a test that also names `layerfs:BeforeWaitFails` parks here
            // first, so a signal it sends is pending when the wait fails
            layerfs_store::admin::stage::gate::reach("layerfs:BeforeWaitFails", &|| false);
            return Err("made to fail by a test".to_owned());
        }
        match std::panic::catch_unwind(AssertUnwindSafe(|| signals.wait())) {
            Ok(Ok(signal)) => Ok(signal),
            Ok(Err(errno)) => Err(errno.to_string()),
            Err(_) => Err("the wait panicked".to_owned()),
        }
    }

    /// The first of `signals` asks `stop` to stop the call; a later one
    /// before the answer is written ends the process with
    /// [`crate::run::UNKNOWN`]. A failed wait goes to [`failed`].
    fn wait(signals: SigSet, stop: Stop) {
        if let Err(why) = next(&signals) {
            failed(&signals, &why);
        }
        stop.request();
        loop {
            match next(&signals) {
                Ok(_) if ANSWERED.load(Ordering::SeqCst) => {}
                Ok(_) => std::process::exit(i32::from(crate::run::UNKNOWN)),
                Err(why) => failed(&signals, &why),
            }
        }
    }

    /// A wait for `signals` failed. It is not retried: the failure is
    /// written to stderr first, then the signals are unblocked on this
    /// thread, the one thread the process has that may take them, so one
    /// pending now or sent later ends the process at once by its default
    /// action (no stop is asked for and there is no exit code: the outcome
    /// is unknown, as with [`crate::run::UNKNOWN`]). The report comes
    /// before the unblock, so a signal already pending cannot end the
    /// process unreported (#373 review F10); an unblock that fails is
    /// reported too. The thread then sleeps for good.
    fn failed(signals: &SigSet, why: &str) -> ! {
        crate::output::diagnostic(&format!(
            "layerfs: waiting for SIGINT and SIGTERM failed ({why}); from now on either ends \
             the process at once"
        ));
        if let Err(error) = signals.thread_unblock() {
            crate::output::diagnostic(&format!(
                "layerfs: SIGINT and SIGTERM stay blocked ({error}): neither ends the process now"
            ));
        }
        loop {
            std::thread::park();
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

/// The command's answer, `code`, is written in full: called right after
/// its last write, so nothing the call holds is dropped before a second
/// signal stops ending the process with exit 3. With `store-fault` (tests
/// only) the process then parks at `layerfs:Answered` when a test names
/// that point (`layerfs-store` `admin/stage.rs`).
pub fn answered(code: std::process::ExitCode) -> std::process::ExitCode {
    imp::answered();
    #[cfg(feature = "store-fault")]
    layerfs_store::admin::stage::gate::reach("layerfs:Answered", &|| false);
    code
}

/// With `store-fault` (tests only): a test that names the point
/// `layerfs:WaitFails` makes every signal wait fail.
#[cfg(feature = "store-fault")]
fn made_to_fail() -> bool {
    std::env::var(layerfs_store::admin::stage::gate::POINT_ENV)
        .is_ok_and(|named| named.split(',').any(|point| point == "layerfs:WaitFails"))
}
