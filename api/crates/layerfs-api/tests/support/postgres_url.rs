//! Parse `LAYERFS_TEST_POSTGRES_URL` (either a `postgres[ql]://` URL or a
//! libpq `key=value` string) into a login-free Store address, user name,
//! password, and `postgres::Config`; [`TestDatabase`] gives a test its own
//! database on that server.
#![allow(dead_code)]

use postgres::config::{Host, SslMode};
use postgres::{Config, NoTls};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DATABASE: AtomicU64 = AtomicU64::new(0);

/// A database of one test's own, `lfs_<tag>_<pid>_<n>`, on the server
/// `LAYERFS_TEST_POSTGRES_URL` names: a Store always lands in the fixed
/// schema `layerfs` of the database its URL names, so tests that shared the
/// URL's own database would meet each other's (and other runs' and
/// checkouts') Stores. `pg` addresses it; it is dropped `WITH (FORCE)` when
/// this goes.
pub struct TestDatabase {
    admin: Config,
    pub name: String,
    pub pg: TestPostgres,
}

impl TestDatabase {
    pub fn create(raw: &str, tag: &str) -> Self {
        let admin = TestPostgres::parse(raw).config;
        let n = NEXT_DATABASE.fetch_add(1, Ordering::Relaxed);
        let name = format!("lfs_{tag}_{}_{n}", std::process::id());
        let mut client = admin.connect(NoTls).expect("the PostgreSQL test server");
        for statement in [
            format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
            format!("CREATE DATABASE {name}"),
        ] {
            client.batch_execute(&statement).unwrap();
        }
        let pg = TestPostgres::with_database(raw, &name);
        Self { admin, name, pg }
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        if let Ok(mut client) = self.admin.connect(NoTls) {
            let drop = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
            let _ = client.batch_execute(&drop);
        }
    }
}

pub struct TestPostgres {
    pub address: String,
    pub user: String,
    pub password: String,
    pub config: Config,
}

impl TestPostgres {
    pub fn parse(raw: &str) -> Self {
        Self::build(raw, None)
    }

    pub fn with_database(raw: &str, database: &str) -> Self {
        Self::build(raw, Some(database))
    }

    fn build(raw: &str, database: Option<&str>) -> Self {
        let mut config: Config = raw
            .parse()
            .expect("LAYERFS_TEST_POSTGRES_URL must be a valid PostgreSQL connection string");
        if let Some(db) = database {
            config.dbname(db);
        }
        let user = config.get_user().unwrap_or("postgres").to_owned();
        let password = config
            .get_password()
            .map(|bytes| String::from_utf8(bytes.to_vec()).expect("UTF-8 PostgreSQL password"))
            .unwrap_or_else(|| "unused".to_owned());

        let address = if let Some((scheme, rest)) = raw
            .split_once("://")
            .filter(|(scheme, _)| matches!(*scheme, "postgres" | "postgresql"))
        {
            let (before_query, query) = rest.split_once('?').unwrap_or((rest, ""));
            let (authority, path) = before_query.split_once('/').unwrap_or((before_query, ""));
            let host_part = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
            let db_segment = match database {
                Some(db) => encode_path_segment(db),
                None => path.to_owned(),
            };
            let filtered_query: Vec<&str> = query
                .split('&')
                .filter(|pair| {
                    if pair.is_empty() {
                        return false;
                    }
                    let raw_key = pair.split_once('=').map_or(*pair, |(k, _)| k);
                    let key = percent_decode_lower(raw_key);
                    let is_login = matches!(
                        key.as_str(),
                        "user" | "password" | "passfile" | "sslpassword"
                    );
                    let is_overridden_db = database.is_some() && key == "dbname";
                    !(is_login || is_overridden_db)
                })
                .collect();
            let mut out = format!("{scheme}://{host_part}");
            if !db_segment.is_empty() {
                out.push('/');
                out.push_str(&db_segment);
            }
            if !filtered_query.is_empty() {
                out.push('?');
                out.push_str(&filtered_query.join("&"));
            }
            out
        } else {
            let hosts = config.get_hosts();
            let addrs = config.get_hostaddrs();
            assert!(
                hosts.len() <= 1 && addrs.len() <= 1,
                "multi-host libpq LAYERFS_TEST_POSTGRES_URL is not supported by TestPostgres"
            );
            let mut params = Vec::new();
            let host = match (hosts.first(), addrs.first()) {
                // On Windows libpq socket paths parse as TCP host strings.
                (Some(Host::Tcp(host)), addr) if !host.starts_with('/') => {
                    if let Some(addr) = addr {
                        params.push(format!("hostaddr={addr}"));
                    }
                    host.clone()
                }
                (None, Some(addr)) => addr.to_string(),
                (Some(_), _) => {
                    panic!(
                        "Unix socket libpq LAYERFS_TEST_POSTGRES_URL is not supported; pass a TCP host or postgresql:// URL"
                    );
                }
                (None, None) => "127.0.0.1".to_owned(),
            };
            let host = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host
            };
            let port = config.get_ports().first().copied().unwrap_or(5432);
            let db = database.or_else(|| config.get_dbname()).unwrap_or(&user);
            let sslmode = match config.get_ssl_mode() {
                SslMode::Disable => "disable",
                SslMode::Prefer => "prefer",
                SslMode::Require => "require",
                _ => "prefer",
            };
            params.push(format!("sslmode={sslmode}"));
            if let Some(timeout) = config.get_connect_timeout() {
                params.push(format!("connect_timeout={}", timeout.as_secs()));
            }
            format!(
                "postgresql://{host}:{port}/{}?{}",
                encode_path_segment(db),
                params.join("&")
            )
        };

        Self {
            address,
            user,
            password,
            config,
        }
    }
}

fn percent_decode_lower(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(((hi << 4) | lo).to_ascii_lowercase());
                i += 3;
                continue;
            }
        }
        out.push(bytes[i].to_ascii_lowercase());
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
