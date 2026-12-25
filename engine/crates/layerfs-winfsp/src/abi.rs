//! Status and file context shared by the safe adapter and its native shim.
pub(crate) type Status = u32;
pub(crate) const IO: Status = 0xc0000185;
pub(crate) const INVALID: Status = 0xc000000d;
pub(crate) const UNSUPPORTED: Status = 0xc00000bb;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Node {
    pub serial: u64,
    pub handle: u64,
    pub size: u64,
    pub time: u64,
    pub directory: u32,
    pub mode: u32,
    pub reparse: u32,
    pub aliases: u32,
    pub attributes: u32,
}
