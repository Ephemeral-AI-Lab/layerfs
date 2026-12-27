//! Passwords enter over stdin only. Validate the login-free address and
//! the resolved URL with the exact driver that dials them.
use super::Result;
use layerfs_persistence::{PostgresConfig, PostgresHost};
use layerfs_win32::private;

pub(super) struct Login {
    pub address: String,
    pub user: String,
    password: String,
    pub sync: String,
}

const BAD_ADDRESS:&str="expected one postgresql://host[:port]/database without login, optional sslmode=require or loopback sslmode=disable";
fn address(url: &str) -> Result<String> {
    let (base, mode) = url
        .split_once('?')
        .map_or((url, None), |(a, b)| (a, Some(b)));
    let tail = base
        .strip_prefix("postgresql://")
        .or_else(|| base.strip_prefix("postgres://"))
        .ok_or(BAD_ADDRESS)?;
    let (host, db) = tail.split_once('/').ok_or(BAD_ADDRESS)?;
    if url.len() > 4096
        || host.is_empty()
        || db.is_empty()
        || db.contains('/')
        || base.contains(['#', '@', '\0', '\r', '\n'])
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:[]".contains(&b))
    {
        return Err(BAD_ADDRESS.into());
    }
    let cfg = base.parse::<PostgresConfig>().map_err(|_| BAD_ADDRESS)?;
    let [PostgresHost::Tcp(server)] = cfg.get_hosts() else {
        return Err(BAD_ADDRESS.into());
    };
    if cfg.get_user().is_some()
        || cfg.get_password().is_some()
        || !cfg.get_hostaddrs().is_empty()
        || cfg.get_ports().len() > 1
        || cfg.get_ports().contains(&0)
        || cfg
            .get_dbname()
            .is_none_or(|d| d.is_empty() || d.contains(['\0', '\n', '\r']))
    {
        return Err(BAD_ADDRESS.into());
    }
    let local = server.eq_ignore_ascii_case("localhost")
        || server
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    match mode {
        None if local => Ok(base.into()),
        None | Some("sslmode=require") => Ok(format!("{base}?sslmode=require")),
        Some("sslmode=disable") if local => Ok(url.into()),
        _ => Err(BAD_ADDRESS.into()),
    }
}
fn encode(out: &mut String, text: &str) {
    use std::fmt::Write;
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b))
        } else {
            write!(out, "%{b:02X}").expect("format to String")
        }
    }
}
impl Login {
    pub fn select(
        url: &str,
        user: Option<&str>,
        password: Option<&str>,
        sync: Option<&str>,
        old: Option<&Self>,
    ) -> Result<Self> {
        let address = address(url)?;
        let user = user
            .or_else(|| old.map(|x| x.user.as_str()))
            .ok_or("provide --user for a new PostgreSQL Store")?;
        // Never forward a previously saved password to a different address or role.
        let password = password
            .or_else(|| {
                old.filter(|x| x.address == address && x.user == user)
                    .map(|x| x.password.as_str())
            })
            .ok_or("provide --password-stdin for a new endpoint or role")?;
        let sync = sync
            .or_else(|| old.map(|x| x.sync.as_str()))
            .unwrap_or("local");
        if [user, password, sync]
            .iter()
            .any(|s| s.is_empty() || s.contains(['\n', '\r', '\0']) || s.len() > 4096)
        {
            return Err(
                "expected a nonempty single-line role, password and synchronous_commit".into(),
            );
        }
        Ok(Self {
            address,
            user: user.into(),
            password: password.into(),
            sync: sync.into(),
        })
    }
    pub fn resolved(&self) -> Result<String> {
        let (scheme, rest) = self.address.split_once("://").ok_or(BAD_ADDRESS)?;
        let mut url = String::with_capacity(
            self.address.len() + 2 + 3 * (self.user.len() + self.password.len()),
        );
        url.push_str(scheme);
        url.push_str("://");
        encode(&mut url, &self.user);
        url.push(':');
        encode(&mut url, &self.password);
        url.push('@');
        url.push_str(rest);
        let source = self
            .address
            .parse::<PostgresConfig>()
            .map_err(|_| BAD_ADDRESS)?;
        let dial = url.parse::<PostgresConfig>().map_err(|_| BAD_ADDRESS)?;
        if url.len() > 4096
            || dial.get_user() != Some(self.user.as_str())
            || dial.get_password() != Some(self.password.as_bytes())
            || dial.get_dbname() != source.get_dbname()
            || dial.get_hosts() != source.get_hosts()
            || dial.get_hostaddrs() != source.get_hostaddrs()
            || dial.get_ports() != source.get_ports()
        {
            return Err("invalid resolved PostgreSQL endpoint".into());
        }
        Ok(url)
    }
    pub fn seal(&self, context: &[u8]) -> Result<Vec<u8>> {
        let data = [
            self.address.as_str(),
            &self.user,
            &self.password,
            &self.sync,
        ]
        .join("\n");
        Ok(private::protect(data.as_bytes(), context)?)
    }
    pub fn open(bytes: &[u8], context: &[u8]) -> Result<Self> {
        let data = private::unprotect(bytes, context)
            .map_err(|_| "cannot unlock PostgreSQL credentials for this user and Store")?;
        // Do not expose a decrypt or UTF-8 error's input through diagnostics.
        let text = std::str::from_utf8(&data).map_err(|_| "invalid protected login")?;
        let fields: Vec<_> = text.split('\n').collect();
        let [url, user, password, sync] = fields.as_slice() else {
            return Err("invalid protected login".into());
        };
        Self::select(url, Some(user), Some(password), Some(sync), None)
    }
}
