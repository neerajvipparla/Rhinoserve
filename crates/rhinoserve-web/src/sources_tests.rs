//! Project keys, fetching and uploads, seen from outside: requests, the database and the disk.

use crate::routes::router;
use crate::state::{AppState, test_state, test_state_after_restart};
use crate::{deploy, poller, sources, uploads};
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use rhinoserve_core::config::{CommandOverrides, ProjectConfig};
use rhinoserve_core::models::{Deploy, RunKind, status};
use rhinoserve_core::{auth, ssh};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;
use tower::ServiceExt;

/// A dashboard with one signed-in admin.
fn signed_in() -> (AppState, String) {
    let state = test_state();
    let user = state.db.create_user("admin", "x").unwrap();
    let token = auth::new_token();
    state.db.create_session(&auth::sha256_hex(&token), user, 3600).unwrap();
    (state, format!("rhinoserve_session={token}"))
}

async fn send(state: &AppState, cookie: &str, method: &str, path: &str, headers: &[(&str, &str)], body: impl Into<Body>) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(path).header("host", "box.example").header("cookie", cookie);
    for (name, value) in headers {
        req = req.header(*name, value.as_bytes());
    }
    let mut req = req.body(body.into()).unwrap();
    req.extensions_mut().insert(ConnectInfo::<SocketAddr>("127.0.0.1:5000".parse().unwrap()));
    let res = router(state.clone()).oneshot(req).await.unwrap();
    let code = res.status();
    (code, String::from_utf8_lossy(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).into_owned())
}

async fn form(state: &AppState, cookie: &str, path: &str, body: &str) -> (StatusCode, String) {
    send(state, cookie, "POST", path, &[("content-type", "application/x-www-form-urlencoded")], body.to_string()).await
}

