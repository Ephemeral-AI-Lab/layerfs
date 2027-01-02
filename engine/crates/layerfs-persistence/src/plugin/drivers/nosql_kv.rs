//! MongoDB (document + time-series bulk commands) and Redis/Valkey (pure-Rust
//! RESP2 subset binary wire codec & live TCP cache + stream client).

use crate::plugin::sanitize::{composite_doc_id, json_escape, validate_url_segment, FenceState};
use crate::plugin::taxonomy::{
    classify_write_status, BuiltinDatabaseKind, CacheTierPlugin, DataPlugin, DeltaOp, DeltaRecord,
    DerivedIndexPlugin, EventSinkPlugin, PluginError, PluginHealth, PluginManifest, PluginQuery,
    PluginQueryPage, PluginRole, PluginWireExchange, TelemetryEvent, WireRequest,
    MAX_PLUGIN_QUERY_ROWS, MAX_PLUGIN_WINDOW_BYTES,
};
use layerfs_content::object::hex::hex;
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_RESP_LINE_BYTES: usize = 1024;
const MAX_SCAN_ITERS: usize = 1024;
const MAX_SCAN_KEYS: usize = 1024;
const MAX_SCAN_KEY_BYTES: usize = 4096;

#[derive(Default)]
struct MongoState {
    fence: FenceState,
    applied_seq: u64,
}

/// MongoDB document + time-series driver using deterministic composite `_id`
/// keys and aggregation-pipeline conditional updates.
pub struct MongoDbDriver {
    plugin_id: String,
    database: String,
    collection: String,
    transport: Arc<dyn PluginWireExchange>,
    state: Mutex<MongoState>,
}

impl MongoDbDriver {
    /// Creates a MongoDB driver targeting validated `database` and `collection`.
    pub fn new(
        plugin_id: impl Into<String>,
        database: impl Into<String>,
        collection: impl Into<String>,
        transport: Arc<dyn PluginWireExchange>,
    ) -> Result<Self, PersistenceError> {
        let database = database.into();
        let collection = collection.into();
        validate_url_segment(&database)?;
        validate_url_segment(&collection)?;
        Ok(Self {
            plugin_id: plugin_id.into(),
            database,
            collection,
            transport,
            state: Mutex::new(MongoState::default()),
        })
    }
}

