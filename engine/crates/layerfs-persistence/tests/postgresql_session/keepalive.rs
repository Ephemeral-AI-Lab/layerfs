//! Keepalives on writer (`Full`/`Light`), mount peer (`gc_intent` trigger) and lane
//! (`SET LOCAL`) before and after `pg_terminate_backend` reopen, plus URL and `Light`
//! opt-outs. Client sockets read via `getsockopt` on Linux clients only (`/proc/self/fd`
//! matched by port pair); server GUCs exact on Linux PostgreSQL (`SELECT version()`),
//! numeric elsewhere. Fixture: `LAYERFS_TEST_POSTGRES_URL` one TCP host (`NoTls`).
use crate::support::pg::{project, url, Schema};
use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::HistoryCatalog;
use layerfs_persistence::internals::{postgresql_pipeline, PipelineReply, PipelineRequest};
use layerfs_persistence::{PostgresCheck as PC, PostgresHandles, PostgresSelection};
use postgres::{Config, SimpleQueryMessage};
use std::str::FromStr;

const CURSOR: [u8; 32] = [71; 32];
const DEF_SOCK: [i32; 5] = [1, 10, 3, 3, 30000];
const GUC_SQL: &str = "SELECT pg_backend_pid(), current_setting('application_name'), \
     current_setting('tcp_keepalives_idle'), current_setting('tcp_keepalives_interval'), \
     current_setting('tcp_keepalives_count'), current_setting('tcp_user_timeout')";
const LANE_SQL: &str = "SELECT pid, query FROM pg_stat_activity WHERE application_name = $1 \
                        AND state = 'idle in transaction' AND query LIKE '%store_lane%'";
const LOCALS: [&str; 4] = [
    "SET LOCAL tcp_keepalives_idle = 10",
    "SET LOCAL tcp_keepalives_interval = 3",
    "SET LOCAL tcp_keepalives_count = 3",
    "SET LOCAL tcp_user_timeout = 30000",
];
type Exp = (Vec<String>, bool, Option<&'static str>, [i32; 5]);

fn pol() -> Vec<String> {
    ["10", "3", "3", "30000"].map(str::to_owned).to_vec()
}
fn edef() -> Exp {
    (pol(), false, None, DEF_SOCK)
}
fn edit_b(b: &[String], i: usize, v: &str) -> Vec<String> {
    let mut x = b.to_vec();
    x[i] = v.to_owned();
    x
}
fn wp(u: &str, kv: &str) -> String {
    if u.starts_with("postgres://") || u.starts_with("postgresql://") {
        format!("{u}{}{kv}", if u.contains('?') { '&' } else { '?' })
    } else {
        format!("{u} {}", kv.replace('&', " "))
    }
}
fn pct(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}
fn kw_esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}
fn url_pw(p: &[u8]) -> String {
    format!(":{}", pct(&String::from_utf8_lossy(p)))
}
fn kw_pw(p: &[u8]) -> String {
    format!(" password='{}'", kw_esc(&String::from_utf8_lossy(p)))
}
fn base_conn(cfg: &Config, u: bool) -> String {
    let host = match cfg.get_hosts().first() {
        Some(postgres::config::Host::Tcp(h)) => h.as_str(),
        _ => panic!("TCP host required"),
    };
    let port = cfg.get_ports().first().copied().unwrap_or(5432);
    let user = cfg.get_user().unwrap_or("postgres");
    let db = cfg.get_dbname().unwrap_or("postgres");
    let ssl = format!("{:?}", cfg.get_ssl_mode()).to_ascii_lowercase();
    let p = cfg.get_password();
    if u {
        let pw = p.map_or(String::new(), url_pw);
        let (user, db) = (pct(user), pct(db));
        format!("postgresql://{user}{pw}@{host}:{port}/{db}?sslmode={ssl}")
    } else {
        let pw = p.map_or(String::new(), kw_pw);
        let (user, db) = (kw_esc(user), kw_esc(db));
        format!("host={host} port={port} user='{user}' dbname='{db}' sslmode={ssl}{pw}")
    }
}

fn writer_gucs(h: &PostgresHandles) -> (i32, String, Vec<String>) {
    let r = postgresql_pipeline(h, &[PipelineRequest::Simple(GUC_SQL)]);
    if let Some(Ok(PipelineReply::Messages(ms))) = r.unwrap().pop() {
        for m in ms {
            if let SimpleQueryMessage::Row(row) = m {
                let pid = row.get(0).unwrap().parse().unwrap();
                let app = row.get(1).unwrap().to_owned();
                let g = (2..6).map(|i| row.get(i).unwrap().to_owned()).collect();
                return (pid, app, g);
            }
        }
    }
    panic!("no GUC row");
}

