//! The first visit, tested through the real router: what a stranger, an owner with the link and an
//! owner who comes back later get.

use crate::auth_tests::{Client, PASSWORD, location, session, text, with_admin};
use crate::https::{FakeHost, Host};
use crate::state::{AppState, test_state, test_state_after_restart, test_state_with_host};
use axum::http::StatusCode;
use rhinoserve_core::auth::sha256_hex;
use rhinoserve_core::store::SETUP_STEP;

const CODE: &str = "0123456789abcdef";

fn form(code: &str) -> String {
    format!("code={code}&username=owner&password=correct+horse&repeat=correct+horse")
}

fn with_link(state: &AppState) -> Client {
    assert!(state.db.set_setup_link(&sha256_hex(CODE), 60).unwrap());
    Client::new(state, "203.0.113.5")
}

/// The owner, just after making the account.
async fn owner_of(state: &AppState) -> Client {
    let client = with_link(state);
    let res = client.post("/setup", &form(CODE)).await;
    assert_eq!((res.status(), location(&res)), (StatusCode::SEE_OTHER, "/setup"));
    client.with("cookie", &session(&res).expect("signed in"))
}

/// A port that Caddy could have. Not 443: on Linux only root may listen there.
fn free_port() -> u16 {
    std::net::TcpListener::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port()
}

fn stored(state: &AppState) -> Option<String> {
    state.db.get_setting(SETUP_STEP).unwrap()
}

#[tokio::test]
async fn the_link_makes_an_owner_once_and_signs_them_in() {
    let state = test_state();
    let visitor = with_link(&state);
    let page = visitor.get("/setup").await;
    assert_eq!((page.status(), page.headers()["cache-control"].to_str().unwrap()), (StatusCode::OK, "no-store"));
    assert!(!text(page).await.contains(CODE));
    assert!(state.db.setup_link_fits(&sha256_hex(CODE)).unwrap(), "looking at the page, as a link preview does, uses nothing up");

    // The whole link, as it was pasted.
    let res = visitor.post("/setup", &form(&format!("http%3A%2F%2Flocalhost%3A8080%2Fsetup%23{CODE}"))).await;
    assert_eq!((res.status(), location(&res)), (StatusCode::SEE_OTHER, "/setup"));
    let owner = visitor.clone().with("cookie", &session(&res).unwrap());
    assert!(text(owner.get("/setup").await).await.contains("A domain and HTTPS for this dashboard"));
    assert!(text(owner.get("/audit").await).await.contains("setup.owner"));

    let again = visitor.post("/setup", &form(CODE)).await;
    assert_eq!((again.status(), session(&again)), (StatusCode::GONE, None));
    assert_eq!(location(&visitor.get("/setup").await), "/login");
    assert_eq!(state.db.user_count().unwrap(), 1);
}

#[tokio::test]
async fn a_wrong_expired_or_replaced_link_gets_the_same_answer_and_is_not_repeated() {
    let state = test_state();
    let visitor = Client::new(&state, "203.0.113.5");
    let mut answers = Vec::new();
    for (stored, ttl) in [(None, 0), (Some("another"), 60), (Some(CODE), -1)] {
        if let Some(code) = stored {
            state.db.set_setup_link(&sha256_hex(code), ttl).unwrap();
        }
        let res = visitor.post("/setup", &form(CODE)).await;
        assert_eq!((res.status(), session(&res)), (StatusCode::GONE, None));
        answers.push(text(res).await);
    }
    assert!(answers[0].contains("rhinoserve setup-link") && !answers[0].contains(CODE) && !answers[0].contains("correct horse"));
    assert!(answers.iter().all(|a| *a == answers[0]));
    assert_eq!((state.db.user_count().unwrap(), stored(&state)), (0, None));
}