fn sh(dir: &Path, script: &str) {
    let out = std::process::Command::new("sh").arg("-ec").arg(script).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// What `tar` makes of a folder that this script filled.
fn packed(script: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    sh(dir.path(), &format!("mkdir f && cd f && {script} && tar -czf ../out.tgz ."));
    std::fs::read(dir.path().join("out.tgz")).unwrap()
}

fn repository(script: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    sh(dir.path(), &format!("git init -q -b main . && git config user.email t@example.com && git config user.name t && git config commit.gpgsign false && {script} && git add . && git commit -qm 'Say hi'"));
    dir
}

async fn finished(state: &AppState, deploy: i64) -> Deploy {
    for _ in 0..600 {
        let d = state.db.get_deploy(deploy).unwrap().unwrap();
        if status::is_terminal(&d.status) && !state.deploy_tasks.lock().unwrap().contains_key(&deploy) {
            return d;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("deploy {deploy} did not end");
}

fn log_of(state: &AppState, d: &Deploy) -> String {
    std::fs::read_to_string(state.paths.build_log(d.project_id, d.id)).unwrap_or_default()
}

/// The files that fetching and uploading left in the data directory.
fn left(state: &AppState) -> usize {
    [state.paths.fetch_dir(), state.paths.uploads_dir()].iter().flat_map(|d| std::fs::read_dir(d).into_iter().flatten()).count()
}

fn deploy_of(answer: &str) -> i64 {
    serde_json::from_str::<serde_json::Value>(answer).unwrap()["deploy_id"].as_i64().unwrap_or_else(|| panic!("no deploy in {answer}"))
}

/// A body whose second half waits until it is told to come.
fn held_back(file: Vec<u8>) -> (Body, tokio::sync::oneshot::Sender<()>) {
    use futures_util::{StreamExt, stream};
    let (go_on, wait) = tokio::sync::oneshot::channel();
    let (first, second) = (file[..file.len() / 2].to_vec(), file[file.len() / 2..].to_vec());
    let rest = async move {
        let _ = wait.await;
        Ok::<_, std::io::Error>(second)
    };
    (Body::from_stream(stream::iter([Ok(first)]).chain(stream::once(rest))), go_on)
}

/// Send something in the background.
fn sending(state: &AppState, cookie: &str, path: &str, token: Option<&str>, body: Body) -> tokio::task::JoinHandle<(StatusCode, String)> {
    let (state, cookie, path, bearer) = (state.clone(), cookie.to_string(), path.to_string(), token.map(|t| format!("Bearer {t}")));
    tokio::spawn(async move {
        let headers: Vec<_> = bearer.iter().map(|b| ("authorization", b.as_str())).collect();
        send(&state, &cookie, "POST", &path, &headers, body).await
    })
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("waited too long until {what}");
}

fn admin(state: &AppState) -> i64 {
    state.db.user_by_name("admin").unwrap().unwrap().0.id
}

/// A token of the admin's, and its number.
fn token(state: &AppState, name: &str, project: Option<i64>) -> (String, i64) {
    let (token, hash) = crate::tokens::new_token();
    (token, state.db.create_api_token(admin(state), "x", name, &hash, project, None).unwrap())
}

const HOST_LINE: &str = "git.example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";

// ---------- uploads ----------

#[tokio::test]
async fn an_upload_goes_live_like_a_deploy_and_can_be_rolled_back_to() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("site", "", "main").unwrap();
    // Meant for builds on this server, which an upload does not have.
    let overrides = CommandOverrides { build: Some("exit 1".into()), install: Some("exit 1".into()), ..Default::default() };
    state.db.set_commands(p, &overrides).unwrap();
    let path = format!("/api/v1/projects/{p}/upload");
    let first = packed("echo one >index.html && mkdir -p sub && echo x >sub/a");
    let hash = {
        use sha2::Digest;
        format!("{:X}", sha2::Sha256::digest(&first))
    };
    let (code, answer) = send(&state, &cookie, "POST", &path, &[("x-commit", "abc1234"), ("x-commit-message", "Größer: <b>"), ("x-sha256", &hash)], first).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{answer}");
    let one = finished(&state, deploy_of(&answer)).await;
    assert_eq!((one.status.as_str(), one.source.as_str(), one.error.as_deref()), (status::LIVE, "upload", None));
    assert_eq!((one.commit_sha.as_deref(), one.commit_message.as_deref()), (Some("abc1234"), Some("Größer: <b>")));
    assert!(!log_of(&state, &one).contains("own install"));
    let release = state.paths.release_dir(p, one.id);
    assert_eq!(std::fs::read_to_string(release.join("index.html")).unwrap(), "one\n");
    assert!(release.join("sub/a").exists());

    let (_, answer) = send(&state, &cookie, "POST", &path, &[], packed("echo two >index.html")).await;
    let two = finished(&state, deploy_of(&answer)).await;
    assert_eq!(two.status, status::LIVE, "{:?}", two.error);
    deploy::rollback(&state, p, one.id).await.unwrap();
    assert_eq!(state.db.get_project(p).unwrap().unwrap().current_deploy_id, Some(one.id));

    assert_eq!(left(&state), 0);
    let audit = state.db.recent_audit(10, None).unwrap();
    assert!(audit.iter().any(|a| a.action == "deploy.upload" && a.detail.contains(&hash.to_lowercase())));
    let (_, page) = send(&state, &cookie, "GET", &format!("/projects/{p}"), &[], "").await;
    assert!(page.contains("Größer: &lt;b&gt;") && !page.contains("<b>"), "the message is shown, as text");
}

#[tokio::test]
async fn an_upload_that_is_wrong_or_cut_off_makes_no_deploy_and_leaves_no_file() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("site", "", "main").unwrap();
    let preview = state.db.create_preview(p, "site-x", "", "x").unwrap();
    let good = packed("echo one >index.html");
    let to = format!("/api/v1/projects/{p}/upload");
    let limit = ((uploads::MAX_MB + 1) << 20).to_string();
    let wrong = "0".repeat(64);
    for (path, headers, body, code, why) in [
        (&to, vec![("x-sha256", wrong.as_str())], good.clone(), StatusCode::BAD_REQUEST, "damaged on the way"),
        (&to, vec![("x-sha256", "abc")], good.clone(), StatusCode::BAD_REQUEST, "64 characters"),
        (&to, vec![("x-commit", "$(id)")], good.clone(), StatusCode::BAD_REQUEST, "commit id"),
        (&to, vec![("content-length", limit.as_str())], good.clone(), StatusCode::PAYLOAD_TOO_LARGE, "512 MB"),
        (&to, vec![], b"PK\x03\x04".to_vec(), StatusCode::BAD_REQUEST, "not a .tar.gz"),
        (&to, vec![], vec![], StatusCode::BAD_REQUEST, "no file"),
        (&format!("/api/v1/projects/{preview}/upload"), vec![], good.clone(), StatusCode::BAD_REQUEST, "preview"),
        (&"/api/v1/projects/999/upload".to_string(), vec![], good.clone(), StatusCode::NOT_FOUND, ""),
    ] {
        let (got, answer) = send(&state, &cookie, "POST", path, &headers, body).await;
        assert!(got == code && answer.contains(why), "{path} {headers:?}: {got} {answer}");
    }
    // A sender that goes away half way, before and after the first piece.
    for pieces in [0, 1] {
        let (piece, error) = (good[..good.len() / 2].to_vec(), std::io::Error::other("connection reset"));
        let body = futures_util::stream::iter((0..pieces).map(move |_| Ok(piece.clone())).chain([Err(error)]));
        let (code, _) = send(&state, &cookie, "POST", &to, &[], Body::from_stream(body)).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
    }
    assert!(state.db.list_deploys(p, 9).unwrap().is_empty());
    assert_eq!(left(&state), 0);

    assert!(state.uploads.lock().unwrap().is_empty(), "every one of them gave its place back");
}

#[tokio::test]
async fn an_upload_is_not_used_if_its_token_session_or_project_is_gone_when_it_is_complete() {
    for gone in ["token", "session", "project"] {
        let (state, cookie) = signed_in();
        let p = state.db.create_project("site", "", "main").unwrap();
        let (secret, number) = token(&state, "ci", None); // for all projects, so it outlives this one
        let (body, go_on) = held_back(packed("echo one >index.html"));
        let upload = sending(&state, &cookie, &format!("/api/v1/projects/{p}/upload"), (gone != "session").then_some(secret.as_str()), body);
        until("the first half is there", || left(&state) == 1).await;
        let expected = match gone {
            "token" => {
                state.db.delete_api_token(admin(&state), number).unwrap();
                StatusCode::UNAUTHORIZED
            }
            "session" => {
                state.db.delete_session(&auth::sha256_hex(cookie.split_once('=').unwrap().1)).unwrap();
                StatusCode::UNAUTHORIZED
            }
            _ => {
                deploy::delete_project(&state, p).await.unwrap();
                StatusCode::NOT_FOUND
            }
        };
        let next = state.db.create_project("next", "", "main").unwrap(); // with the same number, on SQLite
        go_on.send(()).unwrap();
        let (code, answer) = upload.await.unwrap();
        assert_eq!(code, expected, "{gone}: {answer}");
        assert!(state.db.unfinished_deploys().unwrap().is_empty() && state.db.list_deploys(next, 9).unwrap().is_empty(), "{gone}");
        assert_eq!(left(&state), 0, "{gone}");
    }
}

#[tokio::test]
async fn neither_a_project_nor_a_token_gets_both_places_for_uploads() {
    let (state, cookie) = signed_in();
    let to: Vec<String> = ["a", "b", "c"].iter().map(|n| format!("/api/v1/projects/{}/upload", state.db.create_project(n, "", "main").unwrap())).collect();
    let tokens: Vec<String> = ["one", "two", "three"].iter().map(|n| token(&state, n, None).0).collect();
    let file = packed("echo one >index.html");
    let try_it = |path: &str, token: &str| sending(&state, &cookie, path, Some(token), Body::from(file.clone()));

    let (body, go_on) = held_back(file.clone());
    let first = sending(&state, &cookie, &to[0], Some(&tokens[0]), body);
    until("it arrives", || left(&state) == 1).await;
    for (path, token) in [(&to[0], &tokens[1]), (&to[1], &tokens[0])] {
        let (code, answer) = try_it(path, token).await.unwrap();
        assert!(code == StatusCode::SERVICE_UNAVAILABLE && answer.contains("to this project, or with this token"), "{code} {answer}");
    }
    assert_eq!(try_it(&to[1], &tokens[1]).await.unwrap().0, StatusCode::ACCEPTED, "somebody else has room");

    let (body, go_on_too) = held_back(file.clone());
    let second = sending(&state, &cookie, &to[1], Some(&tokens[1]), body);
    until("both arrive", || state.uploads.lock().unwrap().len() == 2).await;
    let (code, answer) = try_it(&to[2], &tokens[2]).await.unwrap();
    assert!(code == StatusCode::SERVICE_UNAVAILABLE && answer.contains("two uploads"), "{code} {answer}");
    go_on.send(()).unwrap();
    go_on_too.send(()).unwrap();
    assert_eq!((first.await.unwrap().0, second.await.unwrap().0), (StatusCode::ACCEPTED, StatusCode::ACCEPTED));
}

#[tokio::test(start_paused = true)]
async fn an_upload_that_only_trickles_in_is_ended_and_one_over_a_slow_line_is_not() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("site", "", "main").unwrap();
    let to = format!("/api/v1/projects/{p}/upload");
    // One piece every so many seconds.
    let arriving = |piece: Vec<u8>, seconds: u64, pieces: usize| {
        Body::from_stream(futures_util::stream::unfold(0, move |n| {
            let piece = piece.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                (n < pieces).then_some((Ok::<_, std::io::Error>(piece), n + 1))
            }
        }))
    };
    let begun = tokio::time::Instant::now();
    let (code, answer) = send(&state, &cookie, "POST", &to, &[], arriving(vec![0x1f, 0x8b], 25, 1000)).await;
    assert!(code == StatusCode::REQUEST_TIMEOUT && answer.contains("too slow"), "{code} {answer}");
    assert!(begun.elapsed() < Duration::from_secs(120), "{:?}", begun.elapsed());

    let mut piece = vec![0; 1_000_000];
    piece[..2].copy_from_slice(&[0x1f, 0x8b]);
    let begun = tokio::time::Instant::now();
    let (code, answer) = send(&state, &cookie, "POST", &to, &[], arriving(piece, 9, 40)).await; // just below 1 Mbit/s
    assert!(code == StatusCode::ACCEPTED && begun.elapsed() > Duration::from_secs(300), "{code} {answer}");
}

