//! Checking a domain before (or after) turning on HTTPS: does its DNS point here, does a real
//! request for it reach this server, and, when it does not, *why not* in plain words.
//!
//! The probe asks the outside world to fetch `https://<domain>/.well-known/rhinoserve-check/<token>`
//! (see `rhinoserve_proxy::CHECK_PATH`): a one-time token only this rhinoserve's proxy answers. If the
//! token comes back, the whole chain (DNS, Cloudflare if any, firewall, Caddy, rhinoserve) works for
//! that name. If something else answers, its status and headers usually say who.

use anyhow::{Context, Result, anyhow, bail};
use std::net::IpAddr;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

// ---- CIDR ranges ----

/// An address range such as `173.245.48.0/20`. Parsing is strict because ranges end up in a
/// generated Caddyfile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text != text.trim() || text.is_empty() {
            return Err("must not have spaces around it".into());
        }
        let (addr, prefix) = text.split_once('/').ok_or("expected ADDRESS/PREFIX")?;
        let addr: IpAddr = addr.parse().map_err(|_| "not an IP address".to_string())?;
        let prefix: u8 = prefix.parse().map_err(|_| "the prefix must be a number".to_string())?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        if prefix > max {
            return Err(format!("the prefix must be at most {max}"));
        }
        Ok(Self { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = if self.prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(self.prefix)) };
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = if self.prefix == 0 { 0 } else { u128::MAX << (128 - u32::from(self.prefix)) };
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

/// Parse a list with one range per line (Cloudflare's published format).
pub fn parse_ranges(text: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        Cidr::parse(line).map_err(|e| anyhow!("`{line}`: {e}"))?;
        out.push(line.to_string());
    }
    Ok(out)
}

pub fn cidrs(ranges: &[String]) -> Vec<Cidr> {
    ranges.iter().filter_map(|r| Cidr::parse(r).ok()).collect()
}

async fn curl(args: &[&str]) -> Result<(i32, String)> {
    let child = Command::new("curl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting curl (is it installed?)")?;
    let out = tokio::time::timeout(Duration::from_secs(40), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("timed out"))??;
    Ok((out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// Cloudflare's published address ranges, from cloudflare.com.
pub async fn fetch_cloudflare_ranges() -> Result<Vec<String>> {
    let mut all = Vec::new();
    for url in ["https://www.cloudflare.com/ips-v4", "https://www.cloudflare.com/ips-v6"] {
        let (code, body) = curl(&["--silent", "--fail", "--max-time", "15", "--proto", "=https", url]).await?;
        if code != 0 {
            bail!("could not download Cloudflare's address list from {url} (curl exit {code})");
        }
        all.extend(parse_ranges(&body)?);
    }
    if all.len() < 10 {
        bail!("Cloudflare's address list looks incomplete ({} ranges)", all.len());
    }
    Ok(all)
}

/// This machine's public address as the internet sees it, if it can be found out.
pub async fn public_ip() -> Option<IpAddr> {
    let (code, body) = curl(&["--silent", "--fail", "--max-time", "8", "--proto", "=https", "https://1.1.1.1/cdn-cgi/trace"]).await.ok()?;
    if code != 0 {
        return None;
    }
    body.lines().find_map(|l| l.strip_prefix("ip=")).and_then(|ip| ip.trim().parse().ok())
}

/// Address ranges that are not out on the internet: private networks, this machine, cloud services
/// such as `169.254.169.254`, multicast, and ranges kept for examples and tests.
const NOT_PUBLIC: &[&str] = &[
    "0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12", "192.0.0.0/24",
    "192.0.2.0/24", "192.88.99.0/24", "192.168.0.0/16", "198.18.0.0/15", "198.51.100.0/24", "203.0.113.0/24", "224.0.0.0/3",
    // Azure's own services, on an address that looks public.
    "168.63.129.16/32",
    // In IPv6 everything outside 2000::/3 is refused as well. These are inside it: documentation, and
    // two ways of wrapping an IPv4 address.
    "2001::/32", "2001:db8::/32", "2002::/16", "3fff::/20",
];

/// Whether an address is another machine out on the internet.
pub fn is_public(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    let in_range = |range: &str| Cidr::parse(range).is_ok_and(|c| c.contains(ip));
    (ip.is_ipv4() || in_range("2000::/3"))
        && !NOT_PUBLIC.iter().any(|range| in_range(range))
        // Only an address of this machine's own can be bound.
        && std::net::UdpSocket::bind((ip, 0)).is_err()
}

/// The address this machine reaches the internet from, if it is a public one. Sends nothing. Behind
/// a cloud provider's address translation it is not, and then nobody here knows the public one.
pub fn own_public_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!NOT_PUBLIC.iter().any(|range| Cidr::parse(range).is_ok_and(|c| c.contains(ip)))).then_some(ip)
}

// ---- DNS ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dns {
    NotFound,
    ThisServer,
    Cloudflare,
    Elsewhere(Vec<IpAddr>),
}

