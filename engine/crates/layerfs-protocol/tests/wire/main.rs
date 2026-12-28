mod admission;
mod capacity_model;
mod control_records;
mod daemon_setup_records;
mod duplex;
mod hello_status;
mod install_records;
mod merge_values;
mod observed_records;
mod status_wire_frozen;

// These are strings for the codec only. Keep the Unix bytes exactly as
// before. On Windows a rooted path also needs a prefix to be absolute.
fn host_path(suffix: &str) -> String {
    if cfg!(windows) {
        format!("C:{suffix}")
    } else {
        suffix.to_owned()
    }
}
