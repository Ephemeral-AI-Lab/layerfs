mod adapter;
mod commands;
mod docker_image_cache;
#[cfg(unix)]
#[path = "../support/engine.rs"]
mod engine;
mod lima;
mod provider_state;
#[cfg(unix)]
#[path = "../support/standin.rs"]
mod standin;
// Linux refuses to run a file open for writing; macOS runs it (#1365)
#[cfg(target_os = "linux")]
mod standin_race;
mod stop_force;
mod test_wait;
#[path = "../support/thread_limit.rs"]
mod thread_limit;
mod tool_threads;
