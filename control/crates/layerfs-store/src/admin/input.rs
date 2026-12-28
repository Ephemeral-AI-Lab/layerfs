//! Input passed by an in-process CLI call. Only a worker route can defer reading it.
use std::cell::RefCell;
use std::io::Read;

/// What a deferred CLI input holds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    /// `file write`'s content.
    Content,
    /// `file apply`'s JSON list of changes.
    Changes,
}

thread_local! {
    /// Set when a deferred `file apply` input this thread's call read is not
    /// JSON: the CLI parsed such an input itself before, and a wrong command
    /// line is exit 2, whichever route reads it.
    static NOT_JSON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(unix)]
/// Records that the deferred input is not JSON.
pub(crate) fn note_not_json() {
    NOT_JSON.with(|flag| flag.set(true));
}

/// Whether the last CLI call's deferred `file apply` input was not JSON;
/// clears the record.
pub fn take_input_not_json() -> bool {
    NOT_JSON.with(|flag| flag.replace(false))
}

/// A CLI input not yet read: stdin or an opened `--from` file.
pub struct Input {
    /// What it holds.
    pub kind: InputKind,
    /// Where it is read from, once.
    pub source: Box<dyn Read + Send>,
    /// The same open file when the input is a regular file, sharing its
    /// offset: a `file apply` list is checked against the worker's budget
    /// through it before anything is sent, and the offset restored. Any
    /// other input gets one when the route is chosen (its spool file).
    pub file: Option<std::fs::File>,
}

thread_local! {
    static INPUT: RefCell<Option<Input>> = const { RefCell::new(None) };
}

/// Runs `call` with the CLI's deferred `input`, taken by the first write
/// whose route is chosen; an input nothing took is dropped unread.
pub fn with_input<T>(input: Option<Input>, call: impl FnOnce() -> T) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            INPUT.with(|held| held.borrow_mut().take());
        }
    }
    NOT_JSON.with(|flag| flag.set(false));
    INPUT.with(|held| *held.borrow_mut() = input);
    let _clear = Clear;
    call()
}

/// Whether this thread's call has a deferred input not yet taken.
pub fn deferred() -> bool {
    INPUT.with(|held| held.borrow().is_some())
}

#[cfg(unix)]
/// The deferred input, for the one method that reads it.
pub(crate) fn take(method: &str) -> Option<Input> {
    matches!(method, "file.write" | "file.apply")
        .then(|| INPUT.with(|held| held.borrow_mut().take()))
        .flatten()
}
