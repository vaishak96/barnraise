//! Pool -> member requests: one HTTP/2 connection per member, either dialled by the pool
//! (LAN mode) or opened by the member (outbound tunnel). Both carry the same requests.

use bytes::Bytes;
use futures_util::Stream;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::client::conn::http2::SendRequest;
use hyper::{Method, Request};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

pub type ReqBody = BoxBody<Bytes, std::io::Error>;
pub type Send2 = SendRequest<ReqBody>;

pub fn full(b: Bytes) -> ReqBody {
    Full::new(b).map_err(|e| match e {}).boxed()
}

pub fn empty() -> ReqBody {
    Empty::<Bytes>::new().map_err(|e| match e {}).boxed()
}

/// TCP connect plus TLS handshake, both bounded by `timeout`.
pub async fn dial_tls(
    host: &str,
    port: u16,
    cfg: Arc<ClientConfig>,
    timeout: Duration,
) -> Result<TlsStream<TcpStream>, String> {
    let tcp = tokio::time::timeout(timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| "connect timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    let name = ServerName::try_from(host.to_string())
        .unwrap_or_else(|_| ServerName::try_from("barnraise.invalid").expect("static name"));
    tokio::time::timeout(timeout, TlsConnector::from(cfg).connect(name, tcp))
        .await
        .map_err(|_| "TLS handshake timed out".to_string())?
        .map_err(|e| format!("TLS handshake failed: {e}"))
}

/// Start an HTTP/2 client on an established stream; the handle ends when the connection does.
pub async fn h2_client<I>(io: I) -> Result<(Send2, tokio::task::JoinHandle<()>), String>
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (send, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .timer(TokioTimer::new())
        .keep_alive_interval(Duration::from_secs(20))
        .keep_alive_timeout(Duration::from_secs(10))
        .keep_alive_while_idle(true)
        .handshake(TokioIo::new(io))
        .await
        .map_err(|e| e.to_string())?;
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok((send, driver))
}

pub struct UpResp {
    pub status: u16,
    body: Incoming,
    read_timeout: Duration,
}

impl UpResp {
    pub async fn bytes(self) -> Result<Bytes, String> {
        let t = self.read_timeout;
        tokio::time::timeout(t, self.body.collect())
            .await
            .map_err(|_| "member went silent".to_string())?
            .map(|c| c.to_bytes())
            .map_err(|e| e.to_string())
    }

    /// Body chunks as they arrive; a member silent for `read_timeout` is an error.
    pub fn stream(self) -> impl Stream<Item = Result<Bytes, String>> + Send + 'static {
        let t = self.read_timeout;
        futures_util::stream::unfold(self.body, move |mut b| async move {
            loop {
                match tokio::time::timeout(t, b.frame()).await {
                    Err(_) => return Some((Err("member went silent".to_string()), b)),
                    Ok(None) => return None,
                    Ok(Some(Err(e))) => return Some((Err(e.to_string()), b)),
                    Ok(Some(Ok(f))) => {
                        if let Ok(d) = f.into_data() {
                            return Some((Ok(d), b));
                        }
                    }
                }
            }
        })
    }
}

/// One request on a member link. `token` is the second factor (the agent's bearer token).
pub async fn call(
    send: &mut Send2,
    method: Method,
    path: &str,
    token: &str,
    body: ReqBody,
    read_timeout: Duration,
) -> Result<UpResp, String> {
    let req = Request::builder()
        .method(method)
        .uri(format!("https://barnraise.invalid{path}"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(body)
        .map_err(|e| e.to_string())?;
    let resp = tokio::time::timeout(read_timeout, send.send_request(req))
        .await
        .map_err(|_| "member went silent".to_string())?
        .map_err(|e| e.to_string())?;
    Ok(UpResp {
        status: resp.status().as_u16(),
        body: resp.into_body(),
        read_timeout,
    })
}
