//! Caddy in front of rhinoserve: HTTPS certificates without building ACME into rhinoserve.
//!
//! Caddy owns ports 80 and 443, gets (and renews) a Let's Encrypt certificate the first time a
//! visitor reaches a domain, and passes the decrypted request to rhinoserve's proxy on loopback.
//! Two pieces connect them:
//!
//! * [`caddyfile`]: the one static Caddyfile this needs (`rhinoserve caddy-config` prints it). It uses
//!   Caddy's *on-demand TLS*, so there is nothing to regenerate or reload when a project's domains
//!   change.
//! * [`ask`]: the endpoint Caddy calls before it requests a certificate. It answers yes only for
//!   a name some project (or the dashboard) really serves, so nobody can make Caddy burn Let's
//!   Encrypt rate limits by pointing random domains at your IP. Only reachable from this machine.
//!
//! With `rhinoserve serve --trust-local-proxy`, rhinoserve also believes the `X-Forwarded-For` and
//! `X-Forwarded-Proto` that Caddy adds (and only from this machine), so rate limits and apps see
//! the real visitor and the real scheme.

use crate::routes::ClientIp;
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use std::net::IpAddr;

/// What goes in the generated Caddyfile.
#[derive(Clone, Debug)]
pub struct CaddyOptions {
    /// Where rhinoserve's dashboard listens (`--bind`), used for the permission check.
    pub dashboard: String,
    /// Where rhinoserve's proxy listens (`--proxy-bind`); Caddy forwards every request here.
    pub upstream: String,
    /// Contact address Let's Encrypt may use to warn about expiring certificates.
    pub email: Option<String>,
    /// Certificates from Caddy's own private CA instead of Let's Encrypt (testing, private networks).
    pub internal: bool,
    /// Caddy's listening ports, if not 80 and 443.
    pub http_port: Option<u16>,
    pub https_port: Option<u16>,
    /// Cloudflare is in front: these are its address ranges (CIDR). The visitor's address is then
    /// taken from `CF-Connecting-IP`, believed only from those ranges, and this server does not
    /// redirect HTTP to HTTPS itself (Cloudflare does; a redirect here loops in "Flexible" mode).
    pub cloudflare: Option<Vec<String>>,
    /// Never try to install Caddy's private CA into the system trust store (tests, dev machines).
    pub skip_install_trust: bool,
    /// The unix socket Caddy takes new configurations on. Without one its control port is off and a
    /// change needs a restart. Never its default, `localhost:2019`: every program on the machine,
    /// deployed apps included, could use that to rewrite the routing.
    pub admin_socket: Option<String>,
}

impl Default for CaddyOptions {
    fn default() -> Self {
        Self {
            dashboard: "127.0.0.1:8080".into(),
            upstream: "127.0.0.1:480".into(),
            email: None,
            internal: false,
            http_port: None,
            https_port: None,
            cloudflare: None,
            skip_install_trust: false,
            admin_socket: None,
        }
    }
}

/// Reject anything that could change the structure of the file: these end up inside a Caddyfile.
fn plain(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.chars().any(|c| c.is_whitespace() || matches!(c, '{' | '}' | '"' | '\'' | '`' | '#' | '\\')) {
        return Err(format!("{label} must not be empty or contain spaces, quotes or braces"));
    }
    Ok(())
}