impl DataPlugin for MongoDbDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.plugin_id.clone(),
            family: BuiltinDatabaseKind::MongoDb.family(),
            role: PluginRole::DerivedIndex,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec!["apply_delta".to_owned(), "append_events".to_owned()],
        }
    }
    fn handshake(
        &self,
        store_id: ExternalStoreId,
        gen: u64,
    ) -> Result<PluginManifest, PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.fence.bind(store_id, gen)?;
        Ok(self.manifest())
    }
    fn health(&self, head_seq: u64, _timeout: Duration) -> Result<PluginHealth, PluginError> {
        let st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        Ok(PluginHealth {
            ok: st.fence.store_id().is_some(),
            store_id: st.fence.store_id(),
            applied_seq: st.applied_seq,
            lag_seqs: head_seq.saturating_sub(st.applied_seq),
            rss_bytes: 0,
            detail: format!("mongodb {}.{}", self.database, self.collection),
        })
    }
    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl DerivedIndexPlugin for MongoDbDriver {
    fn record_fork(&self, _n: &str, _s: &str, _f: u64) -> Result<(), PluginError> {
        Ok(())
    }
    fn advance_generation(&self, new_gen: u64) -> Result<(), PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.fence.advance_generation(new_gen)
    }
    fn apply_delta(&self, records: &[DeltaRecord], head_seq: u64) -> Result<u64, PluginError> {
        let store_hex = {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let (id, _) = st.fence.require_bound()?;
            hex(id.as_bytes())
        };
        let mut updates = Vec::with_capacity(records.len());
        for r in records {
            let seq = i64::try_from(r.commit_seq).map_err(|_| PersistenceError::Malformed)?;
            let comp = json_escape(&composite_doc_id(&r.branch_id, &r.path));
            let oid = hex(&r.object_id);
            let tomb = r.op == DeltaOp::Tombstone;
            // Aggregation-pipeline conditional `$set` avoids E11000 on stale redelivery.
            updates.push(format!(
                "{{\"q\":{{\"_id\":\"{store_hex}:{comp}\"}},\
                 \"u\":[{{\"$set\":{{\
                 \"branch\":\"{}\",\"path\":\"{}\",\
                 \"object_id\":{{\"$cond\":[{{\"$gt\":[{seq},{{\"$ifNull\":[\"$commit_seq\",-1]}}]}},\"{oid}\",\"$object_id\"]}},\
                 \"tombstone\":{{\"$cond\":[{{\"$gt\":[{seq},{{\"$ifNull\":[\"$commit_seq\",-1]}}]}},{tomb},\"$tombstone\"]}},\
                 \"commit_seq\":{{\"$max\":[{{\"$ifNull\":[\"$commit_seq\",-1]}},{seq}]}}\
                 }}}}],\"upsert\":true}}",
                json_escape(&r.branch_id),
                json_escape(&r.path),
            ));
        }
        let cmd = format!(
            "{{\"update\":\"{}\",\"ordered\":true,\"updates\":[{}]}}",
            self.collection,
            updates.join(",")
        )
        .into_bytes();
        if cmd.len() > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let resp = self.transport.exchange(&WireRequest {
            method: "BULK".to_owned(),
            path: format!("/mongodb/{}", self.database),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: cmd,
            deadline: None,
        })?;
        classify_write_status(resp.status, "mongodb bulk update")?;
        if has_non_empty_write_errors(&String::from_utf8_lossy(&resp.body)) {
            return Err(PluginError::Persistence(PersistenceError::Refused {
                status: "mongodb bulk returned writeErrors".to_owned(),
            }));
        }
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.applied_seq = st.applied_seq.max(head_seq);
        Ok(st.applied_seq)
    }
    fn query(&self, query: &PluginQuery) -> Result<PluginQueryPage, PluginError> {
        let applied = {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
            st.applied_seq
        };
        if applied < query.min_commit_seq {
            return Err(PluginError::Lagging {
                current_seq: applied,
                target_seq: query.min_commit_seq,
            });
        }
        let body = format!(
            "{{\"find\":\"{}\",\"limit\":{}}}",
            self.collection,
            query.limit.clamp(1, MAX_PLUGIN_QUERY_ROWS)
        )
        .into_bytes();
        let resp = self.transport.exchange(&WireRequest {
            method: "POST".to_owned(),
            path: format!("/mongodb/{}/find", self.database),
            headers: Vec::new(),
            body,
            deadline: None,
        })?;
        classify_write_status(resp.status, "mongodb find")?;
        Ok(PluginQueryPage {
            rows: Vec::new(),
            next_cursor: None,
            applied_seq: applied,
        })
    }
}

impl EventSinkPlugin for MongoDbDriver {
    fn append_events(&self, events: &[TelemetryEvent]) -> Result<usize, PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        let mut docs = Vec::with_capacity(events.len());
        for e in events {
            docs.push(format!(
                "{{\"at_ms\":{},\"call\":\"{}\",\"outcome\":\"{}\",\"tag\":\"{}\",\
                 \"caller\":\"{}\",\"workspace\":\"{}\",\"sandbox\":\"{}\",\"duration_ms\":{}}}",
                e.at_ms,
                json_escape(&e.call),
                json_escape(&e.outcome),
                json_escape(e.tag.as_deref().unwrap_or("")),
                json_escape(&e.caller),
                json_escape(e.workspace.as_deref().unwrap_or("")),
                json_escape(e.sandbox.as_deref().unwrap_or("")),
                e.duration_ms
            ));
        }
        let body = format!(
            "{{\"insert\":\"events\",\"documents\":[{}]}}",
            docs.join(",")
        )
        .into_bytes();
        if body.len() > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let resp = self.transport.exchange(&WireRequest {
            method: "POST".to_owned(),
            path: format!("/mongodb/{}/insert", self.database),
            headers: Vec::new(),
            body,
            deadline: None,
        })?;
        classify_write_status(resp.status, "mongodb events")?;
        if has_non_empty_write_errors(&String::from_utf8_lossy(&resp.body)) {
            return Err(PluginError::Persistence(PersistenceError::Refused {
                status: "mongodb insert returned writeErrors".to_owned(),
            }));
        }
        Ok(events.len())
    }
}

