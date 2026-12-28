#[cfg(unix)]
#[allow(dead_code)]
#[path = "../support/client.rs"]
mod client;
mod codec;
#[cfg(unix)]
mod decode;
#[cfg(unix)]
#[allow(dead_code)]
#[path = "../support/rig.rs"]
mod rig;
#[cfg(unix)]
mod view;
