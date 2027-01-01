//! UI building blocks in the Rust/UI (shadcn) style: the page shell, cards, stat cards, badges,
//! alerts and icons, plus number formatting. Rendered on the server; the only script on any page
//! is the tiny log follower. Styling lives in `ui.css`, served once and cached for a year.

use maud::{DOCTYPE, Markup, PreEscaped, html};
use rhinoserve_core::auth::sha256_hex;
use std::net::{IpAddr, SocketAddr};
use std::sync::OnceLock;

pub const CSS: &str = include_str!("ui.css");
pub const LOGO: &str = include_str!("logo.svg");

/// Short content hash of the stylesheet and the logo, so their URLs change when they do and they can
/// be cached forever.
pub fn css_version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| sha256_hex(concat!(include_str!("ui.css"), include_str!("logo.svg")))[..10].to_string())
}

/// How the browser that gets this page is connected.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Https,
    /// To its own machine: through an SSH tunnel, or because it runs here.
    Local,
    /// Over plain HTTP from elsewhere. Anyone on the way can read and change what is sent. With where
    /// the dashboard listens, to say how to reach it through SSH.
    Open(SocketAddr),
}

tokio::task_local! {
    /// Set for every request, so that no page that asks for a secret can forget the warning.
    pub static LINK: Link;
}

/// The command that carries the dashboard over SSH to the same port on the owner's computer.
pub fn ssh_tunnel(bind: SocketAddr, server: &str) -> String {
    let ip = if bind.ip().is_unspecified() { IpAddr::from([127, 0, 0, 1]) } else { bind.ip() };
    format!("ssh -L {0}:{1} root@{server}", bind.port(), SocketAddr::new(ip, bind.port()))
}

pub fn link() -> Link {
    LINK.try_with(|l| *l).unwrap_or(Link::Local)
}

/// On a page where something secret is typed, if it would travel in the open.
fn open_link_warning(body: &str) -> Markup {
    let asks = body.contains("type=\"password\"") || body.contains("data-secret");
    html! {
        @if let (true, Link::Open(bind)) = (asks, link()) {
            div.container style="margin-bottom:16px" { div.alert.destructive role="alert" {
                (icon("alert"))
                div.alert-body {
                    strong { "This connection is not encrypted." }
                    " Anyone between you and the server can read what you type here, passwords included. Safer: open the dashboard through SSH. On your own computer run "
                    code { (ssh_tunnel(bind, "<this server>")) } " and open " code { "http://localhost:" (bind.port()) } "."
                }
            } }
        }
    }
}

/// Which top-bar link is highlighted.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    None,
    Projects,
    Alerts,
    System,
    Audit,
    Https,
}

/// Inline icons (24x24, stroke), a handful of Lucide-style paths. Tiny and cacheable with the page.
pub fn icon(name: &str) -> Markup {
    let d = match name {
        "box" => r#"<path d="M21 8l-9-5-9 5v8l9 5 9-5z"/><path d="M3 8l9 5 9-5M12 13v8"/>"#,
        "bell" => r#"<path d="M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9"/><path d="M10.3 21a1.94 1.94 0 0 0 3.4 0"/>"#,
        "activity" => r#"<path d="M22 12h-4l-3 9L9 3l-3 9H2"/>"#,
        "scroll" => r#"<path d="M8 21h12a2 2 0 0 0 2-2v-2H10v2a2 2 0 1 1-4 0V5a2 2 0 1 0-4 0v3h4"/><path d="M19 17V5a2 2 0 0 0-2-2H4"/>"#,
        "plus" => r#"<path d="M5 12h14M12 5v14"/>"#,
        "back" => r#"<path d="m12 19-7-7 7-7M19 12H5"/>"#,
        "external" => r#"<path d="M15 3h6v6M10 14 21 3M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>"#,
        "play" => r#"<path d="m6 3 14 9-14 9z"/>"#,
        "stop" => r#"<rect x="5" y="5" width="14" height="14" rx="2"/>"#,
        "undo" => r#"<path d="M3 7v6h6"/><path d="M21 17a9 9 0 0 0-15-6.7L3 13"/>"#,
        "trash" => r#"<path d="M3 6h18M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/>"#,
        "alert" => r#"<circle cx="12" cy="12" r="10"/><path d="M12 8v4M12 16h.01"/>"#,
        "check" => r#"<path d="M20 6 9 17l-5-5"/>"#,
        "terminal" => r#"<path d="m4 17 6-6-6-6M12 19h8"/>"#,
        "out" => r#"<path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4M16 17l5-5-5-5M21 12H9"/>"#,
        "lock" => r#"<rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>"#,
        _ => "",
    };
    html! {
        svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" {
            (PreEscaped(d))
        }
    }
}