fn has_non_empty_write_errors(body: &str) -> bool {
    let mut rest = body;
    while let Some(idx) = rest.find("\"writeErrors\"") {
        let after = rest[idx + "\"writeErrors\"".len()..].trim_start();
        rest = &rest[idx + "\"writeErrors\"".len()..];
        let Some(val) = after.strip_prefix(':') else {
            continue;
        };
        if let Some(arr) = val.trim_start().strip_prefix('[') {
            if !arr.trim_start().starts_with(']') {
                return true;
            }
        }
    }
    false
}

/// Encodes one RESP2 array command (`*N\r\n$len\r\narg\r\n...`).
pub fn encode_resp_command(args: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// Decoded minimal RESP2 reply enforcing line and bulk-length bounds before allocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RespValue {
    /// `+OK` simple string.
    Simple(String),
    /// `:123` integer.
    Integer(i64),
    /// `$len\r\n...` bulk string (`None` on exact `$-1`).
    Bulk(Option<Vec<u8>>),
    /// `-ERR ...` server error.
    Error(String),
}

fn read_bounded_resp_line<R: BufRead>(reader: &mut R) -> Result<String, PersistenceError> {
    let mut buf = Vec::with_capacity(64);
    loop {
        let avail = reader.fill_buf().map_err(|_| PersistenceError::Uncertain)?;
        if avail.is_empty() {
            return Err(PersistenceError::Uncertain);
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > MAX_RESP_LINE_BYTES + 2 {
                return Err(PersistenceError::Malformed);
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            break;
        }
        let n = avail.len();
        if buf.len().saturating_add(n) > MAX_RESP_LINE_BYTES + 2 {
            return Err(PersistenceError::Malformed);
        }
        buf.extend_from_slice(avail);
        reader.consume(n);
    }
    if buf.len() < 2 || !buf.ends_with(b"\r\n") {
        return Err(PersistenceError::Malformed);
    }
    buf.truncate(buf.len() - 2);
    String::from_utf8(buf).map_err(|_| PersistenceError::Malformed)
}

/// Reads one bounded RESP2 reply from `reader` (header line `<= 1024` bytes,
/// exact `\r\n`, exact `$-1` null bulk, and bulk cap `<= MAX_PLUGIN_WINDOW_BYTES`).
pub fn read_resp_reply<R: BufRead>(
    reader: &mut R,
    max_len: usize,
) -> Result<RespValue, PersistenceError> {
    let cap = max_len.min(MAX_PLUGIN_WINDOW_BYTES);
    let line = read_bounded_resp_line(reader)?;
    let Some(first) = line.as_bytes().first() else {
        return Err(PersistenceError::Malformed);
    };
    let rest = &line[1..];
    match first {
        b'+' => Ok(RespValue::Simple(rest.to_owned())),
        b'-' => Ok(RespValue::Error(rest.to_owned())),
        b':' => Ok(RespValue::Integer(
            rest.parse::<i64>()
                .map_err(|_| PersistenceError::Malformed)?,
        )),
        b'$' => {
            if rest == "-1" {
                return Ok(RespValue::Bulk(None));
            }
            let len = rest
                .parse::<usize>()
                .map_err(|_| PersistenceError::Malformed)?;
            if len > cap {
                return Err(PersistenceError::Malformed);
            }
            let mut buf = vec![0u8; len];
            reader
                .read_exact(&mut buf)
                .map_err(|_| PersistenceError::Uncertain)?;
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .map_err(|_| PersistenceError::Uncertain)?;
            if &crlf != b"\r\n" {
                return Err(PersistenceError::Malformed);
            }
            Ok(RespValue::Bulk(Some(buf)))
        }
        _ => Err(PersistenceError::Malformed),
    }
}

fn read_resp_scan_reply<R: BufRead>(reader: &mut R) -> Result<(String, Vec<String>), PluginError> {
    let header = read_bounded_resp_line(reader)?;
    if let Some(msg) = header.strip_prefix('-') {
        RedisValkeyDriver::check_resp_error(&RespValue::Error(msg.to_owned()))?;
    }
    if header != "*2" {
        return Err(PersistenceError::Malformed.into());
    }
    let cursor = match read_resp_reply(reader, 64)? {
        RespValue::Bulk(Some(b)) => {
            String::from_utf8(b).map_err(|_| PersistenceError::Malformed)?
        }
        _ => return Err(PersistenceError::Malformed.into()),
    };
    let arr_hdr = read_bounded_resp_line(reader)?;
    let count = arr_hdr
        .strip_prefix('*')
        .ok_or(PersistenceError::Malformed)?
        .parse::<usize>()
        .map_err(|_| PersistenceError::Malformed)?;
    if count > MAX_SCAN_KEYS {
        return Err(PersistenceError::Malformed.into());
    }
    let mut keys = Vec::with_capacity(count);
    for _ in 0..count {
        match read_resp_reply(reader, MAX_SCAN_KEY_BYTES)? {
            RespValue::Bulk(Some(b)) => {
                keys.push(String::from_utf8(b).map_err(|_| PersistenceError::Malformed)?);
            }
            _ => return Err(PersistenceError::Malformed.into()),
        }
    }
    Ok((cursor, keys))
}

#[derive(Default)]
struct RedisState {
    fence: FenceState,
    applied_seq: u64,
}

/// Redis / Valkey pure-Rust RESP2-subset [`CacheTierPlugin`] and [`EventSinkPlugin`].
///
/// Keyspace is strictly sandboxed under `lfs:plug:redis:<instance_hex>:`.
pub struct RedisValkeyDriver {
    plugin_id: String,
    key_prefix: String,
    stream_maxlen: usize,
    addr: String,
    state: Mutex<RedisState>,
}

impl RedisValkeyDriver {
    /// Creates a Redis/Valkey driver connecting to TCP `addr` (`host:port`).
    pub fn new(
        plugin_id: impl Into<String>,
        instance_hex: &str,
        addr: impl Into<String>,
        stream_maxlen: usize,
    ) -> Result<Self, PersistenceError> {
        if instance_hex.is_empty()
            || instance_hex.len() > 64
            || !instance_hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(PersistenceError::Malformed);
        }
        Ok(Self {
            plugin_id: plugin_id.into(),
            key_prefix: format!("lfs:plug:redis:{instance_hex}:"),
            stream_maxlen: stream_maxlen.max(16),
            addr: addr.into(),
            state: Mutex::new(RedisState::default()),
        })
    }

    fn scoped_key(&self, key: &str) -> Result<String, PersistenceError> {
        if key.is_empty()
            || key.contains('\r')
            || key.contains('\n')
            || key.contains('\0')
            || key.contains("..")
        {
            return Err(PersistenceError::Malformed);
        }
        Ok(format!("{}{key}", self.key_prefix))
    }

    fn connect_stream(
        &self,
        timeout: Duration,
    ) -> Result<(TcpStream, BufReader<TcpStream>), PluginError> {
        let eff = timeout.max(Duration::from_millis(50));
        let sock_addr = self
            .addr
            .to_socket_addrs()
            .map_err(|_| PersistenceError::BackendUnavailable)?
            .next()
            .ok_or(PersistenceError::BackendUnavailable)?;
        let stream = TcpStream::connect_timeout(&sock_addr, eff)
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        stream
            .set_read_timeout(Some(eff))
            .and_then(|()| stream.set_write_timeout(Some(eff)))
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let reader = BufReader::new(
            stream
                .try_clone()
                .map_err(|_| PersistenceError::BackendUnavailable)?,
        );
        Ok((stream, reader))
    }

    fn check_resp_error(reply: &RespValue) -> Result<(), PluginError> {
        if let RespValue::Error(msg) = reply {
            if msg.contains("LOADING") || msg.contains("BUSY") {
                return Err(PluginError::RateLimited(msg.clone()));
            }
            return Err(PluginError::Persistence(PersistenceError::Refused {
                status: msg.clone(),
            }));
        }
        Ok(())
    }

    fn round_trip(&self, args: &[&[u8]], max_len: usize) -> Result<RespValue, PluginError> {
        let bytes = encode_resp_command(args);
        if bytes.len() > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let (mut stream, mut reader) = self.connect_stream(Duration::from_secs(2))?;
        stream
            .write_all(&bytes)
            .map_err(|_| PersistenceError::Uncertain)?;
        stream.flush().map_err(|_| PersistenceError::Uncertain)?;
        let reply = read_resp_reply(&mut reader, max_len)?;
        Self::check_resp_error(&reply)?;
        Ok(reply)
    }
}

