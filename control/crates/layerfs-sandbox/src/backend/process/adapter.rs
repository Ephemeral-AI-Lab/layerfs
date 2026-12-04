//! The `process` backend's adapter (`Backend::Process`); stored and shown as
//! `"process"` (G6).
use crate::backend::adapter::BackendAdapter;
use crate::{IsolationModel, MountDriver, ProviderCapabilities, SearchPathPolicy};

pub(crate) struct NativeBackend;
pub(crate) static ADAPTER: NativeBackend = NativeBackend;

impl BackendAdapter for NativeBackend {
    fn capabilities(&self) -> ProviderCapabilities {
        // loopback NFS on macOS; FUSE through `fusermount3` on Linux,
        // where it runs only the host environment
        let (name, mount_driver) = match cfg!(target_os = "linux") {
            true => ("process-linux", MountDriver::Fuse),
            false => ("process-macos", MountDriver::LoopbackNfs),
        };
        ProviderCapabilities {
            name,
            isolation: IsolationModel::HostProcess,
            mount_driver,
            requires_image: false,
            search_path_policy: SearchPathPolicy::InheritHost,
            supports_resource_limits: false,
            direct_store_access: true,
        }
    }
}
