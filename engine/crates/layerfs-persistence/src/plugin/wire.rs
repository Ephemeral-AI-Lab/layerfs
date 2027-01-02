//! Out-of-process Sidecar IPC framing over Unix Domain Sockets (`UDS`).
//!
//! Wire format: `[len_be: u32][tag: u8][body...]`, bounded to
//! `MAX_PLUGIN_WINDOW_BYTES` before copying or allocating. Any transport or
//! framing error poisons the client stream so desynchronized bytes are never
//! reused, and `Uncertain` is propagated faithfully without retries.

use crate::plugin::taxonomy::{DataPlugin, PluginError, PluginManifest, MAX_PLUGIN_WINDOW_BYTES};
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

const TAG_HANDSHAKE: u8 = 1;
const TAG_APPLY_DELTA: u8 = 2;
const TAG_APPEND_EVENTS: u8 = 3;
const TAG_HEALTH: u8 = 4;
const TAG_SHUTDOWN: u8 = 5;

const TAG_HANDSHAKE_ACK: u8 = 101;
const TAG_APPLY_ACK: u8 = 102;
const TAG_EVENT_ACK: u8 = 103;
const TAG_HEALTH_ACK: u8 = 104;
const TAG_ERROR: u8 = 199;
const MAX_ERROR_DETAIL_BYTES: usize = 512;

/// Request frame sent from LayerFS host to an out-of-process Sidecar plugin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostFrame {
    /// Initial capability and fence negotiation.
    Handshake {
        /// Protocol version (`1`).
        proto_version: u16,
        /// Bound external namespace identity.
        store_id: ExternalStoreId,
        /// Authoritative catalog generation.
        generation: u64,
    },
    /// Bounded batch of canonical delta records.
    ApplyDelta {
        /// Target contiguous `commit_seq`.
        head_seq: u64,
        /// Encoded delta payload.
        payload: Vec<u8>,
    },
    /// Bounded batch of telemetry events.
    AppendEvents {
        /// Number of events encoded inside `payload`.
        count: u32,
        /// Encoded event payload.
        payload: Vec<u8>,
    },
    /// Liveness and lag probe.
    Health {
        /// Caller's observed head sequence.
        head_seq: u64,
    },
    /// Graceful shutdown notification.
    Shutdown,
}

/// Reply frame sent from an out-of-process Sidecar plugin back to LayerFS.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PluginFrame {
    /// Handshake acknowledgement.
    HandshakeAck {
        /// Plugin identifier.
        plugin_id: String,
        /// Protocol version (`1`).
        proto_version: u16,
    },
    /// Delta application acknowledgement.
    ApplyAck {
        /// Monotonic `commit_seq` applied durably.
        applied_seq: u64,
    },
    /// Telemetry event acceptance count.
    EventAck {
        /// Accepted events.
        accepted: u32,
    },
    /// Health snapshot.
    HealthAck {
        /// Ready flag.
        ok: bool,
        /// Applied `commit_seq`.
        applied_seq: u64,
        /// Resident bytes reported by sidecar.
        rss_bytes: u64,
    },
    /// Explicit error (preserving `Uncertain`).
    Error {
        /// True if outcome may have committed on the target DB.
        uncertain: bool,
        /// Bounded human-readable reason without secrets.
        detail: String,
    },
}

/// Writes one length-prefixed frame, enforcing `MAX_PLUGIN_WINDOW_BYTES`.
pub fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> Result<(), PersistenceError> {
    if payload.is_empty() || payload.len() > MAX_PLUGIN_WINDOW_BYTES {
        return Err(PersistenceError::Malformed);
    }
    let len = u32::try_from(payload.len()).map_err(|_| PersistenceError::Malformed)?;
    writer
        .write_all(&len.to_be_bytes())
        .map_err(|_| PersistenceError::Uncertain)?;
    writer
        .write_all(payload)
        .map_err(|_| PersistenceError::Uncertain)?;
    writer.flush().map_err(|_| PersistenceError::Uncertain)
}