#[cfg(target_os = "linux")]
fn ck_sock_fd(admin: &mut postgres::Client, sport: u16, pid: i32, spec: [i32; 5]) {
    use nix::libc as c;
    fn opt(fd: i32, level: i32, name: i32) -> i32 {
        let (mut val, mut len): (i32, u32) = (0, 4);
        // SAFETY: `fd` is an open socket; `val` is a writable `c_int` of size `len`.
        let rc = unsafe { c::getsockopt(fd, level, name, (&mut val as *mut i32).cast(), &mut len) };
        assert_eq!(rc, 0);
        val
    }
    let sql = "SELECT client_port FROM pg_stat_activity WHERE pid = $1";
    let port: i32 = admin.query_one(sql, &[&pid]).unwrap().get(0);
    let found = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .find_map(|e| {
            let fd: i32 = e.file_name().to_string_lossy().parse().ok()?;
            // `sockaddr_in6` shares family/port offsets with `sockaddr_in` (IPv4 and IPv6).
            // SAFETY: zeroed `sockaddr_in6` is a valid buffer; `fd` is an int fd.
            let mut a: c::sockaddr_in6 = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of::<c::sockaddr_in6>() as u32;
            let gr =
                unsafe { c::getsockname(fd, (&mut a as *mut c::sockaddr_in6).cast(), &mut len) };
            let fam = i32::from(a.sin6_family);
            let fam_ok = gr == 0 && (fam == c::AF_INET || fam == c::AF_INET6);
            (fam_ok && i32::from(u16::from_be(a.sin6_port)) == port).then_some(())?;
            let mut b = a;
            // SAFETY: same `fd` and `len`-byte writable buffer contract as above.
            let pr =
                unsafe { c::getpeername(fd, (&mut b as *mut c::sockaddr_in6).cast(), &mut len) };
            let pok =
                pr == 0 && i32::from(b.sin6_family) == fam && u16::from_be(b.sin6_port) == sport;
            pok.then_some(fd)
        });
    let fd = found.expect("client socket for backend port pair not found");
    let got = [
        opt(fd, c::SOL_SOCKET, c::SO_KEEPALIVE),
        opt(fd, c::IPPROTO_TCP, c::TCP_KEEPIDLE),
        opt(fd, c::IPPROTO_TCP, c::TCP_KEEPINTVL),
        opt(fd, c::IPPROTO_TCP, c::TCP_KEEPCNT),
        opt(fd, c::IPPROTO_TCP, c::TCP_USER_TIMEOUT),
    ];
    for (i, (w, v)) in spec.into_iter().zip(got).enumerate() {
        let ok = w == 0 || (w > 0 && v == w) || (w < 0 && v != -w);
        assert!(ok, "pid {pid} sock[{i}]: {got:?} vs {spec:?}");
    }
}
#[cfg(not(target_os = "linux"))]
fn ck_sock_fd(_admin: &mut postgres::Client, _sport: u16, _pid: i32, _spec: [i32; 5]) {}

struct Ctx {
    admin: postgres::Client,
    sport: u16,
    linux: bool,
    base: Vec<String>,
}