#[tokio::test]
async fn guessing_codes_is_limited_per_address() {
    let state = test_state();
    let owner = with_link(&state);
    let guesser = Client::new(&state, "198.51.100.66");
    for _ in 0..10 {
        assert_eq!(guesser.post("/setup", &form("guess")).await.status(), StatusCode::GONE);
    }
    assert_eq!(guesser.post("/setup", &form(CODE)).await.status(), StatusCode::TOO_MANY_REQUESTS, "the right guess no longer helps");
    // Somebody else's guesses are not the owner's, and neither are the owner's own typing mistakes.
    for _ in 0..12 {
        let res = owner.post("/setup", &format!("code={CODE}&username=owner&password=correct+horse&repeat=other")).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(owner.post("/setup", &form(CODE)).await.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_mistake_in_the_form_does_not_use_the_link_up() {
    let state = test_state();
    let visitor = with_link(&state);
    for (bad, why) in [
        ("username=owner&password=correct+horse&repeat=wrong", "not the same"),
        ("username=owner&password=short&repeat=short", "at least 8"),
        ("username=a+b&password=correct+horse&repeat=correct+horse", "without spaces"),
    ] {
        let res = visitor.post("/setup", &format!("code={CODE}&{bad}")).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let page = text(res).await;
        assert!(page.contains(why) && page.contains(CODE), "the code stays in the form: {page}");
        assert!(!page.contains("correct horse"));
    }
    assert_eq!(visitor.post("/setup", &form(CODE)).await.status(), StatusCode::SEE_OTHER);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_people_with_the_same_link_do_not_both_become_owner() {
    let state = test_state();
    with_link(&state);
    let claims: Vec<_> = (0..4)
        .map(|i| {
            let client = Client::new(&state, &format!("203.0.113.{i}"));
            tokio::spawn(async move { client.post("/setup", &form(CODE).replace("owner", &format!("owner{i}"))).await.status() })
        })
        .collect();
    let mut owners = 0;
    for claim in claims {
        owners += usize::from(claim.await.unwrap() == StatusCode::SEE_OTHER);
    }
    assert_eq!((owners, state.db.user_count().unwrap()), (1, 1));
}

#[tokio::test]
async fn a_server_that_has_an_owner_is_not_pushed_into_the_setup() {
    let state = with_admin();
    assert!(!state.db.set_setup_link(&sha256_hex(CODE), 60).unwrap());
    let owner = Client::new(&state, "203.0.113.5").signed_in().await;
    assert_eq!(location(&owner.get("/setup").await), "/");
    assert!(!text(owner.get("/").await).await.contains("Finish setting up"));
    // And nothing of it can be used on the side, such as having the recovery key shown.
    for path in ["/setup/key", "/setup/key/saved", "/setup/skip", "/setup/finish", "/setup/domain", "/setup/project", "/setup/database", "/setup/deploy"] {
        let res = owner.post(path, "password=correct+horse&step=key&mode=internal&domain=a.example.com&url=x").await;
        assert_eq!((res.status(), location(&res)), (StatusCode::SEE_OTHER, "/"), "{path}");
    }
    assert!(state.db.list_projects().unwrap().is_empty() && stored(&state).is_none());
}

#[tokio::test]
async fn the_setup_goes_on_where_it_was_after_a_restart_and_ends_when_it_is_closed() {
    let state = test_state();
    let owner = owner_of(&state).await;
    for (step, next) in [("domain", "Save your recovery key"), ("key", "Your first project"), ("project", "Add a project first")] {
        assert_eq!(location(&owner.post("/setup/skip", &format!("step={step}")).await), "/setup");
        assert!(text(owner.get("/setup").await).await.contains(next), "after {step}");
    }
    let after = test_state_after_restart(&state);
    let owner = Client { state: after.clone(), ..owner };
    assert!(text(owner.get("/setup").await).await.contains("Add a project first"));
    assert!(text(owner.get("/").await).await.contains("Finish setting up"));
    assert!(text(owner.get("/setup?step=domain").await).await.contains("Turn on HTTPS"), "earlier steps can be looked at again");
    assert!(text(owner.get("/setup").await).await.contains("Add a project first"), "without going back to them");

    assert_eq!(location(&owner.post("/setup/finish", "").await), "/");
    assert_eq!(location(&owner.get("/setup").await), "/");
    assert!(!text(owner.get("/").await).await.contains("Finish setting up"));
}

#[tokio::test]
async fn the_domain_step_turns_https_on_and_a_failure_is_shown_with_what_was_typed() {
    for works in [true, false] {
        let tls = free_port();
        let state = test_state_with_host(Host::Fake(FakeHost { ports: (0, tls), no_dns: (!works).into(), ..Default::default() }));
        let owner = owner_of(&state).await;
        let res = owner.post("/setup/domain", "domain=dash.example.com&mode=cloudflare&email=me%40example.com").await;
        assert_eq!(location(&res), "/setup");
        let mut page = text(owner.get("/setup").await).await;
        for _ in 0..200 {
            if !page.contains("http-equiv=\"refresh\"") {
                break;
            }
            assert!(page.contains("The page refreshes by itself"));
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            page = text(owner.get("/setup").await).await;
        }
        if works {
            assert!(page.contains(&format!("https://dash.example.com:{tls}")) && page.contains("own address"), "{page}");
            assert_eq!(location(&owner.post("/setup/skip", "step=domain").await), "/setup");
        } else {
            assert!(page.contains("That did not work") && page.contains("dash.example.com does not") && page.contains("value=\"dash.example.com\""), "{page}");
            assert!(page.contains("value=\"cloudflare\" checked") && page.contains("me@example.com"), "what was chosen is still there: {page}");
        }
    }
    let state = test_state();
    let owner = owner_of(&state).await;
    for bad in ["domain=dash&mode=letsencrypt", "domain=dash.example.com&mode=other"] {
        assert_eq!(owner.post("/setup/domain", bad).await.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn the_recovery_key_takes_the_password_and_has_to_be_confirmed() {
    let state = test_state();
    let owner = owner_of(&state).await;
    let key = state.db.recovery_key().unwrap();
    let wrong = owner.post("/setup/key", "password=guess").await;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    assert!(!text(wrong).await.contains(&key));
    let shown = owner.post("/setup/key", &format!("password={}", PASSWORD.replace(' ', "+"))).await;
    assert_eq!(shown.headers()["cache-control"], "no-store");
    assert!(text(shown).await.contains(&key));
    assert!(!text(owner.get("/setup?step=key").await).await.contains(&key), "only in answer to the password");
    assert!(!text(owner.get("/audit").await).await.contains(&key));

    let unconfirmed = owner.post("/setup/key/saved", "").await;
    assert_eq!(unconfirmed.status(), StatusCode::BAD_REQUEST);
    assert!(text(unconfirmed).await.contains("tick the box"));
    assert_eq!(location(&owner.post("/setup/key/saved", "saved=yes").await), "/setup");
    assert!(text(owner.get("/setup?step=key").await).await.contains("You said that you saved it"));
}

#[tokio::test]
async fn an_app_without_a_domain_gets_a_port_and_the_last_step_links_to_it() {
    let state = crate::state::test_state_with_proxy("127.0.0.1:8000".parse().unwrap());
    let mut owner = owner_of(&state).await;
    assert_eq!(location(&owner.post("/setup/project", "name=api&branch=main&repo_url=%2Fr").await), "/setup");
    let p = state.db.list_projects().unwrap().remove(0);
    let port = p.public_port.expect("a port was opened");
    assert!(state.public_ports.is_open(port, p.id));
    let deploy = state.db.create_deploy(p.id, "main", "manual").unwrap();
    state.db.set_deploy_process(deploy, 41234, None).unwrap();
    state.db.promote_deploy(p.id, deploy).unwrap();
    owner.headers[0].1 = "box.example:8080".into();
    let page = text(owner.get("/setup?step=deploy").await).await;
    assert!(page.contains("api is running") && page.contains(&format!("href=\"http://box.example:{port}\"")), "{page}");
    assert!(!page.contains("41234"), "the app's own port is not for visitors");

    crate::ports::change(&state, p.id, None).await.unwrap();
    let page = text(owner.get("/setup?step=deploy").await).await;
    assert!(page.contains("Visitors cannot reach it yet"), "{page}");
}

#[tokio::test]
async fn a_project_with_its_domain_and_database() {
    let state = test_state();
    let owner = owner_of(&state).await;
    // A bad domain leaves no project behind, and a password in the address is not sent back.
    for (bad, why) in [
        ("name=api&branch=main&repo_url=%2Fr&domain=not+a+domain", "not a valid domain"),
        ("name=API&branch=main&repo_url=%2Fr", "name must be 1 to 40"),
        ("name=api&branch=main&repo_url=https%3A%2F%2Fu%3As3cret%40host%2Fr", "must not contain a password"),
    ] {
        let res = owner.post("/setup/project", bad).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let page = text(res).await;
        assert!(page.contains(why) && !page.contains("s3cret"), "{page}");
        assert!(state.db.list_projects().unwrap().is_empty());
    }
    let res = owner.post("/setup/project", "name=api&branch=main&repo_url=%2Fr&domain=API.example.com").await;
    assert_eq!(location(&res), "/setup");
    let p = state.db.list_projects().unwrap().remove(0);
    assert_eq!(state.db.project_domains(p.id).unwrap(), ["api.example.com"]);

    state.db.update_project_settings(p.id, "main", "A=1\nDATABASE_URL=old").unwrap();
    let env = |state: &AppState| state.db.get_project(p.id).unwrap().unwrap().env;
    let url = "postgresql%3A%2F%2Fu%3As3cret%40127.0.0.1%3A5432%2Fapp";
    // Inside the server: not tried, not saved, not repeated.
    let res = owner.post("/setup/database", &format!("url={url}&action=check")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let page = text(res).await;
    assert!(page.contains("No database server with a public address") && !page.contains("s3cret"), "{page}");
    assert_eq!(env(&state), "A=1\nDATABASE_URL=old");
    for bad in ["hello", "postgresql%3A%2F%2Fu%3Ap%40h%2Fd%0AEVIL%3D1", ""] {
        assert_eq!(owner.post("/setup/database", &format!("url={bad}&action=save")).await.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(location(&owner.post("/setup/database", &format!("url={url}&action=save")).await), "/setup");
    assert_eq!(env(&state), "A=1\nDATABASE_URL=postgresql://u:s3cret@127.0.0.1:5432/app");
    for page in ["/setup?step=database", "/setup", "/audit"] {
        assert!(!text(owner.get(page).await).await.contains("s3cret"), "{page}");
    }
    assert!(text(owner.get("/setup").await).await.contains("Deploy api"));
}

#[tokio::test]
async fn trying_databases_is_limited() {
    let state = test_state();
    let owner = owner_of(&state).await;
    state.db.create_project("api", "/r", "main").unwrap();
    for _ in 0..10 {
        assert_eq!(owner.post("/setup/database", "url=postgresql%3A%2F%2Fu%3Ap%40127.0.0.1%2Fd").await.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(owner.post("/setup/database", "url=postgresql%3A%2F%2Fu%3Ap%40127.0.0.1%2Fd").await.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_page_that_asks_for_a_secret_says_so_when_the_connection_is_open() {
    let warning = "This connection is not encrypted.";
    let state = test_state();
    let warned = |host: &str, peer: &str, https: bool, path: &'static str| {
        let mut client = Client::new(&state, peer);
        client.headers[0].1 = host.into();
        if https {
            client = client.with("x-forwarded-proto", "https");
        }
        async move { text(client.get(path).await).await.contains(warning) }
    };
    assert!(warned("198.51.100.7:8080", "203.0.113.5", false, "/setup").await);
    assert!(warned("dash.example.com", "203.0.113.5", false, "/login").await);
    assert!(!warned("localhost:8080", "127.0.0.1", false, "/setup").await, "through the SSH tunnel");
    assert!(!warned("[::1]:8080", "::1", false, "/setup").await);
    assert!(!warned("dash.example.com", "127.0.0.1", true, "/setup").await, "through our own proxy");
    assert!(warned("dash.example.com", "203.0.113.5", true, "/setup").await, "anyone can send that header");

    let owner = owner_of(&state).await;
    state.db.create_project("api", "/r", "main").unwrap();
    for path in ["/setup?step=key", "/setup?step=database", "/account"] {
        assert!(text(owner.get(path).await).await.contains(warning), "{path}");
    }
    assert!(!text(owner.get("/audit").await).await.contains(warning), "nothing secret is typed there");
}

#[tokio::test]
async fn the_webhook_address_is_the_one_other_machines_can_use() {
    let state = with_admin();
    let p = state.db.create_project("api", "/r", "main").unwrap();
    state.db.set_webhook_secret(p, "s").unwrap();
    let owner = Client::new(&state, "127.0.0.1").signed_in().await;
    let shown = |client: Client| async move {
        let page = text(client.get("/projects/1").await).await;
        page.split("id=\"webhook-url\">").nth(1).expect("a webhook").split('<').next().unwrap().to_string()
    };
    assert_eq!(shown(owner.clone()).await, "http://box.example/hooks/github/1");
    let unreachable = |client: Client| async move { text(client.get("/projects/1").await).await.contains("Your Git host cannot reach this address") };
    assert!(!unreachable(owner.clone()).await);
    let mut tunnel = owner.clone();
    tunnel.headers[0].1 = "localhost:8080".into();
    assert!(unreachable(tunnel).await);
    assert_eq!(shown(owner.clone().with("x-forwarded-proto", "https")).await, "https://box.example/hooks/github/1");

    // Given a name with HTTPS, that is the address, even for someone looking through a tunnel.
    let tls = free_port();
    let state = test_state_with_host(Host::Fake(FakeHost { ports: (0, tls), ..Default::default() }));
    let mut owner = owner_of(&state).await;
    let p = state.db.create_project("api", "/r", "main").unwrap();
    state.db.set_webhook_secret(p, "s").unwrap();
    owner.post("/setup/domain", "domain=dash.example.com&mode=internal").await;
    while state.https.progress().running {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    state.https.progress().last.expect("it ran").expect("it worked");
    owner.headers[0].1 = "localhost:8080".into();
    assert!(!unreachable(owner.clone()).await);
    assert_eq!(shown(owner).await, format!("https://dash.example.com:{tls}/hooks/github/1"));
}