pub fn classify(ips: &[IpAddr], cloudflare: &[Cidr], mine: Option<IpAddr>) -> Dns {
    if ips.is_empty() {
        return Dns::NotFound;
    }
    if ips.iter().all(|ip| cloudflare.iter().any(|c| c.contains(*ip))) {
        return Dns::Cloudflare;
    }
    if let Some(me) = mine
        && ips.iter().all(|ip| ip.to_canonical() == me.to_canonical()) {
            return Dns::ThisServer;
        }
    Dns::Elsewhere(ips.to_vec())
}

pub async fn resolve(domain: &str) -> Vec<IpAddr> {
    match tokio::time::timeout(Duration::from_secs(8), tokio::net::lookup_host((domain, 443))).await {
        Ok(Ok(addrs)) => {
            let mut ips: Vec<IpAddr> = addrs.map(|a| a.ip()).collect();
            ips.sort();
            ips.dedup();
            ips
        }
        _ => Vec::new(),
    }
}

// ---- the probe ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The token came back: this request reached this rhinoserve.
    Reached,
    /// Something answered, but not us.
    Other { status: u16 },
    /// Nothing accepted the connection (closed port, firewall).
    NoConnection,
    /// The TLS handshake failed or the certificate was refused.
    Tls,
    Timeout,
    NoDns,
    Failed(i32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub outcome: Outcome,
    /// The `Server` header of whatever answered.
    pub server: Option<String>,
    /// Cloudflare's "this hostname is handled by a Workers preview" marker.
    pub preview_error: bool,
}

/// Turn curl's exit code and `-i` output into a [`Probe`].
pub fn parse_probe(exit: i32, output: &str, token: &str) -> Probe {
    let none = |outcome| Probe { outcome, server: None, preview_error: false };
    if exit != 0 {
        return none(match exit {
            6 => Outcome::NoDns,
            7 => Outcome::NoConnection,
            28 => Outcome::Timeout,
            35 | 51 | 58 | 60 | 66 | 77 | 83 => Outcome::Tls,
            other => Outcome::Failed(other),
        });
    }
    let (head, body) = output.split_once("\r\n\r\n").or_else(|| output.split_once("\n\n")).unwrap_or((output, ""));
    let mut lines = head.lines();
    let status: u16 = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
    let header = |name: &str| {
        head.lines()
            .skip(1)
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()))
    };
    let reached = status == 200 && body.trim() == token && header("x-rhinoserve-check").is_some();
    Probe {
        outcome: if reached { Outcome::Reached } else { Outcome::Other { status } },
        server: header("server"),
        preview_error: header("x-preview-user-error").is_some(),
    }
}

