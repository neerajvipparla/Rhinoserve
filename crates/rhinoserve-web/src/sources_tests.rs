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
    req.extensions_mut().insert(ConnectInfo::<SocketAddr>("192.0.2.1:5000".parse().unwrap()));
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

    let _busy = (state.uploads.try_acquire().unwrap(), state.uploads.try_acquire().unwrap());
    assert_eq!(send(&state, &cookie, "POST", &to, &[], good).await.0, StatusCode::SERVICE_UNAVAILABLE);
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
async fn an_upload_that_waits_survives_a_restart_and_goes_when_it_is_cancelled() {
    let (state, cookie) = signed_in();
    let p = state.db.create_project("site", "", "main").unwrap();
    let path = format!("/api/v1/projects/{p}/upload");
    let turn = state.build_turn.clone().acquire_owned().await.unwrap();
    let mut waiting = Vec::new();
    for text in ["one", "two"] {
        let (_, answer) = send(&state, &cookie, "POST", &path, &[], packed(&format!("echo {text} >index.html"))).await;
        waiting.push(deploy_of(&answer));
    }
    assert_eq!(left(&state), 2);
    deploy::cancel_deploy(&state, p, waiting[0]).await.unwrap();
    assert_eq!(left(&state), 1, "a cancelled deploy's upload is deleted");

    deploy::stop_builds(&state).await;
    drop(turn);
    std::fs::write(state.paths.uploads_dir().join("abc.part"), "cut off by the restart").unwrap();
    std::fs::create_dir_all(state.paths.fetch_dir().join("d99/tree")).unwrap();
    let state = test_state_after_restart(&state);
    deploy::reconcile(&state).await;
    let d = finished(&state, waiting[1]).await;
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
    for bad in ["ext::sh -c id", "--upload-pack=x", "https://u:p@example.com/a", "nonsense"] {
        let (code, page) = form(&state, &cookie, &at, &format!("action=address&repo_url={}", bad.replace(' ', "+"))).await;
        assert!(code == StatusCode::BAD_REQUEST && !page.contains("u:p@"), "{bad}");
    }
    assert_eq!(state.db.get_project(p).unwrap().unwrap().repo_url, "https://github.com/you/app.git");
    form(&state, &cookie, &at, "action=address&repo_url=git%40github.com%3Ayou%2Fapp.git").await;
    assert_eq!(state.db.get_project(p).unwrap().unwrap().repo_url, "git@github.com:you/app.git");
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
