use super::output::{clean, json_line, line};
use super::*;

#[test]
fn nothing_from_a_server_can_steer_the_terminal_but_colours_can_stay() {
    let hostile = "a\u{1b}[31mred\u{1b}[0m\u{1b}[2J\u{1b}]0;title\u{7}b\u{9b}2Jc\u{8}\u{202e}d\r\ne\rf\u{1b}";
    assert_eq!(clean(hostile, false), "aredb2Jcd\ne\nf");
    assert_eq!(clean(hostile, true), "a\u{1b}[31mred\u{1b}[0mb2Jcd\ne\nf");
    assert_eq!(line("x\ny\tz\u{1b}[?25l"), "x y z");
    let json = json_line(&serde_json::json!({ "e": "\u{1b}\u{9b}\u{7f}\u{202e}é" }));
    assert_eq!(json, "{\"e\":\"\\u001b\\u009b\\u007f\\u202eé\"}\n");
}

#[test]
fn the_token_is_saved_for_its_owner_only_and_a_loose_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("deep/cli.json");
    let saved = Saved { url: "https://a.example".into(), token: "rhs_secret".into(), allow_http: false };
    save(&file, &saved).unwrap();
    save(&file, &saved).unwrap();
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_dir(file.parent().unwrap()).unwrap().count(), 1, "nothing left beside it");
    assert_eq!(load(&file).unwrap().unwrap().token, "rhs_secret");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load(&file).err().unwrap().message.contains("chmod 600"));
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&file, r#"{"token": "rhs_secret""#).unwrap();
    assert!(!load(&file).err().unwrap().message.contains("rhs_secret"));
}

#[test]
fn a_token_among_the_arguments_is_noticed() {
    assert!(has_token(&format!("rhs_{}", "a1".repeat(32))));
    assert!(has_token(&format!("--token=rhs_{}", "f".repeat(64))));
    assert!(!has_token("rhs_folder/file"));
    assert!(!has_token("my-project"));
}

#[test]
fn addresses_are_https_unless_said_otherwise_and_carry_no_login() {
    let a = Address::parse("Deploy.Example.com/").unwrap();
    assert_eq!((a.tls, a.port, a.url.as_str()), (true, 443, "https://deploy.example.com"));
    let b = Address::parse("http://[::1]:8080").unwrap();
    assert_eq!((b.tls, b.host.as_str(), b.port), (false, "::1", 8080));
    for bad in ["ftp://x", "https://user:pass@x", "https://x/path", "https://x?q=1", "https://", ""] {
        assert!(Address::parse(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn plain_http_goes_only_to_this_computer_unless_allowed() {
    // 192.0.2.1 is reserved for documentation: nothing is sent anywhere.
    let mut server = Server::new(Address::parse("http://192.0.2.1:9").unwrap(), "rhs_x", false).unwrap();
    let refused = server.get("/api/v1/projects").await.unwrap_err();
    assert!(refused.message.contains("plain HTTP") && refused.exit == USAGE, "{}", refused.message);
    assert!(Server::new(Address::parse("https://a").unwrap(), "hunter2", false).is_err());
}

#[test]
fn only_live_counts_as_a_deploy_that_worked() {
    let of = |status: &str, error: Option<&str>| outcome(&json!({ "project_id": 1, "status": status, "error": error }), 1, 9, "p").map_err(|f| f.exit);
    assert_eq!(of("live", None), Ok(()));
    assert_eq!(of("failed", Some("x")), Err(DEPLOY_FAILED));
    assert_eq!(of("stopped", Some("x")), Err(DEPLOY_FAILED));
    assert_eq!(of("stopped", None), Err(REPLACED));
    assert_eq!(of("cancelled", None), Err(REPLACED));
    assert_eq!(of("superseded", None), Err(REPLACED));
    assert_eq!(of("building", None), Err(UNKNOWN));
    // The number was given to another project's deploy.
    assert_eq!(outcome(&json!({ "project_id": 2, "status": "live" }), 1, 9, "p").map_err(|f| f.exit), Err(UNKNOWN));
}

#[test]
fn the_same_repository_is_recognised_however_its_address_is_written() {
    for url in ["git@github.com:me/app.git", "https://github.com/me/app", "ssh://git@github.com/me/app.git/", "https://x:y@github.com/me/app.git"] {
        assert_eq!(repository(url), "github.com/me/app", "{url}");
    }
    assert_ne!(repository("/srv/a"), repository("/srv/b"));
}

#[tokio::test]
async fn a_redirect_is_not_followed_and_a_lost_change_is_not_repeated() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Answers a redirect, then hangs up without an answer, then a gateway's time-out.
    let served = tokio::spawn(async move {
        for answer in ["HTTP/1.1 302 Found\r\nlocation: http://192.0.2.1/\r\ncontent-length: 0\r\n\r\n", "", "HTTP/1.1 504 Gateway Timeout\r\ncontent-length: 0\r\n\r\n"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            socket.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    let mut server = Server::new(Address::parse(&url).unwrap(), "rhs_x", false).unwrap();
    let redirect = server.get("/api/v1/projects").await.unwrap_err();
    assert!(redirect.message.contains("redirect") && redirect.exit == UNREACHABLE, "{}", redirect.message);
    for _ in 0..2 {
        server = Server::new(Address::parse(&url).unwrap(), "rhs_x", false).unwrap();
        let lost = server.call(Method::POST, "/api/v1/projects/1/deploy", None, Duration::from_secs(5)).await.unwrap_err();
        assert_eq!(lost.exit, UNKNOWN, "{}", lost.message);
    }
    served.await.unwrap();
}

#[tokio::test]
async fn an_error_while_waiting_for_a_deploy_is_not_a_failed_deploy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = tokio::spawn(async move {
        for (status, body) in [("200 OK", r#"{"deploy_id":4}"#), ("500 Internal Server Error", r#"{"error":"something went wrong","code":"server_error"}"#)] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let answer = format!("HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}", body.len());
            socket.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    let mut server = Server::new(Address::parse(&url).unwrap(), "rhs_x", false).unwrap();
    let project = Project { id: 1, name: "web".into(), view: json!({}) };
    let e = deploy(&mut server, &project, None, false, true, None, true).await.unwrap_err();
    assert_eq!(e.exit, UNKNOWN, "{}", e.message);
    assert!(e.message.contains("something went wrong") && e.message.contains("Deploy 4 may still be going"), "{}", e.message);
    served.await.unwrap();
}

#[test]
fn fit_shows_the_servers_words_for_a_new_app_and_every_project() {
    let verdict = |fits: &str, advice: &[&str]| json!({ "fits": fits, "why": format!("because {fits}."), "advice": advice });
    let answer = json!({
        "new_app": verdict("tight", &[]),
        "projects": [{ "name": "shop\u{1b}[2J", "deploy": verdict("no", &["Build it elsewhere"]) }],
        "notes": ["All limits together are more than the server has."],
    });
    let text = fit(&answer);
    let rows: Vec<_> = text.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
    assert_eq!(rows[0], "(a new app) tight because tight.");
    assert!(rows[1].starts_with("shop") && rows[1].ends_with("no because no.") && !text.contains('\u{1b}'), "{text:?}");
    assert_eq!(rows[2..], ["Build it elsewhere.", "All limits together are more than the server has."]);
}
