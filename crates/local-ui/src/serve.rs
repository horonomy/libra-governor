//! Listener lifecycle: loopback bind, accept loop, connection caps, idle and
//! shutdown exit. This module is the crate's network entry point; the egress
//! guard (`crates/cli/tests/egress_static_guard.rs`) allows naming
//! `libra_governor_local_ui::serve` only from the dashboard subcommand.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::Request;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

use crate::assets::Asset;
use crate::config::{ConfigError, ServerConfig};
use crate::http::Shared;
use crate::model::DashboardReadModel;
use crate::token::{RunToken, TokenError};

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Token(#[from] TokenError),
    #[error("cannot bind the loopback listener: {0}")]
    Bind(#[source] std::io::Error),
}

/// Why `Server::run` returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// The caller's shutdown future completed (Ctrl-C).
    Shutdown,
    /// No request arrived within `idle_timeout`.
    Idle,
}

/// A bound, not yet running dashboard listener.
pub struct Server {
    listener: TcpListener,
    shared: Arc<Shared>,
    local_addr: SocketAddr,
}

/// Bind the loopback listener and mint the per-run token. Re-validates the
/// config, so a non-loopback address can never reach the socket layer.
pub async fn bind(
    config: ServerConfig,
    model: Arc<dyn DashboardReadModel>,
    assets: &'static [Asset],
) -> Result<Server, ServeError> {
    config.validate()?;
    let listener = TcpListener::bind(SocketAddr::new(config.bind_ip(), config.port))
        .await
        .map_err(ServeError::Bind)?;
    let local_addr = listener.local_addr().map_err(ServeError::Bind)?;
    let token = RunToken::generate()?;
    let shared = Arc::new(Shared::new(config, model, assets, token, local_addr));
    Ok(Server {
        listener,
        shared,
        local_addr,
    })
}

impl Server {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The URL to print once for the operator. The token rides in the
    /// fragment, which browsers never send to the server (ADR-0028 D2).
    /// Treat the result as a secret: print it, never log it.
    pub fn launch_url(&self) -> String {
        let host = self
            .shared
            .allowed_hosts()
            .iter()
            .find(|h| !h.starts_with("localhost"))
            .cloned()
            .unwrap_or_else(|| self.local_addr.to_string());
        format!("http://{host}/#t={}", self.shared.token().expose())
    }

    /// Serve until `shutdown` completes or the idle timeout elapses.
    pub async fn run(self, shutdown: impl Future<Output = ()>) -> ExitReason {
        let slots = Arc::new(Semaphore::new(self.shared.config.max_connections));
        let mut conns: JoinSet<()> = JoinSet::new();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => return ExitReason::Shutdown,
                () = tokio::time::sleep_until(self.shared.idle_deadline()) => {
                    if self.shared.idle_expired() {
                        return ExitReason::Idle;
                    }
                }
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => match Arc::clone(&slots).try_acquire_owned() {
                        Ok(permit) => {
                            conns.spawn(serve_connection(Arc::clone(&self.shared), stream, permit));
                        }
                        // Over the cap: close at once, do no work.
                        Err(_) => drop(stream),
                    },
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                },
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
            }
        }
    }
}

/// Run the dashboard to completion on its own small runtime: bind, hand the
/// launch URL to `on_ready` (print it, never log it), serve until Ctrl-C or
/// the idle timeout, then stop. Blocking reads that are still pinned on a
/// slow ledger are abandoned after a short grace so the process can exit
/// (the caller then ends the process; see `DashboardReadModel`).
pub fn launch(
    config: ServerConfig,
    model: Arc<dyn DashboardReadModel>,
    assets: &'static [Asset],
    on_ready: impl FnOnce(&str),
) -> Result<ExitReason, ServeError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ServeError::Bind)?;
    let outcome = rt.block_on(async {
        let server = bind(config, model, assets).await?;
        on_ready(&server.launch_url());
        Ok(server
            .run(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await)
    });
    rt.shutdown_timeout(SHUTDOWN_GRACE);
    outcome
}

/// How long runtime teardown waits for pinned blocking threads.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

pub(crate) async fn serve_connection<I>(shared: Arc<Shared>, io: I, _permit: OwnedSemaphorePermit)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let cfg = &shared.config;
    let (header_timeout, lifetime) = (cfg.header_read_timeout, cfg.connection_lifetime);
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .max_buf_size(cfg.max_header_bytes)
        .max_headers(cfg.max_header_count)
        .keep_alive(true);
    let svc_shared = Arc::clone(&shared);
    let service = service_fn(move |req: Request<Incoming>| {
        let shared = Arc::clone(&svc_shared);
        async move {
            // The body is never read; the connection closes after the reply.
            let (parts, _body) = req.into_parts();
            Ok::<_, Infallible>(shared.handle(&parts).await)
        }
    });
    let conn = builder.serve_connection(TokioIo::new(io), service);
    // Errors (client reset, malformed request) just end the connection.
    let _ = tokio::time::timeout(lifetime, conn).await;
}
