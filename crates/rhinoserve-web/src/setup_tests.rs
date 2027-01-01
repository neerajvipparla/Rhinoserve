//! The first visit, tested through the real router: what a stranger, an owner with the link and an
//! owner who comes back later get.

use crate::auth_tests::{Client, PASSWORD, location, session, text, with_admin};
use crate::https::{FakeHost, Host, Mode, start_disable, start_enable};
use crate::state::{AppState, Opts, test_state, test_state_after_restart, test_state_restarted_with, test_state_with_host};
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

/// What the form on this step sends along unseen, as the page that is open right now has it.
async fn unseen(owner: &Client, step: &str) -> String {
    unseen_in(owner, step, step).await
}

async fn unseen_in(owner: &Client, step: &str, form: &str) -> String {
    let page = text(owner.get(&format!("/setup?step={step}")).await).await;
    let form = page.split(&format!("action=\"/setup/{form}\"")).nth(1).unwrap_or_else(|| panic!("no form: {page}"));
    let hidden = form.split("</form>").next().unwrap().split("type=\"hidden\" name=\"").skip(1);
    hidden
        .map(|field| {
            let (name, value) = field.split_once("\" value=\"").unwrap();
            format!("{name}={}&", value.split('"').next().unwrap().replace(' ', "+"))
        })
        .collect()
}

