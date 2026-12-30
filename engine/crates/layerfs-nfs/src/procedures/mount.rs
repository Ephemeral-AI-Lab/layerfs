//! MOUNT program 100005 version 3 (RFC 1813 appendix I): one export, handed
//! out by its private path. A Windows UNC parent lists only its public name.
#[cfg(windows)]
use super::unc::{Directory, HANDLE, SHARE};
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
#[cfg(windows)]
pub enum Answer {
    Other,
    Grant,
    Unmount,
}

/// Per-record Windows grant tracking. The transport publishes a grant
/// or unmount only after writing the complete reply.
#[cfg(windows)]
pub struct Observation<'a> {
    pub directory: Option<&'a Directory>,
    pub granted: bool,
    pub answer: &'a mut Answer,
}

/// Decodes and answers one MOUNT call.
pub fn call(
    kernel: &Kernel,
    path: &str,
    #[cfg(windows)] observation: Observation<'_>,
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
            // Only a complete Windows MNT can qualify a later detach.
            #[cfg(windows)]
            if arguments.remaining() != 0 {
                return Err(Accept::GarbageArguments);
            }
            #[cfg(windows)]
            if observation.directory.is_some() && exported(asked, SHARE) {
                // This is a public directory, never a Workspace grant.
                out.u32(MNT3_OK).opaque(HANDLE).u32(1).u32(AUTH_UNIX);
                return Ok(());
            }
            if exported(asked, path) {
                out.u32(MNT3_OK);
                out.opaque(&kernel.encode(kernel.root()));
                out.u32(1).u32(AUTH_UNIX);
                #[cfg(windows)]
                {
                    *observation.answer = Answer::Grant;
                }
            } else {
                out.u32(MNT3ERR_NOENT);
            }
            Ok(())
        }
        // DUMP stays empty. EXPORT never includes the private path.
        2 | 5 => {
            #[cfg(windows)]
            if procedure == 5 && observation.directory.is_some() {
                out.bool(true).opaque(SHARE.as_bytes()).bool(false);
            }
            out.bool(false);
            Ok(())
        }
        3 => {
            let asked = arguments
                .opaque(MNTPATHLEN)
                .map_err(|_| Accept::GarbageArguments)?;
            #[cfg(windows)]
            if arguments.remaining() == 0
                && (exported(asked, path)
                    || (observation.granted
                        && observation.directory.is_some()
                        && exported(asked, SHARE)))
            {
                *observation.answer = Answer::Unmount;
            }
            #[cfg(not(windows))]
            let _ = asked;
            Ok(())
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
