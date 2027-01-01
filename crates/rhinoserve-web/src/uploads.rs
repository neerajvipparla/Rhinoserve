//! Deploying a build that was made somewhere else: `POST /api/v1/projects/{id}/upload` takes a
//! `.tar.gz` of the files to run. It then goes the way of every deploy, without the build.
//!
//! The file is written to the disk as it arrives and looked at only by [`crate::sources::unpack`].
//! Until it is complete no deploy exists, so an upload that is cut off changes nothing.

use crate::{deploy, sources};
use crate::routes::{AppError, ClientIp};
use crate::state::AppState;
use crate::tokens::ApiAuth;
use anyhow::{Context, Result, anyhow};
use axum::{Extension, Json};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use rhinoserve_core::config::ProjectConfig;
use rhinoserve_core::models::{Plan, status};
use rhinoserve_proxy::LongBody;
use rhinoserve_run::exec::append_log;
use rhinoserve_run::fetch::one_line;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// The largest archive.
pub const MAX_MB: u64 = 512;
/// What has to stay free on the disk. The unpacked files need room as well, and are checked again.
const MIN_FREE: u64 = 256 << 20;
/// For the whole upload: the largest one over a line with 1 Mbit/s takes 75 minutes.
const TIME_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);
/// What an upload has to keep up on average, in bytes a second. One that only trickles in would keep
/// its place from others. One that stops moving is ended by the proxy's limits.
const SLOWEST: u64 = 20_000;
const _: () = assert!((MAX_MB << 20) / 115_000 < TIME_LIMIT.as_secs(), "1 Mbit/s is enough for the largest upload");
/// How many may arrive at the same time.
const PLACES: usize = 2;

/// The file while it arrives. Deleted unless it became a deploy's.
struct Arriving(PathBuf);

impl Drop for Arriving {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// An upload's place among those that arrive. A project gets one, and so does a token (or a signed-in
/// user), so that nobody can keep all others out.
struct Place(AppState, i64);

impl Place {
    fn take(state: &AppState, project: i64, auth: &ApiAuth) -> Result<Self, &'static str> {
        let (user, token) = (auth.user.id, auth.token.as_ref().map(|t| t.id));
        let mut arriving = state.uploads.lock().unwrap_or_else(|e| e.into_inner());
        if arriving.iter().any(|(p, u, t)| *p == project || (*u, *t) == (user, token)) {
            return Err("another upload to this project, or with this token, is still arriving. Try again when it is done");
        }
        if arriving.len() >= PLACES {
            return Err("two uploads are already arriving. Try again in a minute");
        }
        arriving.push((project, user, token));
        Ok(Self(state.clone(), project))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.uploads.lock().unwrap_or_else(|e| e.into_inner()).retain(|(project, ..)| *project != self.1);
    }
}

fn refuse(status: StatusCode, why: impl std::fmt::Display) -> Response {
    (status, Json(serde_json::json!({ "error": why.to_string() }))).into_response()
}

/// An optional header that describes the upload. Messages can hold any language, so not just ASCII.
fn about(headers: &HeaderMap, name: &str) -> Option<String> {
    let text = one_line(&String::from_utf8_lossy(headers.get(name)?.as_bytes()));
    Some(text.trim().to_string()).filter(|t| !t.is_empty())
}

