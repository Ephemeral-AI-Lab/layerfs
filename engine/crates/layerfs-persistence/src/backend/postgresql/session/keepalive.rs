//! When a quiet PostgreSQL connection asks whether its server is still there.
use std::time::Duration;
use tokio_postgres::Config;

/// A connection with nothing to send for this long asks whether the server is
/// still there, so a network that forgets quiet connections keeps it: a
/// project import sends nothing while it reads the folder. The driver would
/// first ask after two hours.
const IDLE: Duration = Duration::from_secs(60);
const INTERVAL: Duration = Duration::from_secs(10);

/// Gives `config`, read from `url`, these times. The URL's own values win.
pub(super) fn ask_when_quiet(config: &mut Config, url: &str) {
    // the driver answers its two hours for a URL that says nothing, too
    if !url.contains("keepalives_idle") {
        config.keepalives_idle(IDLE);
    }
    if config.get_keepalives_interval().is_none() {
        config.keepalives_interval(INTERVAL);
    }
}