/// The page shell: sticky top bar with navigation, then the content container. `refresh` adds a
/// meta refresh for pages that show work in progress.
pub fn page(title: &str, user: Option<&str>, active: Nav, refresh: bool, body: Markup) -> Markup {
    let link = |href: &'static str, label: &'static str, ic: &'static str, nav: Nav| {
        html! {
            a href=(href) aria-current=[(active == nav).then_some("page")] title=(label) { (icon(ic)) span.label { (label) } }
        }
    };
    let logo = format!("/static/logo.svg?v={}", css_version());
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                @if refresh { meta http-equiv="refresh" content="3"; }
                link rel="icon" type="image/svg+xml" href=(logo);
                link rel="stylesheet" href=(format!("/static/app.css?v={}", css_version()));
                title { (title) " · Rhino Serve" }
            }
            body {
                header.topbar {
                    div.container {
                        a.brand href="/" aria-label="Rhino Serve" { img src=(logo) alt=""; span.label { "Rhino Serve" } }
                        @if user.is_some() {
                            nav.nav aria-label="Main" {
                                (link("/", "Projects", "box", Nav::Projects))
                                (link("/alerts", "Alerts", "bell", Nav::Alerts))
                                (link("/system", "System", "activity", Nav::System))
                                (link("/https", "HTTPS", "lock", Nav::Https))
                                (link("/audit", "Audit", "scroll", Nav::Audit))
                            }
                        }
                        span.grow {}
                        @if let Some(user) = user {
                            div.user {
                                a.btn.ghost.sm.name href="/account" title="Your account" { (user) }
                                form method="post" action="/logout" {
                                    button.btn.ghost.sm type="submit" { (icon("out")) span.label { "Sign out" } }
                                }
                            }
                        }
                    }
                }
                main { (open_link_warning(&body.0)) div.container { (body) } }
            }
        }
    }
}

pub fn page_head(title: &str, subtitle: Option<&str>, actions: Markup) -> Markup {
    html! {
        div.page-head {
            div.titles {
                h1 { (title) }
                @if let Some(s) = subtitle { p.muted { (s) } }
            }
            div.actions { (actions) }
        }
    }
}

/// A card with an optional title and description above its content.
pub fn card(title: Option<&str>, description: Option<&str>, body: Markup) -> Markup {
    html! {
        section.card {
            @if title.is_some() || description.is_some() {
                div.card-header {
                    @if let Some(t) = title { h2.card-title { (t) } }
                    @if let Some(d) = description { p.card-description { (d) } }
                }
            }
            div.card-content { (body) }
        }
    }
}

/// A card whose content (usually a table) runs edge to edge, with a header bar.
pub fn card_flush(title: &str, actions: Markup, body: Markup) -> Markup {
    html! {
        section.card.flush {
            div.card-header.split { h2.card-title { (title) } div.actions { (actions) } }
            (body)
        }
    }
}

/// One headline figure. `tone` is `""`, `"good"` or `"bad"`.
pub fn stat(label: &str, value: &str, sub: Option<&str>, tone: &str) -> Markup {
    html! {
        div class=(format!("card stat {tone}")) {
            div.label { (label) }
            div.value { (value) }
            @if let Some(s) = sub { div.sub { (s) } }
        }
    }
}