/// Reads one length-prefixed frame, rejecting oversized lengths before
/// allocating. Returns `Ok(None)` only on clean EOF at a frame boundary.
pub fn read_frame_opt<R: Read>(reader: &mut R) -> Result<Option<Vec<u8>>, PersistenceError> {
    let mut len_buf = [0u8; 4];
    let mut filled = 0usize;
    while filled < 4 {
        match reader.read(&mut len_buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(PersistenceError::Uncertain),
            Ok(n) => filled += n,
            Err(_) => return Err(PersistenceError::Uncertain),
        }
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_PLUGIN_WINDOW_BYTES {
        return Err(PersistenceError::Malformed);
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .map_err(|_| PersistenceError::Uncertain)?;
    Ok(Some(buf))
}

/// Reads one length-prefixed frame, treating EOF as `Uncertain`.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, PersistenceError> {
    read_frame_opt(reader)?.ok_or(PersistenceError::Uncertain)
}

/// Encodes a [`HostFrame`], checking `MAX_PLUGIN_WINDOW_BYTES` before copying.
pub fn encode_host_frame(frame: &HostFrame) -> Result<Vec<u8>, PersistenceError> {
    let size = match frame {
        HostFrame::Handshake { .. } => 1 + 42,
        HostFrame::ApplyDelta { payload, .. } => 1 + 8 + payload.len(),
        HostFrame::AppendEvents { payload, .. } => 1 + 4 + payload.len(),
        HostFrame::Health { .. } => 1 + 8,
        HostFrame::Shutdown => 1,
    };
    if size > MAX_PLUGIN_WINDOW_BYTES {
        return Err(PersistenceError::Malformed);
    }
    let mut out = Vec::with_capacity(size);
    match frame {
        HostFrame::Handshake {
            proto_version,
            store_id,
            generation,
        } => {
            out.push(TAG_HANDSHAKE);
            out.extend_from_slice(&proto_version.to_be_bytes());
            out.extend_from_slice(store_id.as_bytes());
            out.extend_from_slice(&generation.to_be_bytes());
        }
        HostFrame::ApplyDelta { head_seq, payload } => {
            out.push(TAG_APPLY_DELTA);
            out.extend_from_slice(&head_seq.to_be_bytes());
            out.extend_from_slice(payload);
        }
        HostFrame::AppendEvents { count, payload } => {
            out.push(TAG_APPEND_EVENTS);
            out.extend_from_slice(&count.to_be_bytes());
            out.extend_from_slice(payload);
        }
        HostFrame::Health { head_seq } => {
            out.push(TAG_HEALTH);
            out.extend_from_slice(&head_seq.to_be_bytes());
        }
        HostFrame::Shutdown => out.push(TAG_SHUTDOWN),
    }
    Ok(out)
}

/// Decodes a [`HostFrame`].
pub fn decode_host_frame(buf: &[u8]) -> Result<HostFrame, PersistenceError> {
    let (&tag, rest) = buf.split_first().ok_or(PersistenceError::Malformed)?;
    match tag {
        TAG_HANDSHAKE if rest.len() == 42 => {
            let proto_version = u16::from_be_bytes([rest[0], rest[1]]);
            let store_bytes: [u8; 32] = rest[2..34]
                .try_into()
                .map_err(|_| PersistenceError::Malformed)?;
            let generation = u64::from_be_bytes(
                rest[34..42]
                    .try_into()
                    .map_err(|_| PersistenceError::Malformed)?,
            );
            Ok(HostFrame::Handshake {
                proto_version,
                store_id: ExternalStoreId::from_bytes(store_bytes),
                generation,
            })
        }
        TAG_APPLY_DELTA if rest.len() >= 8 => Ok(HostFrame::ApplyDelta {
            head_seq: u64::from_be_bytes(
                rest[..8]
                    .try_into()
                    .map_err(|_| PersistenceError::Malformed)?,
            ),
            payload: rest[8..].to_vec(),
        }),
        TAG_APPEND_EVENTS if rest.len() >= 4 => Ok(HostFrame::AppendEvents {
            count: u32::from_be_bytes(
                rest[..4]
                    .try_into()
                    .map_err(|_| PersistenceError::Malformed)?,
            ),
            payload: rest[4..].to_vec(),
        }),
        TAG_HEALTH if rest.len() == 8 => Ok(HostFrame::Health {
            head_seq: u64::from_be_bytes(rest.try_into().map_err(|_| PersistenceError::Malformed)?),
        }),
        TAG_SHUTDOWN if rest.is_empty() => Ok(HostFrame::Shutdown),
        _ => Err(PersistenceError::Malformed),
    }
}

/// Encodes a [`PluginFrame`], checking `MAX_PLUGIN_WINDOW_BYTES` before copying.
pub fn encode_plugin_frame(frame: &PluginFrame) -> Result<Vec<u8>, PersistenceError> {
    let size = match frame {
        PluginFrame::HandshakeAck { plugin_id, .. } => 1 + 2 + plugin_id.len(),
        PluginFrame::ApplyAck { .. } => 1 + 8,
        PluginFrame::EventAck { .. } => 1 + 4,
        PluginFrame::HealthAck { .. } => 1 + 17,
        PluginFrame::Error { detail, .. } => 1 + 1 + detail.len().min(MAX_ERROR_DETAIL_BYTES),
    };
    if size > MAX_PLUGIN_WINDOW_BYTES {
        return Err(PersistenceError::Malformed);
    }
    let mut out = Vec::with_capacity(size);
    match frame {
        PluginFrame::HandshakeAck {
            plugin_id,
            proto_version,
        } => {
            if plugin_id.is_empty() || plugin_id.len() > 63 {
                return Err(PersistenceError::Malformed);
            }
            out.push(TAG_HANDSHAKE_ACK);
            out.extend_from_slice(&proto_version.to_be_bytes());
            out.extend_from_slice(plugin_id.as_bytes());
        }
        PluginFrame::ApplyAck { applied_seq } => {
            out.push(TAG_APPLY_ACK);
            out.extend_from_slice(&applied_seq.to_be_bytes());
        }
        PluginFrame::EventAck { accepted } => {
            out.push(TAG_EVENT_ACK);
            out.extend_from_slice(&accepted.to_be_bytes());
        }
        PluginFrame::HealthAck {
            ok,
            applied_seq,
            rss_bytes,
        } => {
            out.push(TAG_HEALTH_ACK);
            out.push(u8::from(*ok));
            out.extend_from_slice(&applied_seq.to_be_bytes());
            out.extend_from_slice(&rss_bytes.to_be_bytes());
        }
        PluginFrame::Error { uncertain, detail } => {
            out.push(TAG_ERROR);
            out.push(u8::from(*uncertain));
            let clipped = truncate_utf8(detail, MAX_ERROR_DETAIL_BYTES);
            out.extend_from_slice(clipped.as_bytes());
        }
    }
    Ok(out)
}

/// Decodes a [`PluginFrame`], strictly requiring boolean tags in `{0, 1}`.
pub fn decode_plugin_frame(buf: &[u8]) -> Result<PluginFrame, PersistenceError> {
    let (&tag, rest) = buf.split_first().ok_or(PersistenceError::Malformed)?;
    match tag {
        TAG_HANDSHAKE_ACK if (3..=65).contains(&rest.len()) => {
            let proto_version = u16::from_be_bytes([rest[0], rest[1]]);
            let plugin_id =
                String::from_utf8(rest[2..].to_vec()).map_err(|_| PersistenceError::Malformed)?;
            if plugin_id.is_empty()
                || !plugin_id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
            {
                return Err(PersistenceError::Malformed);
            }
            Ok(PluginFrame::HandshakeAck {
                plugin_id,
                proto_version,
            })
        }
        TAG_APPLY_ACK if rest.len() == 8 => Ok(PluginFrame::ApplyAck {
            applied_seq: u64::from_be_bytes(
                rest.try_into().map_err(|_| PersistenceError::Malformed)?,
            ),
        }),
        TAG_EVENT_ACK if rest.len() == 4 => Ok(PluginFrame::EventAck {
            accepted: u32::from_be_bytes(rest.try_into().map_err(|_| PersistenceError::Malformed)?),
        }),
        TAG_HEALTH_ACK if rest.len() == 17 => Ok(PluginFrame::HealthAck {
            ok: decode_bool(rest[0])?,
            applied_seq: u64::from_be_bytes(
                rest[1..9]
                    .try_into()
                    .map_err(|_| PersistenceError::Malformed)?,
            ),
            rss_bytes: u64::from_be_bytes(
                rest[9..17]
                    .try_into()
                    .map_err(|_| PersistenceError::Malformed)?,
            ),
        }),
        TAG_ERROR if !rest.is_empty() => Ok(PluginFrame::Error {
            uncertain: decode_bool(rest[0])?,
            detail: String::from_utf8(rest[1..].to_vec())
                .map_err(|_| PersistenceError::Malformed)?,
        }),
        _ => Err(PersistenceError::Malformed),
    }
}

/// Host client connecting to an out-of-process Sidecar plugin over a Unix Domain Socket.
pub struct UnixSidecarClient {
    stream: Mutex<Option<UnixStream>>,
    manifest: PluginManifest,
}

impl UnixSidecarClient {
    /// Connects with a 5-second handshake timeout.
    pub fn connect(
        socket_path: &Path,
        store_id: ExternalStoreId,
        generation: u64,
        manifest: PluginManifest,
    ) -> Result<Self, PluginError> {
        Self::connect_with_timeout(
            socket_path,
            store_id,
            generation,
            manifest,
            Duration::from_secs(5),
        )
    }

    /// Connects to `socket_path` and completes version + `store_id` handshake
    /// within explicit non-zero `timeout`.
    pub fn connect_with_timeout(
        socket_path: &Path,
        store_id: ExternalStoreId,
        generation: u64,
        manifest: PluginManifest,
        timeout: Duration,
    ) -> Result<Self, PluginError> {
        if timeout.is_zero() {
            return Err(PersistenceError::Malformed.into());
        }
        let mut stream =
            UnixStream::connect(socket_path).map_err(|_| PersistenceError::BackendUnavailable)?;
        stream
            .set_read_timeout(Some(timeout))
            .and_then(|()| stream.set_write_timeout(Some(timeout)))
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let req = encode_host_frame(&HostFrame::Handshake {
            proto_version: manifest.proto_version,
            store_id,
            generation,
        })?;
        write_frame(&mut stream, &req)?;
        let reply = decode_plugin_frame(&read_frame(&mut stream)?)?;
        match reply {
            PluginFrame::HandshakeAck {
                plugin_id,
                proto_version,
            } if plugin_id == manifest.plugin_id && proto_version == manifest.proto_version => {
                Ok(Self {
                    stream: Mutex::new(Some(stream)),
                    manifest,
                })
            }
            PluginFrame::HandshakeAck { .. } => Err(PluginError::FenceMismatch(
                "sidecar manifest/version mismatch".to_owned(),
            )),
            PluginFrame::Error {
                uncertain: true, ..
            } => Err(PluginError::Persistence(PersistenceError::Uncertain)),
            PluginFrame::Error { detail, .. } => Err(PluginError::FenceMismatch(detail)),
            _ => Err(PluginError::Persistence(PersistenceError::Malformed)),
        }
    }

    /// Sends one framed request and awaits its single reply (zero replay).
    /// Any I/O or framing error poisons/closes the stream so stale bytes are
    /// never read by a subsequent call.
    pub fn call(&self, frame: &HostFrame, timeout: Duration) -> Result<PluginFrame, PluginError> {
        if timeout.is_zero() {
            return Err(PersistenceError::Malformed.into());
        }
        let encoded = encode_host_frame(frame)?;
        let mut guard = self
            .stream
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let Some(mut stream) = guard.take() else {
            return Err(PersistenceError::BackendUnavailable.into());
        };
        if stream
            .set_read_timeout(Some(timeout))
            .and_then(|()| stream.set_write_timeout(Some(timeout)))
            .is_err()
        {
            return Err(PersistenceError::BackendUnavailable.into());
        }
        write_frame(&mut stream, &encoded)?;
        let raw = read_frame(&mut stream)?;
        let decoded = decode_plugin_frame(&raw)?;
        *guard = Some(stream);
        Ok(decoded)
    }

    /// Borrowed plugin manifest negotiated at connect time.
    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }
}