pub fn caddyfile(o: &CaddyOptions) -> Result<String, String> {
    plain("--dashboard", &o.dashboard)?;
    plain("--upstream", &o.upstream)?;
    if let Some(path) = &o.admin_socket {
        plain("the control socket", path)?;
    }
    if let Some(email) = &o.email {
        plain("--email", email)?;
        if !email.contains('@') {
            return Err("--email must be an email address".into());
        }
    }
    if let Some(ranges) = &o.cloudflare {
        if ranges.is_empty() {
            return Err("the Cloudflare address list is empty".into());
        }
        for r in ranges {
            // Only well-formed CIDR ranges may reach the file.
            crate::domaincheck::Cidr::parse(r).map_err(|e| format!("Cloudflare range `{r}`: {e}"))?;
        }
    }
    // Without a limit, stopping Caddy waits for every open connection (a WebSocket, a log stream).
    let mut global = String::from("\tgrace_period 10s\n");
    if let Some(email) = &o.email {
        global.push_str(&format!("\temail {email}\n"));
    }
    if o.internal {
        global.push_str("\tlocal_certs\n");
    }
    if o.skip_install_trust {
        global.push_str("\tskip_install_trust\n");
    }
    match &o.admin_socket {
        Some(path) => global.push_str(&format!("\tadmin unix/{path}\n")),
        None => global.push_str(
            "\t# Caddy's control port is off: any program on this machine could use it to change where\n\
             \t# requests go. After editing this file, restart Caddy (a reload needs the control port).\n\
             \tadmin off\n\
             \t# `reverse_proxy` below must be the address of `rhinoserve serve --proxy-bind`. Use a port below\n\
             \t# 1024: any program here can take a higher one while Rhino Serve restarts, and would then\n\
             \t# get every visitor's requests.\n",
        ),
    }
    if let Some(p) = o.http_port {
        global.push_str(&format!("\thttp_port {p}\n"));
    }
    if let Some(p) = o.https_port {
        global.push_str(&format!("\thttps_port {p}\n"));
    }
    global.push_str(&format!("\ton_demand_tls {{\n\t\task http://{}/api/v1/caddy/ask\n\t}}\n", o.dashboard));
    if let Some(ranges) = &o.cloudflare {
        global.push_str(&format!(
            "\tservers {{\n\t\ttrusted_proxies static {}\n\t\tclient_ip_headers CF-Connecting-IP\n\t}}\n",
            ranges.join(" ")
        ));
    }
    // Behind Cloudflare the connecting address is Cloudflare's, so the visitor's (taken from its
    // header, only from its ranges) is passed on explicitly.
    let proxy = if o.cloudflare.is_some() {
        format!("\treverse_proxy {} {{\n\t\theader_up X-Forwarded-For {{client_ip}}\n\t}}\n", o.upstream)
    } else {
        format!("\treverse_proxy {}\n", o.upstream)
    };
    let redirect_port = match o.https_port {
        Some(p) if p != 443 => format!(":{p}"),
        _ => String::new(),
    };
    let http_block = if o.cloudflare.is_some() {
        proxy.clone()
    } else {
        format!("\tredir https://{{host}}{redirect_port}{{uri}} permanent\n")
    };
    let intro = if o.cloudflare.is_some() {
        "# Cloudflare is in front: HTTP is not redirected here (Cloudflare does that), and the visitor's\n\
         # address comes from Cloudflare's header, believed only from Cloudflare's ranges.\n"
    } else {
        ""
    };
    Ok(format!(
        "# Generated by rhinoserve (`rhinoserve caddy-config`).\n\
         # Caddy terminates HTTPS and passes requests to Rhino Serve. A certificate is requested the\n\
         # first time a visitor reaches a domain, and only for domains Rhino Serve says it serves.\n\
         {intro}\
         {{\n{global}}}\n\
         \n\
         https:// {{\n\
         \ttls {{\n\
         \t\ton_demand\n\
         \t}}\n\
         {proxy}\
         }}\n\
         \n\
         http:// {{\n\
         {http_block}\
         }}\n",
    ))
}

#[derive(Deserialize)]
pub struct AskQuery {
    domain: Option<String>,
}

