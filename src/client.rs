//! Small requests to local servers.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Closes the connection when dropped, which tells the server to stop working.
pub struct Connection(tokio::task::JoinHandle<()>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn connect(host: &str, port: u16) -> std::io::Result<(SendRequest<Full<Bytes>>, Connection)> {
    let stream = timeout(Duration::from_secs(10), TcpStream::connect((host, port))).await??;
    let _ = stream.set_nodelay(true);
    let (sender, connection) = handshake(TokioIo::new(stream)).await.map_err(std::io::Error::other)?;
    Ok((sender, Connection(tokio::spawn(async move { drop(connection.await) }))))
}

/// Status and body, or None if the server cannot be reached.
pub async fn fetch(host: &str, port: u16, path: &str, method: &str, seconds: u64) -> Option<(u16, Bytes)> {
    let work = async {
        let (mut sender, _connection) = connect(host, port).await.ok()?;
        let body = if method == "POST" { "{}" } else { "" };
        let request = Request::builder().method(method).uri(path).header("Host", format!("{host}:{port}"))
            .header("Content-Type", "application/json").body(Full::from(body)).ok()?;
        let response = sender.send_request(request).await.ok()?;
        Some((response.status().as_u16(), response.into_body().collect().await.ok()?.to_bytes()))
    };
    timeout(Duration::from_secs(seconds), work).await.ok()?
}

pub async fn fetch_json(host: &str, port: u16, path: &str, method: &str, seconds: u64) -> Option<Value> {
    let (status, body) = fetch(host, port, path, method, seconds).await?;
    if status == 200 { serde_json::from_slice(&body).ok() } else { None }
}

pub async fn is_listening(host: &str, port: u16) -> bool {
    matches!(timeout(Duration::from_secs(1), TcpStream::connect((host, port))).await, Ok(Ok(_)))
}
