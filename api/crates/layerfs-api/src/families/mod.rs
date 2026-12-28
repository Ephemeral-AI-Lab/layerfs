//! The ten call families, one folder each and one file per call (rules 8,
//! 10); each family's `mod.rs` lists its calls.
#[cfg(unix)]
mod backup;
#[cfg(unix)]
mod branch;
#[cfg(unix)]
mod commit;
#[cfg(unix)]
mod file;
pub(crate) mod home;
#[cfg(unix)]
mod machine;
#[cfg(unix)]
mod project;
#[cfg(unix)]
mod sandbox;
#[cfg(unix)]
mod store;
mod workspace;

use crate::dispatch::{Families, Family};

/// The ten families, in the order help lists them, the same from the
/// `layerfs` binary and Node.
pub fn families() -> Families {
    &[
        Family {
            name: "home",
            list: home::calls,
        },
        #[cfg(unix)]
        Family {
            name: "project",
            list: project::calls,
        },
        #[cfg(unix)]
        Family {
            name: "branch",
            list: branch::calls,
        },
        #[cfg(unix)]
        Family {
            name: "commit",
            list: commit::calls,
        },
        #[cfg(unix)]
        Family {
            name: "file",
            list: file::calls,
        },
        #[cfg(unix)]
        Family {
            name: "sandbox",
            list: sandbox::calls,
        },
        Family {
            name: "workspace",
            list: workspace::calls,
        },
        #[cfg(unix)]
        Family {
            name: "machine",
            list: machine::calls,
        },
        #[cfg(unix)]
        Family {
            name: "store",
            list: store::calls,
        },
        #[cfg(unix)]
        Family {
            name: "backup",
            list: backup::calls,
        },
    ]
}