fn escape_redis_glob(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

impl DataPlugin for RedisValkeyDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.plugin_id.clone(),
            family: BuiltinDatabaseKind::RedisValkey.family(),
            role: PluginRole::LocalCacheTier,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec![
                "cache".to_owned(),
                "append_events".to_owned(),
                "resp2_subset".to_owned(),
            ],
        }
    }
    fn handshake(
        &self,
        store_id: ExternalStoreId,
        gen: u64,
    ) -> Result<PluginManifest, PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.fence.bind(store_id, gen)?;
        Ok(self.manifest())
    }
    fn health(&self, _head_seq: u64, timeout: Duration) -> Result<PluginHealth, PluginError> {
        let ping_ok = self
            .connect_stream(timeout)
            .and_then(|(mut s, mut r)| {
                let bytes = encode_resp_command(&[b"PING"]);
                s.write_all(&bytes)
                    .map_err(|_| PersistenceError::Uncertain)?;
                s.flush().map_err(|_| PersistenceError::Uncertain)?;
                let reply = read_resp_reply(&mut r, 64)?;
                Self::check_resp_error(&reply)?;
                Ok(matches!(reply, RespValue::Simple(_)))
            })
            .unwrap_or(false);
        let st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        Ok(PluginHealth {
            ok: st.fence.store_id().is_some() && ping_ok,
            store_id: st.fence.store_id(),
            applied_seq: st.applied_seq,
            lag_seqs: 0,
            rss_bytes: 0,
            detail: format!("redis prefix={}", self.key_prefix),
        })
    }
    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl CacheTierPlugin for RedisValkeyDriver {
    fn get_cached(&self, key: &str, max_len: usize) -> Result<Option<Vec<u8>>, PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        if max_len > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let scoped = self.scoped_key(key)?;
        match self.round_trip(&[b"GET", scoped.as_bytes()], max_len)? {
            RespValue::Bulk(v) => Ok(v),
            _ => Err(PluginError::Persistence(PersistenceError::Malformed)),
        }
    }
    fn put_cached(&self, key: &str, value: &[u8], ttl_ms: u64) -> Result<(), PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        if value.len() > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let scoped = self.scoped_key(key)?;
        let ttl = ttl_ms.max(1).to_string();
        match self.round_trip(
            &[b"SET", scoped.as_bytes(), value, b"PX", ttl.as_bytes()],
            64,
        )? {
            RespValue::Simple(_) => Ok(()),
            _ => Err(PluginError::Persistence(PersistenceError::Malformed)),
        }
    }
    fn drop_prefix(&self, sub_prefix: &str) -> Result<u64, PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        let scoped = self.scoped_key(sub_prefix)?;
        let pattern = format!("{}*", escape_redis_glob(&scoped));
        let (mut stream, mut reader) = self.connect_stream(Duration::from_secs(2))?;
        let mut cursor = "0".to_owned();
        let mut deleted = 0u64;
        for _ in 0..MAX_SCAN_ITERS {
            let scan_cmd = encode_resp_command(&[
                b"SCAN",
                cursor.as_bytes(),
                b"MATCH",
                pattern.as_bytes(),
                b"COUNT",
                b"256",
            ]);
            stream
                .write_all(&scan_cmd)
                .map_err(|_| PersistenceError::Uncertain)?;
            stream.flush().map_err(|_| PersistenceError::Uncertain)?;
            let (next_cursor, keys) = read_resp_scan_reply(&mut reader)?;
            let owned: Vec<&[u8]> = keys
                .iter()
                .filter(|k| k.starts_with(&self.key_prefix) && k.starts_with(&scoped))
                .map(|k| k.as_bytes())
                .collect();
            for chunk in owned.chunks(128) {
                let mut del_args: Vec<&[u8]> = Vec::with_capacity(1 + chunk.len());
                del_args.push(b"DEL");
                del_args.extend_from_slice(chunk);
                let del_cmd = encode_resp_command(&del_args);
                stream
                    .write_all(&del_cmd)
                    .map_err(|_| PersistenceError::Uncertain)?;
                stream.flush().map_err(|_| PersistenceError::Uncertain)?;
                let reply = read_resp_reply(&mut reader, 64)?;
                Self::check_resp_error(&reply)?;
                match reply {
                    RespValue::Integer(n) => {
                        deleted = deleted.saturating_add(u64::try_from(n).unwrap_or(0));
                    }
                    _ => return Err(PluginError::Persistence(PersistenceError::Malformed)),
                }
            }
            if next_cursor == "0" {
                return Ok(deleted);
            }
            cursor = next_cursor;
        }
        Err(PluginError::Persistence(PersistenceError::Refused {
            status: "redis drop_prefix SCAN exceeded iteration limit".to_owned(),
        }))
    }
}