impl Ctx {
    fn new(base_url: &str) -> Self {
        let cfg = Config::from_str(base_url).unwrap();
        assert!(matches!(cfg.get_hosts(), [postgres::config::Host::Tcp(_)]));
        let mut admin = postgres::Client::connect(base_url, postgres::NoTls).unwrap();
        let ver: String = admin.query_one("SELECT version()", &[]).unwrap().get(0);
        let linux = ver.to_ascii_lowercase().contains("linux");
        let brow = admin.query_one(GUC_SQL, &[]).unwrap();
        let base = (2..6).map(|i| brow.get(i)).collect();
        let sport = cfg.get_ports().first().copied().unwrap_or(5432);
        Self {
            admin,
            sport,
            linux,
            base,
        }
    }
    fn open(&self, url: &str, ns: &str, b: &[u8], check: PC) -> PostgresHandles {
        let mut sel = PostgresSelection::new(url, ns);
        sel.check = check;
        let h = PostgresHandles::open_writable(&sel, b, CURSOR).unwrap();
        h.storage.enable_reopen();
        h
    }
    fn check_h(&mut self, h: &PostgresHandles, e: &Exp) -> i32 {
        let (pid, a, g) = writer_gucs(h);
        let (want, exact, app, sock) = e;
        assert_eq!(g.len(), 4);
        let nums = g.iter().all(|v| v.parse::<i64>().is_ok());
        let ok = (!*exact && !self.linux) || g.as_slice() == want.as_slice();
        assert!(nums && ok, "GUCs {g:?} vs {want:?}");
        let aok = app.is_none() || app.as_deref() == Some(a.as_str());
        assert!(aok, "app {a} != {app:?}");
        ck_sock_fd(&mut self.admin, self.sport, pid, *sock);
        pid
    }
    fn probe(&mut self, url: &str, ns: &str, b: &[u8], check: PC, e: &Exp) {
        let h = self.open(url, ns, b, check);
        self.check_h(&h, e);
        h.close();
    }
    fn lane(&mut self, handles: &PostgresHandles, app: &str) {
        let _lane = handles.history.publish_lane().unwrap();
        let rows = self.admin.query(LANE_SQL, &[&app]).unwrap();
        assert_eq!(rows.len(), 1);
        let q: String = rows[0].get(1);
        assert!(LOCALS.iter().all(|l| q.contains(l)), "lane SET LOCAL: {q}");
        ck_sock_fd(&mut self.admin, self.sport, rows[0].get(0), DEF_SOCK);
    }
    fn peer(&mut self, t: &str, prev: i32) -> i32 {
        let sql = format!("SELECT pid,a,b,c,d FROM {t} ORDER BY id DESC LIMIT 1");
        let r = self.admin.query_one(&sql, &[]).unwrap();
        let (pid, g): (i32, Vec<String>) = (r.get(0), (1..5).map(|i| r.get(i)).collect());
        assert!(prev == 0 || pid != prev);
        let ok = g.iter().all(|v| v.parse::<i64>().is_ok()) && (!self.linux || g == pol());
        assert!(ok, "peer GUCs {g:?}");
        ck_sock_fd(&mut self.admin, self.sport, pid, DEF_SOCK);
        pid
    }
}

#[test]
fn keepalive_values_after_reopen_and_url_override_left_alone() {
    let Some(base_url) = url() else { return };
    let mut s = Ctx::new(&base_url);
    let app = format!("pg_ka_{}", std::process::id());
    let u_app = wp(&base_url, &format!("application_name={app}"));
    let schema = Schema::new(u_app, "pkslim");
    let ns = &schema.name;
    let binding = app.as_bytes().to_vec();
    let setup = schema.create(&binding, CURSOR);
    let (stack, branch, _) = project(&setup.history, 0x71);
    drop(setup);
    let handles = s.open(&schema.url, ns, &binding, PC::Full);
    let w1 = s.check_h(&handles, &edef());
    let light = s.open(&schema.url, ns, &binding, PC::Light);
    let l1 = s.check_h(&light, &edef());
    // Light opt-out (`Light` check's `; ` suffix still yields its row group first).
    let cu = wp(&base_url, "keepalives_idle=7");
    let ecl = (s.base.clone(), true, None, [0, 7, 0, 0, 0]);
    s.probe(&cu, ns, &binding, PC::Light, &ecl);
    let t = format!("public.{ns}_ka_log");
    let f = format!("public.{ns}_ka_fn");
    let trig = format!("CREATE TABLE {t} (id bigserial PRIMARY KEY, pid integer, a text, b text, c text, d text); \
         CREATE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         INSERT INTO {t} VALUES (DEFAULT, pg_backend_pid(), current_setting('tcp_keepalives_idle'), \
         current_setting('tcp_keepalives_interval'), current_setting('tcp_keepalives_count'), \
         current_setting('tcp_user_timeout')); RETURN NULL; END $$; \
         CREATE TRIGGER trg_ka AFTER INSERT OR DELETE ON {ns}.gc_intent FOR EACH ROW EXECUTE FUNCTION {f}();");
    s.admin.batch_execute(&trig).unwrap();
    let (m, sc) = (GcIntentKind::Mount, GcScopeKind::Branch);
    let (br, st) = (branch.as_slice(), stack.as_slice());
    let label = GcIntent::shared([0x61; 16], m, sc, br)
        .in_project(st)
        .named(Some("p"), Some("w"))
        .owned(Some("r"), Some("b"));
    handles.history.gc_register(&label).unwrap();
    let p1 = s.peer(&t, 0);
    assert_ne!(p1, w1);
    s.lane(&handles, &app);
    let kill_sql = "SELECT pg_terminate_backend($1, 10000)";
    for pid in [w1, p1, l1] {
        let ok: bool = s.admin.query_one(kill_sql, &[&pid]).unwrap().get(0);
        assert!(ok);
    }
    assert_ne!(s.check_h(&handles, &edef()), w1);
    assert_ne!(s.check_h(&light, &edef()), l1);
    light.close();
    // gc_release runs in the peer's own turn (reopening it); its DELETE fires the trigger.
    handles.history.gc_release(&label.op_id).unwrap();
    s.peer(&t, p1);
    s.lane(&handles, &app);
    let kv = "keepalives_idle=7&keepalives_interval=5&keepalives_retries=4&tcp_user_timeout=45";
    let ku = wp(&base_url, kv);
    let ecu = (s.base.clone(), true, None, [1, 7, 5, 4, 45000]);
    s.probe(&ku, ns, &binding, PC::Full, &ecu);
    let clean = format!("DROP TRIGGER trg_ka ON {ns}.gc_intent; DROP TABLE {t}; DROP FUNCTION {f}");
    s.admin.batch_execute(&clean).unwrap();
    handles.close();
}