/// `variant`: `""` (default), `secondary`, `outline`, `destructive`, `success`, `warning`.
pub fn badge(variant: &str, text: &str) -> Markup {
    html! { span class=(format!("badge {variant}")) { (text) } }
}

/// Deploy status as a badge, coloured by meaning.
pub fn status_badge(status: &str) -> Markup {
    use rhinoserve_core::models::status as s;
    let variant = match status {
        x if x == s::LIVE => "success",
        x if x == s::FAILED => "destructive",
        x if s::is_active(x) => "warning",
        _ => "secondary",
    };
    html! {
        span class=(format!("badge {variant}")) {
            @if s::is_active(status) { span.dot.busy.pulse {} }
            (status)
        }
    }
}

/// A message as a sentence. Many of them are also printed after "error: " on the command line, so
/// they start in lower case there. Something that is a name or an output is left as it is.
pub(crate) fn sentence(text: &str) -> String {
    let text = text.trim();
    let first = text.split(' ').next().unwrap_or("");
    let mut out = text.to_string();
    if !first.is_empty() && first.chars().all(|c| c.is_ascii_lowercase() || matches!(c, ',' | '\'')) {
        out[..1].make_ascii_uppercase();
    }
    if !text.ends_with(['.', '!', '?', ':', '…', ')', '`', '"']) {
        out.push('.');
    }
    out
}

/// `kind`: `destructive`, `success` or `` (neutral).
pub fn alert(kind: &str, text: &str) -> Markup {
    html! {
        div class=(format!("alert {kind}")) role="alert" {
            (icon(if kind == "success" { "check" } else { "alert" }))
            div.alert-body { (sentence(text)) }
        }
    }
}

pub fn empty(text: &str) -> Markup {
    html! { div.empty { (text) } }
}

// ---------- number formatting ----------

/// `1234` -> `1,234`; from 100,000 up, `123k` / `1.2M`.
pub fn fmt_count(n: i64) -> String {
    let a = n.abs() as f64;
    if a >= 1e9 {
        format!("{:.1}B", n as f64 / 1e9)
    } else if a >= 1e6 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if a >= 1e5 {
        format!("{:.0}k", n as f64 / 1e3)
    } else {
        let s = n.abs().to_string();
        let mut out = String::new();
        for (i, c) in s.chars().rev().enumerate() {
            if i > 0 && i % 3 == 0 {
                out.push(',');
            }
            out.push(c);
        }
        let out: String = out.chars().rev().collect();
        if n < 0 { format!("-{out}") } else { out }
    }
}

pub fn fmt_bytes(n: i64) -> String {
    let n = n.max(0) as f64;
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n;
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n:.0} B") } else if v >= 100.0 { format!("{v:.0} {}", units[u]) } else { format!("{v:.1} {}", units[u]) }
}

/// A rate in requests per second, with enough precision to be useful at both ends.
pub fn fmt_rate(per_sec: f64) -> String {
    if per_sec >= 100.0 { format!("{per_sec:.0}/s") } else if per_sec >= 1.0 { format!("{per_sec:.1}/s") } else if per_sec > 0.0 { format!("{per_sec:.2}/s") } else { "0/s".into() }
}

pub fn fmt_ms(ms: f64) -> String {
    if ms >= 1000.0 { format!("{:.2} s", ms / 1000.0) } else if ms >= 100.0 { format!("{ms:.0} ms") } else if ms >= 10.0 { format!("{ms:.1} ms") } else { format!("{ms:.2} ms") }
}