/// Serves one connected Sidecar stream, returning `Ok(())` only on clean EOF
/// at a frame boundary and propagating framing/corruption errors explicitly.
pub fn serve_sidecar_stream<S: Read + Write>(
    stream: &mut S,
    plugin: &dyn DataPlugin,
    mut on_delta: impl FnMut(u64, &[u8]) -> Result<u64, PluginError>,
    mut on_events: impl FnMut(u32, &[u8]) -> Result<u32, PluginError>,
) -> Result<(), PersistenceError> {
    let mut bound_store: Option<ExternalStoreId> = None;
    loop {
        let Some(raw) = read_frame_opt(stream)? else {
            return Ok(());
        };
        let frame = decode_host_frame(&raw)?;
        let reply = match frame {
            HostFrame::Handshake {
                proto_version,
                store_id,
                generation,
            } => match plugin.handshake(store_id, generation) {
                Ok(m) if m.proto_version == proto_version => {
                    bound_store = Some(store_id);
                    PluginFrame::HandshakeAck {
                        plugin_id: m.plugin_id,
                        proto_version: m.proto_version,
                    }
                }
                Ok(_) => PluginFrame::Error {
                    uncertain: false,
                    detail: "protocol version mismatch".to_owned(),
                },
                Err(e) => error_frame(&e),
            },
            HostFrame::ApplyDelta { head_seq, payload } => {
                if bound_store.is_none() {
                    PluginFrame::Error {
                        uncertain: false,
                        detail: "handshake required".to_owned(),
                    }
                } else {
                    match on_delta(head_seq, &payload) {
                        Ok(applied_seq) => PluginFrame::ApplyAck { applied_seq },
                        Err(e) => error_frame(&e),
                    }
                }
            }
            HostFrame::AppendEvents { count, payload } => {
                if bound_store.is_none() {
                    PluginFrame::Error {
                        uncertain: false,
                        detail: "handshake required".to_owned(),
                    }
                } else {
                    match on_events(count, &payload) {
                        Ok(accepted) => PluginFrame::EventAck { accepted },
                        Err(e) => error_frame(&e),
                    }
                }
            }
            HostFrame::Health { head_seq } => match plugin.health(head_seq, Duration::from_secs(2))
            {
                Ok(h) => PluginFrame::HealthAck {
                    ok: h.ok,
                    applied_seq: h.applied_seq,
                    rss_bytes: h.rss_bytes,
                },
                Err(e) => error_frame(&e),
            },
            HostFrame::Shutdown => {
                let _ = plugin.shutdown(Duration::from_secs(2));
                return Ok(());
            }
        };
        let encoded = encode_plugin_frame(&reply)?;
        write_frame(stream, &encoded)?;
    }
}

fn decode_bool(byte: u8) -> Result<bool, PersistenceError> {
    match byte {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(PersistenceError::Malformed),
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn error_frame(err: &PluginError) -> PluginFrame {
    let (uncertain, detail) = match err {
        PluginError::Lagging { .. } => (false, "plugin lagging"),
        PluginError::CursorExpired { .. } => (false, "cursor expired"),
        PluginError::FenceMismatch(_) => (false, "fence mismatch"),
        PluginError::RateLimited(_) => (false, "rate limited"),
        PluginError::Conflict(_) => (false, "conflict"),
        PluginError::Persistence(PersistenceError::Uncertain) => (true, "uncertain outcome"),
        PluginError::Persistence(_) => (false, "persistence error"),
    };
    PluginFrame::Error {
        uncertain,
        detail: detail.to_owned(),
    }
}
