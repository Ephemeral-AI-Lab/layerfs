//! The test server `LAYERFS_TEST_POSTGRES_URL` names, in either form it
//! takes: a `postgres://` URL, or libpq keywords as CI and the lab set it
//! (`host=… port=5432 user=postgres dbname=postgres sslmode=disable`).

use postgres::config::{Host, SslMode};

/// The connection string of `database` on the same server as `source`: a
/// URL's path is replaced; a libpq key/value string gains a final `dbname`,
/// which wins.
pub fn database_url(source: &str, database: &str) -> String {
    if source.starts_with("postgres://") || source.starts_with("postgresql://") {
        let (base, query) = match source.split_once('?') {
            Some((base, query)) => (base, format!("?{query}")),
            None => (source, String::new()),
        };
        let scheme = base.find("://").expect("a PostgreSQL URL") + 3;
        match base[scheme..].find('/').map(|at| scheme + at) {
            Some(at) => format!("{}/{database}{query}", &base[..at]),
            None => format!("{base}/{database}{query}"),
        }
    } else {
        format!("{source} dbname={database}")
    }
}

/// What `store.connect` records for the database a connection string names.
pub struct Login {
    /// The address alone, as a URL whichever form the string takes.
    pub address: String,
    /// The user the client reads, else `postgres`.
    pub user: String,
    /// The password the client reads, else a placeholder (a trust-auth
    /// server takes any password).
    pub password: String,
}

/// The [`Login`] of `connection`, a URL or libpq keywords.
pub fn login(connection: &str) -> Login {
    let read: postgres::Config = connection
        .parse()
        .expect("LAYERFS_TEST_POSTGRES_URL parses as a URL or libpq keywords");
    let user = read.get_user().unwrap_or("postgres").to_owned();
    let password = read.get_password().map_or("unused".to_owned(), |password| {
        String::from_utf8(password.to_vec()).expect("a UTF-8 password")
    });
    let host = match read.get_hosts().first() {
        Some(Host::Tcp(host)) if host.contains(':') => format!("[{host}]"),
        Some(Host::Tcp(host)) => host.clone(),
        other => panic!("a TCP PostgreSQL server: {other:?}"),
    };
    let port = read.get_ports().first().copied().unwrap_or(5432);
    // libpq's default database is the user's name.
    let database = read.get_dbname().unwrap_or(&user).to_owned();
    let sslmode = match read.get_ssl_mode() {
        SslMode::Disable => "disable",
        SslMode::Require => "require",
        _ => "prefer",
    };
    Login {
        address: format!("postgresql://{host}:{port}/{database}?sslmode={sslmode}"),
        user,
        password,
    }
}
