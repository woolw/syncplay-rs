//! Connection to a Syncplay server: TCP, optional STARTTLS, newline-delimited
//! JSON, and automatic reconnects.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

pub enum NetEvent {
    Status(String),
    Warning(String),
    Error(String),
    /// Transport is ready; the client should now send Hello.
    Connected {
        tls: Option<String>,
    },
    Message(Value),
    Disconnected(String),
}

pub enum NetCmd {
    Send(Value),
    Reconnect,
    /// Drop the connection and don't retry until `Reconnect` (e.g. after
    /// the server rejected our password).
    Hold,
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub fn spawn(
    host: String,
    port: u16,
    events: mpsc::UnboundedSender<NetEvent>,
) -> mpsc::UnboundedSender<NetCmd> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(run(host, port, events, rx));
    tx
}

async fn run(
    host: String,
    port: u16,
    events: mpsc::UnboundedSender<NetEvent>,
    mut cmds: mpsc::UnboundedReceiver<NetCmd>,
) {
    let mut retries: u32 = 0;
    let mut allow_tls = true;
    loop {
        let _ = events.send(NetEvent::Status(format!(
            "Attempting to connect to {host}:{port}"
        )));
        match connect(&host, port, allow_tls, &events).await {
            Ok((stream, tls)) => {
                retries = 0;
                let _ = events.send(NetEvent::Connected { tls });
                match session(stream, &events, &mut cmds).await {
                    SessionEnd::Dropped(reason) => {
                        let _ = events.send(NetEvent::Disconnected(reason));
                    }
                    SessionEnd::Hold => {
                        let _ = events.send(NetEvent::Disconnected(
                            "disconnected; press Reconnect to try again".into(),
                        ));
                        loop {
                            match cmds.recv().await {
                                None => return,
                                Some(NetCmd::Reconnect) => break,
                                Some(_) => {}
                            }
                        }
                        continue;
                    }
                    SessionEnd::Closed => return, // client went away
                }
            }
            Err(ConnectError::TlsFailed(e)) => {
                let _ = events.send(NetEvent::Warning(format!(
                    "TLS handshake with {host} failed ({e}). Retrying without encryption."
                )));
                allow_tls = false;
                continue;
            }
            Err(ConnectError::Other(e)) => {
                let _ = events.send(NetEvent::Error(format!(
                    "Could not connect to {host}:{port}: {e}"
                )));
            }
        }
        if events.is_closed() {
            return;
        }
        let delay = Duration::from_secs_f64(0.1 * 2f64.powi(retries.min(5) as i32));
        retries += 1;
        let _ = events.send(NetEvent::Status(format!(
            "Reconnecting in {:.1}s…",
            delay.as_secs_f64()
        )));
        // Drain commands while waiting; a manual reconnect skips the wait.
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                cmd = cmds.recv() => match cmd {
                    None => return,
                    Some(NetCmd::Reconnect) => break,
                    Some(NetCmd::Hold) => loop {
                        match cmds.recv().await {
                            None => return,
                            Some(NetCmd::Reconnect) => break,
                            Some(_) => {}
                        }
                    },
                    Some(NetCmd::Send(_)) => {}
                }
            }
        }
    }
}

enum ConnectError {
    TlsFailed(String),
    Other(String),
}

async fn read_raw_line(stream: &mut TcpStream) -> std::io::Result<String> {
    // Byte-at-a-time so nothing past the newline is buffered before the TLS upgrade.
    let mut buf = Vec::new();
    loop {
        let mut b = [0u8; 1];
        if stream.read(&mut b).await? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if b[0] == b'\n' {
            return Ok(String::from_utf8_lossy(&buf).trim().to_string());
        }
        buf.push(b[0]);
    }
}

