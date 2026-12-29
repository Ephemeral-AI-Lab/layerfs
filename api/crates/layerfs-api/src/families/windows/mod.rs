//! Native Windows calls in CLI and SDK help order.
mod branch;
mod home;
mod project;
mod store;
mod workspace;

pub(crate) use crate::dispatch::table::{Cancellation, Route};
use crate::dispatch::{Families, Family};

/// No Windows table entry starts a Unix host worker or consumes a stop
/// token. Native empty-directory Init enforces its own timeout.
pub(crate) fn behavior(_family: &str, _call: &str) -> (Route, Cancellation) {
    (Route::Direct, Cancellation::Immediate)
}

/// The five families available with the Windows NFS controller.
pub fn families() -> Families {
    &[
        Family {
            name: "home",
            list: home::calls,
        },
        Family {
            name: "project",
            list: project::calls,
        },
        Family {
            name: "branch",
            list: branch::calls,
        },
        Family {
            name: "workspace",
            list: workspace::calls,
        },
        Family {
            name: "store",
            list: store::calls,
        },
    ]
}