fn is_hex(text: &str, lengths: std::ops::RangeInclusive<usize>) -> bool {
    lengths.contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

pub async fn upload(
    State(state): State<AppState>,
    auth: ApiAuth,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    long: Option<Extension<LongBody>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, AppError> {
    let project = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    if project.parent_id.is_some() {
        return Ok(refuse(StatusCode::BAD_REQUEST, "a preview is deployed from its branch. Upload to the project it belongs to"));
    }
    let (commit, message, expected) = (about(&headers, "x-commit"), about(&headers, "x-commit-message"), about(&headers, "x-sha256").map(|s| s.to_lowercase()));
    if commit.as_ref().is_some_and(|c| !is_hex(c, 7..=64)) {
        return Ok(refuse(StatusCode::BAD_REQUEST, "X-Commit must be a commit id: 7 to 64 characters, 0-9 and a-f"));
    }
    if expected.as_ref().is_some_and(|s| !is_hex(s, 64..=64)) {
        return Ok(refuse(StatusCode::BAD_REQUEST, "X-SHA256 must be the SHA-256 of the file: 64 characters, 0-9 and a-f"));
    }
    let too_large = || refuse(StatusCode::PAYLOAD_TOO_LARGE, format!("the file is larger than {MAX_MB} MB, which is the limit"));
    let announced: u64 = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(0);
    if announced > MAX_MB << 20 {
        return Ok(too_large());
    }
    let _place = match Place::take(&state, id, &auth) {
        Ok(place) => place,
        Err(why) => return Ok(([(header::RETRY_AFTER, "30")], refuse(StatusCode::SERVICE_UNAVAILABLE, why)).into_response()),
    };
    let no_room = |more: u64| {
        let free = rhinoserve_run::stats::disk_free_bytes(state.paths.root())?;
        (free < MIN_FREE + more).then(|| {
            refuse(
                StatusCode::INSUFFICIENT_STORAGE,
                format!("there is not enough room on the server's disk: {} MB is free, and {} MB has to stay free. Delete files you no longer need, then try again", free >> 20, MIN_FREE >> 20),
            )
        })
    };
    if let Some(full) = no_room(announced) {
        return Ok(full);
    }

    let dir = state.paths.uploads_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let arriving = Arriving(dir.join(format!("{}.part", rhinoserve_core::auth::new_token())));
    let mut file = tokio::fs::File::create_new(&arriving.0).await.context("creating the file for an upload")?;
    // Forms have to arrive within seconds. This may take as long as [`TIME_LIMIT`].
    if let Some(Extension(long)) = long {
        long.allow();
    }
    let (mut hash, mut size, mut start) = (Sha256::new(), 0u64, Vec::<u8>::new());
    let mut body = body.into_data_stream();
    let begun = tokio::time::Instant::now();
    loop {
        let deadline = begun + TIME_LIMIT.min(Duration::from_secs(60 + size / SLOWEST));
        let piece = match tokio::time::timeout_at(deadline, body.next()).await {
            Err(_) => return Ok(refuse(StatusCode::REQUEST_TIMEOUT, format!("the upload was too slow. It has to arrive with at least {} KB a second, and within two hours", SLOWEST / 1000))),
            Ok(None) => break,
            // Cut off. Most likely nobody is left to read this.
            Ok(Some(Err(e))) => return Ok(refuse(StatusCode::BAD_REQUEST, format!("the upload was cut off: {e}"))),
            Ok(Some(Ok(piece))) => piece,
        };
        let before = size;
        size += piece.len() as u64;
        if size > MAX_MB << 20 {
            return Ok(too_large());
        }
        if start.len() < 2 {
            start.extend(piece.iter().take(2));
            if start.len() >= 2 && start[..2] != [0x1f, 0x8b] {
                return Ok(refuse(StatusCode::BAD_REQUEST, "this is not a .tar.gz file. Make one with: tar -czf app.tar.gz -C <folder> ."));
            }
        }
        // Every 16 MB, for a sender that did not say how much is coming, or for somebody else filling it.
        if before >> 24 != size >> 24
            && let Some(full) = no_room(0) {
                return Ok(full);
            }
        hash.update(&piece);
        file.write_all(&piece).await.context("writing an upload")?;
    }
    file.flush().await.context("writing an upload")?;
    drop(file);
    if size == 0 {
        return Ok(refuse(StatusCode::BAD_REQUEST, "the request has no file in it. Send the .tar.gz as its body"));
    }
    let hash = format!("{:x}", hash.finalize());
    if expected.is_some_and(|expected| expected != hash) {
        return Ok(refuse(StatusCode::BAD_REQUEST, format!("the file was damaged on the way: its SHA-256 is {hash}, which is not what X-SHA256 says")));
    }

    // All that was checked at the start is long ago: since then the token may have been revoked, and the
    // project deleted and its number given to another. Nothing waits from here on until the deploy is on
    // its way, so neither can happen in between, and a sender that goes away leaves nothing half done.
    if !auth.still_valid(&state, &headers)? {
        return Ok(refuse(StatusCode::UNAUTHORIZED, "the API token expired or was revoked while the upload arrived, or you signed out"));
    }
    let project = sources::still_there(&state, &project)?.ok_or(AppError::NotFound)?;
    let deploy_id = state.db.create_upload_deploy(id, &project.branch, commit.as_deref(), message.as_deref())?;
    if let Err(e) = std::fs::rename(&arriving.0, state.paths.upload(deploy_id)) {
        state.db.fail_deploy(deploy_id, "the uploaded file could not be stored")?;
        return Err(anyhow!("storing an upload: {e}").into());
    }
    deploy::spawn_deploy(&state, id, deploy_id);
    state.audit(&auth.actor(), &ip, "deploy.upload", &project.name, &format!("deploy {deploy_id}, {} KB, SHA-256 {hash}", size.div_ceil(1024)));
    replace_waiting(&state, id, deploy_id).await;
    Ok((StatusCode::ACCEPTED, Json(serde_json::json!({ "deploy_id": deploy_id, "sha256": hash }))).into_response())
}

/// One upload per project may wait for its turn, and the newest is the one that counts: each holds as
/// much of the disk as it is large, for as long as others are being built.
async fn replace_waiting(state: &AppState, project_id: i64, deploy_id: i64) {
    let unfinished = state.db.unfinished_deploys().unwrap_or_else(|e| {
        tracing::error!("looking for uploads that deploy {deploy_id} replaces: {e:#}");
        Vec::new()
    });
    for old in unfinished.iter().filter(|d| d.project_id == project_id && d.id < deploy_id && d.is_upload() && d.status == status::QUEUED) {
        append_log(&state.paths.build_log(project_id, old.id), &format!("replaced by a newer upload, deploy {deploy_id}"));
        // An error means that it began or ended just now.
        if let Err(e) = deploy::cancel_deploy(state, project_id, old.id).await {
            tracing::warn!("deploy {} was not replaced by deploy {deploy_id}: {e:#}", old.id);
        }
    }
}

/// How to run what was uploaded. It is built already, so there is nothing to install or build, except for
/// a Python app: an environment names folders of the computer it was made on, so none can be uploaded.
pub fn plan(release: &std::path::Path, cfg: &ProjectConfig) -> Result<Plan> {
    let mut plan = match rhinoserve_build::detect(release, cfg) {
        Ok(plan) => plan,
        Err(e) => {
            let (only, folder) = look_inside(release)?;
            if let Some(program) = only {
                let mut cfg = cfg.clone();
                cfg.app.start = Some(format!("./{program}"));
                rhinoserve_build::detect(release, &cfg)?
            } else if let Some(folder) = folder {
                return Err(anyhow!("the archive holds one folder, `{folder}`, and nothing beside it. Pack what is inside that folder: tar -czf app.tar.gz -C {folder} ."));
            } else {
                return Err(anyhow!("{e:#}. For an upload you can also set the start command on the project page, or pack a single program"));
            }
        }
    };
    if plan.stack != "python" {
        (plan.install, plan.build, plan.path) = (None, Vec::new(), Vec::new());
    }
    Ok(plan)
}

/// The only program at the top of a release, if there is exactly one, and its only entry, if that is a
/// folder. Names that would need quoting in a shell do not count.
fn look_inside(release: &std::path::Path) -> Result<(Option<String>, Option<String>)> {
    use std::os::unix::fs::PermissionsExt;
    let (mut programs, mut folders, mut all) = (Vec::new(), Vec::new(), 0);
    for entry in std::fs::read_dir(release)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b"._") {
            continue; // what a Mac packs beside each file
        }
        all += 1;
        let Some(name) = entry.file_name().to_str().map(String::from).filter(|n| !n.starts_with('-') && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))) else {
            continue;
        };
        let meta = entry.metadata()?; // of a link itself, not of what it points to
        if meta.is_dir() {
            folders.push(name);
        } else if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
            programs.push(name);
        }
    }
    Ok(((programs.len() == 1).then(|| programs.remove(0)), (all == 1).then(|| folders.pop()).flatten()))
}