/// `GET /api/v1/caddy/ask?domain=app.example.com`: 200 if a certificate may be issued for it.
/// Anything else, including a caller that is not this machine, gets a bare 404.
pub async fn ask(State(state): State<AppState>, ClientIp(ip): ClientIp, Query(q): Query<AskQuery>) -> StatusCode {
    let local = ip.parse::<IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback());
    match q.domain.as_deref() {
        Some(domain) if local && state.proxy.knows_host(domain) => StatusCode::OK,
        _ => StatusCode::NOT_FOUND,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_caddyfile_has_on_demand_tls_a_permission_check_and_an_upstream() {
        let text = caddyfile(&CaddyOptions::default()).unwrap();
        assert!(text.contains("ask http://127.0.0.1:8080/api/v1/caddy/ask"), "{text}");
        assert!(text.contains("reverse_proxy 127.0.0.1:480"));
        assert!(text.contains("https:// {") && text.contains("on_demand") && text.contains("grace_period 10s"));
        assert!(text.contains("redir https://{host}{uri} permanent"), "{text}");
        assert!(!text.contains("email") && !text.contains("local_certs") && !text.contains("http_port"));
    }

    #[test]
    fn caddys_control_port_is_never_open_to_other_programs() {
        let by_hand = caddyfile(&CaddyOptions::default()).unwrap();
        assert!(by_hand.contains("\tadmin off\n") && by_hand.contains("restart Caddy"), "{by_hand}");
        assert!(by_hand.contains("Use a port below") && CaddyOptions::default().upstream.ends_with(&format!(":{}", crate::https::internal_port(false))), "{by_hand}");
        let managed = caddyfile(&CaddyOptions { admin_socket: Some("/run/x/admin.sock".into()), ..Default::default() }).unwrap();
        assert!(managed.contains("\tadmin unix//run/x/admin.sock\n") && !managed.contains("admin off"), "{managed}");
        assert!(caddyfile(&CaddyOptions { admin_socket: Some("/run/x }".into()), ..Default::default() }).is_err());
    }

    #[test]
    fn options_change_the_file_and_the_redirect_keeps_a_custom_port() {
        let text = caddyfile(&CaddyOptions {
            dashboard: "127.0.0.1:9000".into(),
            upstream: "127.0.0.1:9001".into(),
            email: Some("ops@example.com".into()),
            internal: true,
            http_port: Some(8000),
            https_port: Some(8443),
            ..Default::default()
        })
        .unwrap();
        for expected in ["email ops@example.com", "local_certs", "http_port 8000", "https_port 8443", "http://127.0.0.1:9000/api/v1/caddy/ask", "reverse_proxy 127.0.0.1:9001", "redir https://{host}:8443{uri} permanent"] {
            assert!(text.contains(expected), "missing {expected}:\n{text}");
        }
    }

    #[test]
    fn values_that_could_rewrite_the_file_are_refused() {
        for bad in ["127.0.0.1:8080 {", "a b", "x\"y", "", "a#b", "a\nb"] {
            assert!(caddyfile(&CaddyOptions { upstream: bad.into(), ..Default::default() }).is_err(), "{bad:?}");
        }
        assert!(caddyfile(&CaddyOptions { email: Some("not-an-email".into()), ..Default::default() }).is_err());
        assert!(caddyfile(&CaddyOptions { email: Some("a@b.c\nevil".into()), ..Default::default() }).is_err());
    }

    #[test]
    fn cloudflare_mode_trusts_its_ranges_skips_the_origin_redirect_and_passes_the_visitor_on() {
        let text = caddyfile(&CaddyOptions {
            cloudflare: Some(vec!["173.245.48.0/20".into(), "2400:cb00::/32".into()]),
            ..Default::default()
        })
        .unwrap();
        for expected in [
            "trusted_proxies static 173.245.48.0/20 2400:cb00::/32",
            "client_ip_headers CF-Connecting-IP",
            "header_up X-Forwarded-For {client_ip}",
        ] {
            assert!(text.contains(expected), "missing {expected}:\n{text}");
        }
        assert!(!text.contains("redir "), "no HTTP->HTTPS redirect at the origin behind Cloudflare:\n{text}");
        assert_eq!(text.matches("reverse_proxy 127.0.0.1:480").count(), 2, "both the https and http sites forward");
        // Not behind Cloudflare: nothing of that.
        let plain = caddyfile(&CaddyOptions::default()).unwrap();
        assert!(!plain.contains("trusted_proxies") && !plain.contains("header_up") && plain.contains("redir "));
    }

    #[test]
    fn cloudflare_ranges_must_be_well_formed_so_nothing_can_be_smuggled_into_the_file() {
        for bad in ["1.2.3.4/33", "1.2.3.4", "x.y/20", "1.2.3.0/24\n}\nevil", "1.2.3.0/24 { }", ""] {
            let o = CaddyOptions { cloudflare: Some(vec![bad.into()]), ..Default::default() };
            assert!(caddyfile(&o).is_err(), "{bad:?}");
        }
        assert!(caddyfile(&CaddyOptions { cloudflare: Some(vec![]), ..Default::default() }).is_err());
    }

    #[test]
    fn the_private_ca_stays_out_of_the_trust_store_when_asked() {
        let text = caddyfile(&CaddyOptions { skip_install_trust: true, internal: true, ..Default::default() }).unwrap();
        assert!(text.contains("\tskip_install_trust\n") && text.contains("\tlocal_certs\n"), "{text}");
    }

    #[tokio::test]
    async fn certificates_are_approved_only_for_served_hosts_and_only_for_this_machine() {
        let state = crate::state::test_state();
        let id = state.db.create_project("api", "/r", "main").unwrap();
        state.db.set_project_domains(id, &["app.example.com".into()]).unwrap();
        crate::deploy::sync_hosts(&state).unwrap();
        let ask = |domain: Option<&str>, ip: &str| {
            let state = state.clone();
            let q = AskQuery { domain: domain.map(str::to_string) };
            let ip = ip.to_string();
            async move { super::ask(State(state), ClientIp(ip), Query(q)).await }
        };
        assert_eq!(ask(Some("app.example.com"), "127.0.0.1").await, StatusCode::OK);
        assert_eq!(ask(Some("APP.example.com"), "::1").await, StatusCode::OK, "case, IPv6 loopback");
        assert_eq!(ask(Some("evil.example.com"), "127.0.0.1").await, StatusCode::NOT_FOUND, "an unknown name gets no certificate");
        assert_eq!(ask(Some("example.com"), "127.0.0.1").await, StatusCode::NOT_FOUND);
        assert_eq!(ask(None, "127.0.0.1").await, StatusCode::NOT_FOUND);
        assert_eq!(ask(Some("app.example.com"), "203.0.113.5").await, StatusCode::NOT_FOUND, "a stranger cannot probe which domains exist");
        assert_eq!(ask(Some("app.example.com"), "").await, StatusCode::NOT_FOUND);
        // A removed domain stops being approved.
        state.db.set_project_domains(id, &[]).unwrap();
        crate::deploy::sync_hosts(&state).unwrap();
        assert_eq!(ask(Some("app.example.com"), "127.0.0.1").await, StatusCode::NOT_FOUND);
    }
}
