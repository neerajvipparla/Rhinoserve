//! A small HTTP/1.1 load generator, used by `scripts/loadtest.sh`.
//!
//! * Closed loop by default (`--rate 0`): each connection sends as fast as the server answers.
//! * Open loop with `--rate R`: requests are *scheduled* at R per second across all connections
//!   and latency is measured from the scheduled time, so a slow server cannot hide its own
//!   queueing by making the generator back off ("coordinated omission").
//! * `--bind IP` sets the source address, to exercise per-client behaviour from 127.0.0.2 etc.
//! * Output is one JSON object on stdout, for the test script to assert on.
//!
//! `rhinoserve-bench serve --port N [--body TEXT] [--delay-ms N]` is also a trivial, very fast HTTP
//! server, so a benchmark can measure the proxy rather than a slow upstream. It answers every
//! request with `TEXT` (default `ok`) and `Connection: keep-alive`; `/delay?ms=N` sleeps first.
//!
//! The load generator speaks keep-alive HTTP/1.1 over plain TCP and understands `Content-Length` and chunked
//! bodies, which is all rhinoserve and the test apps produce.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

struct Args {
    addr: SocketAddr,
    host: String,
    path: String,
    method: String,
    headers: Vec<String>,
    conns: usize,
    secs: f64,
    rate: f64,
    total: u64,
    bind: Option<IpAddr>,
    reconnect: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        addr: "127.0.0.1:8080".parse().unwrap(),
        host: "localhost".into(),
        path: "/".into(),
        method: "GET".into(),
        headers: vec![],
        conns: 16,
        secs: 10.0,
        rate: 0.0,
        total: 0,
        bind: None,
        reconnect: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut val = || it.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--addr" => a.addr = val()?.parse().map_err(|e| format!("--addr: {e}"))?,
            "--host" => a.host = val()?,
            "--path" => a.path = val()?,
            "--method" => a.method = val()?,
            "--header" => a.headers.push(val()?),
            "-c" | "--conns" => a.conns = val()?.parse().map_err(|e| format!("-c: {e}"))?,
            "-d" | "--duration" => a.secs = val()?.parse().map_err(|e| format!("-d: {e}"))?,
            "-r" | "--rate" => a.rate = val()?.parse().map_err(|e| format!("-r: {e}"))?,
            "-n" | "--requests" => a.total = val()?.parse().map_err(|e| format!("-n: {e}"))?,
            "--bind" => a.bind = Some(val()?.parse().map_err(|e| format!("--bind: {e}"))?),
            "--reconnect" => a.reconnect = true,
            "-h" | "--help" => {
                return Err("usage: rhinoserve-bench --addr IP:PORT [--host H] [--path P] [-c N] [-d SECS] \
                            [-r RATE] [-n TOTAL] [--bind SRC_IP] [--header 'K: V'] [--reconnect]".into())
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if a.conns == 0 {
        return Err("-c must be at least 1".into());
    }
    Ok(a)
}

#[derive(Default)]
struct Stats {
    statuses: BTreeMap<u16, u64>,
    latencies_us: Vec<u32>,
    errors: u64,
    retry_after: u64,
    connects: u64,
    sent: u64,
    bytes: u64,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Case-insensitive header lookup in a raw header block.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

struct Response {
    status: u16,
    retry_after: bool,
    bytes: u64,
    keep_alive: bool,
}

async fn read_response(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<Response, String> {
    buf.clear();
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = find(buf, b"\r\n\r\n") {
            break i;
        }
        let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("closed before the response headers".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err("response headers too large".into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("bad status line")?;
    let mut body: Vec<u8> = buf[head_end + 4..].to_vec();
    let mut keep_alive = !header(&head, "connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
    let chunked = header(&head, "transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let mut total_body = 0u64;
    if chunked {
        // Decode chunk by chunk until the terminating 0-size chunk.
        loop {
            let line_end = loop {
                if let Some(i) = find(&body, b"\r\n") {
                    break i;
                }
                let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("closed inside a chunked body".into());
                }
                body.extend_from_slice(&tmp[..n]);
            };
            let size = usize::from_str_radix(String::from_utf8_lossy(&body[..line_end]).trim(), 16)
                .map_err(|_| "bad chunk size")?;
            body.drain(..line_end + 2);
            while body.len() < size + 2 {
                let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("closed inside a chunk".into());
                }
                body.extend_from_slice(&tmp[..n]);
            }
            body.drain(..size + 2);
            total_body += size as u64;
            if size == 0 {
                break;
            }
        }
    } else if let Some(len) = header(&head, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        while body.len() < len {
            let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("closed inside the body".into());
            }
            body.extend_from_slice(&tmp[..n]);
        }
        total_body = len as u64;
    } else if status != 204 && status != 304 {
        // No length: the body runs to EOF and the connection cannot be reused.
        keep_alive = false;
        loop {
            let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            total_body += n as u64;
        }
        total_body += body.len() as u64;
    }
    Ok(Response { status, retry_after: header(&head, "retry-after").is_some(), bytes: total_body, keep_alive })
}

async fn connect(a: &Args) -> Result<TcpStream, String> {
    let socket = if a.addr.is_ipv4() { TcpSocket::new_v4() } else { TcpSocket::new_v6() }.map_err(|e| e.to_string())?;
    if let Some(ip) = a.bind {
        socket.bind(SocketAddr::new(ip, 0)).map_err(|e| format!("bind {ip}: {e}"))?;
    }
    let stream = tokio::time::timeout(Duration::from_secs(5), socket.connect(a.addr))
        .await
        .map_err(|_| "connect timed out".to_string())?
        .map_err(|e| e.to_string())?;
    stream.set_nodelay(true).ok();
    Ok(stream)
}

async fn worker(id: usize, a: Arc<Args>, start: Instant, stop: Arc<AtomicBool>, claimed: Arc<AtomicU64>) -> Stats {
    let mut st = Stats::default();
    let mut request = format!("{} {} HTTP/1.1\r\nHost: {}\r\nConnection: keep-alive\r\n", a.method, a.path, a.host);
    for h in &a.headers {
        request.push_str(h);
        request.push_str("\r\n");
    }
    if a.method != "GET" && a.method != "HEAD" {
        request.push_str("Content-Length: 0\r\n");
    }
    request.push_str("\r\n");
    let request = request.into_bytes();

    // Open loop: connection `id` owns every `conns`-th slot of the global schedule.
    let slot = if a.rate > 0.0 { Duration::from_secs_f64(1.0 / a.rate) } else { Duration::ZERO };
    let mut k = id as u32;
    let deadline = start + Duration::from_secs_f64(a.secs);
    let mut stream: Option<TcpStream> = None;
    let mut buf = Vec::with_capacity(16 * 1024);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let scheduled = if a.rate > 0.0 {
            let at = start + slot * k;
            k += a.conns as u32;
            tokio::time::sleep_until(at.into()).await;
            at
        } else {
            Instant::now()
        };
        if a.total > 0 {
            if claimed.fetch_add(1, Ordering::Relaxed) >= a.total {
                break;
            }
        } else if scheduled >= deadline {
            break;
        }
        if stream.is_none() {
            match connect(&a).await {
                Ok(s) => {
                    st.connects += 1;
                    stream = Some(s);
                }
                Err(_) => {
                    st.errors += 1;
                    st.sent += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            }
        }
        let s = stream.as_mut().unwrap();
        st.sent += 1;
        let result = match s.write_all(&request).await {
            Ok(()) => tokio::time::timeout(Duration::from_secs(30), read_response(s, &mut buf))
                .await
                .unwrap_or_else(|_| Err("response timed out".into())),
            Err(e) => Err(e.to_string()),
        };
        match result {
            Ok(r) => {
                st.latencies_us.push(scheduled.elapsed().as_micros().min(u32::MAX as u128) as u32);
                *st.statuses.entry(r.status).or_default() += 1;
                st.bytes += r.bytes;
                if r.retry_after {
                    st.retry_after += 1;
                }
                if !r.keep_alive || a.reconnect {
                    stream = None;
                }
            }
            Err(_) => {
                st.errors += 1;
                stream = None;
            }
        }
    }
    st
}

fn percentile(sorted: &[u32], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i] as f64 / 1000.0
}

/// The trivial upstream: one task per connection, fixed response, keep-alive.
async fn serve(port: u16, body: String) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    let body = Arc::new(body);
    loop {
        let Ok((mut sock, _)) = listener.accept().await else { continue };
        sock.set_nodelay(true).ok();
        let body = body.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            let mut filled = 0;
            loop {
                let n = match sock.read(&mut buf[filled..]).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                filled += n;
                // Answer every complete request in the buffer (pipelining is not used, but be safe).
                while let Some(end) = find(&buf[..filled], b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                    let path = head.split_whitespace().nth(1).unwrap_or("/");
                    if let Some(ms) = path.strip_prefix("/delay?ms=").and_then(|m| m.parse::<u64>().ok()) {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    if sock.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                    buf.copy_within(end + 4..filled, 0);
                    filled -= end + 4;
                }
                if filled == buf.len() {
                    return; // an oversized request: give up on this connection
                }
            }
        });
    }
}

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("serve") {
        let (mut port, mut body) = (8080u16, "ok".to_string());
        let mut it = std::env::args().skip(2);
        while let Some(flag) = it.next() {
            match flag.as_str() {
                "--port" => port = it.next().and_then(|v| v.parse().ok()).expect("--port N"),
                "--body" => body = it.next().expect("--body TEXT"),
                other => {
                    eprintln!("unknown flag {other}");
                    std::process::exit(2);
                }
            }
        }
        serve(port, body).await;
        return;
    }
    let args = match parse_args() {
        Ok(a) => Arc::new(a),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let start = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let claimed = Arc::new(AtomicU64::new(0));
    let handles: Vec<_> = (0..args.conns)
        .map(|id| tokio::spawn(worker(id, args.clone(), start, stop.clone(), claimed.clone())))
        .collect();
    let mut total = Stats::default();
    for h in handles {
        let s = h.await.expect("worker panicked");
        for (k, v) in s.statuses {
            *total.statuses.entry(k).or_default() += v;
        }
        total.latencies_us.extend(s.latencies_us);
        total.errors += s.errors;
        total.retry_after += s.retry_after;
        total.connects += s.connects;
        total.sent += s.sent;
        total.bytes += s.bytes;
    }
    let elapsed = start.elapsed().as_secs_f64();
    total.latencies_us.sort_unstable();
    let done: u64 = total.statuses.values().sum();
    let class = |lo: u16, hi: u16| -> u64 { total.statuses.range(lo..=hi).map(|(_, v)| v).sum() };
    let statuses = total
        .statuses
        .iter()
        .map(|(k, v)| format!("\"{k}\":{v}"))
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "{{\"sent\":{},\"completed\":{},\"errors\":{},\"status\":{{{}}},\"s2xx\":{},\"s3xx\":{},\"s4xx\":{},\"s5xx\":{},\
         \"retry_after\":{},\"connects\":{},\"bytes\":{},\"elapsed_s\":{:.3},\"rps\":{:.1},\
         \"p50_ms\":{:.3},\"p90_ms\":{:.3},\"p99_ms\":{:.3},\"max_ms\":{:.3}}}",
        total.sent, done, total.errors, statuses, class(200, 299), class(300, 399), class(400, 499), class(500, 599),
        total.retry_after, total.connects, total.bytes, elapsed, done as f64 / elapsed,
        percentile(&total.latencies_us, 0.50), percentile(&total.latencies_us, 0.90),
        percentile(&total.latencies_us, 0.99), percentile(&total.latencies_us, 1.0),
    );
}
