//! Library exports for layerfs-cli.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod discovery;
#[cfg(unix)]
pub mod help;
#[cfg(unix)]
pub mod output;
#[cfg(unix)]
pub mod parse;
#[cfg(unix)]
pub mod run;
#[cfg(unix)]
mod signals;
#[cfg(unix)]
pub mod style;
#[cfg(unix)]
mod usage_words;
#[cfg(unix)]
pub mod view;
#[cfg(unix)]
pub mod worker;

#[cfg(windows)]
#[path = "windows.rs"]
pub mod run;
