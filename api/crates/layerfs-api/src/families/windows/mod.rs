//! Native Windows calls in CLI and SDK help order.
mod branch;
mod home;
mod project;
mod store;
mod workspace;

use crate::dispatch::{Families, Family};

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
