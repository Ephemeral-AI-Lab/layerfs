//! MOUNT program 100005 version 3 (RFC 1813 appendix I): one export, handed
//! out by its path alone. No procedure tells the path.
use crate::{
    kernel::Kernel,
    protocol::{
        rpc::Accept,
        xdr::{Reader, Writer},
    },
};

pub const PROGRAM: u32 = 100_005;
pub const VERSION: u32 = 3;
const MNTPATHLEN: usize = 1024;
const MNT3_OK: u32 = 0;
const MNT3ERR_NOENT: u32 = 2;
const AUTH_UNIX: u32 = 1;

/// Decodes and answers one MOUNT call for the export named `path`.
pub fn call(
    kernel: &Kernel,
    path: &str,
    procedure: u32,
    arguments: &mut Reader<'_>,
    out: &mut Writer,
) -> Result<(), Accept> {
    match procedure {
        0 | 4 => Ok(()),
        1 => {
            let asked = arguments
                .opaque(MNTPATHLEN)
                .map_err(|_| Accept::GarbageArguments)?;
            if exported(asked, path) {
                out.u32(MNT3_OK);
                out.opaque(&kernel.encode(kernel.root()));
                out.u32(1).u32(AUTH_UNIX);
            } else {
                out.u32(MNT3ERR_NOENT);
            }
            Ok(())
        }
        // DUMP and EXPORT: empty lists.
        2 | 5 => {
            out.bool(false);
            Ok(())
        }
        3 => {
            arguments
                .opaque(MNTPATHLEN)
                .map_err(|_| Accept::GarbageArguments)?;
            Ok(())
        }
        _ => Err(Accept::ProcedureUnavailable),
    }
}
/// Whether a call of `procedure` names the export: MNT or UMNT of `path`.
pub fn names_path(path: &str, procedure: u32, arguments: &mut Reader<'_>) -> bool {
    matches!(procedure, 1 | 3)
        && (arguments.opaque(MNTPATHLEN)).is_ok_and(|asked| exported(asked, path))
}
/// The export path, compared without trailing slashes ("/" names the root).
fn exported(asked: &[u8], path: &str) -> bool {
    let trim = |bytes: &[u8]| -> Vec<u8> {
        let mut bytes = bytes.to_vec();
        while bytes.len() > 1 && bytes.last() == Some(&b'/') {
            bytes.pop();
        }
        bytes
    };
    trim(asked) == trim(path.as_bytes())
}
