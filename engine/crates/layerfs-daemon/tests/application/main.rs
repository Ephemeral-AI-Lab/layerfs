mod accept_failures;
mod daemon_slots;
mod hello_version_refusal;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
#[path = "../support/install/host.rs"]
mod host;
mod lifetime;
mod slot_state;
mod telemetry_recording;
mod trim_quiet;
