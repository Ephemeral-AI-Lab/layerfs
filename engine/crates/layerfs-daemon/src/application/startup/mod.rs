//! Daemon startup: command line, configuration, serving assembly, the Store
//! install and the lifecycle owner.
pub(crate) mod cli;
pub(crate) mod config;
pub(crate) mod idle;
pub(crate) mod install;
pub(crate) mod lifecycle;
pub(crate) mod serving;
pub(crate) mod session;
pub(crate) mod trim;