async fn https_settled(state: &AppState) {
    while state.https.progress().running {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    state.https.progress().last.expect("it ran").expect("it worked");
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
async fn wrong_codes_are_limited_per_address_and_never_keep_the_right_one_out() {
    let state = test_state();
    let owner = with_link(&state);
    let guesser = Client::new(&state, "198.51.100.66");
    for _ in 0..10 {
        assert_eq!(guesser.post("/setup", &form("guess")).await.status(), StatusCode::GONE);
    }
    assert_eq!(guesser.post("/setup", &form("guess")).await.status(), StatusCode::TOO_MANY_REQUESTS);
    // Neither do the owner's own typing mistakes, and through a tunnel all of them come from one address.
    let owner = Client { headers: guesser.headers.clone(), ..owner };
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
            tokio::spawn(async move { client.post("/setup", &form(CODE).replace("owner", &format!("owner{i}"))).await })
        })
        .collect();
    let mut owners = 0;
    for claim in claims {
        let res = claim.await.unwrap();
        if res.status() == StatusCode::SEE_OTHER {
            owners += 1;
        } else {
            assert!(text(res).await.contains("set up already"), "asking for a new link would not help");
        }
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
    assert!(text(owner.get("/setup").await).await.contains("the dashboard leads back here until you end the setup"));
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
async fn the_address_of_a_form_leads_back_to_the_setup_and_a_second_click_shows_the_work() {
    let state = test_state();
    let owner = owner_of(&state).await;
    for path in ["/setup/key", "/setup/key/saved", "/setup/skip", "/setup/finish", "/setup/domain", "/setup/project", "/setup/database", "/setup/deploy"] {
        assert_eq!(location(&owner.get(path).await), "/setup", "{path}");
        assert_eq!(location(&Client::new(&state, "203.0.113.9").get(path).await), "/login", "{path}");
    }
    // A page that refreshes itself has to stay where it can be asked for.
    state.https.begin().unwrap();
    let res = owner.post("/setup/domain", "domain=dash.example.com&mode=letsencrypt").await;
    assert_eq!((res.status(), location(&res)), (StatusCode::SEE_OTHER, "/setup?step=domain"));
    assert!(text(owner.get("/setup?step=domain").await).await.contains("http-equiv=\"refresh\""));
}

#[tokio::test]
async fn a_restart_in_the_middle_of_turning_https_on_does_not_count_as_done() {
    let state = test_state_with_host(Host::Fake(FakeHost { ports: (0, free_port()), ..Default::default() }));
    let owner = owner_of(&state).await;
    owner.post("/setup/domain", "domain=dash.example.com&mode=internal").await;
    https_settled(&state).await;
    let restarted = || async {
        let after = test_state_after_restart(&state);
        crate::https::startup(&after).await.unwrap();
        https_settled(&after).await;
        text(Client { state: after, ..owner.clone() }.get("/setup?step=domain").await).await
    };
    assert!(restarted().await.contains("own address"));

    // The name is stored before the certificate is there. Stopped in between, this is what is left.
    state.db.delete_setting("https.dashboard_works").unwrap();
    let page = restarted().await;
    assert!(page.contains("not known yet whether https://dash.example.com works") && page.contains("Turn on HTTPS"), "{page}");
    assert!(!page.contains("own address"));
}

#[tokio::test]
async fn an_address_that_was_checked_before_https_was_changed_has_to_be_checked_again() {
    let state = test_state_with_host(Host::Fake(FakeHost { ports: (0, free_port()), ..Default::default() }));
    let owner = owner_of(&state).await;
    let page = || async { text(owner.get("/setup?step=domain").await).await };
    for off_first in [false, true] {
        owner.post("/setup/domain", "domain=dash.example.com&mode=internal").await;
        https_settled(&state).await;
        assert!(page().await.contains("own address"));
        // On the HTTPS page: another kind of certificate, or off and on again.
        if off_first {
            start_disable(&state).unwrap();
            https_settled(&state).await;
        }
        start_enable(&state, if off_first { Mode::Internal } else { Mode::Cloudflare }, None).unwrap();
        https_settled(&state).await;
        let page = page().await;
        assert!(page.contains("not known yet whether https://dash.example.com works") && !page.contains("own address"), "{page}");
    }
}

#[tokio::test]
async fn the_address_from_dashboard_host_counts_unless_another_one_was_chosen_and_not_seen_to_work() {
    let state = test_state();
    let owner = owner_of(&state).await;
    start_enable(&state, Mode::Internal, None).unwrap();
    https_settled(&state).await;
    let with_dashboard_host = || async {
        let after = test_state_restarted_with(&state, Opts { dashboard_host: Some("dash.example.com".into()), ..state.opts.clone() });
        crate::https::startup(&after).await.unwrap();
        https_settled(&after).await;
        text(Client { state: after, ..owner.clone() }.get("/setup?step=domain").await).await
    };
    let page = with_dashboard_host().await;
    assert!(page.contains("own address") && page.contains("https://dash.example.com"), "{page}");
    // Stopped while another name, sent on the HTTPS page, was waiting for its certificate.
    state.db.set_setting("https.dashboard_host", "panel.example.com").unwrap();
    let page = with_dashboard_host().await;
    assert!(page.contains("whether https://panel.example.com works") && page.contains("value=\"panel.example.com\"") && !page.contains("own address"), "{page}");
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
    assert!(page.contains("If you changed one since") && page.contains("Deploy api again"), "a new variable needs a new deploy: {page}");

    crate::ports::change(&state, p.id, None).await.unwrap();
    let page = text(owner.get("/setup?step=deploy").await).await;
    assert!(page.contains("Visitors cannot reach it yet"), "{page}");
}

#[tokio::test]
async fn only_a_deploy_that_failed_is_said_to_need_fixing() {
    let state = test_state();
    let owner = owner_of(&state).await;
    owner.post("/setup/project", "name=api&branch=main&repo_url=%2Fr").await;
    let p = state.db.list_projects().unwrap().remove(0);
    let advice = "Fix the cause";
    let deploy = state.db.create_deploy(p.id, "main", "manual").unwrap();
    assert!(state.db.cancel_deploy(deploy).unwrap());
    let page = text(owner.get("/setup?step=deploy").await).await;
    assert!(page.contains("The deploy was cancelled") && !page.contains(advice) && page.contains("Deploy api again"), "{page}");

    let deploy = state.db.create_deploy(p.id, "main", "manual").unwrap();
    state.db.fail_deploy(deploy, "the build stopped with code 1").unwrap();
    for path in ["/setup?step=deploy".to_string(), format!("/projects/{}/deploys/{deploy}", p.id)] {
        let page = text(owner.get(&path).await).await;
        assert!(page.contains("The build stopped with code 1.") && page.contains(advice), "{path}: {page}");
    }
}

#[tokio::test]
async fn a_form_acts_only_on_the_project_its_page_named() {
    let state = test_state();
    let owner = owner_of(&state).await;
    let url = "url=postgresql%3A%2F%2Fu%3As3cret%40127.0.0.1%3A5432%2Fapp&action=save";
    let saved = || -> Vec<(String, bool)> { state.db.list_projects().unwrap().into_iter().map(|p| (p.name, p.env.contains("s3cret"))).collect() };
    let refused = |step: &'static str, form: String, why: &'static str| {
        let owner = owner.clone();
        async move {
            let res = owner.post(&format!("/setup/{step}"), &form).await;
            assert_eq!(res.status(), StatusCode::CONFLICT, "{form}");
            let page = text(res).await;
            assert!(page.contains(why) && !page.contains("s3cret"), "{page}");
        }
    };
    owner.post("/setup/project", "name=api&branch=main&repo_url=%2Fr").await;
    // Made elsewhere while the setup is open: none of its business.
    state.db.create_project("other", "/r", "main").unwrap();
    for (step, title) in [("database", "A database for api"), ("deploy", "Deploy api")] {
        assert!(text(owner.get(&format!("/setup?step={step}")).await).await.contains(title));
    }
    let (database, deploy) = (unseen(&owner, "database").await, unseen(&owner, "deploy").await);
    assert_eq!(location(&owner.post("/setup/database", &format!("{database}{url}")).await), "/setup");
    // Clicked twice: the second one finds what the first one saved.
    assert_eq!(location(&owner.post("/setup/database", &format!("{database}{url}")).await), "/setup");
    assert_eq!(saved(), [("api".into(), true), ("other".into(), false)]);

    // A second tab goes back and makes another project, while the first still shows api.
    owner.post("/setup/project", "name=web&branch=main&repo_url=%2Fr").await;
    refused("database", format!("{database}{url}"), "The setup is now about web").await;
    refused("deploy", deploy, "The setup is now about web").await;
    refused("database", url.into(), "Nothing was saved").await;
    let web = state.db.list_projects().unwrap().into_iter().find(|p| p.name == "web").unwrap();
    assert!(!web.env.contains("DATABASE_URL") && state.db.list_deploys(web.id, 9).unwrap().is_empty());

    // An address that came in after the page was opened is not replaced without a word.
    let before = unseen(&owner, "database").await;
    state.db.update_project_settings(web.id, "main", "DATABASE_URL=old").unwrap();
    refused("database", format!("{before}{url}"), "web got a DATABASE_URL after you opened that page").await;
    assert_eq!(state.db.get_project(web.id).unwrap().unwrap().env, "DATABASE_URL=old");
    assert!(text(owner.get("/setup?step=database").await).await.contains("replaces it"));
    let (database, deploy) = (unseen(&owner, "database").await, unseen(&owner, "deploy").await);

    // Deleted, and SQLite gives its number to the next one.
    state.db.delete_project(web.id).unwrap();
    state.db.create_project("next", "/r", "main").unwrap();
    refused("database", format!("{database}{url}"), "is gone, or its secrets cannot be read").await;
    refused("deploy", deploy, "is gone, or its secrets cannot be read").await;
    assert!(saved().iter().all(|(name, has)| *has == (name == "api")));
    let page = text(owner.get("/setup?step=deploy").await).await;
    assert!(page.contains("Add a project first") && page.contains("Finish setup") && !page.contains("Skip"), "nothing comes after it: {page}");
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
    let about = unseen(&owner, "database").await;
    // Inside the server: not tried, not saved, not repeated.
    let res = owner.post("/setup/database", &format!("{about}url={url}&action=check")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let page = text(res).await;
    assert!(page.contains("No database server with a public address") && !page.contains("s3cret"), "{page}");
    assert_eq!(env(&state), "A=1\nDATABASE_URL=old");
    for bad in ["hello", "postgresql%3A%2F%2Fu%3Ap%40h%2Fd%0AEVIL%3D1", ""] {
        assert_eq!(owner.post("/setup/database", &format!("{about}url={bad}&action=save")).await.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(location(&owner.post("/setup/database", &format!("{about}url={url}&action=save")).await), "/setup");
    assert_eq!(env(&state), "A=1\nDATABASE_URL=postgresql://u:s3cret@127.0.0.1:5432/app");
    for page in ["/setup?step=database", "/setup", "/audit"] {
        assert!(!text(owner.get(page).await).await.contains("s3cret"), "{page}");
    }
    assert!(text(owner.get("/setup").await).await.contains("Deploy api"));
}

#[tokio::test]
async fn a_project_for_uploads_needs_only_a_name_and_shows_how_to_upload() {
    let state = test_state();
    let owner = owner_of(&state).await;
    assert!(text(owner.get("/setup?step=project").await).await.contains("Create project for uploads"));
    // Nobody gets one by leaving the address out.
    let res = owner.post("/setup/project", "name=api&branch=main&repo_url=").await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(text(res).await.contains("or choose to upload builds") && state.db.list_projects().unwrap().is_empty());
    assert_eq!(location(&owner.post("/setup/project", "name=api&uploads=yes").await), "/setup");
    let p = state.db.list_projects().unwrap().remove(0);
    assert!(!p.has_repo() && p.branch == "main");

    let page = text(owner.get("/setup?step=deploy").await).await;
    assert!(page.contains(&format!("http://box.example/api/v1/projects/{}/upload", p.id)) && page.contains("is not encrypted") && !page.contains("action=\"/setup/deploy\""), "{page}");
    let about = unseen_in(&owner, "project", "address").await;
    let res = owner.post("/setup/deploy", &about).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(text(res).await.contains("Nothing was deployed: this project has no repository"));
    for failed in [true, false] {
        let deploy = state.db.create_upload_deploy(p.id, "main", None, None).unwrap();
        match failed {
            true => state.db.fail_deploy(deploy, "it holds no program").unwrap(),
            false => drop(state.db.promote_deploy(p.id, deploy).unwrap()),
        }
        let page = text(owner.get("/setup?step=deploy").await).await;
        assert!(page.contains(if failed { "Upload api again" } else { "upload it again" }) && !page.contains("action=\"/setup/deploy\"") && !page.contains("address wrong"), "{page}");
    }
}

#[tokio::test]
async fn a_mistyped_address_is_corrected_without_a_new_project() {
    let state = test_state();
    let owner = owner_of(&state).await;
    owner.post("/setup/project", "name=api&branch=main&repo_url=git%40github.com%3Ayuo%2Fapp.git&domain=api.example.com").await;
    let p = state.db.list_projects().unwrap().remove(0);
    assert!(text(owner.get("/setup?step=deploy").await).await.contains("create a key for it"));
    let deploy = state.db.create_deploy(p.id, "main", "manual").unwrap();
    state.db.fail_deploy(deploy, "github.com found no such repository").unwrap();
    assert!(text(owner.get("/setup?step=deploy").await).await.contains("href=\"/setup?step=project\">Correct it"));

    let about = unseen_in(&owner, "project", "address").await;
    let res = owner.post("/setup/address", &format!("{about}repo_url=https%3A%2F%2Fu%3As3cret%40host%2Fr")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let page = text(res).await;
    assert!(page.contains("must not contain a password") && !page.contains("s3cret"), "{page}");
    assert_eq!(location(&owner.post("/setup/address", &format!("{about}repo_url=git%40github.com%3Ayou%2Fapp.git")).await), "/setup");
    let now = state.db.get_project(p.id).unwrap().unwrap();
    assert_eq!((now.repo_url.as_str(), state.db.project_domains(p.id).unwrap()), ("git@github.com:you/app.git", vec!["api.example.com".to_string()]));
    assert!(text(owner.get("/setup").await).await.contains("Deploy api again"), "back to what failed");
    assert!(state.db.recent_audit(1, None).unwrap()[0].action == "project.repo");

    // Nor once it is live: the next push would put another app in its place.
    state.db.promote_deploy(p.id, state.db.create_deploy(p.id, "main", "manual").unwrap()).unwrap();
    assert!(!text(owner.get("/setup?step=project").await).await.contains("/setup/address"));
    assert_eq!(owner.post("/setup/address", &format!("{about}repo_url=%2Fother")).await.status(), StatusCode::CONFLICT);
    assert_eq!(state.db.get_project(p.id).unwrap().unwrap().repo_url, "git@github.com:you/app.git");

    // Not on another project that has its number by now.
    state.db.delete_project(p.id).unwrap();
    let next = state.db.create_project("next", "/r", "main").unwrap();
    assert_eq!(owner.post("/setup/address", &format!("{about}repo_url=%2Fother")).await.status(), StatusCode::CONFLICT);
    assert_eq!(state.db.get_project(next).unwrap().unwrap().repo_url, "/r");
}

#[tokio::test]
async fn trying_databases_is_limited() {
    let state = test_state();
    let owner = owner_of(&state).await;
    owner.post("/setup/project", "name=api&branch=main&repo_url=%2Fr").await;
    let form = format!("{}url=postgresql%3A%2F%2Fu%3Ap%40127.0.0.1%2Fd", unseen(&owner, "database").await);
    for _ in 0..10 {
        assert_eq!(owner.post("/setup/database", &form).await.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(owner.post("/setup/database", &form).await.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_page_that_asks_for_a_secret_says_so_when_the_connection_is_open() {
    let warning = "This connection is not encrypted.";
    let state = test_state();
    let asked = |state: &AppState, host: &str, peer: &str, https: bool, path: &'static str| {
        let mut client = Client::new(state, peer);
        client.headers[0].1 = host.into();
        if https {
            client = client.with("x-forwarded-proto", "https");
        }
        async move { text(client.get(path).await).await.contains(warning) }
    };
    let warned = |host: &str, peer: &str, https: bool, path: &'static str| asked(&state, host, peer, https, path);
    assert!(warned("198.51.100.7:8080", "203.0.113.5", false, "/setup").await);
    assert!(warned("dash.example.com", "203.0.113.5", false, "/login").await);
    assert!(!warned("localhost:8080", "127.0.0.1", false, "/setup").await, "through the SSH tunnel");
    assert!(!warned("[::1]:8080", "::1", false, "/setup").await);
    assert!(!warned("dash.example.com", "127.0.0.1", true, "/setup").await, "through our own proxy");
    assert!(warned("dash.example.com", "203.0.113.5", true, "/setup").await, "anyone can send that header");

    // `--secure-cookies` stands for a proxy that does the HTTPS, which someone can still walk around.
    let flagged = |bind: &str| test_state_restarted_with(&state, Opts { secure_cookies: true, dashboard_bind: bind.parse().unwrap(), ..state.opts.clone() });
    let (open, behind) = (flagged("0.0.0.0:8080"), flagged("127.0.0.1:8080"));
    assert!(asked(&open, "198.51.100.7:8080", "203.0.113.5", false, "/login").await, "straight to the public port");
    assert!(!asked(&open, "dash.example.com", "203.0.113.5", true, "/login").await, "through a proxy on another machine");
    assert!(!asked(&behind, "dash.example.com", "127.0.0.1", false, "/login").await, "only the proxy gets here");

    let owner = owner_of(&state).await;
    owner.post("/setup/project", "name=api&branch=main&repo_url=%2Fr").await;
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
    https_settled(&state).await;
    owner.headers[0].1 = "localhost:8080".into();
    assert!(!unreachable(owner.clone()).await);
    assert_eq!(shown(owner).await, format!("https://dash.example.com:{tls}/hooks/github/1"));
}
