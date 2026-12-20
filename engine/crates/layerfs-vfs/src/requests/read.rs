//! READ and READLINK: one owner visit, at most one base read, then the reply.
use super::lookup::Custody;
use super::ReadFailure;
use crate::ports::mount::{RequestServices, ServiceError, ServiceReply};
use crate::{KernelReadOperation, KernelWindow, Refusal};
use layerfs_overlay::{KernelMount, OverlayError, CELL_BYTES, READ_WINDOW};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadDataInput {
    File { offset: u64, length: u32 },
    Link,
}

/// The bytes of one READ or READLINK reply. Its request holds nothing in the
/// engine: no source, reader or lease was recorded, so nothing is released
/// after the reply and dropping this value is all that ends it.
pub struct KernelData {
    bytes: Bytes,
    logical_len: Option<u64>,
    inherited: Option<[u8; 32]>,
}
enum Bytes {
    /// A file window the visit decided whole, still in its completion.
    Visit(ServiceReply<Arc<KernelWindow>>),
    Owned(Vec<u8>),
}
impl KernelData {
    pub fn bytes(&self) -> &[u8] {
        match &self.bytes {
            Bytes::Visit(window) => window.get().whole(false).unwrap_or_default(),
            Bytes::Owned(data) => data,
        }
    }
    /// The regular file's logical length from the same view as these bytes.
    pub fn logical_len(&self) -> Option<u64> {
        self.logical_len
    }
    /// The base root every byte was read at, when the inode had no local
    /// row at the visit: the bytes are then the inode's content at that root.
    pub fn inherited_root(&self) -> Option<[u8; 32]> {
        self.inherited
    }

    /// One read-only owner visit copies the window's local bytes and names
    /// the base root the rest belongs to. Only when the rest is needed does
    /// the request take one Store reader and read it at that root. A window
    /// decided locally, a refusal and a window at or beyond a remembered end
    /// of file take no reader and read nothing from the Store. Each step runs
    /// on the thread serving the request (a FUSE mount's receive loop), so
    /// nothing is handed to another thread.
    ///
    /// The answer is the inode as it stood at the visit. A failure owns
    /// nothing in the engine either.
    pub async fn read(
        services: Arc<dyn RequestServices>,
        mount: KernelMount,
        request: u64,
        serial: u64,
        handle: Option<u64>,
        input: ReadDataInput,
    ) -> Result<Result<Self, Refusal>, ReadFailure> {
        Self::read_guarded(services, mount, request, serial, handle, input, ()).await
    }

    /// Keeps the caller's descriptor claim through the owner visit. Once
    /// the visit decides the window, fetching inherited bytes needs only
    /// the immutable root and the local bytes the job already supplied.
    pub async fn read_guarded(
        services: Arc<dyn RequestServices>,
        mount: KernelMount,
        request: u64,
        serial: u64,
        handle: Option<u64>,
        input: ReadDataInput,
        guard: impl Send,
    ) -> Result<Result<Self, Refusal>, ReadFailure> {
        let operation = KernelReadOperation::Data { serial };
        let mut custody = Custody::unowned(services, mount, request, serial, handle, operation);
        custody.data_input = Some(input);
        match custody.window(input, guard).await {
            Ok(answer) => Ok(answer),
            Err(reason) => Err(ReadFailure::new(reason, custody)),
        }
    }
}
impl Custody {
    async fn window(
        &self,
        input: ReadDataInput,
        guard: impl Send,
    ) -> Result<Result<KernelData, Refusal>, ServiceError> {
        let (offset, length, link) = match input {
            ReadDataInput::File { offset, length } => (offset, length, false),
            ReadDataInput::Link => (0, CELL_BYTES as u32, true),
        };
        if length as usize > READ_WINDOW {
            return Err(Box::new(OverlayError::Invalid("kernel read window")));
        }
        let (mount, serial, handle) = self.target();
        let visit = self
            .services
            .read_visit(mount, serial, handle, offset, length)
            .await;
        drop(guard);
        let visit = visit?;
        if visit.get().whole(link).is_some() {
            let window = visit.get();
            let logical_len = window
                .local
                .as_ref()
                .map(|local| local.size)
                .or(window.length);
            let inherited = window.local.is_none().then_some(window.root);
            return Ok(Ok(KernelData {
                bytes: Bytes::Visit(visit),
                logical_len,
                inherited,
            }));
        }
        // The request's own copy: the job and its receipt are gone before any
        // provider wait.
        let window = KernelWindow::clone(visit.get());
        drop(visit);
        let inherited = window.local.is_none().then_some(window.root);
        let base = if window.inherits(offset, link) {
            // One Store reader, admitted outside the owner job.
            Some(self.services.base().await?)
        } else {
            None
        };
        let answer = window.finish_with_len(base.as_ref(), serial, offset, length, link);
        drop(base); // Return the actual reader before the reply.
        match answer {
            Ok(answer) => Ok(answer.map(|(data, logical_len)| KernelData {
                bytes: Bytes::Owned(data),
                logical_len,
                inherited,
            })),
            Err(error) => Err(self.services.failed_base_read(error.into())),
        }
    }
}
