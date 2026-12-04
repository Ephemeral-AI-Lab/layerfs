//! Linux platform facts for the process runtime, which runs only the
//! built-in host environment there (host mode): its daemon mounts as this
//! user through `fusermount3` (the daemon's `fuse-user` route), so its
//! mounts come off with `fusermount3 -u`/`-uz` (`mounts`). The mount table
//! (`/proc/self/mountinfo`) and the confined open of an inspection read are
//! the namespaces backend's `linux` facts, which fit unchanged.
pub(crate) mod mounts;
