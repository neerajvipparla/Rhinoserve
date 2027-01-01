//! The "Source" and "Upload a build" cards of the project page, and the form behind the first.

use crate::routes::{AppError, AuthUser, ClientIp, html_status, parent_project, render_project_in, safe_to_repeat};
use crate::sources;
use crate::state::AppState;
use crate::ui::{alert, card};
use crate::views::ProjectPage;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use maud::{Markup, html};
use rhinoserve_core::models::{Project, User};
use rhinoserve_core::{ssh, util};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct SourceForm {
    /// `address`, `check`, `create-key`, `remove-key` or `forget-hosts`.
    action: String,
    #[serde(default)]
    repo_url: String,
}

/// Change where a project's code comes from, or say what is wrong with the address. Empty: it only
/// takes uploads.
pub(crate) fn set_address(state: &AppState, user: &User, ip: &str, p: &Project, url: &str) -> anyhow::Result<Result<(), &'static str>> {
    if !url.is_empty()
        && let Err(why) = util::validate_repo_url(url) {
            return Ok(Err(why));
        }
    state.db.set_repo_url(p.id, url)?;
    source_changed(state, p.id);
    state.audit(&user.username, ip, "project.repo", &p.name, if url.is_empty() { "removed: uploads only" } else { url });
    Ok(Ok(()))
}

