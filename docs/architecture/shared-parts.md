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

### Operating system randomness

[`layerfs_os::random::fill`](../../engine/crates/layerfs-os/src/random.rs)
fills the caller's buffer or reports failure. Unix reads `/dev/urandom`.
Only Windows uses the existing `getrandom` 0.2.17 package directly.
NFS export names, Commit attempt IDs and SQLite compaction use this
same interface. Callers discard the buffer on failure.

### Observation waits

The [OS tests](../../engine/crates/layerfs-os/tests/facts/shared.rs)
exercise the common wait contract on both platforms. Listener errors
use the host's own codes. Process boot identity and signal delivery
belong to the Unix implementation.

The [controller](../../control/crates/layerfs-sandbox/src/route/daemon/channel/windows.rs)
uses `layerfs_os::process::wait` for the child it owns. The same fixed
interval observer checks the old UNC client and its replacement grant
against a single deadline. [Receipt joins](../../control/crates/layerfs-sandbox/src/record/receipts.rs)
and [Unix process groups](../../engine/crates/layerfs-os/src/process/groups.rs)
use `wait_bounded`. A completed observation or error wins even at the
deadline. A pending observation can spend only the remaining budget.
The fixed-interval `wait` retains its full pause.

For transport waits the [NFS server](../../engine/crates/layerfs-nfs/src/server.rs)
caps short pauses at one millisecond. The duplex channel can wake both
directions as soon as the first caller quarantines the socket.

| Windows transport | Reason for the local wait |
| --- | --- |
| [Direct drain](../../engine/crates/layerfs-nfs/src/server/windows.rs) | Bound the pause by the remaining seal budget. The listener and established connections must both be quiet at the same observation. |
| [Record I/O](../../engine/crates/layerfs-nfs/src/windows_stream.rs) | Lock admission shares the seal deadline. Idle connections use a variable delay and wake on shutdown. |
| [Duplex I/O](../../engine/crates/layerfs-protocol/src/duplex/channel.rs) | A nonblocking socket can report zero progress. A condition variable bounds the pause between 250 microseconds and 8 milliseconds. Shutdown wakes the waiters. The mutex protects wait registration only. The framer retains the partial transfer. |