async fn connect(
    host: &str,
    port: u16,
    allow_tls: bool,
    events: &mpsc::UnboundedSender<NetEvent>,
) -> Result<(Box<dyn Stream>, Option<String>), ConnectError> {
    let mut tcp = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect((host, port)))
        .await
        .map_err(|_| ConnectError::Other("timed out".into()))?
        .map_err(|e| ConnectError::Other(e.to_string()))?;
    tcp.set_nodelay(true).ok();
    if let Ok(addr) = tcp.peer_addr() {
        let _ = events.send(NetEvent::Status(format!("Reached {host} ({})", addr.ip())));
    }
    if !allow_tls {
        return Ok((Box::new(tcp), None));
    }

    let req = format!("{}\r\n", json!({"TLS": {"startTLS": "send"}}));
    tcp.write_all(req.as_bytes())
        .await
        .map_err(|e| ConnectError::Other(e.to_string()))?;
    let line = tokio::time::timeout(Duration::from_secs(10), read_raw_line(&mut tcp))
        .await
        .map_err(|_| ConnectError::Other("server did not answer the TLS request".into()))?
        .map_err(|e| ConnectError::Other(e.to_string()))?;
    let answer: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    let supports = answer["TLS"]["startTLS"]
        .as_str()
        .is_some_and(|s| s.contains("true"));
    if !supports {
        let _ = events.send(NetEvent::Warning(
            "This server does not support TLS; the connection is NOT encrypted.".into(),
        ));
        return Ok((Box::new(tcp), None));
    }

    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ConnectError::Other(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| ConnectError::TlsFailed(e.to_string()))?;
    let tls = connector
        .connect(name, tcp)
        .await
        .map_err(|e| ConnectError::TlsFailed(e.to_string()))?;
    let version = tls
        .get_ref()
        .1
        .protocol_version()
        .and_then(|v| v.as_str())
        .unwrap_or("TLS")
        .replace('_', ".");
    Ok((Box::new(tls), Some(version)))
}

enum SessionEnd {
    Dropped(String),
    Hold,
    Closed,
}

async fn session(
    stream: Box<dyn Stream>,
    events: &mpsc::UnboundedSender<NetEvent>,
    cmds: &mut mpsc::UnboundedReceiver<NetCmd>,
) -> SessionEnd {
    let (r, mut w) = tokio::io::split(stream);
    let mut lines = BufReader::new(r).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    let line = line.trim();
                    if line.is_empty() { continue; }
                    match serde_json::from_str::<Value>(line) {
                        Ok(v) => { let _ = events.send(NetEvent::Message(v)); }
                        Err(_) => { let _ = events.send(NetEvent::Error(format!("Server sent invalid JSON: {line}"))); }
                    }
                }
                Ok(None) => return SessionEnd::Dropped("server closed the connection".into()),
                Err(e) => return SessionEnd::Dropped(e.to_string()),
            },
            cmd = cmds.recv() => match cmd {
                None => return SessionEnd::Closed,
                Some(NetCmd::Hold) => return SessionEnd::Hold,
                Some(NetCmd::Reconnect) => return SessionEnd::Dropped("reconnect requested".into()),
                Some(NetCmd::Send(v)) => {
                    let line = format!("{v}\r\n");
                    if let Err(e) = w.write_all(line.as_bytes()).await {
                        return SessionEnd::Dropped(e.to_string());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STARTTLS handshake only (no Hello, so no user appears on the server).
    /// `SYNCPLAY_TLS_TEST=syncplay.pl:8999 cargo test tls -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn tls_handshake() {
        let target = std::env::var("SYNCPLAY_TLS_TEST").expect("SYNCPLAY_TLS_TEST");
        let (host, port) = target.rsplit_once(':').unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let result = connect(host, port.parse().unwrap(), true, &tx).await;
        match result {
            Ok((_, tls)) => {
                eprintln!("negotiated: {tls:?}");
                assert!(tls.is_some(), "expected an encrypted connection");
            }
            Err(ConnectError::TlsFailed(e)) | Err(ConnectError::Other(e)) => panic!("{e}"),
        }
    }
}