/// What the poller said was about the way things were before.
fn source_changed(state: &AppState, id: i64) {
    state.source_problems.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

pub async fn save(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<SourceForm>,
) -> Result<Response, AppError> {
    let p = parent_project(&state, id)?;
    let page = |status: StatusCode, error: Option<&str>, note: Option<&str>| -> Result<Response, AppError> {
        let p = parent_project(&state, id)?;
        Ok(html_status(status, render_project_in(&state, &user, &p, &headers, error, note, 24)?))
    };
    let done = |note: &str| page(StatusCode::OK, None, Some(note));
    let fail = |why: &str| page(StatusCode::BAD_REQUEST, Some(why), None);
    let changed = || source_changed(&state, id);
    match f.action.as_str() {
        "address" => {
            let url = f.repo_url.trim();
            if url == p.repo_url {
                return done("The repository address is the same as before.");
            }
            if let Err(why) = set_address(&state, &user, &ip, &p, url)? {
                return fail(why);
            }
            done(if url.is_empty() {
                "Saved. This project now only takes uploads. The running app stays as it is."
            } else if state.db.previews_of(id)?.is_empty() {
                "Saved. Check access to see if this server can read it. The next deploy uses it."
            } else {
                "Saved. Check access to see if this server can read it. The next deploy uses it. Previews of branches that this repository does not have will be deleted."
            })
        }
        "create-key" => {
            let (private, public) = ssh::generate_key(&format!("rhinoserve-{}", p.name))?;
            state.db.set_deploy_key(id, Some((&private, &public)))?;
            changed();
            let detail = public.split(' ').next_back().unwrap_or_default();
            state.audit(&user.username, &ip, if p.deploy_key.is_some() { "project.key_replaced" } else { "project.key_created" }, &p.name, &format!("{detail} {}", ssh::fingerprint(&format!("x {public}")).unwrap_or_default()));
            done("This project has a new key. Add its public half where the repository is hosted, then check access.")
        }
        "remove-key" => {
            state.db.set_deploy_key(id, None)?;
            changed();
            state.audit(&user.username, &ip, "project.key_removed", &p.name, "");
            done("The key is deleted here. Remove it where the repository is hosted as well.")
        }
        "forget-hosts" => {
            state.db.set_repo_host_keys(id, None)?;
            changed();
            state.audit(&user.username, &ip, "project.hosts_forgotten", &p.name, "");
            done("Forgotten. The next connection trusts the key the host shows then, and saves it. Check access to see its fingerprint.")
        }
        "check" => {
            if !p.has_repo() {
                return fail(sources::NO_REPO);
            }
            // In a task of its own: a browser that goes away must not leave it half done.
            let (task_state, project) = (state.clone(), p.clone());
            let found = tokio::spawn(async move { sources::look(&task_state, &project).await }).await.map_err(anyhow::Error::from)?;
            if sources::still_there(&state, &p)?.is_none() {
                return Err(AppError::NotFound);
            }
            changed();
            match found {
                Err(e) => fail(&format!("No access: {e:#}.")),
                Ok(look) => {
                    let first = match look.trusted.is_empty() {
                        true => String::new(),
                        false => format!(" This was the first connection to {}. Compare that fingerprint with the one the host publishes.", look.trusted.join(", ")),
                    };
                    match look.commit {
                        Some(commit) => done(&format!("Access works. Branch {} is at commit {}.{first}", p.branch, &commit[..commit.len().min(8)])),
                        None => fail(&format!("This server can read the repository, but it has no branch `{}`. Change the branch in Settings.{first}", p.branch)),
                    }
                }
            }
        }
        _ => fail("unknown action"),
    }
}

/// A form with one button.
fn button(id: i64, action: &str, class: &str, text: &str, confirm: Option<&str>) -> Markup {
    html! {
        form method="post" action=(format!("/projects/{id}/source")) onsubmit=[confirm.map(|c| format!("return confirm('{c}')"))] {
            input type="hidden" name="action" value=(action);
            button class=(format!("btn sm {class}")) type="submit" { (text) }
        }
    }
}

pub fn source_card(v: &ProjectPage) -> Markup {
    let p = v.project;
    let address = ssh::address(&p.repo_url);
    let host = address.as_ref().map(|(host, port)| ssh::known_name(host, *port));
    // Only together: clearing unreadable secrets removes the private half alone.
    let key = p.deploy_key_public.as_ref().filter(|_| p.deploy_key.is_some());
    // What comes after the host: `ssh://git@host/owner/repo.git` or `git@host:owner/repo.git`.
    let after_host = match p.repo_url.strip_prefix("ssh://") {
        Some(rest) => rest.split_once('/'),
        None => p.repo_url.split_once(':'),
    };
    let path = after_host.map_or("", |(_, path)| path).trim_matches('/').trim_end_matches(".git");
    card(Some("Source"), Some("Where the code comes from."), html! {
        div #source {}
        @if let Some(problem) = &v.source_problem { div style="margin-bottom:12px" { (alert("destructive", &format!("New commits are not noticed: {problem}."))) } }
        form method="post" action=(format!("/projects/{}/source", p.id)) {
            div.field { label for="ru" { "Repository address" }
                input.input #ru type="text" name="repo_url" autocomplete="off" autocapitalize="off" spellcheck="false" placeholder="git@github.com:you/app.git"
                    value=(safe_to_repeat(&p.repo_url)) aria-describedby="ruh";
                p.help #ruh { "Empty: this project only takes uploads." }
            }
            div.field { input type="hidden" name="action" value="address"; button.btn type="submit" { "Save address" } }
        }
        @if p.has_repo() {
            @if let Some(key) = key {
                div.field {
                    label for="pk" { "Public key of this project" }
                    textarea #pk readonly rows="3" style="min-height:0" spellcheck="false" { (key) }
                    @match host.as_deref() {
                        None => p.help { "This key is not used: it only works with an SSH address, such as "
                            code { (ssh::from_web_address(&p.repo_url).unwrap_or_else(|| "git@host:owner/repo.git".into())) } "." },
                        Some("github.com") => p.help { "On GitHub, open the repository, then Settings, Deploy keys, "
                            a href=(format!("https://github.com/{path}/settings/keys/new")) rel="noreferrer" target="_blank" { "Add deploy key" }
                            ". Paste this line and leave \"Allow write access\" off." },
                        Some("gitlab.com") => p.help { "On GitLab, open the project, then "
                            a href=(format!("https://gitlab.com/{path}/-/settings/repository")) rel="noreferrer" target="_blank" { "Settings, Repository" }
                            ", Deploy keys, \"Add new key\". Paste this line and leave \"Grant write permissions\" off." },
                        Some("bitbucket.org") => p.help { "On Bitbucket, open the repository, then Repository settings, Access keys, \"Add key\". Paste this line." },
                        Some(host) => p.help { "On " (host) ", look in the repository's settings for \"Deploy keys\" or \"Access keys\", and add this line with read access only. On a server without such a page, add it to "
                            code { "~/.ssh/authorized_keys" } " of the user in the address." },
                    }
                    p.help { "The private half is encrypted here and is never shown. Builds and apps cannot read it." }
                }
            } @else if host.is_some() {
                p.help { "This project has no key of its own, so the server's SSH setup (the keys of root) is used. With its own key, it can read this one repository and nothing else." }
            } @else if let Some(ssh_address) = ssh::from_web_address(&p.repo_url) {
                p.help { "Fetched without a password, which works for public repositories. For a private one, change the address to " code { (ssh_address) } " and create a key." }
            }
            div.row style="margin-top:8px" {
                (button(p.id, "check", "outline", "Check access", None))
                @if key.is_some() {
                    (button(p.id, "create-key", "ghost", "Replace key", Some("Replace this key? The old one is deleted at once, and deploys fail until the new one is added where the repository is hosted.")))
                    (button(p.id, "remove-key", "ghost", "Remove key", Some("Remove this key? Without it, this server may not be able to read the repository.")))
                } @else if host.is_some() {
                    (button(p.id, "create-key", "outline", "Create a key", None))
                }
            }
            @if let Some(lines) = &p.repo_host_keys {
                p.help style="margin-top:8px" { "Hosts trusted on the first connection. If one shows another key later, nothing is fetched from it." }
                ul.small { @for line in lines.lines() { li { code { (sources::describe_host(line)) } } } }
                (button(p.id, "forget-hosts", "ghost", "Forget the saved host key", Some("Forget it? Only do this if the host says that its key was replaced. The next connection trusts whatever key it is shown.")))
            }
        }
    })
}

/// Shared by both examples. Everything is read from the environment, and nothing from a commit is
/// ever part of the script: a commit message can hold anything.
fn upload_step(url: &str, project: i64) -> String {
    format!(
        r#"      - name: Upload, and wait until it is live
        env:
          SERVER: {url}
          PROJECT: "{project}"
          TOKEN: ${{{{ secrets.RHINOSERVE_TOKEN }}}}
        run: |
          # Tries again while another upload with this token is on its way.
          curl --silent --show-error --fail-with-body --retry 5 --retry-delay 30 -o answer.json \
            -H "Authorization: Bearer $TOKEN" \
            -H "X-Commit: $(git rev-parse HEAD)" \
            -H "X-Commit-Message: $(git log -1 --format=%s)" \
            -H "X-SHA256: $(sha256sum app.tar.gz | cut -d ' ' -f 1)" \
            -X POST -T app.tar.gz "$SERVER/api/v1/projects/$PROJECT/upload" || {{ cat answer.json; exit 1; }}
          deploy=$(jq -r .deploy_id answer.json)
          for i in $(seq 120); do
            answer=$(curl --silent --show-error --fail-with-body -H "Authorization: Bearer $TOKEN" "$SERVER/api/v1/deploys/$deploy") || {{ sleep 5; continue; }}
            case $(echo "$answer" | jq -r .status) in
              live | superseded) echo "Deploy $deploy is live"; exit 0 ;;
              failed | cancelled | stopped) echo "$answer" | jq -r '.status + ": " + (.error // "")'; exit 1 ;;
            esac
            sleep 5
          done
          echo "Deploy $deploy is not live after 10 minutes"; exit 1
"#
    )
}

