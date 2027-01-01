//! Health gating: an app is "up" when it answers HTTP on its port.
//!
//! Default (no `health` path): `GET /` and any status except 502-504 counts. With a custom
//! path the app must answer 2xx or 3xx, so a broken `/healthz` fails the deploy.

use crate::Runner;
use anyhow::{Result, bail};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// One probe. Returns the HTTP status if the app answered at all.
pub async fn probe(port: u16, path: &str) -> Option<u16> {
    let attempt = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = [0u8; 64];
        let mut got = 0;
        while got < buf.len() {
            let n = stream.read(&mut buf[got..]).await.ok()?;
            if n == 0 {
                break;
            }
            got += n;
            if buf[..got].contains(&b'\n') {
                break;
            }
        }
        let line = std::str::from_utf8(&buf[..got]).ok()?;
        let mut parts = line.split_whitespace();
        let version = parts.next()?;
        if !version.starts_with("HTTP/") {
            return None;
        }
        parts.next()?.parse::<u16>().ok()
    };
    tokio::time::timeout(Duration::from_secs(2), attempt).await.ok().flatten()
}

pub fn is_healthy(status: u16, custom_path: bool) -> bool {
    if custom_path {
        (200..400).contains(&status)
    } else {
        !(502..=504).contains(&status)
    }
}

/// Poll until `passes` consecutive probes succeed. Gives up early if the instance exits.
pub async fn wait_healthy(
    runner: &dyn Runner,
    instance: i64,
    port: u16,
    path: Option<&str>,
    timeout: Duration,
    passes: u32,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut streak = 0;
    let mut last = String::from("no response");
    loop {
        if !runner.is_running(instance).await {
            bail!("the process exited before becoming healthy (see the app log)");
        }
        match probe(port, path.unwrap_or("/")).await {
            Some(status) if is_healthy(status, path.is_some()) => {
                streak += 1;
                if streak >= passes {
                    return Ok(());
                }
            }
            Some(status) => {
                streak = 0;
                last = format!("HTTP {status}");
            }
            None => {
                streak = 0;
                last = "no response".into();
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "not healthy after {}s on port {port} (last: {last})",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_rules() {
        assert!(is_healthy(200, false));
        assert!(is_healthy(404, false), "any answer but 502-504 passes by default");
        assert!(!is_healthy(502, false));
        assert!(!is_healthy(503, false));
        assert!(is_healthy(204, true));
        assert!(!is_healthy(404, true));
        assert!(!is_healthy(500, true));
    }

    #[tokio::test]
    async fn probe_reads_status_line() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut b = [0u8; 256];
                let _ = s.read(&mut b).await;
                let _ = s.write_all(b"HTTP/1.1 418 I'm a teapot\r\n\r\n").await;
            }
        });
        assert_eq!(probe(port, "/").await, Some(418));
        assert_eq!(probe(1, "/").await, None);
    }
}
