//! Our own accept loop, so every server (pool, agent, dashboard) gets the same hardening:
//! a cap on concurrent connections, a TLS handshake timeout, a header read timeout against
//! slow-header clients, and a hook to refuse locked-out addresses before any handshake work.

use crate::tls::{TUNNEL_ALPN, fingerprint};
use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::Request;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tower::Service;

/// The SHA-256 fingerprint of the client certificate a connection presented, if any. The
/// handshake already checked it against the server's allow-list.
#[derive(Clone, Debug)]
pub struct PeerFp(pub Option<String>);

/// Per-server policy hooks. The default does nothing.
pub trait Gate: Send + Sync + 'static {
    /// True when connections from `ip` are refused outright (lockout).
    fn locked(&self, _ip: IpAddr) -> bool {
        false
    }
    /// A TLS handshake from `ip` failed or timed out.
    fn tls_failed(&self, _ip: IpAddr) {}
    /// A client negotiated the tunnel ALPN: the stream now belongs to the gate.
    fn tunnel(&self, _io: TlsStream<TcpStream>, _peer: SocketAddr, _peer_fp: Option<String>) {}
}

pub struct NoGate;
impl Gate for NoGate {}

#[derive(Clone, Copy)]
pub struct Opts {
    pub max_conns: usize,
    pub header_timeout: Duration,
    pub handshake_timeout: Duration,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            max_conns: 512,
            header_timeout: Duration::from_secs(10),
            handshake_timeout: Duration::from_secs(5),
        }
    }
}

/// A running server. `stop` closes the listener and every open connection (a "dead machine").
pub struct Server {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
    pub addr: SocketAddr,
}

impl Server {
    pub async fn stop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(t) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), t).await;
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

pub fn serve(
    listener: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    app: Router,
    gate: Arc<dyn Gate>,
    opts: Opts,
) -> Server {
    let addr = listener.local_addr().expect("bound listener");
    let (stop, mut stopped) = watch::channel(false);
    let acceptor = tls.map(TlsAcceptor::from);
    let task = tokio::spawn(async move {
        let sem = Arc::new(Semaphore::new(opts.max_conns));
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                _ = stopped.changed() => break,
                r = listener.accept() => {
                    let Ok((tcp, peer)) = r else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    while conns.try_join_next().is_some() {}
                    if gate.locked(peer.ip()) {
                        continue; // dropped before any handshake work
                    }
                    let Ok(permit) = sem.clone().try_acquire_owned() else { continue };
                    let _ = tcp.set_nodelay(true);
                    conns.spawn(connection(tcp, peer, acceptor.clone(), app.clone(), gate.clone(), opts, permit));
                }
            }
        }
        conns.abort_all();
        while conns.join_next().await.is_some() {}
    });
    Server {
        stop,
        task: Some(task),
        addr,
    }
}

async fn connection(
    tcp: TcpStream,
    peer: SocketAddr,
    acceptor: Option<TlsAcceptor>,
    app: Router,
    gate: Arc<dyn Gate>,
    opts: Opts,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let Some(acceptor) = acceptor else {
        return http(TokioIo::new(tcp), peer, None, app, opts).await;
    };
    let tls = match tokio::time::timeout(opts.handshake_timeout, acceptor.accept(tcp)).await {
        Ok(Ok(t)) => t,
        _ => return gate.tls_failed(peer.ip()),
    };
    let (alpn, peer_fp) = {
        let c = tls.get_ref().1;
        (
            c.alpn_protocol().map(<[u8]>::to_vec),
            c.peer_certificates()
                .and_then(|c| c.first())
                .map(|c| fingerprint(c)),
        )
    };
    if alpn.as_deref() == Some(TUNNEL_ALPN) {
        return gate.tunnel(tls, peer, peer_fp);
    }
    http(TokioIo::new(tls), peer, peer_fp, app, opts).await;
}

async fn http<I>(io: TokioIo<I>, peer: SocketAddr, peer_fp: Option<String>, app: Router, opts: Opts)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let app = app
        .layer(axum::Extension(ConnectInfo(peer)))
        .layer(axum::Extension(PeerFp(peer_fp)));
    let svc = service_fn(move |req: Request<Incoming>| {
        let mut app = app.clone();
        async move { Ok::<_, Infallible>(app.call(req).await.unwrap_or_else(|e| match e {})) }
    });
    let mut b = auto::Builder::new(TokioExecutor::new());
    b.http1()
        .timer(TokioTimer::new())
        .header_read_timeout(opts.header_timeout);
    b.http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Duration::from_secs(20))
        .keep_alive_timeout(Duration::from_secs(10));
    let _ = b.serve_connection_with_upgrades(io, svc).await;
}

/// Serve one HTTP/2 connection (an outbound tunnel): the member answers the pool's requests.
pub async fn serve_h2<I>(io: I, app: Router)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // not reachable from the control paths: the peer address is a non-loopback sentinel
    let sentinel = SocketAddr::from(([0, 0, 0, 0], 0));
    let app = app.layer(axum::Extension(ConnectInfo(sentinel)));
    let svc = service_fn(move |req: Request<Incoming>| {
        let mut app = app.clone();
        async move { Ok::<_, Infallible>(app.call(req).await.unwrap_or_else(|e| match e {})) }
    });
    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .timer(TokioTimer::new())
        .keep_alive_interval(Duration::from_secs(20))
        .keep_alive_timeout(Duration::from_secs(10))
        .serve_connection(TokioIo::new(io), svc)
        .await;
}
