//! Expand family declarations into the call table and its routing rules.
// Declare each call and its independent host and cancellation rules together.
// Keep the public Call struct and its JSON representation unchanged.
macro_rules! calls {
    ($($entry:path => $route:ident, $stop:ident;)+) => {
        pub(super) fn calls() -> crate::dispatch::Calls {
            &[$($entry),+]
        }

        pub(super) fn behavior(name: &str) -> (super::Route, super::Cancellation) {
            $(if name == $entry.call {
                return (super::Route::$route, super::Cancellation::$stop);
            })+
            (super::Route::Direct, super::Cancellation::Immediate)
        }
    };
}

macro_rules! catalog {
    ($($family:ident),+) => {
        /// The ten families in help order, shared by the CLI and Node.
        pub fn families() -> Families {
            &[$(Family { name: stringify!($family), list: $family::calls }),+]
        }

        pub(crate) fn behavior(family: &str, call: &str) -> (Route, Cancellation) {
            match family {
                $(stringify!($family) => $family::behavior(call),)+
                _ => (Route::Direct, Cancellation::Immediate),
            }
        }
    };
}