#[tokio::test]
async fn an_upload_whose_project_is_deleted_leaves_no_file_and_does_not_run_for_the_next_project() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("site", "", "main").unwrap();
    let turn = state.build_turn.clone().acquire_owned().await.unwrap();
    let path = format!("/api/v1/projects/{p}/upload");
    send(&state, &cookie, "POST", &path, &[], packed("echo one >index.html")).await;
    assert_eq!(left(&state), 1);
    // What is left to do of a deletion that had already looked for deploys to cancel.
    state.db.delete_project(p).unwrap();
    drop(turn);
    until("the file is gone", || left(&state) == 0).await;

    // The same, and both numbers are given out again before its turn comes (on SQLite).
    let p = state.db.create_project("site", "", "main").unwrap();
    let turn = state.build_turn.clone().acquire_owned().await.unwrap();
    send(&state, &cookie, "POST", &path, &[], packed("echo one >index.html")).await;
    state.db.delete_project(p).unwrap();
    let next = state.db.create_project("next", "", "main").unwrap();
    let theirs = state.db.create_deploy(next, "main", "manual").unwrap();
    deploy::spawn_deploy(&state, next, theirs);
    drop(turn);
    let d = finished(&state, theirs).await;
    assert!(d.error.as_deref().unwrap().contains("no repository"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(log_of(&state, &d).matches("deploy failed").count(), 1, "it ran once: {}", log_of(&state, &d));
}

#[tokio::test]
async fn an_archive_that_is_refused_fails_its_deploy_and_leaves_what_is_live() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("site", "", "main").unwrap();
    let path = format!("/api/v1/projects/{p}/upload");
    let (_, answer) = send(&state, &cookie, "POST", &path, &[], packed("echo one >index.html")).await;
    let live = finished(&state, deploy_of(&answer)).await;
    for (script, why) in [
        ("echo x >index.html && ln -s /etc/passwd secrets", "points outside"),
        ("mkdir dist && echo x >dist/index.html", "-C dist ."),
        ("echo x >notes.txt", "start command"),
    ] {
        let (_, answer) = send(&state, &cookie, "POST", &path, &[], packed(script)).await;
        let d = finished(&state, deploy_of(&answer)).await;
        assert!(d.status == status::FAILED && d.error.as_deref().unwrap().contains(why), "{script}: {:?}", d.error);
        assert!(!state.paths.release_dir(p, d.id).exists() && log_of(&state, &d).contains(why));
    }
    assert_eq!(state.db.get_project(p).unwrap().unwrap().current_deploy_id, Some(live.id));
    assert_eq!(left(&state), 0);
}

