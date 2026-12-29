//! TLS of every PostgreSQL connection. The driver reads `sslmode` first
//! (`disable` never negotiates), then asks the server with one `SSLRequest`;
//! only a server that answers that it speaks TLS reaches
//! [`Handshake::connect`], which is where the connector is built. A
//! connection that stays plain costs nothing here.
use postgres_native_tls::TlsStream;
use std::{convert::Infallible, error::Error, fmt, future::Future, pin::Pin, sync::OnceLock};
use tokio_postgres::{
    tls::{MakeTlsConnect, TlsConnect},
    Socket,
};

/// The process's one TLS connector (#63): building one loads the system's
/// trust roots (on Linux 35-60 ms of processor time a pass, and OpenSSL makes
/// two), so every connection that speaks TLS shares it. `None` when it could
/// not be built.
fn connector() -> Option<native_tls::TlsConnector> {
    static TLS: OnceLock<Option<native_tls::TlsConnector>> = OnceLock::new();
    TLS.get_or_init(|| native_tls::TlsConnector::new().ok())
        .clone()
}

/// What every connection is dialled with, whatever its `sslmode`.
#[derive(Clone, Copy)]
pub(crate) struct Tls;

impl MakeTlsConnect<Socket> for Tls {
    type Stream = TlsStream<Socket>;
    type TlsConnect = Handshake;
    type Error = Infallible;
    fn make_tls_connect(&mut self, host: &str) -> Result<Handshake, Infallible> {
        Ok(Handshake {
            host: host.to_owned(),
        })
    }
}

/// One connection's handshake, begun once its server accepted TLS.
pub(crate) struct Handshake {
    /// The name the server's certificate must carry.
    host: String,
}

impl TlsConnect<Socket> for Handshake {
    type Stream = TlsStream<Socket>;
    type Error = Box<dyn Error + Send + Sync>;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Stream, Self::Error>> + Send>>;
    fn connect(self, socket: Socket) -> Self::Future {
        Box::pin(async move {
            let connector = connector().ok_or(NoConnector)?;
            let tls = postgres_native_tls::TlsConnector::new(connector, &self.host);
            Ok(tls.connect(socket).await?)
        })
    }
}

/// The process's connector could not be built, so no connection of it can
/// speak TLS.
#[derive(Debug)]
pub(crate) struct NoConnector;

impl fmt::Display for NoConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the system's TLS could not be started")
    }
}

impl Error for NoConnector {}

/// Whether `error` is a connection refused for [`NoConnector`].
pub(crate) fn unstarted(error: &postgres::Error) -> bool {
    error
        .source()
        .is_some_and(|cause| cause.is::<NoConnector>())
}