impl EventSinkPlugin for RedisValkeyDriver {
    fn append_events(&self, events: &[TelemetryEvent]) -> Result<usize, PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        if events.is_empty() {
            return Ok(0);
        }
        let stream_key = format!("{}events", self.key_prefix);
        let maxlen = self.stream_maxlen.to_string();
        let mut encoded = Vec::with_capacity(events.len());
        let mut total_bytes = 0usize;
        for ev in events {
            let dur = ev.duration_ms.to_string();
            let frame = encode_resp_command(&[
                b"XADD",
                stream_key.as_bytes(),
                b"MAXLEN",
                b"~",
                maxlen.as_bytes(),
                b"*",
                b"call",
                ev.call.as_bytes(),
                b"outcome",
                ev.outcome.as_bytes(),
                b"duration_ms",
                dur.as_bytes(),
            ]);
            total_bytes = total_bytes.saturating_add(frame.len());
            if total_bytes > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
            encoded.push(frame);
        }
        let (mut stream, mut reader) = self.connect_stream(Duration::from_secs(2))?;
        for frame in encoded {
            stream
                .write_all(&frame)
                .map_err(|_| PersistenceError::Uncertain)?;
            stream.flush().map_err(|_| PersistenceError::Uncertain)?;
            let reply = read_resp_reply(&mut reader, 128)?;
            Self::check_resp_error(&reply)?;
        }
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.applied_seq = st.applied_seq.saturating_add(events.len() as u64);
        Ok(events.len())
    }
}
