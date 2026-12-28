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

/// Path-specific observations only, applied after the reply write.
pub enum Answer {
    Other,
    Grant,
    Unmount,
}

/// Decodes and answers one MOUNT call.
pub fn call(
    kernel: &Kernel,
    path: &str,
    procedure: u32,
    arguments: &mut Reader<'_>,
    out: &mut Writer,
) -> Result<Answer, Accept> {
    match procedure {
        0 | 4 => Ok(Answer::Other),
        1 => {
            let asked = arguments
                .opaque(MNTPATHLEN)
                .map_err(|_| Accept::GarbageArguments)?;
            // Only a complete Windows MNT can qualify a later detach.
            #[cfg(windows)]
            if arguments.remaining() != 0 {
                return Err(Accept::GarbageArguments);
            }
            if exported(asked, path) {
                out.u32(MNT3_OK);
                out.opaque(&kernel.encode(kernel.root()));
                out.u32(1).u32(AUTH_UNIX);
                Ok(Answer::Grant)
            } else {
                out.u32(MNT3ERR_NOENT);
                Ok(Answer::Other)
            }
        }
        // DUMP and EXPORT: empty lists.
        2 | 5 => {
            out.bool(false);
            Ok(Answer::Other)
        }
        3 => {
            let asked = arguments
                .opaque(MNTPATHLEN)
                .map_err(|_| Accept::GarbageArguments)?;
            Ok(if arguments.remaining() == 0 && exported(asked, path) {
                Answer::Unmount
            } else {
                Answer::Other
            })
        }
        _ => Err(Accept::ProcedureUnavailable),
    }
}
/// Whether a call of `procedure` names the export: MNT or UMNT of `path`.
pub fn names_path(path: &str, procedure: u32, arguments: &mut Reader<'_>) -> bool {
    matches!(procedure, 1 | 3)
        && (arguments.opaque(MNTPATHLEN)).is_ok_and(|asked| exported(asked, path))
        && (!cfg!(windows) || arguments.remaining() == 0)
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