/// Ask for the check token at `scheme://domain/...` the way a visitor's browser would (certificate
/// verified, no redirects followed).
pub async fn probe(domain: &str, scheme: &str, token: &str) -> Probe {
    let url = format!("{scheme}://{domain}{}{token}", rhinoserve_proxy::CHECK_PATH);
    match curl(&["--silent", "--include", "--max-time", "15", "--max-redirs", "0", "--proto", "=http,https", &url]).await {
        Ok((exit, out)) => parse_probe(exit, &out, token),
        Err(_) => Probe { outcome: Outcome::Failed(-1), server: None, preview_error: false },
    }
}

/// Ask the server on this machine for `https://domain/...`, whatever DNS says. This is the request
/// that makes Caddy get the certificate, so it is given longer. `verify` checks the certificate the
/// way a browser would (one from Caddy's private CA would fail that).
pub async fn probe_here(domain: &str, port: u16, token: &str, verify: bool) -> Probe {
    let url = format!("https://{domain}:{port}{}{token}", rhinoserve_proxy::CHECK_PATH);
    let here = format!("{domain}:{port}:127.0.0.1");
    let mut args = vec!["--silent", "--include", "--max-time", "35", "--noproxy", "*", "--proto", "=https", "--resolve", &here, &url];
    if !verify {
        args.push("--insecure");
    }
    match curl(&args).await {
        Ok((exit, out)) => parse_probe(exit, &out, token),
        Err(_) => Probe { outcome: Outcome::Timeout, server: None, preview_error: false },
    }
}

// ---- what it means ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Ok,
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    pub text: String,
}

fn f(level: Level, text: impl Into<String>) -> Finding {
    Finding { level, text: text.into() }
}