/// Percent of `part` in `whole`, `—` when there is no whole.
pub fn fmt_pct_of(part: i64, whole: i64) -> String {
    if whole <= 0 {
        return "—".into();
    }
    let p = part as f64 / whole as f64 * 100.0;
    if p == 0.0 { "0%".into() } else if p < 0.01 { "<0.01%".into() } else if p < 10.0 { format!("{p:.2}%") } else { format!("{p:.1}%") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_are_readable() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1234), "1,234");
        assert_eq!(fmt_count(99_999), "99,999");
        assert_eq!(fmt_count(123_456), "123k");
        assert_eq!(fmt_count(1_234_567), "1.2M");
        assert_eq!(fmt_count(3_400_000_000), "3.4B");
        assert_eq!(fmt_count(-1234), "-1,234");
    }

    #[test]
    fn bytes_rates_latencies_and_percentages() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(1023), "1023 B");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(fmt_bytes(250 * 1024 * 1024), "250 MB");
        assert_eq!(fmt_bytes(-5), "0 B");
        assert_eq!(fmt_rate(0.0), "0/s");
        assert_eq!(fmt_rate(0.256), "0.26/s");
        assert_eq!(fmt_rate(12.34), "12.3/s");
        assert_eq!(fmt_rate(1500.0), "1500/s");
        assert_eq!(fmt_ms(0.456), "0.46 ms");
        assert_eq!(fmt_ms(12.34), "12.3 ms");
        assert_eq!(fmt_ms(250.0), "250 ms");
        assert_eq!(fmt_ms(2500.0), "2.50 s");
        assert_eq!(fmt_pct_of(0, 0), "—");
        assert_eq!(fmt_pct_of(0, 100), "0%");
        assert_eq!(fmt_pct_of(1, 100_000), "<0.01%");
        assert_eq!(fmt_pct_of(5, 100), "5.00%");
        assert_eq!(fmt_pct_of(50, 100), "50.0%");
    }

    #[test]
    fn the_stylesheet_is_small_themed_and_versioned() {
        assert!(CSS.len() < 20_000, "the stylesheet should stay small: {} bytes", CSS.len());
        for token in ["--background", "--card", "--primary", "--destructive", "--border", "--radius", "--chart-1", "prefers-color-scheme:dark"] {
            assert!(CSS.contains(token), "missing {token}");
        }
        assert_eq!(css_version().len(), 10);
        assert_eq!(css_version(), css_version());
    }

    #[test]
    fn the_shell_highlights_the_current_section_and_declares_its_assets() {
        let html = page("Alerts", Some("admin"), Nav::Alerts, false, html! { p { "hi" } }).into_string();
        assert!(html.contains(r#"href="/alerts" aria-current="page""#), "{html}");
        assert_eq!(html.matches("aria-current").count(), 1, "exactly one active link");
        assert!(html.contains(&format!("/static/app.css?v={}", css_version())));
        assert_eq!(html.matches(&format!("/static/logo.svg?v={}", css_version())).count(), 2, "in the tab and in the top bar");
        assert!(html.contains(r#"rel="icon""#) && html.contains("<title>Alerts · Rhino Serve</title>"));
        let signed_out = page("Sign in", None, Nav::None, false, html! {}).into_string();
        assert!(!signed_out.contains("Sign out") && !signed_out.contains(r#"class="nav""#));
    }

    #[test]
    fn messages_read_as_sentences_and_names_stay_as_they_are() {
        for (text, shown) in [
            ("the port is taken", "The port is taken."),
            ("`a.b` is taken. Pick another", "`a.b` is taken. Pick another."),
            ("npm: command not found", "npm: command not found."),
            ("my-app is down", "my-app is down."),
            ("Done.", "Done."),
            ("", "."),
        ] {
            assert_eq!(sentence(text), shown);
        }
    }

    #[test]
    fn components_render_semantic_variants() {
        assert!(status_badge("live").into_string().contains("badge success"));
        assert!(status_badge("failed").into_string().contains("badge destructive"));
        let busy = status_badge("building").into_string();
        assert!(busy.contains("badge warning") && busy.contains("pulse"));
        assert!(alert("destructive", "boom").into_string().contains("alert destructive"));
        assert!(stat("Requests", "1,234", Some("12/s"), "bad").into_string().contains("card stat bad"));
        let c = card(Some("T"), Some("D"), html! { "x" }).into_string();
        assert!(c.contains("card-title") && c.contains("card-description") && c.contains("card-content"));
    }
}