/// Keyword conninfo (`://` in a value is not a URL scheme), `options` GUC names vs
/// value substrings, and `#` in URL query values matching the driver (no fragment
/// cut, credentials before first `@` skipped).
#[test]
fn keepalive_scheme_and_options_guc_opt_out() {
    let Some(base_url) = url() else { return };
    let mut s = Ctx::new(&base_url);
    let cfg = Config::from_str(&base_url).unwrap();
    let (kw, u) = (base_conn(&cfg, false), base_conn(&cfg, true));
    let schema = Schema::new(base_url, "pkopt");
    let ns = &schema.name;
    let binding = format!("pg-ka-opt-binding-{}", std::process::id()).into_bytes();
    drop(schema.create(&binding, CURSOR));
    let b = s.base.clone();
    let (e0, e3) = (edit_b(&b, 0, "7"), edit_b(&b, 3, "45000"));
    let c1 = wp(&u, "application_name=keepalives_probe");
    let c2 = wp(&kw, "options='-c application_name=tcp_user_timeout'");
    let c3 = wp(&u, "options=-c%20application_name%3Dtcp_user_timeout");
    let c4 = wp(&u, "options=-c%20application_name%3Dtcp_keepalives_idle");
    let c5 = format!("{u}&application_name=x#keepalives_idle=7");
    let c6 = wp(&u, "%6Beepalives_idle=7");
    let c7 = wp(&kw, "application_name='a://b' tcp_user_timeout=45");
    let c8 = wp(&kw, "options='-c tcp_user_timeout=45000'");
    let c9 = wp(&kw, "options='--tcp_keepalives_idle=7'");
    let c10 = wp(&u, "options=-c%20tcp_user_timeout%3D45000");
    let c11 = format!("{u}&application_name=x#y&keepalives_idle=7");
    let c12 = wp(&kw, "application_name=keepalives_probe");
    let c13 = wp(&kw, "options='--tcp-user-timeout=45000'");
    let c14 = wp(&u, "options=-c%20tcp-user-timeout%3D45000");
    // Columns: (conn, want GUCs, exact-on-all-servers flag, expected app, socket spec).
    let cases = [
        (c1, edef()),
        (c2, edef()),
        (c3, edef()),
        (c4, edef()),
        (c5, (pol(), false, Some("x#keepalives_idle=7"), DEF_SOCK)),
        (c6, (b.clone(), true, None, [0, 7, 0, 0, 0])),
        (c7, (b.clone(), false, None, [0, -10, 0, 0, 45000])),
        (c8, (e3.clone(), false, None, [0, -10, 0, 0, -30000])),
        (c9, (e0, false, None, [0; 5])),
        (c10, (e3.clone(), false, None, [0; 5])),
        (c11, (b, false, Some("x#y"), [0, 7, 0, 0, -30000])),
        (c12, edef()),
        (c13, (e3.clone(), false, None, [0, -10, 0, 0, -30000])),
        (c14, (e3, false, None, [0; 5])),
    ];
    for (conn, e) in cases {
        s.probe(&conn, ns, &binding, PC::Full, &e);
    }
}