/// Explain, in order of importance, what the DNS lookup and the two probes say about `domain`.
pub fn diagnose(domain: &str, dns: &Dns, https: &Probe, http: &Probe, https_on: bool, mine: Option<IpAddr>) -> Vec<Finding> {
    let here = mine.map_or("this server's public address".to_string(), |ip| ip.to_string());
    let mut out = Vec::new();
    match dns {
        Dns::NotFound => out.push(f(
            Level::Error,
            format!("{domain} does not resolve. Add a DNS record (type A) for it pointing at {here}."),
        )),
        Dns::Elsewhere(ips) => out.push(f(
            Level::Error,
            format!(
                "{domain} points at {}, which is not this server{}. Change its A record to {here}.",
                ips.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "),
                mine.map_or(String::new(), |ip| format!(" ({ip})")),
            ),
        )),
        Dns::Cloudflare => out.push(f(Level::Ok, format!("{domain} goes through Cloudflare."))),
        Dns::ThisServer => out.push(f(Level::Ok, format!("{domain} points at this server."))),
    }
    if matches!(dns, Dns::NotFound) {
        return out;
    }
    if !https_on && !matches!(https.outcome, Outcome::Reached) {
        out.push(f(Level::Info, "HTTPS is not turned on in Rhino Serve yet, so no certificate is expected."));
    }
    match &https.outcome {
        Outcome::Reached => out.push(f(
            Level::Ok,
            "A real HTTPS request for this domain reached Rhino Serve and the certificate was accepted.",
        )),
        Outcome::Other { status } if https.preview_error => out.push(f(
            Level::Error,
            format!(
                "Cloudflare answered ({status}) with its own \"Page not found\" page and never reached this server. \
                 A Workers custom domain with Preview enabled can capture every subdomain of the zone: turn Preview off \
                 for it (Workers & Pages, your Worker, Domains), and check Workers routes and Pages custom domains for {domain}."
            ),
        )),
        Outcome::Other { status } if https.server.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("cloudflare")) => {
            let why = match status {
                521 => "Cloudflare could not connect to this server: check that ports 80 and 443 are open to the internet and that Rhino Serve's HTTPS is on.",
                522..=524 => "Cloudflare could not get an answer from this server in time: check the firewall and that Rhino Serve is running.",
                525 | 526 => "Cloudflare could not complete a secure connection to this server: the certificate may not be ready yet (the first visit requests it, try again in a minute). If it persists, set Cloudflare's SSL/TLS mode to Full.",
                520 => "This server closed the connection unexpectedly.",
                _ => "Cloudflare answered, but the request did not reach Rhino Serve.",
            };
            out.push(f(Level::Error, format!("Cloudflare returned {status}. {why}")));
        }
        Outcome::Other { status } => out.push(f(
            Level::Error,
            format!(
                "Something answered ({status}{}) but it is not this Rhino Serve. Another web server may be using port 443, or the DNS record points at a different machine.",
                https.server.as_ref().map_or(String::new(), |s| format!(", {s}")),
            ),
        )),
        Outcome::Tls if https_on => {
            let mut text = "The secure connection failed. The first visit requests the certificate; wait a minute and check again.".to_string();
            if matches!(dns, Dns::Cloudflare) {
                text.push_str(" Behind Cloudflare, make sure its SSL/TLS mode is Full or Full (strict), not Flexible, and that port 80 is open (the certificate is validated over it).");
            } else {
                text.push_str(" Let's Encrypt validates over port 80, so ports 80 and 443 must both be open to the internet.");
            }
            out.push(f(Level::Warn, text));
        }
        Outcome::Tls => {}
        Outcome::NoConnection | Outcome::Timeout => out.push(f(
            Level::Error,
            "Could not connect to port 443. Open ports 80 and 443 in the firewall or cloud security group, and check that nothing else is using them.",
        )),
        Outcome::NoDns => out.push(f(Level::Error, "The lookup failed from this server.")),
        Outcome::Failed(code) => out.push(f(Level::Warn, format!("The HTTPS check failed (curl exit {code}).")),),
    }
    if https_on && matches!(https.outcome, Outcome::Tls | Outcome::NoConnection | Outcome::Timeout) {
        match &http.outcome {
            Outcome::NoConnection | Outcome::Timeout => out.push(f(
                Level::Error,
                "Port 80 is not reachable either. Let's Encrypt needs it to validate the domain.",
            )),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_other_machines_on_the_internet_are_public() {
        for ip in ["1.1.1.1", "172.15.0.1", "172.32.0.1", "100.63.0.1", "2606:4700::1111", "2a05:d018::1"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "127.0.0.1", "127.9.9.9", "0.0.0.0", "10.1.2.3", "172.16.0.1", "172.31.255.255", "192.168.1.1", "169.254.169.254", "100.100.100.200",
            "192.0.0.192", "168.63.129.16", "198.18.0.1", "203.0.113.9", "224.0.0.1", "240.0.0.1", "255.255.255.255",
            "::", "::1", "::ffff:127.0.0.1", "::ffff:10.0.0.1", "fd00:ec2::254", "fe80::1", "ff02::1", "64:ff9b::a9fe:a9fe", "2002:7f00:1::", "2001:db8::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        assert!(NOT_PUBLIC.iter().all(|range| Cidr::parse(range).is_ok()));
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn probe_of(outcome: Outcome) -> Probe {
        Probe { outcome, server: None, preview_error: false }
    }

    #[test]
    fn cidr_parsing_is_strict_and_matching_is_exact() {
        let net = Cidr::parse("173.245.48.0/20").unwrap();
        assert!(net.contains(ip("173.245.48.1")) && net.contains(ip("173.245.63.255")));
        assert!(!net.contains(ip("173.245.64.0")) && !net.contains(ip("8.8.8.8")));
        let v6 = Cidr::parse("2400:cb00::/32").unwrap();
        assert!(v6.contains(ip("2400:cb00:1::1")) && !v6.contains(ip("2400:cb01::1")));
        assert!(!v6.contains(ip("173.245.48.1")), "families never mix");
        assert!(Cidr::parse("0.0.0.0/0").unwrap().contains(ip("1.2.3.4")));
        assert!(Cidr::parse("1.2.3.4/32").unwrap().contains(ip("1.2.3.4")) && !Cidr::parse("1.2.3.4/32").unwrap().contains(ip("1.2.3.5")));
        assert!(Cidr::parse("1.2.3.4/20").unwrap().contains(ip("::ffff:1.2.3.5")), "IPv4-mapped addresses are unmapped first");
        for bad in ["", "1.2.3.4", "1.2.3.4/33", "::/129", "a/20", "1.2.3.4/x", " 1.2.3.4/20", "1.2.3.4/20 ", "1.2.3.4/20\n}"] {
            assert!(Cidr::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn range_lists_parse_and_reject_garbage() {
        let ok = parse_ranges("173.245.48.0/20\n103.21.244.0/22\n\n  2400:cb00::/32  \n").unwrap();
        assert_eq!(ok, vec!["173.245.48.0/20", "103.21.244.0/22", "2400:cb00::/32"]);
        assert!(parse_ranges("173.245.48.0/20\n<html>error</html>").is_err());
        assert_eq!(cidrs(&ok).len(), 3);
    }

    #[test]
    fn dns_is_classified_as_cloudflare_this_server_elsewhere_or_missing() {
        let cf = cidrs(&["104.16.0.0/13".to_string(), "2606:4700::/32".to_string()]);
        let me = Some(ip("192.0.2.140"));
        assert_eq!(classify(&[], &cf, me), Dns::NotFound);
        assert_eq!(classify(&[ip("104.21.42.229"), ip("2606:4700:3031::ac43:a7aa")], &cf, me), Dns::Cloudflare);
        assert_eq!(classify(&[ip("192.0.2.140")], &cf, me), Dns::ThisServer);
        assert_eq!(classify(&[ip("1.2.3.4")], &cf, me), Dns::Elsewhere(vec![ip("1.2.3.4")]));
        assert_eq!(classify(&[ip("104.21.42.229"), ip("1.2.3.4")], &cf, me), Dns::Elsewhere(vec![ip("104.21.42.229"), ip("1.2.3.4")]), "a mix is not clean");
        assert_eq!(classify(&[ip("192.0.2.140")], &cf, None), Dns::Elsewhere(vec![ip("192.0.2.140")]), "without our own address it cannot be called ours");
    }

    #[test]
    fn curl_output_becomes_a_probe() {
        let token = "t0k3n";
        let ok = "HTTP/2 200 \r\ncontent-type: text/plain\r\nx-rhinoserve-check: ok\r\nserver: cloudflare\r\n\r\nt0k3n\n";
        assert_eq!(parse_probe(0, ok, token), Probe { outcome: Outcome::Reached, server: Some("cloudflare".into()), preview_error: false });
        // The right body without our marker header is not proof (some other server echoing a path).
        assert!(matches!(parse_probe(0, "HTTP/1.1 200 OK\r\n\r\nt0k3n", token).outcome, Outcome::Other { status: 200 }));
        let preview = "HTTP/2 404 \r\nserver: cloudflare\r\nx-preview-user-error: true\r\ncontent-type: text/html\r\n\r\n<html>Page not found</html>";
        let p = parse_probe(0, preview, token);
        assert_eq!((p.outcome, p.server.as_deref(), p.preview_error), (Outcome::Other { status: 404 }, Some("cloudflare"), true));
        assert_eq!(parse_probe(0, "HTTP/1.1 301 Moved\nLocation: https://x/\n\n", token).outcome, Outcome::Other { status: 301 });
        for (exit, want) in [(6, Outcome::NoDns), (7, Outcome::NoConnection), (28, Outcome::Timeout), (35, Outcome::Tls), (60, Outcome::Tls), (56, Outcome::Failed(56))] {
            assert_eq!(parse_probe(exit, "", token).outcome, want, "curl exit {exit}");
        }
    }

    fn texts(findings: &[Finding]) -> String {
        findings.iter().map(|f| format!("{:?}: {}", f.level, f.text)).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn the_cloudflare_preview_capture_we_hit_in_practice_is_named() {
        let https = Probe { outcome: Outcome::Other { status: 404 }, server: Some("cloudflare".into()), preview_error: true };
        let out = diagnose("api.example.com", &Dns::Cloudflare, &https, &probe_of(Outcome::Other { status: 301 }), true, None);
        let all = texts(&out);
        assert!(all.contains("Preview enabled") && all.contains("Workers custom domain") && all.contains("never reached this server"), "{all}");
        assert_eq!(out[0].level, Level::Ok, "the DNS line comes first");
        assert!(out.iter().any(|f| f.level == Level::Error));
    }

    #[test]
    fn dns_problems_are_reported_first_and_stop_the_rest() {
        let nowhere = diagnose("a.example.com", &Dns::NotFound, &probe_of(Outcome::NoDns), &probe_of(Outcome::NoDns), true, Some(ip("1.2.3.4")));
        assert_eq!(nowhere.len(), 1);
        assert!(nowhere[0].text.contains("does not resolve") && nowhere[0].text.contains("1.2.3.4"));
        let wrong = diagnose("a.example.com", &Dns::Elsewhere(vec![ip("9.9.9.9")]), &probe_of(Outcome::Other { status: 200 }), &probe_of(Outcome::Other { status: 200 }), true, Some(ip("1.2.3.4")));
        assert!(wrong[0].text.contains("9.9.9.9") && wrong[0].text.contains("1.2.3.4") && wrong[0].level == Level::Error, "{}", texts(&wrong));
    }

    #[test]
    fn success_and_the_common_failures_have_clear_messages() {
        let reached = diagnose("a.example.com", &Dns::ThisServer, &probe_of(Outcome::Reached), &probe_of(Outcome::Other { status: 301 }), true, None);
        assert!(reached.iter().all(|f| f.level == Level::Ok), "{}", texts(&reached));

        let closed = diagnose("a.example.com", &Dns::ThisServer, &probe_of(Outcome::NoConnection), &probe_of(Outcome::NoConnection), true, None);
        let all = texts(&closed);
        assert!(all.contains("Open ports 80 and 443") && all.contains("Port 80 is not reachable"), "{all}");

        let tls_direct = texts(&diagnose("a.example.com", &Dns::ThisServer, &probe_of(Outcome::Tls), &probe_of(Outcome::Other { status: 301 }), true, None));
        assert!(tls_direct.contains("port 80") && tls_direct.contains("wait a minute"), "{tls_direct}");
        let tls_cf = texts(&diagnose("a.example.com", &Dns::Cloudflare, &probe_of(Outcome::Tls), &probe_of(Outcome::Other { status: 200 }), true, None));
        assert!(tls_cf.contains("Flexible") && tls_cf.contains("Full"), "{tls_cf}");

        let off = texts(&diagnose("a.example.com", &Dns::ThisServer, &probe_of(Outcome::Tls), &probe_of(Outcome::Other { status: 200 }), false, None));
        assert!(off.contains("HTTPS is not turned on"), "{off}");

        let stranger = Probe { outcome: Outcome::Other { status: 200 }, server: Some("nginx/1.24".into()), preview_error: false };
        let other = texts(&diagnose("a.example.com", &Dns::ThisServer, &stranger, &probe_of(Outcome::Other { status: 200 }), true, None));
        assert!(other.contains("not this Rhino Serve") && other.contains("nginx/1.24"), "{other}");

        for (status, needle) in [(521, "ports 80 and 443"), (525, "Full"), (522, "firewall")] {
            let cf = Probe { outcome: Outcome::Other { status }, server: Some("cloudflare".into()), preview_error: false };
            let t = texts(&diagnose("a.example.com", &Dns::Cloudflare, &cf, &probe_of(Outcome::Other { status: 200 }), true, None));
            assert!(t.contains(&format!("Cloudflare returned {status}")) && t.contains(needle), "{t}");
        }
    }
}
