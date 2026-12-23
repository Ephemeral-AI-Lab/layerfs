//! Test-only re-exports for protocol checks that live outside product source.
use crate::procedures::program;
use crate::protocol::{attributes::Status, xdr::Writer};

/// Runs [`program::read_into_xdr`]'s window loop against `read_window` so
/// protocol tests can inject partial-window failures and `u64` offset
/// overflows through the production XDR reply builder.
pub fn read_into_xdr<F>(offset: u64, count: u32, out: &mut Writer, read_window: F)
where
    F: FnMut(u64, u32, &mut Vec<u8>) -> Result<bool, Status>,
{
    program::read_windows_into_xdr(offset, count, out, read_window);
}