#[tokio::test]
async fn an_upload_that_waits_survives_a_restart_and_goes_when_it_is_cancelled_or_replaced() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("site", "", "main").unwrap();
    let other = state.db.create_project("other", "", "main").unwrap();
    // Or its logs would be taken for those of a project that is gone.
    let (_, answer) = send(&state, &cookie, "POST", &format!("/api/v1/projects/{p}/upload"), &[], packed("echo zero >index.html")).await;
    finished(&state, deploy_of(&answer)).await;
    let turn = state.build_turn.clone().acquire_owned().await.unwrap();
    let mut waiting = Vec::new();
    for (project, text) in [(p, "one"), (other, "x"), (p, "two")] {
        let (_, answer) = send(&state, &cookie, "POST", &format!("/api/v1/projects/{project}/upload"), &[], packed(&format!("echo {text} >index.html"))).await;
        waiting.push(deploy_of(&answer));
    }
    let replaced = finished(&state, waiting[0]).await;
    assert!(replaced.status == status::CANCELLED && log_of(&state, &replaced).contains(&format!("replaced by a newer upload, deploy {}", waiting[2])));
    assert_eq!(left(&state), 2, "one for each project");
    deploy::cancel_deploy(&state, other, waiting[1]).await.unwrap();
    assert_eq!(left(&state), 1, "a cancelled deploy's upload is deleted");

    deploy::stop_builds(&state).await;
    drop(turn);
    std::fs::write(state.paths.uploads_dir().join("abc.part"), "cut off by the restart").unwrap();
    std::fs::create_dir_all(state.paths.fetch_dir().join("d99/tree")).unwrap();
    let state = test_state_after_restart(&state);
    deploy::reconcile(&state).await;
    let d = finished(&state, waiting[2]).await;
    assert_eq!((d.status.as_str(), d.error.as_deref()), (status::LIVE, None));
    assert_eq!(std::fs::read_to_string(state.paths.release_dir(p, d.id).join("index.html")).unwrap(), "two\n");
    for _ in 0..100 {
        if left(&state) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("something from before the restart is still there");
}

