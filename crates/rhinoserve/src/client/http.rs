//! Talking to a Rhino Serve dashboard: one address, one token, HTTPS unless it is this computer.
//!
//! Redirects are never followed, so the token goes nowhere but to the address it was saved for.

use super::Fail;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Bytes, Frame};
use hyper::client::conn::http1::SendRequest;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};

pub type Body = UnsyncBoxBody<Bytes, std::io::Error>;

/// The largest answer that is read.
const MAX_ANSWER: usize = 16 << 20;

#[derive(Debug, PartialEq)]
pub struct Address {
    pub tls: bool,
    /// Without the brackets of an IPv6 address.
    pub host: String,
    pub port: u16,
    /// As it is saved and shown: `https://host[:port]`.
    pub url: String,
}

impl Address {
    pub fn parse(text: &str) -> Result<Self, Fail> {
        let bad = || Fail::usage("the server's address must look like https://deploy.example.com, with no path, user name or password");
        let text = text.trim();
        let text = if text.contains("://") { text.to_string() } else { format!("https://{text}") };
        let uri: hyper::Uri = text.parse().map_err(|_| bad())?;
        let tls = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => return Err(bad()),
        };
        let authority = uri.authority().ok_or_else(bad)?;
        if authority.as_str().contains('@') || uri.path() != "/" || uri.query().is_some() || authority.host().is_empty() {
            return Err(bad());
        }
        let host = authority.host().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
        let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
        let url = format!("{}://{}", if tls { "https" } else { "http" }, authority.as_str().to_ascii_lowercase());
        Ok(Self { tls, host, port, url })
    }

    /// The `Host` header.
    fn authority(&self) -> &str {
        self.url.split_once("://").map_or("", |(_, a)| a)
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub struct Server {
    pub address: Address,
    token: HeaderValue,
    allow_http: bool,
    /// Kept for the next question of a command that keeps asking.
    open: Option<SendRequest<Body>>,
}

pub fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed_unsync()
}

/// A file as a request's body, read as it is sent.
pub fn from_file(file: tokio::fs::File) -> Body {
    let pieces = futures_util::stream::try_unfold(file, async |mut file| {
        let mut piece = vec![0; 64 << 10];
        let read = file.read(&mut piece).await?;
        piece.truncate(read);
        Ok::<_, std::io::Error>((read > 0).then(|| (Frame::data(Bytes::from(piece)), file)))
    });
    StreamBody::new(pieces.boxed()).boxed_unsync()
}

