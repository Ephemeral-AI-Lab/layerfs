//! The daemon's control-capacity read model: open connections and the single
//! admission limit.
//!
//! It is a plain value object shared by the daemon that publishes it, the
//! operator read that forwards it, and `sandbox.get` that exposes it as
//! `daemon_capacity`. Missing fields read as zero so versions can differ.
use crate::sdk::SdkValue;

/// The daemon backend method that returns this read model.
pub const OPERATION: &str = "backend.daemon.connection_failures";

/// The daemon's control-connection capacity: open connections and the limit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CapacityModel {
    /// Control connections currently open.
    pub open: i64,
    /// Most control connections the daemon admits at once.
    pub limit: i64,
}

impl CapacityModel {
    /// Parse one `backend.daemon.connection_failures` answer. A field the
    /// record does not carry reads as zero.
    #[must_use]
    pub fn parse(value: &SdkValue) -> Self {
        Self {
            open: value.get_int("open").unwrap_or(0),
            limit: value.get_int("limit").unwrap_or(0),
        }
    }

    /// The answer a daemon publishes for this model.
    #[must_use]
    pub fn to_sdk(&self) -> SdkValue {
        SdkValue::map([
            ("open", SdkValue::Int(self.open)),
            ("limit", SdkValue::Int(self.limit)),
        ])
    }
}
