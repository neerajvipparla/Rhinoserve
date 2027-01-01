//! The API routes that programs use, and the shape of every error, through the real router.

use crate::auth_tests::{Client, text, with_admin};
use crate::deploy;
use crate::deploy::tests::{finished, project, repo};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use rhinoserve_core::models::status;
use serde_json::{Value, json};
use std::net::SocketAddr;
use tower::ServiceExt;

/// A token of the admin, for every project or one.
fn bearer(state: &AppState, only: Option<i64>) -> String {
    let (token, hash) = crate::tokens::new_token();
    let user = state.db.user_by_name("admin").unwrap().unwrap();
    state.db.create_api_token(user.0.id, &user.1, &hash[..8], &hash, only, None).unwrap();
    token
}

async fn call(state: &AppState, token: &str, method: &str, path: &str, body: &str) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path).header("host", "box.example").header("authorization", format!("Bearer {token}"));
    if !body.is_empty() {
        req = req.header("content-type", "application/json");
    }
    let mut req = req.body(Body::from(body.to_string())).unwrap();
    req.extensions_mut().insert(ConnectInfo::<SocketAddr>("192.0.2.1:5000".parse().unwrap()));
    let res = crate::routes::router(state.clone()).oneshot(req).await.unwrap();
    let code = res.status();
    let body = text(res).await;
    (code, serde_json::from_str(&body).unwrap_or_else(|_| panic!("{method} {path} answered {code} with {body:?}")))
}

