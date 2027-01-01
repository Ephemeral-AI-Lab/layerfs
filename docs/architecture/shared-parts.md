# Shared parts

Keep each shared implementation in the lowest crate all its callers may use.
Name the module for the job it does. Check the dependency rules before moving it.

| I need to | Start here |
| --- | --- |
| Encode or decode hex | `layerfs_content::object::hex`, or `layerfs_protocol::sdk` for callers without content |
| Read wall time in milliseconds | `layerfs_os::clock` |
| Fill a random byte buffer | `layerfs_os::random::fill` |
| Read the PID namespace | `layerfs_os::process::pid_namespace` |
| Classify an accept error | `layerfs_os::accept::passing`, or `layerfs_machine::route::accept` for the guest worker |
| Quote one shell word | `layerfs_home::reply::outcome::shell_word` |
| Bound a control connection | `layerfs_protocol::duplex::fence::Fence` |
| Check an absolute project path | `layerfs_store_service::filesystem::path::path` |
| Sort spill records | `layerfs_persistence` in `storage/spill/sort.rs` |
| Write name hints in batches | `layerfs_history::catalog::write_bindings` |
| Store temporary rows | `layerfs_content` in `records.rs` |
| Read an entry by path | `layerfs_content::filesystem::tree::entries::TreeTable` |
| Wait for a child or process | `layerfs_os::process::wait` or `wait_while` |
| Lock a file | `layerfs_home::lock::flock` |

Run `python3 tools/check_product_boundary.py` before adding a helper.
It checks listed spellings in new files. Explain exceptions beside their paths.
Different durability, timeout or error rules can justify separate implementations.
