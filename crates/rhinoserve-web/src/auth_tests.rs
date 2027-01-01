//! Signing in, two-factor codes, API tokens and the checks on every route, tested through the real
//! router: what matters is what a request gets back, not what a handler does when called directly.

use crate::routes::router;
use crate::state::{AppState, test_state};
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use rhinoserve_core::{auth, util};
use std::net::SocketAddr;
use tower::ServiceExt;

pub(crate) const PASSWORD: &str = "correct horse";

/// A request to the dashboard. Comes straight from `ip`, unless that is an X-Forwarded-For.
#[derive(Clone)]
pub(crate) struct Client {
    pub(crate) state: AppState,
    pub(crate) peer: String,
    pub(crate) headers: Vec<(String, String)>,
}

impl Client {
    pub(crate) fn new(state: &AppState, peer: &str) -> Self {
        Self { state: state.clone(), peer: peer.into(), headers: vec![("host".into(), "box.example".into())] }
    }

    pub(crate) fn with(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub(crate) async fn send(&self, method: &str, path: &str, form: &str) -> Response {
        let mut req = Request::builder().method(method).uri(path).header("content-type", "application/x-www-form-urlencoded");
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        let mut req = req.body(Body::from(form.to_string())).unwrap();
        let peer = if self.peer.contains(':') { format!("[{}]:5000", self.peer) } else { format!("{}:5000", self.peer) };
        req.extensions_mut().insert(ConnectInfo::<SocketAddr>(peer.parse().unwrap()));
        router(self.state.clone()).oneshot(req).await.unwrap()
    }

    pub(crate) async fn get(&self, path: &str) -> Response {
        self.send("GET", path, "").await
    }

    pub(crate) async fn post(&self, path: &str, form: &str) -> Response {
        self.send("POST", path, form).await
    }

    pub(crate) async fn sign_in(&self, name: &str, password: &str) -> Response {
        self.post("/login", &format!("username={name}&password={}", password.replace(' ', "+"))).await
    }

    /// This client with the session it gets from signing in.
    pub(crate) async fn signed_in(&self) -> Self {
        let res = self.sign_in("admin", PASSWORD).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        self.clone().with("cookie", &session(&res).expect("a session"))
    }
}

/// `rhinoserve_session=...` from a response, if it set one.
pub(crate) fn session(res: &Response) -> Option<String> {
    let cookie = res.headers().get("set-cookie")?.to_str().unwrap();
    Some(cookie.split(';').next().unwrap().to_string())
}

pub(crate) async fn text(res: Response) -> String {
    String::from_utf8(to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
}

pub(crate) fn location(res: &Response) -> &str {
    res.headers().get("location").map_or("", |l| l.to_str().unwrap())
}

pub(crate) fn with_admin() -> AppState {
    let state = test_state();
    state.db.create_user("admin", &auth::hash_password(PASSWORD).unwrap()).unwrap();
    state
}

/// The value of `name="..." value="..."` in a page.
fn hidden(page: &str, name: &str) -> String {
    let (_, rest) = page.split_once(&format!("name=\"{name}\" value=\"")).unwrap_or_else(|| panic!("no {name} in {page}"));
    rest.split('"').next().unwrap().to_string()
}

/// An authenticator app. It remembers the step it was set up in and counts from there, so that a
/// test does not depend on when the next step begins.
struct App {
    secret: String,
    step: i64,
}

impl App {
    fn new(secret: String) -> Self {
        Self { secret, step: util::now() / 30 }
    }

    fn code(&self, steps: i64) -> String {
        auth::totp_at(&self.secret, self.step + steps).unwrap()
    }
}

/// The lines of the page's `pre`: recovery codes, or a token.
pub(crate) fn shown_once(page: &str) -> Vec<String> {
    let (_, rest) = page.split_once("<pre class=\"log\">").expect("something to copy");
    rest.split("</pre>").next().unwrap().lines().map(str::to_string).filter(|l| !l.is_empty()).collect()
}

// ---------- every route ----------

/// (path with IDs filled in, route, methods), read from the router's source so that a route added
/// later is covered without anyone remembering to.
fn routes() -> Vec<(String, String, Vec<&'static str>)> {
    let source = include_str!("routes.rs");
    let table = source.split("Router::new()").nth(1).unwrap().split(".with_state(").next().unwrap();
    let found: Vec<_> = table
        .split(".route(")
        .skip(1)
        .map(|r| {
            let route = r.split('"').nth(1).unwrap().to_string();
            let handlers = r.splitn(3, '"').nth(2).unwrap();
            let methods = [("GET", "get("), ("POST", "post("), ("PUT", "put("), ("PATCH", "patch("), ("DELETE", "delete(")]
                .into_iter()
                .filter(|(_, call)| handlers.contains(call))
                .map(|(m, _)| m)
                .collect::<Vec<_>>();
            assert!(!methods.is_empty(), "{route}: no method recognised");
            (route.replace("{id}", "1").replace("{did}", "1"), route, methods)
        })
        .collect();
    assert!(found.len() > 50, "the router's source was not understood: {}", found.len());
    found
}

/// Everything that answers without signing in, and why that is fine.
const PUBLIC: &[&str] = &[
    "/healthz",               // says "ok"
    "/login",                 // the way in
    "/login/code",            // the way in, with proof that the password was right
    "/setup",                 // makes the first account, for whoever has the one-time link; see setup_tests.rs
    "/logout",                // ends the session it is sent with, if any
    "/static/app.css",        // the stylesheet
    "/static/logo.svg",       // the logo
    "/hooks/github/{id}",     // signed with the project's webhook secret
    "/api/v1/caddy/ask",      // for Caddy, and refuses requests from other machines
];

#[tokio::test]
async fn every_route_needs_a_session_or_token_except_a_known_few() {
    let state = with_admin();
    let p = state.db.create_project("api", "/r", "main").unwrap();
    state.db.set_webhook_secret(p, "secret").unwrap();
    let stranger = Client::new(&state, "203.0.113.5");
    for (path, route, methods) in routes() {
        for method in methods {
            let res = stranger.send(method, &path, "").await;
            if PUBLIC.contains(&route.as_str()) {
                continue;
            }
            if route.starts_with("/api/") {
                assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{method} {route}");
            } else {
                assert_eq!((res.status(), location(&res)), (StatusCode::SEE_OTHER, "/login"), "{method} {route}");
            }
        }
    }
    assert_eq!(stranger.get("/api/v1/caddy/ask?domain=x").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(stranger.post("/hooks/github/1", "").await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn every_form_refuses_a_request_from_another_site() {
    let state = with_admin();
    let id = state.db.create_project("api", "/r", "main").unwrap();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    let mut checked = 0;
    for (path, route, methods) in routes() {
        for method in methods.into_iter().filter(|m| *m != "GET") {
            for origin in ["https://evil.example", "null", "https://box.example.evil.example", "https://app.box.example"] {
                let res = owner.clone().with("origin", origin).send(method, &path, "").await;
                assert_eq!(res.status(), StatusCode::FORBIDDEN, "{method} {route} from {origin}");
            }
            checked += 1;
        }
    }
    assert!(checked > 25, "{checked}");
    assert!(state.db.get_project(id).unwrap().is_some());
    // The same request from the dashboard itself is fine.
    let res = owner.with("origin", "https://box.example").post("/projects/1/auto-deploy", "auto_deploy=on").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn ids_are_checked_against_the_project_in_the_path() {
    let state = with_admin();
    let (a, b) = (state.db.create_project("a", "/r", "main").unwrap(), state.db.create_project("b", "/r", "main").unwrap());
    let deploy_of_b = state.db.create_deploy(b, "main", "manual").unwrap();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    for rest in ["", "/stream", "/log", "/app-log"] {
        assert_eq!(owner.get(&format!("/projects/{a}/deploys/{deploy_of_b}{rest}")).await.status(), StatusCode::NOT_FOUND, "{rest}");
    }
    for action in [format!("/projects/{a}/rollback/{deploy_of_b}"), format!("/projects/{a}/deploys/{deploy_of_b}/cancel")] {
        assert_eq!(owner.post(&action, "").await.status(), StatusCode::BAD_REQUEST, "{action}");
    }
    assert_eq!(owner.post("/projects/999/delete", "").await.status(), StatusCode::NOT_FOUND);

    // A preview has no settings of its own, as its page shows none.
    let preview = state.db.create_preview(a, "a-x", "/r", "x").unwrap();
    assert_eq!(owner.post(&format!("/projects/{preview}/settings"), "branch=other&env=A%3D1").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(state.db.get_project(preview).unwrap().unwrap().branch, "x");
}

// ---------- signing in ----------

#[tokio::test]
async fn signing_in_and_out() {
    let state = with_admin();
    let client = Client::new(&state, "203.0.113.5");
    let wrong = client.sign_in("admin", "wrong").await;
    assert_eq!((wrong.status(), session(&wrong)), (StatusCode::UNAUTHORIZED, None));
    let owner = client.signed_in().await;
    assert_eq!(owner.get("/").await.status(), StatusCode::OK);
    assert_eq!(owner.get("/api/v1/projects").await.status(), StatusCode::OK);

    // A neighbouring app that sets a cookie of the same name does not sign the owner out.
    let crowded = Client::new(&state, "203.0.113.5").with("cookie", "rhinoserve_session=junk").with("cookie", &owner.headers.last().unwrap().1);
    assert_eq!(crowded.get("/").await.status(), StatusCode::OK);

    assert_eq!(owner.post("/logout", "").await.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&owner.get("/").await), "/login");
}

#[tokio::test]
async fn guessing_locks_out_the_guesser_and_not_the_owner() {
    let state = with_admin();
    let attacker = Client::new(&state, "198.51.100.66");
    for _ in 0..5 {
        assert_eq!(attacker.sign_in("admin", "guess").await.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(attacker.sign_in("ADMIN ", "guess").await.status(), StatusCode::TOO_MANY_REQUESTS, "however the name is written");
    assert_eq!(attacker.sign_in("admin", PASSWORD).await.status(), StatusCode::TOO_MANY_REQUESTS, "the right guess no longer helps");
    Client::new(&state, "203.0.113.5").signed_in().await;

    // Through our own proxy, the address is the one it forwards.
    let forwarded = |ip: &str| Client::new(&state, "127.0.0.1").with("x-forwarded-for", ip);
    assert_eq!(forwarded("198.51.100.66").sign_in("admin", PASSWORD).await.status(), StatusCode::TOO_MANY_REQUESTS);
    forwarded("203.0.113.6").signed_in().await;
    // And a stranger cannot pretend to be someone else with that header.
    assert_eq!(attacker.clone().with("x-forwarded-for", "203.0.113.7").sign_in("admin", PASSWORD).await.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn one_ipv6_network_is_one_guesser() {
    let state = with_admin();
    for i in 1..=5 {
        assert_eq!(Client::new(&state, &format!("2001:db8:1:2::{i}")).sign_in("admin", "guess").await.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(Client::new(&state, "2001:db8:1:2:ffff::9").sign_in("admin", PASSWORD).await.status(), StatusCode::TOO_MANY_REQUESTS);
    Client::new(&state, "2001:db8:1:3::1").signed_in().await;
}

#[tokio::test]
async fn trying_many_names_from_one_address_is_limited_too() {
    let state = with_admin();
    // Counted directly: sixty real password checks would take a while in a debug build.
    for i in 0..60 {
        let limits = crate::routes::password_limits(&format!("name{i}"), "198.51.100.66");
        state.throttle.attempt(&limits).unwrap();
    }
    assert_eq!(Client::new(&state, "198.51.100.66").sign_in("another", "guess").await.status(), StatusCode::TOO_MANY_REQUESTS);
    Client::new(&state, "203.0.113.5").signed_in().await;
}

#[tokio::test]
async fn signing_in_forgets_earlier_mistakes() {
    let state = with_admin();
    let client = Client::new(&state, "203.0.113.5");
    for _ in 0..3 {
        for _ in 0..4 {
            assert_eq!(client.sign_in("admin", "typo").await.status(), StatusCode::UNAUTHORIZED);
        }
        client.signed_in().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_sign_ins_is_turned_away_quickly_and_costs_no_attempts() {
    let state = with_admin();
    let started = std::time::Instant::now();
    let tasks: Vec<_> = (0..60)
        .map(|i| {
            let client = Client::new(&state, &format!("198.51.100.{i}"));
            tokio::spawn(async move {
                let res = client.sign_in("admin", "guess").await;
                (res.status(), res.headers().contains_key("retry-after"), started.elapsed())
            })
        })
        .collect();
    let mut busy = Vec::new();
    for t in tasks {
        match t.await.unwrap() {
            (StatusCode::SERVICE_UNAVAILABLE, retry, took) => {
                assert!(retry);
                busy.push(took);
            }
            (status, ..) => assert_eq!(status, StatusCode::UNAUTHORIZED),
        }
    }
    assert!(busy.len() >= 30, "{} were turned away", busy.len());
    // Being turned away is not a wrong guess: that address still has all its attempts.
    let limits = crate::routes::password_limits("admin", "198.51.100.59");
    for _ in 0..4 {
        state.throttle.attempt(&limits).unwrap();
    }
    Client::new(&state, "203.0.113.5").signed_in().await;
}

#[tokio::test]
async fn an_oversized_sign_in_form_is_refused_before_it_is_read() {
    let state = with_admin();
    let client = Client::new(&state, "203.0.113.5");
    for path in ["/login", "/login/code"] {
        let res = client.post(path, &format!("username=admin&pending=x&code=x&password={}", "a".repeat(20_000))).await;
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE, "{path}");
    }
}

#[tokio::test]
async fn the_cookie_is_secure_exactly_when_the_request_came_over_https() {
    let state = with_admin();
    let secure = |res: &Response| res.headers().get("set-cookie").unwrap().to_str().unwrap().contains("; Secure");
    for (peer, proto, want) in [
        ("127.0.0.1", Some("https"), true),   // our proxy, or a TLS proxy on this machine, says so
        ("::1", Some("https"), true),
        ("127.0.0.1", Some("http"), false),
        ("127.0.0.1", None, false),
        ("198.51.100.9", Some("https"), false), // a stranger's header is not believed
        ("198.51.100.9", None, false),
    ] {
        let mut client = Client::new(&state, peer);
        if let Some(p) = proto {
            client = client.with("x-forwarded-proto", p);
        }
        let res = client.sign_in("admin", PASSWORD).await;
        assert_eq!(secure(&res), want, "{peer} {proto:?}");
        let cookie = res.headers().get("set-cookie").unwrap().to_str().unwrap();
        assert!(cookie.contains("; HttpOnly") && cookie.contains("; SameSite=Lax"), "{cookie}");
        // Clearing it needs the same attributes, or the browser keeps it.
        assert_eq!(secure(&client.post("/logout", "").await), want);
    }
}

// ---------- password ----------

#[tokio::test]
async fn changing_the_password_needs_the_old_one_and_signs_out_other_sessions() {
    let state = with_admin();
    let here = Client::new(&state, "203.0.113.5").signed_in().await;
    let elsewhere = Client::new(&state, "203.0.113.6").signed_in().await;
    let change = |current: &str, new: &str, repeat: &str| {
        let (here, form) = (here.clone(), format!("current={current}&new={new}&repeat={repeat}").replace(' ', "+"));
        async move { here.post("/account/password", &form).await }
    };
    for (current, new, repeat, why) in [
        ("wrong", "new password", "new password", "not your current password"),
        (PASSWORD, "new password", "new passwort", "not the same"),
        (PASSWORD, "short", "short", "at least 8"),
    ] {
        let res = change(current, new, repeat).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(text(res).await.contains(why), "{why}");
    }
    assert_eq!(elsewhere.get("/").await.status(), StatusCode::OK, "nothing has changed yet");

    let res = change(PASSWORD, "new password", "new password").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(here.get("/").await.status(), StatusCode::OK);
    assert_eq!(location(&elsewhere.get("/").await), "/login");
    let client = Client::new(&state, "203.0.113.7");
    assert_eq!(client.sign_in("admin", PASSWORD).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(client.sign_in("admin", "new password").await.status(), StatusCode::SEE_OTHER);
}

/// Password checks wait in a queue. Someone who keeps signing in with a leaked password is in there
/// at the moment its owner changes it.
#[tokio::test]
async fn whoever_was_still_signing_in_with_the_old_password_does_not_get_in() {
    let state = with_admin();
    let attempts: Vec<_> = (0..6)
        .map(|i| {
            let client = Client::new(&state, &format!("198.51.100.{i}"));
            tokio::spawn(async move { client.sign_in("admin", PASSWORD).await })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    // What `rhinoserve user reset-password` does, and, with the old hash, the account page.
    state.db.set_password(1, None, "another hash", None).unwrap();
    let mut told = 0;
    for attempt in attempts {
        let res = attempt.await.unwrap();
        if let Some(cookie) = session(&res) {
            let inside = Client::new(&state, "198.51.100.9").with("cookie", &cookie);
            assert_eq!(location(&inside.get("/").await), "/login", "an old sign-in still works");
        } else if text(res).await.contains("changed in the meantime. Sign in again") {
            told += 1;
        }
    }
    assert!(told > 0, "nobody was waiting, so nothing was tested");
}

#[tokio::test]
async fn a_stolen_session_cannot_be_used_to_guess_the_password() {
    let state = with_admin();
    let thief = Client::new(&state, "203.0.113.5").signed_in().await;
    for _ in 0..5 {
        assert_eq!(thief.post("/account/two-factor/disable", "password=guess").await.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(thief.post("/account/two-factor/disable", "password=correct+horse").await.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn an_open_log_stream_ends_with_its_session() {
    let state = with_admin();
    let p = state.db.create_project("api", "/r", "main").unwrap();
    state.db.create_deploy(p, "main", "manual").unwrap();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    let stream = owner.get(&format!("/projects/{p}/logs/stream")).await;
    assert_eq!(stream.status(), StatusCode::OK);
    let reading = tokio::spawn(to_bytes(stream.into_body(), usize::MAX));
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    assert!(!reading.is_finished(), "it stays open while signed in");
    owner.post("/logout", "").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), reading).await.expect("the stream ends").unwrap().unwrap();
}

// ---------- two-factor sign-in ----------

/// Turn it on through the pages. Returns the app and the recovery codes.
async fn turn_on(client: &Client) -> (App, Vec<String>) {
    let app = App::new(hidden(&text(client.post("/account/two-factor/start", "").await).await, "secret"));
    let form = format!("secret={}&code={}&password=correct+horse", app.secret, app.code(0));
    let res = client.post("/account/two-factor/confirm", &form).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["cache-control"], "no-store");
    (app, shown_once(&text(res).await))
}

/// The first step, which must not sign in by itself.
async fn pending(client: &Client) -> String {
    let res = client.sign_in("admin", PASSWORD).await;
    assert_eq!((res.status(), session(&res)), (StatusCode::OK, None));
    assert_eq!(res.headers()["cache-control"], "no-store", "it holds the proof of the password");
    hidden(&text(res).await, "pending")
}

async fn enter(client: &Client, pending: &str, code: &str) -> Response {
    client.post("/login/code", &format!("pending={pending}&code={code}")).await
}

#[tokio::test]
async fn two_factor_needs_a_working_code_and_the_password_to_be_turned_on() {
    let state = with_admin();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    let elsewhere = Client::new(&state, "203.0.113.6").signed_in().await;
    let page = text(owner.post("/account/two-factor/start", "").await).await;
    let secret = hidden(&page, "secret");
    assert!(page.contains("otpauth://totp/Rhino%20Serve:admin%40box.example?secret=") && page.contains("<svg"), "{page}");
    let good = App::new(secret.clone()).code(0);
    for (code, password, why) in [("000000x", "correct+horse", "code is not right"), (good.as_str(), "wrong", "not your password")] {
        let res = owner.post("/account/two-factor/confirm", &format!("secret={secret}&code={code}&password={password}")).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let page = text(res).await;
        assert!(page.contains(why) && hidden(&page, "secret") == secret, "the same key can be tried again");
    }
    assert!(!state.db.two_factor_on(1).unwrap());
    assert_eq!(elsewhere.get("/").await.status(), StatusCode::OK);

    let (_, codes) = turn_on(&owner).await;
    assert_eq!(codes.len(), 10);
    assert_eq!(owner.get("/").await.status(), StatusCode::OK);
    assert_eq!(location(&elsewhere.get("/").await), "/login", "other sessions end");
    // Turning it on twice would replace the key the owner's phone has.
    assert_eq!(owner.post("/account/two-factor/start", "").await.status(), StatusCode::BAD_REQUEST);
    let again = format!("secret={secret}&code={good}&password=correct+horse");
    assert_eq!(owner.post("/account/two-factor/confirm", &again).await.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn sign_in_then_asks_for_a_code_that_works_once() {
    let state = with_admin();
    let (app, _) = turn_on(&Client::new(&state, "203.0.113.5").signed_in().await).await;
    let client = Client::new(&state, "203.0.113.5");
    let step_one = pending(&client).await;
    assert_eq!(client.clone().with("cookie", &format!("rhinoserve_session={step_one}")).get("/").await.status(), StatusCode::SEE_OTHER, "half-way is not in");

    assert_eq!(enter(&client, &step_one, &app.code(0)).await.status(), StatusCode::UNAUTHORIZED, "the code it was turned on with was used");
    let res = enter(&client, &step_one, &app.code(3)).await;
    assert_eq!((res.status(), &res.headers()["cache-control"]), (StatusCode::UNAUTHORIZED, &"no-store".parse().unwrap()), "too far ahead");
    let next = app.code(1);
    let res = enter(&client, &step_one, &next).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(client.clone().with("cookie", &session(&res).unwrap()).get("/").await.status(), StatusCode::OK);
    assert_eq!(enter(&client, &step_one, &next).await.status(), StatusCode::UNAUTHORIZED, "used");
}

#[tokio::test]
async fn the_proof_of_the_password_cannot_be_made_up_or_kept() {
    let state = with_admin();
    let (_, codes) = turn_on(&Client::new(&state, "203.0.113.5").signed_in().await).await;
    let client = Client::new(&state, "203.0.113.5");
    let good = pending(&client).await;
    let (claim, signature) = good.rsplit_once('.').unwrap();
    let later = format!("1.{}.{signature}", util::now() + 9999);
    let other_user = format!("2.{}.{signature}", claim.split_once('.').unwrap().1);
    for bad in ["", "1", "1.2", &format!("{claim}."), &format!("{claim}.sha256="), &later, &other_user] {
        let res = enter(&client, bad, &codes[0]).await;
        assert_eq!((res.status(), session(&res)), (StatusCode::UNAUTHORIZED, None), "{bad}");
    }
    // An expired one that was really signed here.
    let hash = state.db.user_by_id(1).unwrap().unwrap().1;
    let old = format!("1.{}", util::now() - 1);
    let old = format!("{old}.{}", auth::sign_webhook(&state.sign_in_key, format!("{old}.{hash}").as_bytes()));
    assert_eq!(enter(&client, &old, &codes[0]).await.status(), StatusCode::UNAUTHORIZED);
    // A new password ends sign-ins that were half done with the old one.
    state.db.set_password(1, None, &auth::hash_password("something else").unwrap(), None).unwrap();
    assert_eq!(enter(&client, &good, &codes[0]).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(state.db.two_factor(1).unwrap().unwrap().codes_left, 10, "no recovery code was used up");
}

#[tokio::test]
async fn codes_cannot_be_guessed_but_a_recovery_code_still_gets_the_owner_in() {
    let state = with_admin();
    let (app, codes) = turn_on(&Client::new(&state, "203.0.113.5").signed_in().await).await;
    // Someone who has the password tries codes from several addresses.
    for i in 0..10 {
        let attacker = Client::new(&state, &format!("198.51.100.{i}"));
        let step_one = pending(&attacker).await;
        assert_eq!(enter(&attacker, &step_one, "000000").await.status(), StatusCode::UNAUTHORIZED);
    }
    let client = Client::new(&state, "203.0.113.5");
    let step_one = pending(&client).await;
    let res = enter(&client, &step_one, &app.code(1)).await;
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(text(res).await.contains("use a recovery code"));

    // Except from an address with too many wrong attempts. That one is not told to try one.
    let busy = Client::new(&state, "198.51.100.66");
    let from_there = pending(&busy).await;
    let [_, address] = crate::routes::password_limits("admin", "198.51.100.66");
    while state.throttle.attempt(std::slice::from_ref(&address)).is_ok() {}
    for code in [&app.code(1), &codes[4]] {
        let res = enter(&busy, &from_there, code).await;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        let page = text(res).await;
        assert!(page.contains("from your network address. Wait") && !page.contains("or use a recovery code"), "{page}");
    }

    let typed = codes[3].to_lowercase().replace('-', "+");
    assert_eq!(enter(&client, &step_one, &typed).await.status(), StatusCode::SEE_OTHER);
    assert_eq!(enter(&client, &step_one, &typed).await.status(), StatusCode::UNAUTHORIZED, "each works once");
    assert_eq!(enter(&client, &step_one, &app.code(1)).await.status(), StatusCode::SEE_OTHER, "and codes work again");
    let log = state.db.recent_audit(50, None).unwrap();
    assert!(log.iter().any(|e| e.action == "login" && e.detail == "with a recovery code, 9 left"));
}

#[tokio::test]
async fn turning_two_factor_off_or_replacing_codes_needs_the_password() {
    let state = with_admin();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    let (_, old) = turn_on(&owner).await;
    for path in ["/account/two-factor/disable", "/account/two-factor/recovery-codes"] {
        assert_eq!(owner.post(path, "password=wrong").await.status(), StatusCode::BAD_REQUEST, "{path}");
    }
    assert!(state.db.two_factor_on(1).unwrap());
    let new = shown_once(&text(owner.post("/account/two-factor/recovery-codes", "password=correct+horse").await).await);
    let client = Client::new(&state, "203.0.113.6");
    let step_one = pending(&client).await;
    assert_eq!(enter(&client, &step_one, &old[0]).await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(enter(&client, &step_one, &new[0]).await.status(), StatusCode::SEE_OTHER);

    assert_eq!(owner.post("/account/two-factor/disable", "password=correct+horse").await.status(), StatusCode::OK);
    Client::new(&state, "203.0.113.7").signed_in().await;
}

// ---------- API tokens ----------

/// Make a token through the page. Returns a client that sends it.
async fn token(owner: &Client, form: &str) -> (Client, String) {
    let res = owner.post("/account/tokens", &format!("{form}&password=correct+horse")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["cache-control"], "no-store");
    let token = shown_once(&text(res).await).remove(0);
    (Client::new(&owner.state, "192.0.2.1").with("authorization", &format!("Bearer {token}")), token)
}

#[tokio::test]
async fn a_token_is_shown_once_stored_hashed_and_stops_when_revoked() {
    let state = with_admin();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    let (api, secret) = token(&owner, "name=ci&project=&days=90").await;
    assert!(secret.starts_with("rhs_") && secret.len() == 68);
    assert!(!text(owner.get("/account").await).await.contains(&secret));
    let stored: String = state.db.with(|c| Ok(c.query_row("SELECT token_hash FROM api_tokens", (), |r| r.get(0))?)).unwrap();
    assert_eq!(stored, auth::sha256_hex(&secret));

    assert_eq!(api.get("/api/v1/projects").await.status(), StatusCode::OK);
    assert!(state.db.api_tokens(1).unwrap()[0].last_used_at.is_some());
    // It opens the API, not the dashboard: no page, and no making of more tokens.
    assert_eq!(location(&api.get("/").await), "/login");
    assert_eq!(location(&api.post("/account/tokens", "name=x&project=&days=&password=correct+horse").await), "/login");

    // Another user cannot revoke it.
    let other = state.db.create_user("bob", "h").unwrap();
    state.db.create_session(&auth::sha256_hex("bobs"), other, 3600).unwrap();
    let bob = Client::new(&state, "203.0.113.8").with("cookie", "rhinoserve_session=bobs");
    assert_eq!(bob.post("/account/tokens/1/revoke", "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(api.get("/api/v1/projects").await.status(), StatusCode::OK);

    assert_eq!(owner.post("/account/tokens/1/revoke", "").await.status(), StatusCode::OK);
    let res = api.get("/api/v1/projects").await;
    assert_eq!((res.status(), res.headers()["www-authenticate"].to_str().unwrap()), (StatusCode::UNAUTHORIZED, "Bearer"));
    assert!(text(res).await.contains("expired or revoked"));
    let log = state.db.recent_audit(50, None).unwrap();
    assert!(log.iter().any(|e| e.action == "token.create") && log.iter().any(|e| e.action == "token.revoke"));
    assert!(log.iter().all(|e| !format!("{e:?}").contains(&secret)));
}

#[tokio::test]
async fn unclear_choices_make_no_token() {
    let state = with_admin();
    let p = state.db.create_project("api", "/r", "main").unwrap();
    let preview = state.db.create_preview(p, "api-x", "/r", "x").unwrap();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    for form in ["name=&project=&days=", "name=a&project=999&days=", "name=a&project=x&days=", "name=a&project=&days=x", "name=a&project=&days=-1", "name=a%0Ab&project=&days=", &format!("name={}&project=&days=", "a".repeat(41)), &format!("name=a&project={preview}&days=")] {
        assert_eq!(owner.post("/account/tokens", &format!("{form}&password=correct+horse")).await.status(), StatusCode::BAD_REQUEST, "{form}");
    }
    assert!(state.db.api_tokens(1).unwrap().is_empty());
}

#[tokio::test]
async fn a_stolen_session_cannot_make_itself_a_token() {
    let state = with_admin();
    let thief = Client::new(&state, "203.0.113.5").signed_in().await;
    let res = thief.post("/account/tokens", "name=ci&project=&days=&password=guess").await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(text(res).await.contains("not your password"));
    assert_eq!(thief.post("/account/tokens", "name=ci&project=&days=").await.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(state.db.api_tokens(1).unwrap().is_empty());
    assert!(text(thief.get("/account").await).await.contains("id=\"tw\" type=\"password\""), "the form asks for it");
}

#[tokio::test]
async fn a_bad_token_is_refused_even_with_a_good_session() {
    let state = with_admin();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    for bad in ["Bearer", "Bearer ", "Bearer rhs_wrong", "bearer x"] {
        assert_eq!(owner.clone().with("authorization", bad).get("/api/v1/projects").await.status(), StatusCode::UNAUTHORIZED, "{bad}");
    }
    // Otherwise this would be a way around the cross-site check.
    let p = state.db.create_project("api", "/r", "main").unwrap();
    let cross_site = owner.with("authorization", "Bearer x").with("origin", "https://evil.example");
    assert_eq!(cross_site.post(&format!("/api/v1/projects/{p}/deploy"), "").await.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(cross_site.post(&format!("/projects/{p}/delete"), "").await.status(), StatusCode::FORBIDDEN, "and only the API looks at tokens");
    assert!(state.db.get_project(p).unwrap().is_some());
}

#[tokio::test]
async fn an_expired_token_is_refused() {
    let state = with_admin();
    let hash = state.db.user_by_id(1).unwrap().unwrap().1;
    state.db.create_api_token(1, &hash, "old", &auth::sha256_hex("rhs_old"), None, Some(util::now() - 1)).unwrap();
    assert_eq!(Client::new(&state, "192.0.2.1").with("authorization", "Bearer rhs_old").get("/api/v1/projects").await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_token_for_one_project_reaches_only_that_project() {
    let state = with_admin();
    let (mine, other) = (state.db.create_project("mine", "/r", "main").unwrap(), state.db.create_project("other", "/r", "main").unwrap());
    let preview = state.db.create_preview(mine, "mine-x", "/r", "x").unwrap();
    let deploys = [mine, preview, other].map(|p| state.db.create_deploy(p, "main", "manual").unwrap());
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    let (api, _) = token(&owner, &format!("name=ci&project={mine}&days=")).await;

    for (path, _, methods) in routes().into_iter().filter(|(_, r, _)| r.starts_with("/api/") && !PUBLIC.contains(&r.as_str())) {
        let route = path;
        for method in methods {
            let about_a_project = route.starts_with("/api/v1/projects/1") || route.starts_with("/api/v1/deploys/1");
            let status = api.send(method, &route, "").await.status();
            if route == "/api/v1/projects" || about_a_project {
                assert_ne!(status, StatusCode::FORBIDDEN, "{method} {route}");
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {route} is about the whole server");
            }
            if about_a_project && !route.contains("deploys") {
                for id in [other, 999] {
                    let foreign = route.replacen("/projects/1", &format!("/projects/{id}"), 1);
                    assert_eq!(api.send(method, &foreign, "").await.status(), StatusCode::FORBIDDEN, "{method} {foreign}");
                }
            }
        }
    }
    assert_eq!(api.get(&format!("/api/v1/projects/{preview}")).await.status(), StatusCode::OK, "its previews belong to it");
    for (deploy, want) in deploys.into_iter().zip([StatusCode::OK, StatusCode::OK, StatusCode::FORBIDDEN]) {
        assert_eq!(api.get(&format!("/api/v1/deploys/{deploy}")).await.status(), want);
    }
    assert_eq!(api.get("/api/v1/deploys/999").await.status(), StatusCode::FORBIDDEN);

    let list: serde_json::Value = serde_json::from_str(&text(api.get("/api/v1/projects").await).await).unwrap();
    let names: Vec<_> = list.as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["mine", "mine-x"]);

    // The audit log says which token acted.
    assert_eq!(api.post(&format!("/api/v1/projects/{mine}/deploy"), "").await.status(), StatusCode::OK);
    let log = state.db.recent_audit(10, None).unwrap();
    assert!(log.iter().any(|e| e.action == "deploy.trigger" && e.actor == "token ci #1 (admin)"), "{log:?}");

    // With the project gone, so is the token: it must not turn into one for everything.
    state.db.delete_project(mine).unwrap();
    assert_eq!(api.get("/api/v1/projects").await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn repository_addresses_with_a_password_are_refused_and_old_ones_hidden() {
    let state = with_admin();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    for (name, password) in [("api", "s3cret"), ("api", "s3%2Fcret"), ("api", "p%40s3%2Fcret"), ("not+a+name", "s3%2Fcret")] {
        let res = owner.post("/projects", &format!("name={name}&repo_url=https%3A%2F%2Fbob%3A{password}%40github.com%2Fa%2Fb&branch=main")).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let page = text(res).await;
        assert!(page.contains("git@host:owner/repo.git") || name != "api", "{page}");
        assert!(!page.contains("cret") && !page.contains("bob"), "{page}");
    }
    assert!(state.db.list_projects().unwrap().is_empty());
    // Any other address is still there to be corrected.
    let page = text(owner.post("/projects", "name=not+a+name&repo_url=https%3A%2F%2Fgithub.com%2Fa%2Fb&branch=main").await).await;
    assert!(page.contains("https://github.com/a/b"), "{page}");

    // Saved by an older version.
    let p = state.db.create_project("old", "https://bob:s3cret@github.com/a/b", "main").unwrap();
    for path in ["/".to_string(), format!("/projects/{p}"), "/api/v1/projects".into(), format!("/api/v1/projects/{p}")] {
        let page = text(owner.get(&path).await).await;
        assert!(page.contains("old") && !page.contains("s3cret"), "{path}");
    }
}

/// A git server that wants a password. Returns an address on it with a token as the user name, as an
/// older version could have saved it.
fn private_repository() -> String {
    use std::io::{Read, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut connection in server.incoming().flatten() {
            let _ = connection.read(&mut [0; 4096]);
            let _ = connection.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"git\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    format!("http://ghp_canary@127.0.0.1:{port}/a/b")
}

#[tokio::test]
async fn what_git_says_about_an_old_address_does_not_show_its_token() {
    let state = with_admin();
    let p = state.db.create_project("old", &private_repository(), "main").unwrap();
    let deploy = crate::deploy::trigger(&state, p, "manual").await.unwrap();
    while !state.deploy_tasks.lock().unwrap().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    let log = text(owner.get(&format!("/projects/{p}/deploys/{deploy}/log")).await).await;
    assert!(log.contains("could not read Password for") && log.contains("***@127.0.0.1"), "{log}");
    assert!(!log.contains("ghp_canary"), "{log}");

    let Err(error) = crate::sources::look(&state, &state.db.get_project(p).unwrap().unwrap()).await else { panic!("it was let in") };
    let error = format!("{error:#}");
    assert!(error.contains("asks for a password") && error.contains("***@127.0.0.1") && !error.contains("ghp_canary"), "{error}");
}

// ---------- damaged secrets ----------

#[tokio::test]
async fn a_project_with_a_damaged_secret_fails_clearly_and_the_others_work() {
    let state = with_admin();
    let (broken, good) = (state.db.create_project("broken", "/r", "main").unwrap(), state.db.create_project("good", "/r", "main").unwrap());
    state.db.set_webhook_secret(broken, "hook").unwrap();
    state.db.with(|c| Ok(c.execute("UPDATE projects SET env = 'rhs:v1:00' WHERE id = ?1", [broken])?)).unwrap();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;

    let dashboard = text(owner.get("/").await).await;
    assert!(dashboard.contains("broken") && dashboard.contains("good"));
    assert_eq!(owner.get(&format!("/projects/{good}")).await.status(), StatusCode::OK);
    for (method, path) in [("GET", ""), ("POST", "/deploy"), ("POST", "/rollback/1")] {
        let res = owner.send(method, &format!("/projects/{broken}{path}"), "").await;
        assert!(res.status().is_server_error() || path.starts_with("/rollback"), "{path}: {}", res.status());
        let page = text(res).await;
        assert!(page.contains(&format!("the variables of project {broken} cannot be read")) && page.contains("rhinoserve key clear-unreadable"), "{path}: {page}");
    }
    assert!(text(owner.post(&format!("/api/v1/projects/{broken}/deploy"), "").await).await.contains("cannot be read"));
    assert!(state.db.list_deploys(broken, 10).unwrap().is_empty());
    assert_eq!(owner.post("/projects/999/deploy", "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(owner.post("/api/v1/projects/999/deploy", "").await.status(), StatusCode::NOT_FOUND);

    // Nothing is saved over it, and no app starts without its variables.
    let stored = || state.db.with(|c| Ok(c.query_row("SELECT env FROM projects WHERE id = ?1", [broken], |r| r.get::<String>(0))?)).unwrap();
    assert!(owner.post(&format!("/projects/{broken}/settings"), "branch=main&env=A%3D1").await.status().is_server_error());
    assert_eq!(stored(), "rhs:v1:00");
    let listed = state.db.list_projects().unwrap().into_iter().find(|p| p.id == broken).unwrap();
    assert!(crate::deploy::effective_env(&state, &listed).unwrap_err().to_string().contains("cannot be read"));

    // At a start the others come up, and this one says why it did not.
    let plan = r#"{"stack":"static","install":null,"build":[],"run":{"kind":"static","dir":".","spa":false},"health":null}"#;
    let live = [broken, good].map(|p| {
        let d = state.db.create_deploy(p, "main", "manual").unwrap();
        state.db.set_deploy_plan(d, plan).unwrap();
        state.db.promote_deploy(p, d).unwrap();
        std::fs::create_dir_all(state.paths.release_dir(p, d)).unwrap();
        std::fs::write(state.paths.release_dir(p, d).join("index.html"), "hi").unwrap();
        d
    });
    crate::deploy::reconcile(&state).await;
    let error = || state.db.get_deploy(live[0]).unwrap().unwrap().error;
    for _ in 0..500 {
        if state.proxy.upstream_of(good).is_some() && error().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(state.proxy.upstream_of(good).is_some() && state.proxy.upstream_of(broken).is_none());
    assert!(error().unwrap().contains("the variables of project"), "{:?}", error());

    // Strangers learn nothing about it, not even that it exists. (`hooks.rs` tests signed requests.)
    let stranger = Client::new(&state, "198.51.100.9");
    let [known, unknown] = [stranger.post(&format!("/hooks/github/{broken}"), "{}").await, stranger.post("/hooks/github/999", "{}").await];
    assert_eq!((known.status(), unknown.status()), (StatusCode::UNAUTHORIZED, StatusCode::UNAUTHORIZED));
    assert_eq!(text(known).await, text(unknown).await);
}

/// A webhook receiver. Returns its address and the requests it gets, headers and all.
fn receiver() -> (String, std::sync::mpsc::Receiver<String>) {
    use std::io::{Read, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/hook", server.local_addr().unwrap());
    let (got, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut connection in server.incoming().flatten() {
            let (mut request, mut part) = (String::new(), [0; 4096]);
            // The body is one JSON object, and nothing in the headers ends like one.
            while !request.ends_with('}') {
                let n = connection.read(&mut part).unwrap();
                assert!(n > 0, "the request ended early: {request}");
                request.push_str(std::str::from_utf8(&part[..n]).unwrap());
            }
            let _ = connection.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = got.send(request);
        }
    });
    (address, requests)
}

#[tokio::test]
async fn a_project_with_a_damaged_secret_is_cleaned_up_at_the_start_and_can_be_deleted() {
    let state = with_admin();
    let (broken, good) = (state.db.create_project("broken", "/r", "main").unwrap(), state.db.create_project("good", "/r", "main").unwrap());
    let preview = state.db.create_preview(broken, "broken-x", "/r", "x").unwrap();
    // More deploys than logs are kept for, and then one that was being built when the server stopped.
    let deploys: Vec<i64> = (0..12).map(|_| state.db.create_deploy(broken, "main", "manual").unwrap()).collect();
    for d in &deploys {
        rhinoserve_run::exec::append_log(&state.paths.build_log(broken, *d), "built");
        state.db.fail_deploy(*d, "x").unwrap();
    }
    let interrupted = state.db.create_deploy(broken, "main", "manual").unwrap();
    state.db.set_deploy_status(interrupted, rhinoserve_core::models::status::BUILDING).unwrap();
    std::fs::create_dir_all(state.paths.release_dir(broken, interrupted)).unwrap();
    state.db.with(|c| Ok(c.execute("UPDATE projects SET env = 'rhs:v1:00' WHERE id = ?1", [broken])?)).unwrap();
    let (address, requests) = receiver();
    state.db.set_setting(crate::alerts::K_URL, &address).unwrap();
    state.db.set_setting(crate::alerts::K_SECRET, "s").unwrap();

    crate::deploy::reconcile(&state).await;
    let told = tokio::task::spawn_blocking(move || requests.recv_timeout(std::time::Duration::from_secs(10))).await.unwrap().unwrap();
    assert!(told.contains("deploy.failed") && told.contains(r#""project":"broken""#), "{told}");
    let left = || (state.paths.build_log(broken, deploys[0]).exists(), state.paths.release_dir(broken, interrupted).exists());
    for _ in 0..500 {
        if left() == (false, false) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(left(), (false, false), "the oldest log, and the files of the interrupted deploy");

    // A token for another project is not told that this one exists, let alone what is wrong with it.
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    let (api, _) = token(&owner, &format!("name=ci&project={good}&days=")).await;
    for path in [format!("/api/v1/projects/{broken}"), format!("/api/v1/deploys/{interrupted}")] {
        let res = api.get(&path).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{path}: {}", text(res).await);
    }

    let path = format!("/projects/{broken}");
    let page = text(owner.get(&path).await).await;
    assert!(page.contains(&format!("action=\"{path}/delete\"")), "its page has the button");
    assert!(page.contains("also deletes its branch previews") && !page.contains("/stop"), "nothing of it runs: {page}");

    // It can be stopped as well, which needs none of its secrets.
    state.db.promote_deploy(broken, interrupted).unwrap();
    state.proxy.set_upstream(broken, Some(rhinoserve_proxy::Upstream::new(interrupted, 1)), None);
    assert!(text(owner.get(&path).await).await.contains(&format!("action=\"{path}/stop\"")));
    assert_eq!(owner.post(&format!("{path}/stop"), "").await.status(), StatusCode::SEE_OTHER);
    assert!(state.proxy.upstream_of(broken).is_none() && state.db.get_deploy(interrupted).unwrap().unwrap().stopped_on_purpose());
    let again = owner.post(&format!("{path}/stop"), "").await;
    assert_eq!(again.status(), StatusCode::BAD_REQUEST);
    assert!(text(again).await.contains("only a running project can be stopped"));
    let res = owner.post(&format!("{path}/delete"), "").await;
    assert_eq!((res.status(), location(&res)), (StatusCode::SEE_OTHER, "/"));
    assert_eq!(state.db.list_projects().unwrap().iter().map(|p| p.id).collect::<Vec<_>>(), [good]);
    for gone in [broken, preview] {
        assert!(!state.paths.project_dir(gone).exists());
    }
    assert!(state.db.recent_audit(5, None).unwrap().iter().any(|e| e.action == "project.delete" && e.target == "broken" && e.detail.is_empty()));
}

#[tokio::test]
async fn without_a_signing_key_nothing_is_sent_until_there_is_a_new_one() {
    let state = with_admin();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    let (address, requests) = receiver();
    state.db.set_setting(crate::alerts::K_URL, &address).unwrap(); // what `key clear-unreadable` leaves of a damaged key

    let alert = state.db.open_alert("disk_high", "host", None, "Disk use is at 97%").unwrap().unwrap();
    crate::alerts::notify(&state, crate::alerts::Event::Firing(&alert));
    let page = text(owner.get("/alerts").await).await;
    assert!(page.contains("Disk use is at 97%") && page.contains("but not sent: there is no secret to sign them with") && page.contains("Regenerate secret</button>"), "{page}");
    let res = owner.post("/alerts/test", "").await;
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    assert!(text(res).await.contains("Delivery failed: there is no secret"));

    owner.post("/alerts/secret", "").await;
    assert!(!text(owner.get("/alerts").await).await.contains("but not sent"));
    assert_eq!(owner.post("/alerts/test", "").await.status(), StatusCode::OK);
    let first = requests.recv().unwrap();
    assert!(first.contains("alert.test"), "the first thing it ever got: {first}");
    let (headers, body) = first.split_once("\r\n\r\n").unwrap();
    let signature = headers.lines().find_map(|l| l.strip_prefix("X-Rhinoserve-Signature-256: ")).unwrap();
    assert!(auth::verify_webhook(&state.db.get_setting(crate::alerts::K_SECRET).unwrap().unwrap(), body.as_bytes(), signature));
}

#[tokio::test]
async fn the_alerts_page_works_with_a_damaged_webhook_address_and_says_so() {
    let state = with_admin();
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    state.db.open_alert("disk_high", "host", None, "Disk use is at 97%").unwrap();
    state.db.set_setting(crate::alerts::K_URL, "https://hooks.example/x").unwrap();
    state.db.with(|c| Ok(c.execute("UPDATE settings SET value = 'rhs:v1:00' WHERE key = ?1", [crate::alerts::K_URL])?)).unwrap();

    let res = owner.get("/alerts").await;
    assert_eq!(res.status(), StatusCode::OK);
    let page = text(res).await;
    assert!(page.contains("Disk use is at 97%") && page.contains("but not sent: the setting alert_webhook_url cannot be read"), "{page}");
    assert!(text(owner.get("/api/v1/alerts").await).await.contains(r#""webhook_configured":true"#));
    assert!(text(owner.post("/alerts/test", "").await).await.contains("Delivery failed: the setting alert_webhook_url"));

    // Limits can still be changed, but the damaged address is not written over.
    let limits = "cpu_pct=80&mem_pct=80&disk_pct=80&down_checks=3";
    assert_eq!(owner.post("/alerts/settings", &format!("webhook_url=&{limits}")).await.status(), StatusCode::SEE_OTHER);
    assert!(owner.post("/alerts/settings", &format!("webhook_url=https%3A%2F%2Fnew.example&{limits}")).await.status().is_server_error());
    let stored: String = state.db.with(|c| Ok(c.query_row("SELECT value FROM settings WHERE key = ?1", [crate::alerts::K_URL], |r| r.get(0))?)).unwrap();
    assert_eq!(stored, "rhs:v1:00");

    // With the key damaged instead, no new address is saved that could not be signed for.
    state.db.delete_setting(crate::alerts::K_URL).unwrap();
    state.db.set_setting(crate::alerts::K_SECRET, "s").unwrap();
    state.db.with(|c| Ok(c.execute("UPDATE settings SET value = 'rhs:v1:00' WHERE key = ?1", [crate::alerts::K_SECRET])?)).unwrap();
    assert!(owner.post("/alerts/settings", &format!("webhook_url=https%3A%2F%2Fnew.example&{limits}")).await.status().is_server_error());
    assert_eq!(state.db.get_setting(crate::alerts::K_URL).unwrap(), None);
}

/// The core encrypts settings by name, and the names are chosen here: renaming one on this side
/// alone would quietly store it in plain text.
#[test]
fn the_alert_address_and_key_are_settings_the_core_encrypts() {
    for name in [crate::alerts::K_URL, crate::alerts::K_SECRET] {
        assert!(rhinoserve_core::secrets::SECRET_SETTINGS.contains(&name), "{name}");
    }
}