fn workflow(branch: &str, arm: bool, steps: &str, upload: &str) -> String {
    let runner = if arm { "ubuntu-24.04-arm" } else { "ubuntu-latest" };
    format!(
        "name: Deploy\non:\n  push:\n    branches: [\"{branch}\"]\n# Never two at once, and the newest push wins.\nconcurrency: deploy\njobs:\n  deploy:\n    runs-on: {runner}\n    permissions:\n      contents: read\n    steps:\n      - uses: actions/checkout@v5\n{steps}{upload}"
    )
}

/// For a server of the kind this one is. Linked with musl, so that it runs whatever version of the C
/// library the server has.
pub fn rust_example(url: &str, project: i64, branch: &str, arm: bool) -> String {
    let target = if arm { "aarch64-unknown-linux-musl" } else { "x86_64-unknown-linux-musl" };
    let steps = format!(
        r#"      - name: Build
        run: |
          sudo apt-get update && sudo apt-get install -y musl-tools
          rustup target add {target}
          cargo build --release --locked --target {target}
      - name: Pack the program
        run: |
          # The program's name, if it is not the repository's. Copy other files it needs beside it.
          name=${{GITHUB_REPOSITORY#*/}}
          mkdir pack
          cp "target/{target}/release/$name" pack/
          tar -czf app.tar.gz -C pack .
"#
    );
    workflow(branch, arm, &steps, &upload_step(url, project))
}

pub fn node_example(url: &str, project: i64, branch: &str, arm: bool) -> String {
    let steps = r#"      - uses: actions/setup-node@v5
        with:
          node-version: 24 # the version your server has
      - name: Build
        run: |
          npm ci
          npm run build --if-present
          npm prune --omit=dev
      - name: Pack the app with its packages
        run: |
          tar -czf "$RUNNER_TEMP/app.tar.gz" --exclude=./.git .
          mv "$RUNNER_TEMP/app.tar.gz" .
"#;
    workflow(branch, arm, steps, &upload_step(url, project))
}

/// The commands that pack a folder and send it.
pub fn from_terminal(url: &str, project: i64) -> String {
    format!(
        "tar -czf app.tar.gz -C folder-with-the-files .\ncurl --fail-with-body -H \"Authorization: Bearer $TOKEN\" -X POST -T app.tar.gz \\\n  {url}/api/v1/projects/{project}/upload"
    )
}

pub fn upload_card(v: &ProjectPage) -> Markup {
    let (p, arm) = (v.project, cfg!(target_arch = "aarch64"));
    let plain = v.base_url.starts_with("http://");
    card(Some("Upload a build"), Some("Build somewhere else, such as in GitHub Actions, and send only the files to run. Recommended for Rust, and for servers with 1 GB of memory."), html! {
        div #upload {}
        p.small { "Send a " code { ".tar.gz" } " of the files to run. It is started and checked like every deploy, and you can roll back to it. There is no build on this server." }
        ol.howto.small style="margin-top:8px" {
            li { a href="/account" { "Create an API token" } " that is limited to this project." }
            li { "In the repository on GitHub, open Settings, Secrets and variables, Actions, and save it as " code { "RHINOSERVE_TOKEN" } "." }
            li { "Save one of the examples below as " code { ".github/workflows/deploy.yml" } " and push." }
        }
        @if v.hook_is_local { div style="margin:12px 0" { (alert("", "You are looking at this page through an address that only works on your own machine, and the examples show that address. Replace it with the one this server is reached at from outside.")) } }
        @else if plain { div style="margin:12px 0" { (alert("", "The address in the examples is not encrypted, so others on the way can read the token. Turn on HTTPS for the dashboard first, on the HTTPS page.")) } }
        @if p.auto_deploy && p.has_repo() { div style="margin:12px 0" { (alert("", "Auto-deploy is on, so a push is also built on this server. Turn it off if you upload builds.")) } }
        details { summary { "GitHub Actions for Rust" } pre.log #example-rust { (rust_example(v.base_url, p.id, &p.branch, arm)) } }
        details { summary { "GitHub Actions for Node.js" } pre.log #example-node { (node_example(v.base_url, p.id, &p.branch, arm)) } }
        details { summary { "From a terminal" } pre.log #example-curl { (from_terminal(v.base_url, p.id)) } }
        p.help style="margin-top:8px" {
            "At most " (crate::uploads::MAX_MB) " MB packed and 2 GB unpacked. A single program is started by itself, and a folder with "
            code { "package.json" } " with its start script. For anything else, set the start command under Commands, or put a " code { "rhinoserve.toml" } " in the archive. "
            "The headers " code { "X-Commit" } ", " code { "X-Commit-Message" } " and " code { "X-SHA256" } " are optional."
        }
    })
}