#[test]
fn an_upload_is_run_as_it_is_and_never_built() {
    let plan = |script: &str, cfg: &ProjectConfig| {
        let dir = tempfile::tempdir().unwrap();
        sh(dir.path(), script);
        uploads::plan(dir.path(), cfg)
    };
    let none = ProjectConfig::default();
    let node = plan(r#"echo '{"scripts":{"build":"x","start":"node s.js"}}' >package.json"#, &none).unwrap();
    assert!(node.install.is_none() && node.build.is_empty() && matches!(node.run, RunKind::Command { .. }));
    // An environment cannot come from another computer, so a Python app gets its packages here.
    let python = plan("echo flask >requirements.txt && echo 'web: flask run' >Procfile", &none).unwrap();
    assert!(python.install.unwrap().contains("pip install -r requirements.txt") && python.path == [".venv/bin"]);
    // The command in the settings that installs something else is not for an upload, and leaves nothing behind.
    let mut pip = ProjectConfig::default();
    pip.build.install = Some("pip install x".into());
    let node = plan(r#"echo '{"scripts":{"start":"node s.js"}}' >package.json"#, &pip).unwrap();
    assert!(node.install.is_none() && node.build.is_empty() && node.path.is_empty());
    let one = plan("echo x >my-api && chmod +x my-api && echo x >config.json", &none).unwrap();
    assert!(matches!(one.run, RunKind::Command { cmd } if cmd == "./my-api"));
    // Not with a name that would mean something to a shell, and not when there is a choice.
    assert!(plan("echo x >'a;id' && chmod +x 'a;id'", &none).is_err());
    assert!(plan("echo x >a && echo x >b && chmod +x a b", &none).is_err());
    assert!(plan("ln -s /bin/sh app", &none).is_err());
    let mut cfg = none;
    cfg.app.start = Some("./b --serve".into());
    cfg.build.commands = Some(vec!["make".into()]);
    let chosen = plan("echo x >a && echo x >b", &cfg).unwrap();
    assert!(chosen.build.is_empty() && matches!(chosen.run, RunKind::Command { cmd } if cmd == "./b --serve"));
}

// ---------- repositories ----------

#[tokio::test]
async fn a_deploy_records_the_commit_and_its_message_and_keeps_no_copy_of_the_repository() {
    let (state, _) = signed_in();
    let repo = repository("echo hi >index.html");
    let p = state.db.create_project("site", &repo.path().to_string_lossy(), "main").unwrap();
    std::fs::create_dir_all(state.paths.repo_dir(p)).unwrap(); // from an older version
    // The project has to look as if it was deployed before, or everything it has is cleared away.
    let old = state.db.create_deploy(p, "main", "manual").unwrap();
    state.db.set_deploy_status(old, status::CLONING).unwrap();
    state.db.fail_deploy(old, "x").unwrap();
    let d = finished(&state, deploy::trigger(&state, p, "manual").await.unwrap()).await;
    assert_eq!((d.status.as_str(), d.commit_message.as_deref()), (status::LIVE, Some("Say hi")), "{:?}", d.error);
    assert!(log_of(&state, &d).contains(&format!("commit {}", d.commit_sha.unwrap())));
    assert!(!state.paths.repo_dir(p).exists());
    assert_eq!(left(&state), 0);
}

#[tokio::test]
async fn a_project_without_a_repository_says_so_wherever_it_would_be_fetched() {
    let (state, cookie) = signed_in();
    let (code, _) = form(&state, &cookie, "/projects", "name=up&repo_url=&branch=main").await;
    assert_eq!(code, StatusCode::SEE_OTHER);
    let p = state.db.list_projects().unwrap()[0].id;
    let (_, page) = send(&state, &cookie, "GET", &format!("/projects/{p}"), &[], "").await;
    assert!(page.contains("Takes uploads only") && !page.contains(&format!("action=\"/projects/{p}/deploy\"")) && !page.contains("Branch previews"), "{page}");
    for path in [format!("/projects/{p}/deploy"), format!("/api/v1/projects/{p}/deploy"), format!("/projects/{p}/source")] {
        let (code, answer) = form(&state, &cookie, &path, "action=check").await;
        assert!(code == StatusCode::BAD_REQUEST && answer.contains("no repository"), "{path}: {code} {answer}");
    }
    state.db.set_preview_settings(p, true, None, 3, "", false).unwrap();
    let project = state.db.get_project(p).unwrap().unwrap();
    assert!(crate::previews::create(&state, &project, "other").is_err());
    assert!(state.db.list_deploys(p, 9).unwrap().is_empty());
}

#[tokio::test]
async fn a_project_key_is_made_shown_by_half_replaced_and_removed() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("api", "git@github.com:you/app.git", "main").unwrap();
    let (at, page_at) = (format!("/projects/{p}/source"), format!("/projects/{p}"));
    let (_, page) = send(&state, &cookie, "GET", &page_at, &[], "").await;
    assert!(page.contains("the keys of root") && page.contains("Create a key") && !page.contains("Replace key"));

    let (code, page) = form(&state, &cookie, &at, "action=create-key").await;
    let first = state.db.get_project(p).unwrap().unwrap();
    assert_eq!(code, StatusCode::OK);
    assert!(page.contains(first.deploy_key_public.as_ref().unwrap()) && page.contains("https://github.com/you/app/settings/keys/new"));
    let secret_part = first.deploy_key.as_ref().unwrap().lines().nth(3).unwrap().to_string();
    assert!(!page.contains(&secret_part) && !page.contains("PRIVATE KEY"));
    let (_, api) = send(&state, &cookie, "GET", &format!("/api/v1{page_at}"), &[], "").await;
    assert!(!api.contains(&secret_part) && !api.contains("PRIVATE KEY"));

    // However the address is written, the link leads to the repository.
    for (address, link) in [
        ("ssh://git@github.com/you/app.git", "https://github.com/you/app/settings/keys/new"),
        ("git@github.com:/you/app.git/", "https://github.com/you/app/settings/keys/new"),
        ("ssh://git@gitlab.com:22/group/sub/app.git", "https://gitlab.com/group/sub/app/-/settings/repository"),
    ] {
        state.db.set_repo_url(p, address).unwrap();
        let (_, page) = send(&state, &cookie, "GET", &page_at, &[], "").await;
        assert!(page.contains(&format!("href=\"{link}\"")), "{address}");
    }

    form(&state, &cookie, &at, "action=create-key").await;
    assert_ne!(state.db.get_project(p).unwrap().unwrap().deploy_key_public, first.deploy_key_public);
    form(&state, &cookie, &at, "action=remove-key").await;
    assert!(state.db.get_project(p).unwrap().unwrap().deploy_key.is_none());
    let actions: Vec<_> = state.db.recent_audit(9, None).unwrap().into_iter().rev().map(|a| a.action).collect();
    assert_eq!(actions, ["project.key_created", "project.key_replaced", "project.key_removed"]);

    let preview = state.db.create_preview(p, "api-x", "git@github.com:you/app.git", "x").unwrap();
    assert_eq!(form(&state, &cookie, &format!("/projects/{preview}/source"), "action=create-key").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_address_can_be_changed_to_another_valid_one_or_to_none() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("api", "https://github.com/you/app.git", "main").unwrap();
    let at = format!("/projects/{p}/source");
    let (_, page) = send(&state, &cookie, "GET", &format!("/projects/{p}"), &[], "").await;
    assert!(page.contains("git@github.com:you/app.git"), "the address a private repository needs is suggested");
    for bad in ["ext::sh -c id", "--upload-pack=x", "https://u:p@example.com/a", "nonsense", "git@[git.example.com:2222]:a"] {
        let (code, page) = form(&state, &cookie, &at, &format!("action=address&repo_url={}", bad.replace(' ', "+"))).await;
        assert!(code == StatusCode::BAD_REQUEST && !page.contains("u:p@"), "{bad}");
    }
    assert_eq!(state.db.get_project(p).unwrap().unwrap().repo_url, "https://github.com/you/app.git");
    let (_, page) = form(&state, &cookie, &at, "action=address&repo_url=git%40github.com%3Ayou%2Fapp.git").await;
    assert_eq!(state.db.get_project(p).unwrap().unwrap().repo_url, "git@github.com:you/app.git");
    assert!(page.contains("The next deploy uses it.") && !page.contains("will be deleted"));
    state.db.create_preview(p, "api-x", "git@github.com:you/app.git", "x").unwrap();
    let (_, page) = form(&state, &cookie, &at, "action=address&repo_url=git%40github.com%3Ayou%2Fother.git").await;
    assert!(page.contains("Previews of branches that this repository does not have will be deleted."));
    form(&state, &cookie, &at, "action=address&repo_url=").await;
    assert!(!state.db.get_project(p).unwrap().unwrap().has_repo());
}

#[tokio::test]
async fn checking_access_says_what_was_found() {
    let (state, cookie) = signed_in();
    let repo = repository("echo hi >a");
    let p = state.db.create_project("api", &repo.path().to_string_lossy(), "main").unwrap();
    let at = format!("/projects/{p}/source");
    let (code, page) = form(&state, &cookie, &at, "action=check").await;
    assert!(code == StatusCode::OK && page.contains("Access works. Branch main is at commit"), "{code}");
    state.db.update_project_settings(p, "gone", "").unwrap();
    let (code, page) = form(&state, &cookie, &at, "action=check").await;
    assert!(code == StatusCode::BAD_REQUEST && page.contains("no branch `gone`"));
    state.db.set_repo_url(p, "/nonexistent/repo").unwrap();
    let (code, page) = form(&state, &cookie, &at, "action=check").await;
    assert!(code == StatusCode::BAD_REQUEST && page.contains("there is no Git repository at /nonexistent/repo"), "{page}");
    assert_eq!(left(&state), 0);
}

#[tokio::test]
async fn a_poll_that_fails_is_shown_on_the_page_until_it_works_again() {
    let (state, cookie) = signed_in();
    let repo = repository("echo hi >a");
    let p = state.db.create_project("api", "/nonexistent/repo", "main").unwrap();
    state.db.set_auto_deploy(p, true).unwrap();
    poller::poll_once(&state).await.unwrap();
    let (_, page) = send(&state, &cookie, "GET", &format!("/projects/{p}"), &[], "").await;
    assert!(page.contains("New commits are not noticed: there is no Git repository"), "{page}");
    state.db.update_project_settings(p, "gone", "").unwrap();
    state.db.set_repo_url(p, &repo.path().to_string_lossy()).unwrap();
    poller::poll_once(&state).await.unwrap();
    let (_, page) = send(&state, &cookie, "GET", &format!("/projects/{p}"), &[], "").await;
    assert!(page.contains("New commits are not noticed: the repository has no branch `gone`"), "{page}");
    state.db.update_project_settings(p, "main", "").unwrap();
    poller::poll_once(&state).await.unwrap();
    let (_, page) = send(&state, &cookie, "GET", &format!("/projects/{p}"), &[], "").await;
    assert!(!page.contains("New commits are not noticed"));
}

/// A repository on a server that says nothing, until it is dropped.
fn silent_server() -> (std::net::TcpListener, String) {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("git://{}/a", server.local_addr().unwrap());
    (server, address)
}

#[tokio::test]
async fn what_was_found_out_about_a_deleted_project_is_not_used_for_the_next_one() {
    let (state, cookie) = signed_in();
    for by_hand in [false, true] {
        let (server, address) = silent_server();
        let p = state.db.create_project("api", &address, "main").unwrap();
        state.db.set_auto_deploy(p, true).unwrap();
        let (task_state, task_cookie) = (state.clone(), cookie.clone());
        let look = tokio::spawn(async move {
            match by_hand {
                true => form(&task_state, &task_cookie, &format!("/projects/{p}/source"), "action=check").await.0,
                false => poller::poll_once(&task_state).await.map(|()| StatusCode::OK).unwrap(),
            }
        });
        until("it is asked", || left(&state) == 1).await;
        state.db.delete_project(p).unwrap();
        let next = state.db.create_project("next", "", "main").unwrap(); // with the same number, on SQLite
        drop(server);
        assert_eq!(look.await.unwrap(), if by_hand { StatusCode::NOT_FOUND } else { StatusCode::OK });
        assert!(state.source_problems.lock().unwrap().is_empty());
        state.db.delete_project(next).unwrap();
    }
}

#[tokio::test]
async fn looking_for_new_commits_ends_at_once_when_the_server_stops() {
    let (state, _) = signed_in();
    let (_server, address) = silent_server();
    let p = state.db.create_project("api", &address, "main").unwrap();
    state.db.set_auto_deploy(p, true).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let polling = tokio::spawn(poller::run(state.clone(), Duration::from_millis(1), stopped));
    until("it is asked", || left(&state) == 1).await;
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), polling).await.expect("it goes on").unwrap();
}