#[tokio::test]
async fn every_error_of_the_api_is_json_with_a_code() {
    let state = with_admin();
    let p = state.db.create_project("api", "", "main").unwrap();
    let all = bearer(&state, None);
    for (method, path, body, want, code) in [
        ("GET", "/api/v1/projects/999", "", 404, "not_found"),
        ("GET", "/api/v1/deploys/999", "", 404, "not_found"),
        ("GET", "/api/v1/nothing-here", "", 404, "not_found"),
        ("DELETE", "/api/v1/projects", "", 405, "method_not_allowed"),
        ("GET", "/api/v1/projects/abc", "", 400, "bad_request"),
        ("POST", &format!("/api/v1/projects/{p}/env"), "{", 400, "bad_request"),
        ("POST", &format!("/api/v1/projects/{p}/deploy"), "", 400, "no_repository"),
    ] {
        let (status, answer) = call(&state, &all, method, path, body).await;
        assert_eq!((status.as_u16(), answer["code"].as_str()), (want, Some(code)), "{method} {path}: {answer}");
        assert!(!answer["error"].as_str().unwrap().contains('<'), "{answer}");
    }
    let (status, answer) = call(&state, "rhs_wrong", "GET", "/api/v1/projects", "").await;
    assert_eq!((status, &answer["code"]), (StatusCode::UNAUTHORIZED, &json!("unauthorized")));
    // Refused by the guard, before any handler.
    let cross = Client::new(&state, "192.0.2.1").with("origin", "https://evil.example");
    let res = cross.post(&format!("/api/v1/projects/{p}/stop"), "").await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(text(res).await.contains(r#""code":"forbidden""#));
    // Pages stay pages.
    assert!(text(Client::new(&state, "192.0.2.1").signed_in().await.get("/projects/999").await).await.contains("<html"));
}

#[tokio::test]
async fn variables_are_set_and_removed_and_values_are_shown_only_on_request() {
    let state = with_admin();
    let p = state.db.create_project("api", "", "main").unwrap();
    state.db.update_project_settings(p, "main", "# keep me\nOLD=1\nGONE=2").unwrap();
    let all = bearer(&state, None);
    let path = format!("/api/v1/projects/{p}/env");
    let change = json!({ "set": { "OLD": "sk-secret value ", "QUOTED": "'q'", "NEW": "a=b" }, "unset": ["GONE", "NEVER"] });
    let (status, answer) = call(&state, &all, "POST", &path, &change.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({ "added": ["NEW", "QUOTED"], "changed": ["OLD"], "removed": ["GONE"] }));
    assert!(state.db.get_project(p).unwrap().unwrap().env.starts_with("# keep me\nOLD="));

    let (_, names) = call(&state, &all, "GET", &path, "").await;
    assert_eq!(names, json!({ "variables": [{ "name": "NEW" }, { "name": "OLD" }, { "name": "QUOTED" }] }));
    let (_, values) = call(&state, &all, "GET", &format!("{path}?values=true"), "").await;
    let values: Vec<_> = values["variables"].as_array().unwrap().iter().map(|v| v["value"].as_str().unwrap()).collect();
    assert_eq!(values, ["a=b", "sk-secret value ", "'q'"], "exactly what was sent");
    let audit = format!("{:?}", state.db.recent_audit(20, None).unwrap());
    assert!(audit.contains("OLD") && !audit.contains("sk-secret"), "{audit}");

    for bad in [json!({ "set": { "A": "1\nB=2" } }), json!({ "set": { "sk-secret": "1" } }), json!({ "set": { "A": "1" }, "unset": ["A"] }), json!({ "sett": {} })] {
        let (status, answer) = call(&state, &all, "POST", &path, &bad.to_string()).await;
        assert!(status.is_client_error(), "{bad}: {answer}");
        assert!(!answer.to_string().contains("sk-secret"), "{answer}");
    }
    let preview = state.db.create_preview(p, "api-x", "", "x").unwrap();
    assert_eq!(call(&state, &all, "GET", &format!("/api/v1/projects/{preview}/env"), "").await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_build_log_is_read_in_steps_and_hides_other_projects_from_a_token_for_one() {
    let state = with_admin();
    let mine = state.db.create_project("mine", "/r", "main").unwrap();
    let d = state.db.create_deploy(mine, "main", "manual").unwrap();
    let log = state.paths.build_log(mine, d);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "waiting: only one build runs at a time, and secret-shop (deploy 7) is building now\nbuilding\n").unwrap();
    let (all, one) = (bearer(&state, None), bearer(&state, Some(mine)));
    let path = format!("/api/v1/deploys/{d}/log");

    assert!(call(&state, &all, "GET", &path, "").await.1["data"].as_str().unwrap().contains("secret-shop"));
    let (_, first) = call(&state, &one, "GET", &path, "").await;
    assert_eq!(first["data"], "waiting: only one build runs at a time, and *********** (deploy 7) is building now\nbuilding\n");
    assert_eq!((&first["status"], &first["done"]), (&json!(status::QUEUED), &json!(false)));
    let cursor = first["cursor"].as_str().unwrap();

    rhinoserve_run::exec::append_log(&log, "more");
    let (_, next) = call(&state, &one, "GET", &format!("{path}?cursor={cursor}"), "").await;
    assert_eq!(next["data"], "[rhinoserve] more\n");
    // A made-up place does not get at the name either.
    for made_up in ["50.0000000000000000.0000000000000000", "nonsense", "99999999999999999999.a.b"] {
        let (_, answer) = call(&state, &one, "GET", &format!("{path}?cursor={made_up}"), "").await;
        assert!(!answer.to_string().contains("secret-shop") && !answer.to_string().contains("ecret"), "{answer}");
    }
    state.db.cancel_deploy(d).unwrap();
    let cursor = next["cursor"].as_str().unwrap();
    let (_, last) = call(&state, &one, "GET", &format!("{path}?cursor={cursor}"), "").await;
    assert_eq!((&last["data"], &last["done"]), (&json!(""), &json!(true)));
}

#[tokio::test]
async fn a_project_can_be_stopped_started_restarted_and_rolled_back() {
    let state = with_admin();
    let files = repo(&[("index.html", "hi")]);
    let p = project(&state, "site", &files);
    let all = bearer(&state, Some(p));
    let at = |what: &str| format!("/api/v1/projects/{p}/{what}");

    let (status, answer) = call(&state, &all, "POST", &at("start"), "").await;
    assert_eq!((status, &answer["code"]), (StatusCode::CONFLICT, &json!("not_possible")), "{answer}");
    let (_, logs) = call(&state, &all, "GET", &at("logs"), "").await;
    assert_eq!(logs["deploy_id"], Value::Null);

    let first = deploy::trigger(&state, p, "manual").await.unwrap();
    assert_eq!(finished(&state, first).await.status, status::LIVE);
    let second = deploy::trigger(&state, p, "manual").await.unwrap();
    assert_eq!(finished(&state, second).await.status, status::LIVE);
    let status_of = |d| state.db.get_deploy(d).unwrap().unwrap().status;

    // The project's lock is let go a moment after the deploy is live.
    let free = async || drop(state.project_lock(p).lock().await);
    free().await;
    let (status, answer) = call(&state, &all, "POST", &at("stop"), "").await;
    assert_eq!((status, &answer["already"]), (StatusCode::OK, &json!(false)), "{answer}");
    assert_eq!(status_of(second), status::STOPPED);
    assert_eq!(call(&state, &all, "POST", &at("stop"), "").await.1["already"], json!(true));
    let (status, answer) = call(&state, &all, "POST", &at("start"), "").await;
    assert_eq!((status, &answer["already"]), (StatusCode::OK, &json!(false)), "{answer}");
    assert_eq!(status_of(second), status::LIVE);
    assert_eq!(call(&state, &all, "POST", &at("start"), "").await.1["already"], json!(true));
    let (status, answer) = call(&state, &all, "POST", &at("restart"), "").await;
    assert_eq!((status, &answer["already"]), (StatusCode::OK, &json!(false)), "{answer}");
    assert_eq!(status_of(second), status::LIVE);

    let (status, answer) = call(&state, &all, "POST", &at("rollback"), "").await;
    assert_eq!((status, &answer["deploy_id"]), (StatusCode::OK, &json!(first)), "{answer}");
    // Nothing before the first one.
    let (status, answer) = call(&state, &all, "POST", &at("rollback"), "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let (status, answer) = call(&state, &all, "POST", &at("rollback"), &format!(r#"{{"deploy_id": {second}}}"#)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let (_, listed) = call(&state, &all, "GET", "/api/v1/projects", "").await;
    assert_eq!((&listed[0]["status"], &listed[0]["domains"]), (&json!(status::LIVE), &json!([])), "{listed}");
    let (_, logs) = call(&state, &all, "GET", &at("logs"), "").await;
    assert_eq!(logs["deploy_id"], json!(second));
    assert_eq!(call(&state, &all, "GET", &format!("{}?deploy=999", at("logs")), "").await.0, StatusCode::NOT_FOUND);

    let busy = state.project_lock(p);
    let _held = busy.lock().await;
    assert_eq!(call(&state, &all, "POST", &at("restart"), "").await.1["code"], json!("busy"));
}

#[tokio::test]
async fn a_rollback_never_goes_to_the_release_that_was_rolled_back_from() {
    let state = with_admin();
    let files = repo(&[("index.html", "hi")]);
    let p = project(&state, "site", &files);
    let all = bearer(&state, Some(p));
    // A clock of our own: in a test everything is live within the same second.
    let mut clock = 0;
    let mut live = |d: i64| {
        clock += 1;
        state.db.with(|c| Ok(c.execute("UPDATE deploys SET finished_at = ?2 WHERE id = ?1", [d, clock])?)).unwrap();
    };
    let deployed = async || {
        let d = deploy::trigger(&state, p, "manual").await.unwrap();
        assert_eq!(finished(&state, d).await.status, status::LIVE);
        drop(state.project_lock(p).lock().await);
        d
    };
    let back = async || call(&state, &all, "POST", &format!("/api/v1/projects/{p}/rollback"), "").await.1["deploy_id"].as_i64().unwrap();

    let (first, second, bad) = (deployed().await, deployed().await, deployed().await);
    live(first);
    live(second);
    live(bad);
    assert_eq!(back().await, second);
    live(second);
    live(deployed().await); // the fix, and it is bad as well
    assert_eq!(back().await, second, "not the bad one from before");
    live(second);
    live(deployed().await); // bad again: the clean-up after it must leave the good one
    assert_eq!(back().await, second, "still there");
}

#[tokio::test]
async fn a_restart_that_leaves_the_app_stopped_says_so() {
    let state = with_admin();
    let files = repo(&[("index.html", "hi")]);
    let p = project(&state, "site", &files);
    let all = bearer(&state, Some(p));
    let d = deploy::trigger(&state, p, "manual").await.unwrap();
    assert_eq!(finished(&state, d).await.status, status::LIVE);
    drop(state.project_lock(p).lock().await);
    let mut plan: Value = serde_json::from_str(&state.db.get_deploy(d).unwrap().unwrap().plan.unwrap()).unwrap();
    plan["run"] = json!({ "kind": "command", "cmd": "exit 3" });
    state.db.set_deploy_plan(d, &plan.to_string()).unwrap();

    let (status, answer) = call(&state, &all, "POST", &format!("/api/v1/projects/{p}/restart"), "").await;
    assert_eq!((status, &answer["code"]), (StatusCode::CONFLICT, &json!("stopped")), "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("rhinoserve start site"), "{answer}");
    assert_eq!(state.db.get_deploy(d).unwrap().unwrap().status, status::STOPPED);
    // It was stopped already, so this changes nothing.
    let (_, answer) = call(&state, &all, "POST", &format!("/api/v1/projects/{p}/start"), "").await;
    assert_eq!(answer["code"], json!("not_possible"), "{answer}");
}

#[test]
fn every_route_of_the_api_is_in_the_document() {
    let listed = include_str!("../../../docs/API.md");
    let routes: Vec<_> = include_str!("routes.rs").split(".route(").filter_map(|r| r.split('"').nth(1)).filter(|r| r.starts_with("/api/")).collect();
    assert!(routes.len() > 15, "{routes:?}");
    for route in routes {
        // In the table, with or without a query.
        assert!(listed.contains(&format!("{route}`")) || listed.contains(&format!("{route}?")), "{route} is missing from docs/API.md");
    }
}
