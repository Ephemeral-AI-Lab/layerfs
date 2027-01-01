//! Bounded protocol record error.
use std::fmt;

/// Invalid bounded control input; the mount channel owns authentication errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlError(pub &'static str);

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ControlError {}
