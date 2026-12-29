//! The ten call families, one folder each and one file per call (rules 8,
//! 10); each family's `mod.rs` lists its calls.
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

mod backup;
mod branch;
mod commit;
mod file;
pub(crate) mod home;
mod machine;
mod project;
mod sandbox;
mod store;
mod workspace;

use crate::dispatch::{Families, Family};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Direct,
    Host,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cancellation {
    Immediate,
    Cooperative,
    Cancellable,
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

catalog!(home, project, branch, commit, file, sandbox, workspace, machine, store, backup);
