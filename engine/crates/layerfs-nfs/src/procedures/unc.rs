//! The Windows redirector needs a listed share for path-based RENAME.
//! The listed directory is synthetic. Its handle can never name a Workspace
//! inode. Only an exact LOOKUP of the independent, unlisted child admits one.
use super::{mount::Answer, program};
use crate::{
    kernel::Kernel,
    protocol::{
        attributes::Status,
        rpc::Accept,
        xdr::{Garbage, Reader, Writer},
    },
};

pub(crate) const SHARE: &str = "/layerfs";
// Distinct from the 25-byte Workspace handles. No mount identity or
// Workspace credential is encoded in the public handle.
pub(crate) const HANDLE: &[u8] = b"LayerFS Windows NFSv3 UNC parent";

pub(crate) struct Directory {
    child: [u8; 32],
}

impl Directory {
    pub fn parse(path: &str) -> Option<Self> {
        let child = path.strip_prefix(SHARE)?.strip_prefix('/')?.as_bytes();
        if !child
            .iter()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return None;
        }
        Some(Self {
            child: child.try_into().ok()?,
        })
    }

    pub fn request<'a>(&self, op: u32, args: &Reader<'a>) -> Option<Reader<'a>> {
        let mut input = args.preview();
        (op != 0 && input.opaque(64).ok()? == HANDLE).then_some(input)
    }

    pub fn names_child(&self, op: u32, args: &Reader<'_>) -> bool {
        op == 3
            && self.request(op, args).is_some_and(|mut q| {
                q.opaque(255) == Ok(self.child.as_slice()) && q.remaining() == 0
            })
    }

    // A read-only directory with no enumerable children. Workspace inode
    // numbers start at one. This directory owns no lookup or kernel state.
    fn attr(kernel: &Kernel, out: &mut Writer) {
        let id = kernel.identity();
        out.u32(2).u32(0o555).u32(3).u32(id.uid).u32(id.gid);
        out.u64(0).u64(0).u32(0).u32(0).u64(id.fsid).u64(0);
        out.u64(0).u64(0).u64(0);
    }

    pub fn call(
        &self,
        kernel: &Kernel,
        op: u32,
        mut args: Reader<'_>,
        out: &mut Writer,
    ) -> Result<Answer, Accept> {
        let bad = |_: Garbage| Accept::GarbageArguments;
        let success = |out: &mut Writer| {
            out.u32(Status::Ok.code()).bool(true);
            Self::attr(kernel, out);
        };
        match op {
            1 => {
                out.u32(Status::Ok.code());
                Self::attr(kernel, out);
            }
            3 => {
                let name = args.opaque(4096).map_err(bad)?;
                if args.remaining() != 0 {
                    return Err(Accept::GarbageArguments);
                }
                if name == self.child.as_slice() {
                    let root = kernel.root();
                    match kernel.getattr(root) {
                        Ok(stat) => {
                            out.u32(Status::Ok.code()).opaque(&kernel.encode(root));
                            kernel.identity().post_op(out, &stat);
                            out.bool(true);
                            Self::attr(kernel, out);
                            return Ok(Answer::Grant);
                        }
                        Err(why) => {
                            out.u32(why.code());
                        }
                    }
                } else if matches!(name, b"." | b"..") {
                    out.u32(Status::Ok.code()).opaque(HANDLE).bool(true);
                    Self::attr(kernel, out);
                } else {
                    out.u32(Status::NoEnt.code());
                }
                out.bool(true);
                Self::attr(kernel, out);
            }
            4 => {
                let requested = args.u32().map_err(bad)?;
                success(out);
                out.u32(requested & 3); // READ | LOOKUP
            }
            5 | 6 => {
                out.u32(Status::IsDir.code()).bool(false);
            }
            16 | 17 => {
                let cookie = args.u64().map_err(bad)?;
                let _verifier = args.u64().map_err(bad)?;
                let count = args.u32().map_err(bad)?;
                let max = if op == 17 {
                    args.u32().map_err(bad)?
                } else {
                    count
                };
                if cookie != 0 {
                    out.u32(Status::BadCookie.code()).bool(false);
                } else if count < 8 || (max as usize) < super::directory::FIXED {
                    out.u32(Status::TooSmall.code()).bool(false);
                } else {
                    success(out);
                    out.u64(0).bool(false).bool(true);
                }
            }
            18..=20 => {
                success(out);
                program::filesystem(op, out);
            }
            2 | 7..=15 | 21 => {
                program::failed(op, Status::RoFs, out);
            }
            _ => return Err(Accept::ProcedureUnavailable),
        }
        Ok(Answer::Other)
    }
}