#[tokio::test]
async fn saved_hosts_are_listed_with_their_fingerprint_and_can_be_forgotten() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("api", "git@git.example.com:you/app.git", "main").unwrap();
    state.db.set_repo_host_keys(p, Some(HOST_LINE)).unwrap();
    let (_, page) = send(&state, &cookie, "GET", &format!("/projects/{p}"), &[], "").await;
    assert!(page.contains("git.example.com (SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU)"), "{page}");
    form(&state, &cookie, &format!("/projects/{p}/source"), "action=forget-hosts").await;
    assert!(state.db.get_project(p).unwrap().unwrap().repo_host_keys.is_none());
}

// ---------- the examples ----------

#[tokio::test]
async fn the_examples_hold_the_right_address_and_working_scripts() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("api", "", "release/1").unwrap();
    let (_, page) = send(&state, &cookie, "GET", &format!("/projects/{p}"), &[], "").await;
    assert!(page.contains("SERVER: http://box.example") && page.contains("is not encrypted"));
    let (_, page) = send(&state, &cookie, "GET", &format!("/projects/{p}"), &[("x-forwarded-proto", "https")], "").await;
    assert!(page.contains("SERVER: https://box.example") && !page.contains("is not encrypted"));
    for arm in [false, true] {
        for text in [crate::source_ui::rust_example("https://deploy.example.com", p, "release/1", arm), crate::source_ui::node_example("https://deploy.example.com", p, "release/1", arm)] {
            assert!(text.contains("SERVER: https://deploy.example.com\n") && text.contains(&format!("PROJECT: \"{p}\"")) && text.contains("branches: [\"release/1\"]"), "{text}");
            assert!(text.contains("TOKEN: ${{ secrets.RHINOSERVE_TOKEN }}\n"), "{text}");
            // Only the token comes from GitHub's own templates: those are pasted into the script.
            assert_eq!(text.matches("${{").count(), 1, "{text}");
            assert_eq!(text.contains("-arm\n"), arm);
            for script in text.split("        run: |\n").skip(1) {
                let script: String = script.lines().take_while(|l| l.starts_with("          ")).map(|l| format!("{}\n", &l[10..])).collect();
                let out = std::process::Command::new("bash").args(["-n", "-c", &script]).output().unwrap();
                assert!(out.status.success() && script.len() > 10, "{script}\n{}", String::from_utf8_lossy(&out.stderr));
            }
        }
    }
}

#[test]
fn the_shipped_host_keys_are_what_describes_a_host() {
    let line = ssh::lines_for(ssh::PUBLISHED, "gitlab.com").next().unwrap();
    assert!(sources::describe_host(line).starts_with("gitlab.com (SHA256:"));
}