impl Server {
    pub fn new(address: Address, token: &str, allow_http: bool) -> Result<Self, Fail> {
        // The token is not in the message: it may be a password that was given by mistake.
        if !token.starts_with("rhs_") || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(Fail::auth("that is not an API token. Make one on the dashboard's Account page; it starts with rhs_"));
        }
        let mut token = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| Fail::auth("that is not an API token"))?;
        token.set_sensitive(true);
        Ok(Self { address, token, allow_http, open: None })
    }

    async fn connect(&self) -> Result<SendRequest<Body>, Fail> {
        let Address { tls, host, port, url } = &self.address;
        let unreachable = |why: String| Fail::unreachable(format!("cannot reach {url}: {why}. Check the address, and that Rhino Serve is running there"));
        let mut addresses: Vec<_> = tokio::net::lookup_host((host.as_str(), *port)).await.map_err(|e| unreachable(e.to_string()))?.collect();
        if !tls && !self.allow_http {
            // Decided by where the connection would go, not by what the name looks like.
            addresses.retain(|a| a.ip().to_canonical().is_loopback());
            if addresses.is_empty() {
                return Err(Fail::usage(format!("{url} is plain HTTP to another machine, so anyone on the way could read the token. Use https://, or say so with `rhinoserve login --allow-http {url}`")));
            }
        }
        let tcp = tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(&addresses[..]))
            .await
            .map_err(|_| unreachable("no answer within 15 seconds".into()))?
            .map_err(|e| unreachable(e.to_string()))?;
        let stream: Box<dyn Stream> = if *tls {
            let name = ServerName::try_from(host.clone()).map_err(|_| unreachable("that is not a host name".into()))?;
            let secured = tokio::time::timeout(Duration::from_secs(15), tokio_rustls::TlsConnector::from(tls_config()?).connect(name, tcp))
                .await
                .map_err(|_| unreachable("HTTPS was not set up within 15 seconds".into()))?
                .map_err(|e| unreachable(e.to_string()))?;
            Box::new(secured)
        } else {
            Box::new(tcp)
        };
        let (send, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.map_err(|e| unreachable(e.to_string()))?;
        tokio::spawn(connection);
        Ok(send)
    }

    /// One request and its answer. A failure after something that changes the server was sent says
    /// that the outcome is unknown; only questions are asked a second time.
    pub async fn send(&mut self, method: Method, path: &str, headers: &[(&str, String)], length: u64, body: impl FnOnce() -> Body, limit: Duration) -> Result<(StatusCode, Bytes), Fail> {
        let asking = method == Method::GET;
        let mut reused = self.open.take().filter(|_| asking);
        if let Some(send) = &mut reused
            && send.ready().await.is_err()
        {
            reused = None;
        }
        let mut again = reused.is_some();
        let mut send = match reused {
            Some(send) => send,
            None => self.connect().await?,
        };
        let mut body = Some(body);
        loop {
            let mut request = Request::builder()
                .method(method.clone())
                .uri(path)
                .header(header::HOST, self.address.authority())
                .header(header::AUTHORIZATION, self.token.clone())
                .header(header::USER_AGENT, concat!("rhinoserve/", env!("CARGO_PKG_VERSION")));
            if !asking {
                request = request.header(header::CONTENT_LENGTH, length);
            }
            for (name, value) in headers {
                request = request.header(*name, HeaderValue::from_bytes(value.as_bytes()).map_err(|_| Fail::usage(format!("{name} cannot be sent: it has a control character in it")))?);
            }
            // Only a question is sent twice, and a question has no body.
            let request = request.body(body.take().map_or_else(|| full(""), |body| body())).map_err(|e| Fail::usage(format!("that request cannot be made: {e}")))?;
            let answer = tokio::time::timeout(limit, async {
                let response = send.send_request(request).await.map_err(|e| e.to_string())?;
                let status = response.status();
                let body = Limited::new(response.into_body(), MAX_ANSWER).collect().await.map_err(|e| e.to_string())?.to_bytes();
                Ok::<_, String>((status, body))
            })
            .await
            .unwrap_or_else(|_| Err(format!("no answer within {} seconds", limit.as_secs())));
            match answer {
                // A proxy that gave up on the answer says nothing about whether the server did it.
                Ok((status, _)) if !asking && matches!(status.as_u16(), 502 | 504) => {
                    return Err(Fail::unknown(format!("{} answered {status}. It may or may not have happened: check with `rhinoserve status` before you repeat it", self.address.url)));
                }
                Ok(answer) => {
                    self.open = Some(send);
                    return Ok(answer);
                }
                // The server had closed the connection that was kept. Ask on a new one.
                Err(_) if again => {
                    again = false;
                    send = self.connect().await?;
                }
                Err(why) if asking => return Err(Fail::unreachable(format!("lost the connection to {}: {why}. Try again", self.address.url))),
                Err(why) => return Err(Fail::unknown(format!("lost the connection to {} after sending: {why}. It may or may not have happened: check with `rhinoserve status` before you repeat it", self.address.url))),
            }
        }
    }

    /// Send, and read the answer as the API's JSON. Anything but success becomes a [`Fail`].
    pub async fn call(&mut self, method: Method, path: &str, json: Option<Value>, limit: Duration) -> Result<Value, Fail> {
        let body = json.map(|v| v.to_string()).unwrap_or_default();
        let headers: &[(&str, String)] = if body.is_empty() { &[] } else { &[("content-type", "application/json".to_string())] };
        let length = body.len() as u64;
        let (status, answer) = self.send(method, path, headers, length, || full(body), limit).await?;
        read(&self.address.url, status, &answer)
    }

    pub async fn get(&mut self, path: &str) -> Result<Value, Fail> {
        self.call(Method::GET, path, None, Duration::from_secs(30)).await
    }
}

/// What an answer says.
pub fn read(url: &str, status: StatusCode, body: &[u8]) -> Result<Value, Fail> {
    let json: Option<Value> = serde_json::from_slice(body).ok();
    if status.is_success() {
        return json.ok_or_else(|| Fail::unreachable(format!("{url} did not answer like a Rhino Serve dashboard. Check the address")));
    }
    if status.is_redirection() {
        return Err(Fail::unreachable(format!("{url} answered with a redirect, which is not followed so that the token stays put. Log in with the address your browser ends up at")));
    }
    let told = json.as_ref().and_then(|j| j["error"].as_str());
    let code = json.as_ref().and_then(|j| j["code"].as_str());
    let message = told.map_or_else(|| format!("{url} answered {status}. Check that the address is a Rhino Serve dashboard, and that it is running"), str::to_string);
    Err(match status.as_u16() {
        401 => Fail::auth(format!("{message}. Make a new token on the Account page, then run `rhinoserve login {url}`")),
        403 => Fail { exit: super::AUTH, code: code.unwrap_or("forbidden").to_string(), message },
        // A proxy in front, or a server that is starting or busy: worth another try.
        429 | 502..=504 => Fail { exit: super::UNREACHABLE, code: code.unwrap_or("unavailable").to_string(), message },
        _ if told.is_none() => Fail::unreachable(message),
        _ if code == Some("stopped") => Fail { exit: super::DEPLOY_FAILED, code: "stopped".into(), message },
        _ => Fail { exit: super::FAILED, code: code.unwrap_or("error").to_string(), message },
    })
}

/// The web's usual certificate authorities, and those in `RHINOSERVE_CA_FILE` (for a private one, such
/// as Caddy's own). The computer's certificate store is not read: on a Mac that is the keychain.
fn tls_config() -> Result<Arc<rustls::ClientConfig>, Fail> {
    let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    if let Some(file) = std::env::var_os("RHINOSERVE_CA_FILE") {
        let bad = || Fail::usage("RHINOSERVE_CA_FILE must name a file of certificates in PEM form");
        for cert in CertificateDer::pem_file_iter(&file).map_err(|_| bad())? {
            roots.add(cert.map_err(|_| bad())?).map_err(|_| bad())?;
        }
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| Fail::usage(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}
