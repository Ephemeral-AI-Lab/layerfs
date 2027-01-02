//! Shared input sanitization, identifier/path validation, RFC 8259 JSON
//! escaping, SQL quoting, length-prefixed composite ids, and monotonic
//! [`FenceState`] enforced uniformly across all 10 database plugin drivers.

use crate::plugin::taxonomy::PluginError;
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use std::fmt::Write as _;

/// Escapes any UTF-8 string into valid RFC 8259 JSON contents (without outer
/// quotes), escaping `"`, `\\`, and every control byte `0x00..=0x1f`.
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Formats one finite `f32` for JSON, rejecting `NaN` and infinities.
pub fn format_f32_json(v: f32) -> Result<String, PersistenceError> {
    if !v.is_finite() {
        return Err(PersistenceError::Malformed);
    }
    Ok(v.to_string())
}

/// Quotes one SQL string literal under standard SQL (`''`), rejecting NUL bytes.
pub fn sql_quote_standard(s: &str) -> Result<String, PersistenceError> {
    if s.as_bytes().contains(&0) {
        return Err(PersistenceError::Malformed);
    }
    Ok(format!("'{}'", s.replace('\'', "''")))
}

/// Quotes one backslash-escaped SQL string literal for MySQL, TiDB, and
/// ClickHouse (escaping `\\`, `'`, `\r`, `\n`, and `\x1a`), rejecting NUL bytes.
pub fn sql_quote_mysql(s: &str) -> Result<String, PersistenceError> {
    if s.as_bytes().contains(&0) {
        return Err(PersistenceError::Malformed);
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("''"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\u{1a}' => out.push_str("\\Z"),
            c => out.push(c),
        }
    }
    out.push('\'');
    Ok(out)
}

/// Validates a SQL schema, database, or datasource identifier against strict
/// lowercase ASCII rules (`[a-z_][a-z0-9_]{0,62}`), refusing reserved system
/// namespaces (`public`, `information_schema`, `pg_*`, `mysql*`, `sys`).
pub fn validate_sql_ident(name: &str) -> Result<(), PersistenceError> {
    let bytes = name.as_bytes();
    let ok = (1..=63).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
        && !matches!(name, "public" | "information_schema" | "sys")
        && !name.starts_with("pg_")
        && !name.starts_with("mysql");
    if ok {
        Ok(())
    } else {
        Err(PersistenceError::Refused {
            status: format!("invalid or reserved SQL identifier {name:?}"),
        })
    }
}

/// Validates a single URL path segment (bucket, collection, index, database)
/// against traversal and path/query injection characters.
pub fn validate_url_segment(seg: &str) -> Result<(), PersistenceError> {
    let ok = (1..=128).contains(&seg.len())
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(PersistenceError::Malformed)
    }
}

/// Builds a collision-free length-prefixed composite document id for
/// `(branch_id, path)` pairs even when `branch_id` contains `:`.
pub fn composite_doc_id(branch_id: &str, path: &str) -> String {
    format!("{}:{branch_id}:{path}", branch_id.len())
}

/// Shared handshake and monotonic-generation fence enforced across all drivers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FenceState {
    bound: Option<(ExternalStoreId, u64)>,
}

impl FenceState {
    /// Creates an unbound fence prior to `handshake`.
    pub const fn new() -> Self {
        Self { bound: None }
    }

    /// Binds `store_id` and `generation`, rejecting namespace swaps or
    /// regressed generations on repeated handshakes.
    pub fn bind(&mut self, store_id: ExternalStoreId, generation: u64) -> Result<(), PluginError> {
        if let Some((prev_id, prev_gen)) = self.bound {
            if prev_id != store_id || generation < prev_gen {
                return Err(PluginError::FenceMismatch(
                    "store_id mismatch or generation regression".to_owned(),
                ));
            }
        }
        self.bound = Some((store_id, generation));
        Ok(())
    }

    /// Advances generation monotonically; requires an existing handshake.
    pub fn advance_generation(&mut self, new_generation: u64) -> Result<(), PluginError> {
        let Some((store_id, prev_gen)) = self.bound else {
            return Err(PluginError::FenceMismatch("handshake required".to_owned()));
        };
        if new_generation < prev_gen {
            return Err(PluginError::FenceMismatch(
                "generation regression refused".to_owned(),
            ));
        }
        self.bound = Some((store_id, new_generation));
        Ok(())
    }

    /// Returns the bound `(store_id, generation)` or `FenceMismatch` before handshake.
    pub fn require_bound(&self) -> Result<(ExternalStoreId, u64), PluginError> {
        self.bound
            .ok_or_else(|| PluginError::FenceMismatch("handshake required".to_owned()))
    }

    /// Returns the bound `store_id`, if any.
    pub const fn store_id(&self) -> Option<ExternalStoreId> {
        match self.bound {
            Some((id, _)) => Some(id),
            None => None,
        }
    }

    /// Returns the bound `generation`, or `0` before handshake.
    pub const fn generation(&self) -> u64 {
        match self.bound {
            Some((_, g)) => g,
            None => 0,
        }
    }
}
