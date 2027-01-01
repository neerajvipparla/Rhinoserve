//! Queries. All of them are plain functions on [`Db`] so callers never see SQL.

use crate::db::Db;
use crate::models::{Alert, ApiToken, AuditEntry, Check, Deploy, JobRun, MetricPoint, Project, RequestTotals, RouteSample, RouteTotals, TwoFactor, User, status};
use crate::secrets::{self, SECRET_SETTINGS, SecretKey};
use crate::util::now;
use anyhow::{Result, bail};
use crate::sql::{Conn, OptionalExtension, Row, params, params_from_iter};

/// The one-time link to the web setup: the hash of its code, a space, and when its time is up.
const SETUP_LINK: &str = "setup.link";
/// How far the web setup has come. Absent on a server that was not set up through it, and once it is
/// finished.
pub const SETUP_STEP: &str = "setup.step";
const UPSERT_SETTING: &str = "INSERT INTO settings (key, value) VALUES (?1, ?2)
                              ON CONFLICT(key) DO UPDATE SET value = excluded.value";

const PROJECT_COLS: &str = "id,name,repo_url,branch,auto_deploy,env,current_deploy_id,created_at,\
    webhook_secret,parent_id,previews_enabled,preview_domain,max_previews,preview_env,\
    preview_inherit_env,doppler_token,doppler_preview_token,\
    install_command,build_commands,start_command,health_path,public_port,memory_limit_mb,\
    deploy_key,deploy_key_public,repo_host_keys,background";
const JOB_RUN_COLS: &str = "id,project_id,deploy_id,job,due,started_at,finished_at,ok,detail,skipped";
const DEPLOY_COLS: &str = "id,project_id,branch,commit_sha,status,port,pid,error,plan,source,\
                           created_at,started_at,finished_at,commit_message";

/// A project with its secrets opened, or marked `unreadable`.
fn project_row(key: Option<&SecretKey>, r: &Row) -> crate::sql::Result<Project> {
    let id: i64 = r.get(0)?;
    let mut unreadable = None;
    let mut open = |column: &'static str, i: usize| -> crate::sql::Result<Option<String>> {
        let Some(stored) = r.get::<Option<String>>(i)? else { return Ok(None) };
        Ok(secrets::open(key, "projects", column, id, stored).map_err(|e| unreadable = Some(e.to_string())).ok())
    };
    let mut project = Project {
        id,
        name: r.get(1)?,
        repo_url: r.get(2)?,
        branch: r.get(3)?,
        auto_deploy: r.get::<i64>(4)? != 0,
        env: open("env", 5)?.unwrap_or_default(),
        current_deploy_id: r.get(6)?,
        created_at: r.get(7)?,
        webhook_secret: open("webhook_secret", 8)?,
        parent_id: r.get(9)?,
        previews_enabled: r.get::<i64>(10)? != 0,
        preview_domain: r.get(11)?,
        max_previews: r.get(12)?,
        preview_env: open("preview_env", 13)?.unwrap_or_default(),
        preview_inherit_env: r.get::<i64>(14)? != 0,
        doppler_token: open("doppler_token", 15)?,
        doppler_preview_token: open("doppler_preview_token", 16)?,
        install_command: r.get(17)?,
        build_commands: r.get(18)?,
        start_command: r.get(19)?,
        health_path: r.get(20)?,
        public_port: r.get(21)?,
        memory_limit_mb: r.get(22)?,
        background: Default::default(),
        deploy_key: open("deploy_key", 23)?,
        deploy_key_public: r.get(24)?,
        repo_host_keys: r.get(25)?,
        unreadable: None,
    };
    if let Some(text) = r.get::<Option<String>>(26)? {
        match serde_json::from_str(&text) {
            Ok(settings) => project.background = settings,
            // Going on without the list of kept folders could cost the owner their files.
            Err(e) => unreadable = Some(format!("the workers, jobs and kept folders of project {id} cannot be read: {e}")),
        }
    }
    project.unreadable = unreadable;
    Ok(project)
}

/// For loading one project: unlike in a list, an unreadable secret is an error.
fn readable(project: Option<Project>) -> Result<Option<Project>> {
    if let Some(p) = &project {
        p.secrets_ok()?;
    }
    Ok(project)
}

/// The columns of a metrics row, in the order they are bound, and the `DO UPDATE` that replaces
/// every one but the key. (`INSERT OR REPLACE` is SQLite-only; `ON CONFLICT` works in both.)
const METRIC_COLS: &str = "scope, ts, cpu, mem_bytes, load_pct, mem_pct, disk_pct, req, s2xx, s3xx, s4xx, s5xx, limited, bytes_out, span_s, p50_ms, p95_ms";
const METRIC_UPDATE: &str = "cpu = excluded.cpu, mem_bytes = excluded.mem_bytes, load_pct = excluded.load_pct,
    mem_pct = excluded.mem_pct, disk_pct = excluded.disk_pct, req = excluded.req, s2xx = excluded.s2xx,
    s3xx = excluded.s3xx, s4xx = excluded.s4xx, s5xx = excluded.s5xx, limited = excluded.limited,
    bytes_out = excluded.bytes_out, span_s = excluded.span_s, p50_ms = excluded.p50_ms, p95_ms = excluded.p95_ms";

const ALERT_COLS: &str =
    "id,kind,scope,project_id,message,state,started_at,resolved_at,last_delivery_error";

fn alert_row(r: &Row) -> crate::sql::Result<Alert> {
    Ok(Alert {
        id: r.get(0)?,
        kind: r.get(1)?,
        scope: r.get(2)?,
        project_id: r.get(3)?,
        message: r.get(4)?,
        state: r.get(5)?,
        started_at: r.get(6)?,
        resolved_at: r.get(7)?,
        last_delivery_error: r.get(8)?,
    })
}

fn job_run_row(r: &Row) -> crate::sql::Result<JobRun> {
    Ok(JobRun {
        id: r.get(0)?,
        project_id: r.get(1)?,
        deploy_id: r.get(2)?,
        job: r.get(3)?,
        due: r.get(4)?,
        started_at: r.get(5)?,
        finished_at: r.get(6)?,
        ok: r.get(7)?,
        detail: r.get(8)?,
        skipped: r.get(9)?,
    })
}

fn alert_by_id(c: &Conn, id: i64) -> Result<Alert> {
    Ok(c.query_row(&format!("SELECT {ALERT_COLS} FROM alerts WHERE id = ?1"), [id], alert_row)?)
}

/// What an automatic trigger (webhook or poll) did.
#[derive(Debug, PartialEq, Eq)]
pub enum AutoTrigger {
    Created(i64),
    Skipped(&'static str),
}

fn deploy_row(r: &Row) -> crate::sql::Result<Deploy> {
    Ok(Deploy {
        id: r.get(0)?,
        project_id: r.get(1)?,
        branch: r.get(2)?,
        commit_sha: r.get(3)?,
        status: r.get(4)?,
        port: r.get(5)?,
        pid: r.get(6)?,
        error: r.get(7)?,
        plan: r.get(8)?,
        source: r.get(9)?,
        created_at: r.get(10)?,
        started_at: r.get(11)?,
        finished_at: r.get(12)?,
        commit_message: r.get(13)?,
    })
}

const TOKEN_COLS: &str = "id, user_id, name, project_id, created_at, expires_at, last_used_at";

fn token_row(r: &Row) -> crate::sql::Result<ApiToken> {
    Ok(ApiToken {
        id: r.get(0)?,
        user_id: r.get(1)?,
        name: r.get(2)?,
        project_id: r.get(3)?,
        created_at: r.get(4)?,
        expires_at: r.get(5)?,
        last_used_at: r.get(6)?,
    })
}

/// The password or the two-factor sign-in was changed after a request had proved that it knew them,
/// so the proof no longer counts.
#[derive(Debug)]
pub struct CredentialsChanged;

impl std::fmt::Display for CredentialsChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the password or two-factor sign-in was changed in the meantime")
    }
}

impl std::error::Error for CredentialsChanged {}

/// Make sure that `checked`, the hash a password was checked against a moment ago, is still the
/// user's, and keep it so until the transaction ends. Checks wait in a queue, and someone who
/// changes their password must also shut out whoever is waiting there with the old one.
///
/// An update and not a select, so that it waits for a change which another process (`rhinoserve user
/// reset-password`) is in the middle of.
fn still_current(tx: &Conn, user_id: i64, checked: &str) -> Result<()> {
    match tx.execute("UPDATE users SET password_hash = ?2 WHERE id = ?1 AND password_hash = ?2", params![user_id, checked])? {
        0 => Err(CredentialsChanged.into()),
        _ => Ok(()),
    }
}

fn insert_user(tx: &Conn, username: &str, password_hash: &str) -> Result<i64> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE lower(username) = lower(?1))",
        [username],
        |r| r.get(0),
    )?;
    if exists {
        bail!("user `{username}` already exists");
    }
    Ok(tx.insert_id(
        "INSERT INTO users (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
        params![username, password_hash, now()],
    )?)
}

fn insert_session(c: &Conn, token_hash: &str, user_id: i64, ttl_secs: i64) -> Result<()> {
    let t = now();
    c.execute("DELETE FROM sessions WHERE expires_at < ?1", [t])?;
    c.execute(
        "INSERT INTO sessions (token_hash, user_id, created_at, expires_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![token_hash, user_id, t, t + ttl_secs],
    )?;
    Ok(())
}

fn end_sessions(c: &Conn, user_id: i64, keep: Option<&str>) -> Result<()> {
    c.execute("DELETE FROM sessions WHERE user_id = ?1 AND token_hash <> ?2", params![user_id, keep.unwrap_or("")])?;
    Ok(())
}

fn replace_codes(c: &Conn, user_id: i64, hashes: &[String]) -> Result<()> {
    c.execute("DELETE FROM recovery_codes WHERE user_id = ?1", [user_id])?;
    for hash in hashes {
        c.execute("INSERT INTO recovery_codes (user_id, code_hash) VALUES (?1, ?2)", params![user_id, hash])?;
    }
    Ok(())
}

impl Db {
    // ---- users and sessions ----

    pub fn create_user(&self, username: &str, password_hash: &str) -> Result<i64> {
        self.with(|c| {
            c.transaction(|tx| {
                // Someone may be claiming the setup link right now: see `claim_setup_link`.
                tx.execute("DELETE FROM settings WHERE key = ?1", [SETUP_LINK])?;
                insert_user(tx, username, password_hash)
            })
        })
    }

    // ---- the first owner, through the web ----

    /// Make this the setup link, in place of any earlier one. Only the hash of its code is kept.
    /// `false`: someone has an account already, so there is nothing to set up.
    pub fn set_setup_link(&self, code_hash: &str, ttl_secs: i64) -> Result<bool> {
        if self.user_count()? > 0 {
            return Ok(false);
        }
        self.set_setting(SETUP_LINK, &format!("{code_hash} {}", now() + ttl_secs))?;
        Ok(true)
    }

    /// The stored setup link, if `code_hash` is its code and its time is not up.
    fn setup_link(&self, code_hash: &str) -> Result<Option<String>> {
        Ok(self.get_setting(SETUP_LINK)?.filter(|link| {
            let (hash, ends) = link.split_once(' ').unwrap_or_default();
            crate::auth::same(hash, code_hash) && ends.parse().is_ok_and(|ends: i64| ends > now())
        }))
    }

    pub fn setup_link_fits(&self, code_hash: &str) -> Result<bool> {
        Ok(self.setup_link(code_hash)?.is_some())
    }

    /// Use the setup link up and create the owner. `None`: the link is not good, or no longer.
    /// `step` is where the rest of the setup starts; see [`SETUP_STEP`].
    pub fn claim_setup_link(&self, code_hash: &str, username: &str, password_hash: &str, step: &str) -> Result<Option<i64>> {
        let Some(link) = self.setup_link(code_hash)? else { return Ok(None) };
        self.with(|c| {
            c.transaction(|tx| {
                // The link is taken before anything else. So of two people with the same link, or one
                // of them and `rhinoserve init`, the second waits here and then finds nothing to take.
                if tx.execute("DELETE FROM settings WHERE key = ?1 AND value = ?2", params![SETUP_LINK, link])? != 1 {
                    return Ok(None);
                }
                if tx.query_row("SELECT COUNT(*) FROM users", (), |r| r.get::<i64>(0))? > 0 {
                    return Ok(None);
                }
                let id = insert_user(tx, username, password_hash)?;
                // In here too: an owner whose browser never saw the answer goes on with the setup
                // after signing in.
                tx.execute(UPSERT_SETTING, params![SETUP_STEP, step])?;
                Ok(Some(id))
            })
        })
    }

    pub fn user_count(&self) -> Result<i64> {
        self.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM users", (), |r| r.get(0))?))
    }

    /// Returns the user and their password hash.
    pub fn user_by_name(&self, username: &str) -> Result<Option<(User, String)>> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT id, username, password_hash FROM users WHERE lower(username) = lower(?1)",
                [username],
                |r| {
                    Ok((
                        User {
                            id: r.get(0)?,
                            username: r.get(1)?,
                        },
                        r.get(2)?,
                    ))
                },
            )
            .optional()?)
        })
    }

    /// Like [`user_by_name`](Self::user_by_name).
    pub fn user_by_id(&self, id: i64) -> Result<Option<(User, String)>> {
        self.with(|c| {
            Ok(c.query_row("SELECT id, username, password_hash FROM users WHERE id = ?1", [id], |r| {
                Ok((User { id: r.get(0)?, username: r.get(1)? }, r.get(2)?))
            })
            .optional()?)
        })
    }

    /// A session without any check, for tests. To sign someone in, use [`sign_in`](Self::sign_in).
    pub fn create_session(&self, token_hash: &str, user_id: i64, ttl_secs: i64) -> Result<()> {
        self.with(|c| insert_session(c, token_hash, user_id, ttl_secs))
    }

    /// Start a session for someone whose password was checked against the hash `checked`, and, if
    /// `with_code`, who also gave a two-factor or recovery code. [`CredentialsChanged`] if that is
    /// not (any more) what this user needs to sign in.
    pub fn sign_in(&self, token_hash: &str, user_id: i64, ttl_secs: i64, checked: &str, with_code: bool) -> Result<()> {
        self.with(|c| {
            c.transaction(|tx| {
                still_current(tx, user_id, checked)?;
                let needs_code = tx.query_row("SELECT COUNT(totp_secret) FROM users WHERE id = ?1", [user_id], |r| r.get::<i64>(0))? > 0;
                if needs_code && !with_code {
                    return Err(CredentialsChanged.into());
                }
                insert_session(tx, token_hash, user_id, ttl_secs)
            })
        })
    }

    pub fn user_for_session(&self, token_hash: &str) -> Result<Option<User>> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT u.id, u.username FROM sessions s JOIN users u ON u.id = s.user_id
                 WHERE s.token_hash = ?1 AND s.expires_at > ?2",
                params![token_hash, now()],
                |r| {
                    Ok(User {
                        id: r.get(0)?,
                        username: r.get(1)?,
                    })
                },
            )
            .optional()?)
        })
    }

    pub fn delete_session(&self, token_hash: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM sessions WHERE token_hash = ?1", [token_hash])?;
            Ok(())
        })
    }

    /// Sign a user out everywhere.
    pub fn end_sessions(&self, user_id: i64) -> Result<()> {
        self.with(|c| end_sessions(c, user_id, None))
    }

    // What asks for the password takes `checked`, the hash it was checked against, and fails with
    // `CredentialsChanged` if that is not the user's any more. `None` is for root on the server.

    /// Change a password and sign the user out everywhere but in the session `keep` (a token hash;
    /// `None` keeps none). Returns whether there is such a user.
    pub fn set_password(&self, user_id: i64, checked: Option<&str>, password_hash: &str, keep: Option<&str>) -> Result<bool> {
        self.with(|c| {
            c.transaction(|tx| {
                if let Some(checked) = checked {
                    still_current(tx, user_id, checked)?;
                }
                let found = tx.execute("UPDATE users SET password_hash = ?2 WHERE id = ?1", params![user_id, password_hash])? > 0;
                end_sessions(tx, user_id, keep)?;
                Ok(found)
            })
        })
    }

    // ---- two-factor sign-in ----

    /// Works without the secret key, unlike [`two_factor`](Self::two_factor).
    pub fn two_factor_on(&self, user_id: i64) -> Result<bool> {
        self.with(|c| Ok(c.query_row("SELECT COUNT(totp_secret) FROM users WHERE id = ?1", [user_id], |r| r.get::<i64>(0))? > 0))
    }

    /// `None` while it is off.
    pub fn two_factor(&self, user_id: i64) -> Result<Option<TwoFactor>> {
        let row = self.with(|c| {
            Ok(c.query_row(
                "SELECT totp_secret, (SELECT COUNT(*) FROM recovery_codes WHERE user_id = ?1) FROM users WHERE id = ?1",
                [user_id],
                |r| Ok((r.get::<Option<String>>(0)?, r.get::<i64>(1)?)),
            )
            .optional()?)
        })?;
        let Some((Some(secret), codes_left)) = row else { return Ok(None) };
        Ok(Some(TwoFactor { secret: secrets::open(self.key(), "users", "totp_secret", user_id, secret)?, codes_left }))
    }

    /// Turn two-factor sign-in on and end the user's other sessions, all or nothing. `step` is the
    /// step of the code that proved the app works, which cannot be used again. An existing setup is
    /// not replaced: that is an error.
    pub fn enable_two_factor(&self, user_id: i64, checked: &str, secret: &str, step: i64, code_hashes: &[String], keep_session: &str) -> Result<()> {
        let sealed = secrets::seal(self.key(), "users", "totp_secret", user_id, secret)?;
        self.with(|c| {
            c.transaction(|tx| {
                still_current(tx, user_id, checked)?;
                let on = tx.execute(
                    "UPDATE users SET totp_secret = ?2, totp_last_step = ?3 WHERE id = ?1 AND totp_secret IS NULL",
                    params![user_id, sealed, step],
                )?;
                if on == 0 {
                    bail!("two-factor sign-in is already on");
                }
                replace_codes(tx, user_id, code_hashes)?;
                end_sessions(tx, user_id, Some(keep_session))
            })
        })
    }

    /// Returns whether it was on.
    pub fn disable_two_factor(&self, user_id: i64, checked: Option<&str>) -> Result<bool> {
        self.with(|c| {
            c.transaction(|tx| {
                if let Some(checked) = checked {
                    still_current(tx, user_id, checked)?;
                }
                replace_codes(tx, user_id, &[])?;
                Ok(tx.execute("UPDATE users SET totp_secret = NULL WHERE id = ?1 AND totp_secret IS NOT NULL", [user_id])? > 0)
            })
        })
    }

    /// Claim the 30-second step of a correct code. False if it, or a later one, was used before.
    pub fn use_totp_step(&self, user_id: i64, step: i64) -> Result<bool> {
        self.with(|c| Ok(c.execute("UPDATE users SET totp_last_step = ?2 WHERE id = ?1 AND totp_last_step < ?2", params![user_id, step])? > 0))
    }

    /// Use up a recovery code. False if there is no such code (any more).
    pub fn use_recovery_code(&self, user_id: i64, code_hash: &str) -> Result<bool> {
        self.with(|c| Ok(c.execute("DELETE FROM recovery_codes WHERE user_id = ?1 AND code_hash = ?2", params![user_id, code_hash])? > 0))
    }

    /// The old codes stop working.
    pub fn replace_recovery_codes(&self, user_id: i64, checked: &str, code_hashes: &[String]) -> Result<()> {
        self.with(|c| {
            c.transaction(|tx| {
                still_current(tx, user_id, checked)?;
                replace_codes(tx, user_id, code_hashes)
            })
        })
    }

    // ---- API tokens ----

    /// `project_id`: `None` gives the token everything its user can do.
    pub fn create_api_token(&self, user_id: i64, checked: &str, name: &str, token_hash: &str, project_id: Option<i64>, expires_at: Option<i64>) -> Result<i64> {
        self.with(|c| {
            c.transaction(|tx| {
                still_current(tx, user_id, checked)?;
                let taken: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM api_tokens WHERE user_id = ?1 AND name = ?2)",
                    params![user_id, name],
                    |r| r.get(0),
                )?;
                if taken {
                    bail!("you already have a token called `{name}`. Pick another name, or revoke the old one first");
                }
                Ok(tx.insert_id(
                    "INSERT INTO api_tokens (user_id, name, token_hash, project_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![user_id, name, token_hash, project_id, now(), expires_at],
                )?)
            })
        })
    }

    /// A user's tokens, newest first.
    pub fn api_tokens(&self, user_id: i64) -> Result<Vec<ApiToken>> {
        self.with(|c| Ok(c.query_all(&format!("SELECT {TOKEN_COLS} FROM api_tokens WHERE user_id = ?1 ORDER BY id DESC"), [user_id], token_row)?))
    }

    /// The token with this hash and the user it acts for, unless it has expired. Records the use,
    /// to the minute, so a busy client does not turn every read into a write.
    pub fn user_for_api_token(&self, token_hash: &str) -> Result<Option<(User, ApiToken)>> {
        self.with(|c| {
            let t = now();
            let token = c
                .query_row(
                    &format!("SELECT {TOKEN_COLS} FROM api_tokens WHERE token_hash = ?1 AND (expires_at IS NULL OR expires_at > ?2)"),
                    params![token_hash, t],
                    token_row,
                )
                .optional()?;
            let Some(token) = token else { return Ok(None) };
            let user = c.query_row("SELECT id, username FROM users WHERE id = ?1", [token.user_id], |r| {
                Ok(User { id: r.get(0)?, username: r.get(1)? })
            })?;
            if token.last_used_at.is_none_or(|last| last <= t - 60) {
                c.execute("UPDATE api_tokens SET last_used_at = ?2 WHERE id = ?1", params![token.id, t])?;
            }
            Ok(Some((user, token)))
        })
    }

    /// Delete one of this user's tokens. Returns its name, or `None` if the user has no such token.
    pub fn delete_api_token(&self, user_id: i64, id: i64) -> Result<Option<String>> {
        self.with(|c| {
            let gone = c.query_all("DELETE FROM api_tokens WHERE id = ?1 AND user_id = ?2 RETURNING name", params![id, user_id], |r| r.get(0))?;
            Ok(gone.into_iter().next())
        })
    }

    // ---- projects ----

    /// `repo_url` is empty for a project that only receives uploads: see [`Project::has_repo`].
    pub fn create_project(&self, name: &str, repo_url: &str, branch: &str) -> Result<i64> {
        self.with(|c| {
            let exists: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE name = ?1)",
                [name],
                |r| r.get(0),
            )?;
            if exists {
                bail!("a project named `{name}` already exists. Pick another name");
            }
            Ok(c.insert_id(
                "INSERT INTO projects (name, repo_url, branch, created_at, memory_limit_mb) VALUES (?1,?2,?3,?4,?5)",
                params![name, repo_url, branch, now(), crate::config::DEFAULT_MEMORY_MB],
            )?)
        })
    }

    /// Production projects only; previews are shown under their parent.
    pub fn list_top_level_projects(&self) -> Result<Vec<Project>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {PROJECT_COLS} FROM projects WHERE parent_id IS NULL ORDER BY name"
            ))?;
            Ok(stmt
                .query_map((), |r| project_row(self.key(), r))?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// Previews of `parent_id`, least recently active first (the order they are evicted in).
    pub fn previews_of(&self, parent_id: i64) -> Result<Vec<Project>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {PROJECT_COLS} FROM projects p WHERE parent_id = ?1
                 ORDER BY COALESCE((SELECT MAX(created_at) FROM deploys WHERE project_id = p.id),
                                   p.created_at) ASC, id ASC"
            ))?;
            Ok(stmt
                .query_map([parent_id], |r| project_row(self.key(), r))?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    pub fn preview_for_branch(&self, parent_id: i64, branch: &str) -> Result<Option<Project>> {
        readable(self.with(|c| {
            Ok(c.query_row(
                &format!("SELECT {PROJECT_COLS} FROM projects WHERE parent_id = ?1 AND branch = ?2"),
                params![parent_id, branch],
                |r| project_row(self.key(), r),
            )
            .optional()?)
        })?)
    }

    /// Projects (and previews) that deploy themselves when their branch moves. Without a repository
    /// there is no branch to watch.
    pub fn list_auto_deploy_projects(&self) -> Result<Vec<Project>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {PROJECT_COLS} FROM projects WHERE auto_deploy = 1 AND repo_url != '' ORDER BY id"
            ))?;
            Ok(stmt
                .query_map((), |r| project_row(self.key(), r))?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    pub fn create_preview(&self, parent_id: i64, name: &str, repo_url: &str, branch: &str) -> Result<i64> {
        self.with(|c| {
            let taken: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE name = ?1)",
                [name],
                |r| r.get(0),
            )?;
            if taken {
                bail!("a project named `{name}` already exists. Pick another name");
            }
            Ok(c.insert_id(
                "INSERT INTO projects (name, repo_url, branch, auto_deploy, parent_id, created_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5)",
                params![name, repo_url, branch, parent_id, now()],
            )?)
        })
    }

    pub fn set_auto_deploy(&self, id: i64, enabled: bool) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE projects SET auto_deploy = ?2 WHERE id = ?1", params![id, enabled])?;
            Ok(())
        })
    }

    /// Change where a project is fetched from, for its previews as well. Empty: it only receives uploads.
    pub fn set_repo_url(&self, id: i64, repo_url: &str) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE projects SET repo_url = ?2 WHERE id = ?1 OR parent_id = ?1", params![id, repo_url])?;
            Ok(())
        })
    }

    /// Give a project its own SSH key, as (private, public), or take it away with `None`.
    pub fn set_deploy_key(&self, id: i64, key: Option<(&str, &str)>) -> Result<()> {
        self.get_project(id)?; // never write over a secret that cannot be read
        let sealed = key.map(|(private, _)| secrets::seal(self.key(), "projects", "deploy_key", id, private)).transpose()?;
        self.with(|c| {
            c.execute(
                "UPDATE projects SET deploy_key = ?2, deploy_key_public = ?3 WHERE id = ?1",
                params![id, sealed, key.map(|(_, public)| public)],
            )?;
            Ok(())
        })
    }

    /// Replace the `known_hosts` lines of the Git hosts that were trusted the first time.
    pub fn set_repo_host_keys(&self, id: i64, lines: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE projects SET repo_host_keys = ?2 WHERE id = ?1", params![id, lines.filter(|l| !l.is_empty())])?;
            Ok(())
        })
    }

    pub fn set_webhook_secret(&self, id: i64, secret: &str) -> Result<()> {
        self.get_project(id)?; // never write over a secret that cannot be read
        self.with(|c| {
            let sealed = secrets::seal(self.key(), "projects", "webhook_secret", id, secret)?;
            c.execute("UPDATE projects SET webhook_secret = ?2 WHERE id = ?1", params![id, sealed])?;
            Ok(())
        })
    }

    /// Give a project a fixed public port, or take it away with `None`. A port can belong to only
    /// one project; the error names the owner.
    pub fn set_public_port(&self, id: i64, port: Option<u16>) -> Result<()> {
        self.with(|c| {
            c.transaction(|tx| {
                if let Some(port) = port {
                    let owner: Option<String> = tx
                        .query_row(
                            "SELECT name FROM projects WHERE public_port = ?1 AND id != ?2",
                            params![port, id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(owner) = owner {
                        bail!("port {port} is already the public port of project `{owner}`. Pick another port");
                    }
                }
                tx.execute("UPDATE projects SET public_port = ?2 WHERE id = ?1", params![id, port])?;
                Ok(())
            })
        })
    }

    /// Projects that have a public port, with the port.
    pub fn public_ports(&self) -> Result<Vec<(i64, u16)>> {
        self.with(|c| {
            Ok(c.query_all(
                "SELECT id, public_port FROM projects WHERE public_port IS NOT NULL ORDER BY id",
                (),
                |r| Ok((r.get::<i64>(0)?, r.get::<u16>(1)?)),
            )?)
        })
    }

    /// Replace a project's build/start overrides. `None` (or blank) means "use the detected one".
    pub fn set_commands(&self, id: i64, o: &crate::config::CommandOverrides) -> Result<()> {
        let blank = |v: &Option<String>| v.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        self.with(|c| {
            c.execute(
                "UPDATE projects SET install_command = ?2, build_commands = ?3, start_command = ?4, health_path = ?5 WHERE id = ?1",
                params![id, blank(&o.install), blank(&o.build), blank(&o.start), blank(&o.health)],
            )?;
            Ok(())
        })
    }

    /// Set (or remove, with `None`) the most memory a project's app may use. It applies the next time
    /// the app starts.
    pub fn set_memory_limit(&self, id: i64, mb: Option<u32>) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE projects SET memory_limit_mb = ?2 WHERE id = ?1", params![id, mb])?;
            Ok(())
        })
    }

    /// What the project page says about kept folders, workers and so on. It applies from the next deploy.
    pub fn set_background(&self, id: i64, settings: &crate::background::BackgroundSettings) -> Result<()> {
        let text = serde_json::to_string(settings)?;
        self.with(|c| {
            c.execute("UPDATE projects SET background = ?2 WHERE id = ?1", params![id, text])?;
            Ok(())
        })
    }

    /// Set (or clear, with `None`) a project's Doppler service tokens. `None` leaves a token
    /// as it is; `Some("")` removes it.
    pub fn set_doppler_tokens(&self, id: i64, token: Option<&str>, preview_token: Option<&str>) -> Result<()> {
        self.get_project(id)?; // never write over a secret that cannot be read
        let clean = |column, t: Option<&str>| t.map(|t| secrets::seal(self.key(), "projects", column, id, t.trim())).transpose();
        let (token, preview_token) = (clean("doppler_token", token)?, clean("doppler_preview_token", preview_token)?);
        self.with(|c| {
            c.transaction(|tx| {
                if let Some(t) = token {
                    tx.execute("UPDATE projects SET doppler_token = ?2 WHERE id = ?1", params![id, Some(t).filter(|t| !t.is_empty())])?;
                }
                if let Some(t) = preview_token {
                    tx.execute("UPDATE projects SET doppler_preview_token = ?2 WHERE id = ?1", params![id, Some(t).filter(|t| !t.is_empty())])?;
                }
                Ok(())
            })
        })
    }

    pub fn set_preview_settings(
        &self,
        id: i64,
        enabled: bool,
        domain: Option<&str>,
        max_previews: u32,
        preview_env: &str,
        inherit_env: bool,
    ) -> Result<()> {
        self.get_project(id)?; // never write over a secret that cannot be read
        let preview_env = secrets::seal(self.key(), "projects", "preview_env", id, preview_env)?;
        self.with(|c| {
            c.execute(
                "UPDATE projects SET previews_enabled = ?2, preview_domain = ?3, max_previews = ?4,
                     preview_env = ?5, preview_inherit_env = ?6 WHERE id = ?1",
                params![id, enabled, domain, max_previews, preview_env, inherit_env],
            )?;
            Ok(())
        })
    }

    /// Decide whether `sha` on `branch` needs a deploy and, if so, queue one, atomically: the
    /// check and the insert happen under one lock, so a webhook and the poller racing on the
    /// same push create a single deploy. The commit is recorded on the new row immediately, so
    /// a deploy that fails before it ever clones (bad variables, say) still counts as having
    /// seen this commit and is not retried every poll.
    ///
    /// `allow_first` lets a webhook start a project's very first deploy; the poller never does.
    pub fn create_auto_deploy(
        &self,
        project_id: i64,
        branch: &str,
        sha: &str,
        source: &str,
        allow_first: bool,
    ) -> Result<AutoTrigger> {
        self.with(|c| {
            c.transaction(|tx| {
                // The newest deploy, and the newest that was built from the repository. An upload says
                // nothing about the branch: without the second one, the next poll would take the branch
                // for changed and deploy it over the upload.
                let latest: Vec<(Option<String>, String)> = tx.query_all(
                    "SELECT commit_sha, source FROM deploys WHERE project_id = ?1 AND branch = ?2 AND (source <> ?3
                       OR id = (SELECT MAX(id) FROM deploys WHERE project_id = ?1 AND branch = ?2))
                     ORDER BY id DESC LIMIT 2",
                    params![project_id, branch, Deploy::UPLOAD],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if !allow_first && latest.iter().all(|(_, source)| source == Deploy::UPLOAD) {
                    return Ok(AutoTrigger::Skipped("never deployed; deploy it once by hand first"));
                }
                // With an upload as the newest, both count. Otherwise only the newest: a push can go back.
                let both = latest.first().is_some_and(|(_, source)| source == Deploy::UPLOAD);
                if latest.iter().take(if both { 2 } else { 1 }).any(|(seen, _)| seen.as_deref() == Some(sha)) {
                    return Ok(AutoTrigger::Skipped("this commit already has a deploy"));
                }
                // A queued deploy has not cloned yet, so it will pick up the branch tip anyway. An
                // upload will not: it brings files of its own.
                let queued: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM deploys WHERE project_id = ?1 AND branch = ?2 AND status = ?3 AND source <> ?4
                         ORDER BY id DESC LIMIT 1",
                        params![project_id, branch, status::QUEUED, Deploy::UPLOAD],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(id) = queued {
                    tx.execute("UPDATE deploys SET commit_sha = ?2 WHERE id = ?1", params![id, sha])?;
                    return Ok(AutoTrigger::Skipped("a deploy is already queued and will pick this up"));
                }
                let id = tx.insert_id(
                    "INSERT INTO deploys (project_id, branch, commit_sha, status, source, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![project_id, branch, sha, status::QUEUED, source, now()],
                )?;
                Ok(AutoTrigger::Created(id))
            })
        })
    }

    /// Works without the secret key, unlike listing them.
    pub fn project_count(&self) -> Result<i64> {
        self.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM projects", (), |r| r.get(0))?))
    }

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        self.with(|c| {
            let mut stmt =
                c.prepare(&format!("SELECT {PROJECT_COLS} FROM projects ORDER BY name"))?;
            Ok(stmt
                .query_map((), |r| project_row(self.key(), r))?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// An error if one of its secrets cannot be decrypted, so that nothing mistakes it for empty.
    pub fn get_project(&self, id: i64) -> Result<Option<Project>> {
        readable(self.find_project(id)?)
    }

    /// Like [`get_project`](Self::get_project), but a project with a damaged secret is returned the
    /// way the lists do it: marked, and without its secrets. For what does not need them, such as
    /// deleting it.
    pub fn find_project(&self, id: i64) -> Result<Option<Project>> {
        self.with(|c| {
            Ok(c.query_row(
                &format!("SELECT {PROJECT_COLS} FROM projects WHERE id = ?1"),
                [id],
                |r| project_row(self.key(), r),
            )
            .optional()?)
        })
    }

    pub fn update_project_settings(&self, id: i64, branch: &str, env: &str) -> Result<()> {
        self.get_project(id)?; // never write over a secret that cannot be read
        let env = secrets::seal(self.key(), "projects", "env", id, env)?;
        self.with(|c| {
            c.execute(
                "UPDATE projects SET branch = ?2, env = ?3 WHERE id = ?1",
                params![id, branch, env],
            )?;
            Ok(())
        })
    }

    pub fn delete_project(&self, id: i64) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM projects WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    // ---- scheduled jobs ----

    /// Record that a job starts now. `None` if it is still running.
    pub fn start_job_run(&self, project_id: i64, deploy_id: i64, job: &str, due: Option<i64>) -> Result<Option<i64>> {
        self.with(|c| {
            // The unique index on unfinished runs turns a second start into "nothing inserted".
            let id = c.query_all(
                "INSERT INTO job_runs (project_id, deploy_id, job, due, started_at) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING RETURNING id",
                params![project_id, deploy_id, job, due, now()],
                |r| r.get::<i64>(0),
            )?;
            Ok(id.first().copied())
        })
    }

    /// The job was due again while it was running.
    pub fn skip_job_run(&self, project_id: i64, job: &str, due: i64) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE job_runs SET skipped = skipped + 1, due = ?3 WHERE project_id = ?1 AND job = ?2 AND finished_at IS NULL", params![project_id, job, due])?;
            Ok(())
        })
    }

    /// Was something done about what was due at `due`, or about a later time up to `now`?
    pub fn job_was_handled(&self, project_id: i64, job: &str, due: i64, now: i64) -> Result<bool> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM job_runs WHERE project_id = ?1 AND job = ?2 AND due >= ?3 AND due <= ?4)",
                params![project_id, job, due, now],
                |r| r.get(0),
            )?)
        })
    }

    /// A run ended: well, or with this problem.
    pub fn finish_job_run(&self, id: i64, problem: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE job_runs SET finished_at = ?2, ok = ?3, detail = ?4 WHERE id = ?1 AND finished_at IS NULL",
                params![id, now(), i64::from(problem.is_none()), problem],
            )?;
            Ok(())
        })
    }

    /// Runs that have not finished, of every project.
    pub fn running_job_runs(&self) -> Result<Vec<JobRun>> {
        self.with(|c| Ok(c.query_all(&format!("SELECT {JOB_RUN_COLS} FROM job_runs WHERE finished_at IS NULL ORDER BY id"), (), job_run_row)?))
    }

    pub fn get_job_run(&self, id: i64) -> Result<Option<JobRun>> {
        self.with(|c| Ok(c.query_row(&format!("SELECT {JOB_RUN_COLS} FROM job_runs WHERE id = ?1"), [id], job_run_row).optional()?))
    }

    /// A project's runs, newest first.
    pub fn job_runs(&self, project_id: i64, limit: i64) -> Result<Vec<JobRun>> {
        self.with(|c| Ok(c.query_all(&format!("SELECT {JOB_RUN_COLS} FROM job_runs WHERE project_id = ?1 ORDER BY id DESC LIMIT ?2"), params![project_id, limit], job_run_row)?))
    }

    /// Forget all but the newest `keep` runs of a job. Returns the others, whose logs can go. The last one
    /// that the schedule asked for stays too: without it, the same time would count as missed and run again.
    pub fn prune_job_runs(&self, project_id: i64, job: &str, keep: i64) -> Result<Vec<i64>> {
        self.with(|c| {
            Ok(c.query_all(
                "DELETE FROM job_runs WHERE project_id = ?1 AND job = ?2 AND finished_at IS NOT NULL
                     AND id NOT IN (SELECT id FROM job_runs WHERE project_id = ?1 AND job = ?2 ORDER BY id DESC LIMIT ?3)
                     AND id NOT IN (SELECT id FROM job_runs WHERE project_id = ?1 AND job = ?2 AND due IS NOT NULL ORDER BY id DESC LIMIT 1) RETURNING id",
                params![project_id, job, keep],
                |r| r.get::<i64>(0),
            )?)
        })
    }

    // ---- metrics ----

    pub fn record_metric(&self, scope: &str, point: &MetricPoint) -> Result<()> {
        self.record_metrics(&[(scope.to_string(), point.clone())])
    }

    /// Write many samples in one transaction: a sampling tick is one commit, not one per
    /// project. A scope's whole row is written at once, so resource figures and request
    /// counts for the same instant can never overwrite each other's columns.
    pub fn record_metrics(&self, points: &[(String, MetricPoint)]) -> Result<()> {
        self.with(|c| {
            c.transaction(|tx| {
                for (scope, p) in points {
                    tx.execute(
                        &format!("INSERT INTO metrics_1m ({METRIC_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)
                                  ON CONFLICT (scope, ts) DO UPDATE SET {METRIC_UPDATE}"),
                        params![
                            scope, p.ts, p.cpu, p.mem_bytes, p.load_pct, p.mem_pct, p.disk_pct,
                            p.req, p.s2xx, p.s3xx, p.s4xx, p.s5xx, p.limited, p.bytes_out, p.span_s, p.p50_ms, p.p95_ms
                        ],
                    )?;
                }
                Ok(())
            })
        })
    }

    /// Oldest first: 15-minute averages for the older stretch, then raw samples.
    pub fn metrics_since(&self, scope: &str, since_ts: i64) -> Result<Vec<MetricPoint>> {
        const COLS: &str = "ts, cpu, mem_bytes, load_pct, mem_pct, disk_pct,
                            req, s2xx, s3xx, s4xx, s5xx, limited, bytes_out, span_s, p50_ms, p95_ms";
        self.with(|c| {
            let mut stmt = c.prepare_cached(&format!(
                "SELECT {COLS} FROM metrics_15m WHERE scope = ?1 AND ts >= ?2
                 UNION ALL
                 SELECT {COLS} FROM metrics_1m WHERE scope = ?1 AND ts >= ?2
                 ORDER BY ts"
            ))?;
            Ok(stmt
                .query_map(params![scope, since_ts], |r| {
                    Ok(MetricPoint {
                        ts: r.get(0)?,
                        cpu: r.get(1)?,
                        mem_bytes: r.get(2)?,
                        load_pct: r.get(3)?,
                        mem_pct: r.get(4)?,
                        disk_pct: r.get(5)?,
                        req: r.get(6)?,
                        s2xx: r.get(7)?,
                        s3xx: r.get(8)?,
                        s4xx: r.get(9)?,
                        s5xx: r.get(10)?,
                        limited: r.get(11)?,
                        bytes_out: r.get(12)?,
                        span_s: r.get(13)?,
                        p50_ms: r.get(14)?,
                        p95_ms: r.get(15)?,
                    })
                })?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// Requests per minute and 5xx per minute across all projects, per timestamp, for the
    /// dashboard's traffic chart. One query; rates use the span each row covers, so 1-minute and
    /// 15-minute rows are comparable.
    pub fn traffic_series(&self, since_ts: i64) -> Result<Vec<(i64, f64, f64)>> {
        self.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT ts, SUM(req), SUM(s5xx), MAX(span_s)
                 FROM (SELECT ts, req, s5xx, span_s FROM metrics_15m WHERE ts >= ?1 AND scope LIKE 'p:%'
                       UNION ALL
                       SELECT ts, req, s5xx, span_s FROM metrics_1m WHERE ts >= ?1 AND scope LIKE 'p:%') AS m
                 WHERE req IS NOT NULL AND span_s > 0
                 GROUP BY ts ORDER BY ts",
            )?;
            Ok(stmt
                .query_map([since_ts], |r| {
                    let span: f64 = r.get(3)?;
                    let (req, errs): (i64, Option<i64>) = (r.get(1)?, r.get(2)?);
                    Ok((r.get(0)?, req as f64 / span * 60.0, errs.unwrap_or(0) as f64 / span * 60.0))
                })?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// One project's request totals since `since_ts` (a primary-key range scan).
    pub fn request_totals_of(&self, scope: &str, since_ts: i64) -> Result<Option<RequestTotals>> {
        Ok(self.request_totals_in(since_ts, Some(scope))?.into_iter().next())
    }

    /// Every project's request totals since `since_ts`, in one pass over both tables (not one
    /// query per project).
    pub fn request_totals(&self, since_ts: i64) -> Result<Vec<RequestTotals>> {
        self.request_totals_in(since_ts, None)
    }

    fn request_totals_in(&self, since_ts: i64, scope: Option<&str>) -> Result<Vec<RequestTotals>> {
        self.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT scope, SUM(req), SUM(s2xx), SUM(s3xx), SUM(s4xx), SUM(s5xx), SUM(limited),
                        SUM(bytes_out), SUM(span_s), MAX(p95_ms)
                 FROM (SELECT scope, req, s2xx, s3xx, s4xx, s5xx, limited, bytes_out, span_s, p95_ms
                         FROM metrics_15m WHERE ts >= ?1 AND scope LIKE 'p:%' AND (CAST(?2 AS TEXT) IS NULL OR scope = ?2)
                       UNION ALL
                       SELECT scope, req, s2xx, s3xx, s4xx, s5xx, limited, bytes_out, span_s, p95_ms
                         FROM metrics_1m WHERE ts >= ?1 AND scope LIKE 'p:%' AND (CAST(?2 AS TEXT) IS NULL OR scope = ?2)) AS m
                 GROUP BY scope",
            )?;
            Ok(stmt
                .query_map(params![since_ts, scope], |r| {
                    let n = |i: usize| -> crate::sql::Result<i64> { Ok(r.get::<Option<i64>>(i)?.unwrap_or(0)) };
                    Ok(RequestTotals {
                        scope: r.get(0)?,
                        req: n(1)?,
                        s2xx: n(2)?,
                        s3xx: n(3)?,
                        s4xx: n(4)?,
                        s5xx: n(5)?,
                        limited: n(6)?,
                        bytes_out: n(7)?,
                        span_s: r.get::<Option<f64>>(8)?.unwrap_or(0.0),
                        worst_p95_ms: r.get(9)?,
                    })
                })?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// The newest `limit` raw samples, newest first (for alert evaluation).
    pub fn recent_metrics(&self, scope: &str, limit: i64) -> Result<Vec<MetricPoint>> {
        let mut points = self.metrics_since(scope, 0)?;
        points.reverse();
        points.truncate(limit.max(0) as usize);
        Ok(points)
    }

    /// The most memory each scope used since `since_ts`, and when the first of those samples was taken.
    /// Builds (`b:`, and `o:` for one that ran out of memory) count however old they are: there is one per
    /// deploy, and those can be months apart.
    pub fn memory_peaks(&self, since_ts: i64) -> Result<std::collections::HashMap<String, (i64, i64)>> {
        self.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT scope, MAX(mem_bytes), MIN(ts)
                 FROM (SELECT scope, ts, mem_bytes FROM metrics_15m
                       UNION ALL
                       SELECT scope, ts, mem_bytes FROM metrics_1m) AS m
                 WHERE mem_bytes IS NOT NULL AND (ts >= ?1 OR scope LIKE 'b:%' OR scope LIKE 'o:%') GROUP BY scope",
            )?;
            Ok(stmt.query_map([since_ts], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?.collect::<crate::sql::Result<_>>()?)
        })
    }

    /// Fold raw samples older than `keep_raw_secs` into 15-minute averages and delete them. Of memory
    /// the highest value is kept: what an app needs for a moment is what has to fit.
    /// The cutoff is aligned down to a 15-minute boundary so a bucket is only ever averaged
    /// once it is complete; running it again does nothing. One transaction, so a crash
    /// half-way loses nothing.
    pub fn rollup_metrics(&self, now_ts: i64, keep_raw_secs: i64) -> Result<usize> {
        const BUCKET: i64 = 900;
        let cutoff = (now_ts - keep_raw_secs).div_euclid(BUCKET) * BUCKET;
        self.with(|c| {
            c.transaction(|tx| {
                tx.execute(
                    &format!("INSERT INTO metrics_15m ({METRIC_COLS})
                     SELECT scope, (ts / ?1) * ?1, AVG(cpu), CAST(MAX(mem_bytes) AS BIGINT),
                            AVG(load_pct), AVG(mem_pct), AVG(disk_pct),
                            CAST(SUM(req) AS BIGINT), CAST(SUM(s2xx) AS BIGINT), CAST(SUM(s3xx) AS BIGINT),
                            CAST(SUM(s4xx) AS BIGINT), CAST(SUM(s5xx) AS BIGINT), CAST(SUM(limited) AS BIGINT),
                            CAST(SUM(bytes_out) AS BIGINT), SUM(span_s), AVG(p50_ms), MAX(p95_ms)
                     FROM metrics_1m WHERE ts < ?2 GROUP BY scope, (ts / ?1) * ?1
                     ON CONFLICT (scope, ts) DO UPDATE SET {METRIC_UPDATE}"),
                    params![BUCKET, cutoff],
                )?;
                Ok(tx.execute("DELETE FROM metrics_1m WHERE ts < ?1", [cutoff])?)
            })
        })
    }

    /// Drop 15-minute averages older than `before_ts`, but not the newest one of a project's builds.
    pub fn prune_metrics(&self, before_ts: i64) -> Result<usize> {
        self.with(|c| {
            Ok(c.execute(
                "DELETE FROM metrics_15m WHERE ts < ?1 AND NOT ((scope LIKE 'b:%' OR scope LIKE 'o:%')
                   AND ts = (SELECT MAX(newest.ts) FROM metrics_15m AS newest WHERE newest.scope = metrics_15m.scope))",
                [before_ts],
            )?)
        })
    }

    /// Forget a deleted project's history.
    pub fn delete_metrics(&self, scope: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM metrics_1m WHERE scope = ?1", [scope])?;
            c.execute("DELETE FROM metrics_15m WHERE scope = ?1", [scope])?;
            Ok(())
        })
    }

    // ---- per-route request metrics ----

    /// Write one tick's route samples (for any number of projects) in one transaction.
    pub fn record_route_metrics(&self, samples: &[(i64, RouteSample)]) -> Result<()> {
        self.with(|c| {
            c.transaction(|tx| {
                for (project, s) in samples {
                    tx.execute(
                        "INSERT INTO route_metrics
                           (project_id, route, ts, span_s, req, s2xx, s3xx, s4xx, s5xx, limited,
                            upstream_errors, bytes_out, p50_ms, p95_ms)
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
                         ON CONFLICT (project_id, route, ts) DO UPDATE SET
                            span_s = excluded.span_s, req = excluded.req, s2xx = excluded.s2xx,
                            s3xx = excluded.s3xx, s4xx = excluded.s4xx, s5xx = excluded.s5xx,
                            limited = excluded.limited, upstream_errors = excluded.upstream_errors,
                            bytes_out = excluded.bytes_out, p50_ms = excluded.p50_ms, p95_ms = excluded.p95_ms",
                        params![
                            project, s.route, s.ts, s.span_s, s.req, s.s2xx, s.s3xx, s.s4xx, s.s5xx, s.limited,
                            s.upstream_errors, s.bytes_out, s.p50_ms, s.p95_ms
                        ],
                    )?;
                }
                Ok(())
            })
        })
    }

    /// A project's routes over the window starting at `since_ts`, busiest first.
    pub fn route_totals(&self, project: i64, since_ts: i64, limit: i64) -> Result<Vec<RouteTotals>> {
        self.with(|c| {
            Ok(c.query_all(
                "SELECT route, CAST(SUM(req) AS BIGINT), CAST(SUM(s2xx) + SUM(s3xx) AS BIGINT),
                        CAST(SUM(s4xx) - SUM(limited) AS BIGINT), CAST(SUM(limited) AS BIGINT),
                        CAST(SUM(s5xx) AS BIGINT), CAST(SUM(upstream_errors) AS BIGINT),
                        CAST(SUM(bytes_out) AS BIGINT),
                        CAST(SUM(p50_ms * req) / NULLIF(SUM(CASE WHEN p50_ms IS NULL THEN 0 ELSE req END), 0) AS DOUBLE PRECISION),
                        MAX(p95_ms)
                 FROM route_metrics WHERE project_id = ?1 AND ts >= ?2
                 GROUP BY route
                 ORDER BY SUM(req) DESC, route ASC
                 LIMIT ?3",
                params![project, since_ts, limit],
                |r| {
                    Ok(RouteTotals {
                        route: r.get(0)?,
                        req: r.get(1)?,
                        served: r.get(2)?,
                        client_errors: r.get::<i64>(3)?.max(0),
                        limited: r.get(4)?,
                        s5xx: r.get(5)?,
                        upstream_errors: r.get(6)?,
                        bytes_out: r.get(7)?,
                        p50_ms: r.get(8)?,
                        p95_ms: r.get(9)?,
                    })
                },
            )?)
        })
    }

    /// Drop route samples older than `before_ts`.
    pub fn prune_route_metrics(&self, before_ts: i64) -> Result<usize> {
        self.with(|c| Ok(c.execute("DELETE FROM route_metrics WHERE ts < ?1", [before_ts])?))
    }

    // ---- bulk reads for the dashboard (a fixed number of queries however many projects) ----

    /// The newest uptime check of every project that has one.
    pub fn last_checks(&self) -> Result<std::collections::HashMap<i64, Check>> {
        self.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT c.project_id, c.ts, c.ok, c.status, c.latency_ms
                 FROM checks c
                 JOIN (SELECT project_id, MAX(ts) AS mts FROM checks GROUP BY project_id) m
                   ON c.project_id = m.project_id AND c.ts = m.mts",
            )?;
            Ok(stmt
                .query_map((), |r| {
                    Ok((
                        r.get::<i64>(0)?,
                        Check { ts: r.get(1)?, ok: r.get::<i64>(2)? != 0, status: r.get(3)?, latency_ms: r.get(4)? },
                    ))
                })?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// Each project's most recent deploy.
    pub fn latest_deploy_per_project(&self) -> Result<std::collections::HashMap<i64, Deploy>> {
        self.with(|c| {
            let mut stmt = c.prepare_cached(&format!(
                "SELECT {DEPLOY_COLS} FROM deploys WHERE id IN (SELECT MAX(id) FROM deploys GROUP BY project_id)"
            ))?;
            Ok(stmt
                .query_map((), deploy_row)?
                .map(|d| d.map(|d| (d.project_id, d)))
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    pub fn deploys_by_ids(&self, ids: &[i64]) -> Result<std::collections::HashMap<i64, Deploy>> {
        if ids.is_empty() {
            return Ok(Default::default());
        }
        self.with(|c| {
            let marks = vec!["?"; ids.len()].join(",");
            let mut stmt = c.prepare(&format!("SELECT {DEPLOY_COLS} FROM deploys WHERE id IN ({marks})"))?;
            Ok(stmt
                .query_map(params_from_iter(ids.iter()), deploy_row)?
                .map(|d| d.map(|d| (d.id, d)))
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    pub fn domains_by_project(&self) -> Result<std::collections::HashMap<i64, Vec<String>>> {
        let mut out: std::collections::HashMap<i64, Vec<String>> = Default::default();
        for (domain, project) in self.all_domains()? {
            out.entry(project).or_default().push(domain);
        }
        out.values_mut().for_each(|d| d.sort());
        Ok(out)
    }

    pub fn preview_counts(&self) -> Result<std::collections::HashMap<i64, usize>> {
        self.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT parent_id, COUNT(*) FROM projects WHERE parent_id IS NOT NULL GROUP BY parent_id",
            )?;
            Ok(stmt
                .query_map((), |r| Ok((r.get::<i64>(0)?, r.get::<i64>(1)? as usize)))?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    // ---- uptime checks ----

    pub fn record_check(&self, project_id: i64, ok: bool, status: Option<u16>, latency_ms: Option<u32>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO checks (project_id, ts, ok, status, latency_ms) VALUES (?1,?2,?3,?4,?5)",
                params![project_id, now(), ok, status, latency_ms],
            )?;
            Ok(())
        })
    }

    /// Newest first.
    pub fn recent_checks(&self, project_id: i64, limit: i64) -> Result<Vec<Check>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT ts, ok, status, latency_ms FROM checks WHERE project_id = ?1
                 ORDER BY ts DESC, id DESC LIMIT ?2",
            )?;
            Ok(stmt
                .query_map(params![project_id, limit], |r| {
                    Ok(Check {
                        ts: r.get(0)?,
                        ok: r.get::<i64>(1)? != 0,
                        status: r.get(2)?,
                        latency_ms: r.get(3)?,
                    })
                })?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// (checks, successful checks) since `since_ts`.
    pub fn uptime_counts(&self, project_id: i64, since_ts: i64) -> Result<(i64, i64)> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(ok), 0) FROM checks WHERE project_id = ?1 AND ts >= ?2",
                params![project_id, since_ts],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
    }

    pub fn prune_checks(&self, before_ts: i64) -> Result<usize> {
        self.with(|c| Ok(c.execute("DELETE FROM checks WHERE ts < ?1", [before_ts])?))
    }

    // ---- alerts ----

    /// Open an alert unless one of this kind and scope is already firing. `Some(alert)` means it
    /// is new and should be announced; `None` means it was already open.
    pub fn open_alert(&self, kind: &str, scope: &str, project_id: Option<i64>, message: &str) -> Result<Option<Alert>> {
        self.with(|c| {
            // The unique index on firing alerts turns a second open into "nothing inserted".
            let changed = c.query_all(
                "INSERT INTO alerts (kind, scope, project_id, message, state, started_at)
                 VALUES (?1, ?2, ?3, ?4, 'firing', ?5) ON CONFLICT DO NOTHING RETURNING id",
                params![kind, scope, project_id, message, now()],
                |r| r.get::<i64>(0),
            )?;
            match changed.first() {
                Some(id) => Ok(Some(alert_by_id(c, *id)?)),
                None => Ok(None),
            }
        })
    }

    /// Close the firing alert of this kind and scope, if there is one.
    pub fn resolve_alert(&self, kind: &str, scope: &str) -> Result<Option<Alert>> {
        self.with(|c| {
            let id: Option<i64> = c
                .query_row(
                    "SELECT id FROM alerts WHERE kind = ?1 AND scope = ?2 AND state = 'firing'",
                    params![kind, scope],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(id) = id else { return Ok(None) };
            c.execute(
                "UPDATE alerts SET state = 'resolved', resolved_at = ?2 WHERE id = ?1",
                params![id, now()],
            )?;
            Ok(Some(alert_by_id(c, id)?))
        })
    }

    pub fn firing_alerts(&self) -> Result<Vec<Alert>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {ALERT_COLS} FROM alerts WHERE state = 'firing' ORDER BY started_at DESC"
            ))?;
            Ok(stmt.query_map((), alert_row)?.collect::<crate::sql::Result<_>>()?)
        })
    }

    pub fn recent_alerts(&self, limit: i64) -> Result<Vec<Alert>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {ALERT_COLS} FROM alerts ORDER BY id DESC LIMIT ?1"
            ))?;
            Ok(stmt.query_map([limit], alert_row)?.collect::<crate::sql::Result<_>>()?)
        })
    }

    pub fn set_alert_delivery_error(&self, id: i64, error: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE alerts SET last_delivery_error = ?2 WHERE id = ?1", params![id, error])?;
            Ok(())
        })
    }

    pub fn prune_alerts(&self, before_ts: i64) -> Result<usize> {
        self.with(|c| {
            Ok(c.execute("DELETE FROM alerts WHERE state = 'resolved' AND resolved_at < ?1", [before_ts])?)
        })
    }

    // ---- settings ----

    /// Secret settings (`secrets::SECRET_SETTINGS`) are encrypted where they are stored.
    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let stored: Option<String> = self.with(|c| {
            Ok(c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional()?)
        })?;
        Ok(match stored {
            Some(v) if SECRET_SETTINGS.contains(&key) => Some(secrets::open(self.key(), "settings", "value", key, v)?),
            other => other,
        })
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let value = match SECRET_SETTINGS.contains(&key) {
            true => {
                self.get_setting(key)?; // never write over a secret that cannot be read
                secrets::seal(self.key(), "settings", "value", key, value)?
            }
            false => value.to_string(),
        };
        self.with(|c| {
            c.execute(UPSERT_SETTING, params![key, value])?;
            Ok(())
        })
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM settings WHERE key = ?1", [key])?;
            Ok(())
        })
    }

    // ---- audit log ----

    pub fn audit(&self, actor: &str, ip: &str, action: &str, target: &str, detail: &str) -> Result<()> {
        // Keep one line from growing without bound (a branch name or domain list is user input).
        let cap = |s: &str, n: usize| s.chars().take(n).collect::<String>();
        self.with(|c| {
            c.execute(
                "INSERT INTO audit (ts, actor, ip, action, target, detail) VALUES (?1,?2,?3,?4,?5,?6)",
                params![now(), cap(actor, 64), cap(ip, 64), cap(action, 64), cap(target, 200), cap(detail, 500)],
            )?;
            Ok(())
        })
    }

    /// Newest first. `before` is an entry id, for paging back through older entries.
    pub fn recent_audit(&self, limit: i64, before: Option<i64>) -> Result<Vec<AuditEntry>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT id, ts, actor, ip, action, target, detail FROM audit
                 WHERE (CAST(?1 AS BIGINT) IS NULL OR id < ?1) ORDER BY id DESC LIMIT ?2",
            )?;
            Ok(stmt
                .query_map(params![before, limit.clamp(1, 500)], |r| {
                    Ok(AuditEntry {
                        id: r.get(0)?,
                        ts: r.get(1)?,
                        actor: r.get(2)?,
                        ip: r.get(3)?,
                        action: r.get(4)?,
                        target: r.get(5)?,
                        detail: r.get(6)?,
                    })
                })?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// Drop entries older than `before_ts`, and anything beyond the newest `keep_rows` so the
    /// table cannot be grown without limit.
    pub fn prune_audit(&self, before_ts: i64, keep_rows: i64) -> Result<usize> {
        self.with(|c| {
            let by_age = c.execute("DELETE FROM audit WHERE ts < ?1", [before_ts])?;
            let by_count = c.execute(
                "DELETE FROM audit WHERE id <= (SELECT id FROM audit ORDER BY id DESC LIMIT 1 OFFSET ?1)",
                [keep_rows],
            )?;
            Ok(by_age + by_count)
        })
    }

    // ---- domains ----

    /// Replace a project's domains. A domain another project already uses is an error that
    /// names the owner; nothing is changed in that case.
    pub fn set_project_domains(&self, project_id: i64, domains: &[String]) -> Result<()> {
        self.with(|c| {
            c.transaction(|tx| {
                tx.execute("DELETE FROM domains WHERE project_id = ?1", [project_id])?;
                for d in domains {
                    let owner: Option<String> = tx
                        .query_row(
                            "SELECT p.name FROM domains d JOIN projects p ON p.id = d.project_id
                             WHERE d.domain = ?1 AND d.project_id != ?2",
                            params![d, project_id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(owner) = owner {
                        bail!("domain `{d}` is already used by project `{owner}`. Remove it there first");
                    }
                    tx.execute(
                        "INSERT INTO domains (domain, project_id) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                        params![d, project_id],
                    )?;
                }
                Ok(())
            })
        })
    }

    pub fn project_domains(&self, project_id: i64) -> Result<Vec<String>> {
        self.with(|c| {
            let mut stmt =
                c.prepare("SELECT domain FROM domains WHERE project_id = ?1 ORDER BY domain")?;
            Ok(stmt
                .query_map([project_id], |r| r.get(0))?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// Every (domain, project id) pair, for rebuilding the proxy's route table.
    pub fn all_domains(&self) -> Result<Vec<(String, i64)>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT domain, project_id FROM domains")?;
            Ok(stmt
                .query_map((), |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    // ---- deploys ----

    pub fn create_deploy(&self, project_id: i64, branch: &str, source: &str) -> Result<i64> {
        self.with(|c| {
            Ok(c.insert_id(
                "INSERT INTO deploys (project_id, branch, status, source, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![project_id, branch, status::QUEUED, source, now()],
            )?)
        })
    }

    /// A deploy of a build that was uploaded, with what its sender said about it.
    pub fn create_upload_deploy(&self, project_id: i64, branch: &str, commit: Option<&str>, message: Option<&str>) -> Result<i64> {
        self.with(|c| {
            Ok(c.insert_id(
                "INSERT INTO deploys (project_id, branch, commit_sha, commit_message, status, source, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![project_id, branch, commit, message, status::QUEUED, Deploy::UPLOAD, now()],
            )?)
        })
    }

    pub fn get_deploy(&self, id: i64) -> Result<Option<Deploy>> {
        self.with(|c| {
            Ok(c.query_row(
                &format!("SELECT {DEPLOY_COLS} FROM deploys WHERE id = ?1"),
                [id],
                deploy_row,
            )
            .optional()?)
        })
    }

    pub fn list_deploys(&self, project_id: i64, limit: i64) -> Result<Vec<Deploy>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {DEPLOY_COLS} FROM deploys WHERE project_id = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            Ok(stmt
                .query_map(params![project_id, limit], deploy_row)?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    /// Deploys whose release directory may still exist, newest first.
    pub fn runnable_deploys(&self, project_id: i64) -> Result<Vec<Deploy>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {DEPLOY_COLS} FROM deploys
                 WHERE project_id = ?1 AND status IN (?2, ?3) ORDER BY id DESC"
            ))?;
            Ok(stmt
                .query_map(
                    params![project_id, status::LIVE, status::SUPERSEDED],
                    deploy_row,
                )?
                .collect::<crate::sql::Result<_>>()?)
        })
    }

    pub fn set_deploy_status(&self, id: i64, new_status: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE deploys SET status = ?2,
                     started_at = COALESCE(started_at, CASE WHEN ?2 = 'cloning' THEN CAST(?3 AS BIGINT) END)
                 WHERE id = ?1",
                params![id, new_status, now()],
            )?;
            Ok(())
        })
    }

    pub fn set_deploy_commit(&self, id: i64, sha: &str) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE deploys SET commit_sha = ?2 WHERE id = ?1", params![id, sha])?;
            Ok(())
        })
    }

    /// The first line of the commit's message, for the list of deploys.
    pub fn set_deploy_message(&self, id: i64, message: &str) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE deploys SET commit_message = ?2 WHERE id = ?1", params![id, message])?;
            Ok(())
        })
    }

    pub fn set_deploy_plan(&self, id: i64, plan_json: &str) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE deploys SET plan = ?2 WHERE id = ?1", params![id, plan_json])?;
            Ok(())
        })
    }

    pub fn set_deploy_process(&self, id: i64, port: u16, pid: Option<u32>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE deploys SET port = ?2, pid = ?3 WHERE id = ?1",
                params![id, port, pid],
            )?;
            Ok(())
        })
    }

    pub fn fail_deploy(&self, id: i64, error: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE deploys SET status = ?2, error = ?3, finished_at = ?4 WHERE id = ?1",
                params![id, status::FAILED, error, now()],
            )?;
            Ok(())
        })
    }

    /// Make `deploy_id` the project's live deploy and retire the previous one, atomically.
    /// Returns the previous live deploy id, if any.
    pub fn promote_deploy(&self, project_id: i64, deploy_id: i64) -> Result<Option<i64>> {
        self.with(|c| {
            c.transaction(|tx| {
                let previous: Option<i64> = tx.query_row(
                    "SELECT current_deploy_id FROM projects WHERE id = ?1",
                    [project_id],
                    |r| r.get(0),
                )?;
                let t = now();
                // A restart of what is live is not a new release: its jobs that fell due in the gap still run.
                let since = "CASE WHEN status = ?2 AND finished_at IS NOT NULL THEN finished_at ELSE ?3 END";
                if let Some(prev) = previous.filter(|p| *p != deploy_id) {
                    tx.execute(
                        "UPDATE deploys SET status = ?2, pid = NULL, port = NULL WHERE id = ?1",
                        params![prev, status::SUPERSEDED],
                    )?;
                }
                tx.execute(
                    &format!("UPDATE deploys SET status = ?2, error = NULL, finished_at = {since} WHERE id = ?1"),
                    params![deploy_id, status::LIVE, t],
                )?;
                tx.execute(
                    "UPDATE projects SET current_deploy_id = ?2 WHERE id = ?1",
                    params![project_id, deploy_id],
                )?;
                Ok(previous.filter(|p| *p != deploy_id))
            })
        })
    }

    /// The user abandoned a deploy that was still in flight. A deploy that already finished is
    /// left as it is; returns whether this one was cancelled.
    pub fn cancel_deploy(&self, id: i64) -> Result<bool> {
        self.with(|c| {
            Ok(c.execute(
                "UPDATE deploys SET status = ?2, pid = NULL, port = NULL, finished_at = ?3
                 WHERE id = ?1 AND status IN ('queued','cloning','building','starting')",
                params![id, status::CANCELLED, now()],
            )? > 0)
        })
    }

    /// Mark a live deploy as no longer running (e.g. it could not be restarted).
    pub fn mark_stopped(&self, deploy_id: i64, error: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE deploys SET status = ?2, error = ?3, pid = NULL, port = NULL WHERE id = ?1",
                params![deploy_id, status::STOPPED, error],
            )?;
            Ok(())
        })
    }

    /// Deploys that have not finished, oldest first: after a restart, the ones it caught waiting or
    /// at work.
    pub fn unfinished_deploys(&self) -> Result<Vec<Deploy>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {DEPLOY_COLS} FROM deploys WHERE status IN ('queued','cloning','building','starting') ORDER BY id"
            ))?;
            Ok(stmt.query_map((), deploy_row)?.collect::<crate::sql::Result<_>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_and_deploy_lifecycle() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/tmp/r", "main").unwrap();
        assert!(db.create_project("api", "/tmp/r", "main").is_err());

        let d1 = db.create_deploy(p, "main", "manual").unwrap();
        assert_eq!(db.promote_deploy(p, d1).unwrap(), None);
        let d2 = db.create_deploy(p, "main", "manual").unwrap();
        assert_eq!(db.promote_deploy(p, d2).unwrap(), Some(d1));

        assert_eq!(db.get_deploy(d1).unwrap().unwrap().status, status::SUPERSEDED);
        assert_eq!(db.get_deploy(d2).unwrap().unwrap().status, status::LIVE);
        assert_eq!(db.get_project(p).unwrap().unwrap().current_deploy_id, Some(d2));
        assert_eq!(db.runnable_deploys(p).unwrap().len(), 2);

        // When a release went live: kept through a restart, and new after a rollback to it.
        let long_ago = |d: i64| db.with(|c| Ok(c.execute("UPDATE deploys SET finished_at = 5 WHERE id = ?1", [d])?)).unwrap();
        let since = |d| db.get_deploy(d).unwrap().unwrap().finished_at;
        long_ago(d1);
        long_ago(d2);
        assert_eq!(db.promote_deploy(p, d2).unwrap(), None);
        assert_eq!(since(d2), Some(5));
        db.promote_deploy(p, d1).unwrap();
        assert!(since(d1) > Some(5));
        db.promote_deploy(p, d2).unwrap();

        db.delete_project(p).unwrap();
        assert!(db.get_deploy(d1).unwrap().is_none(), "deploys cascade");
    }

    #[test]
    fn a_setup_link_makes_one_owner_and_only_while_there_is_none() {
        let db = Db::open_test().unwrap();
        assert!(!db.setup_link_fits("").unwrap(), "no link, so no code fits");
        assert!(db.set_setup_link("first", 60).unwrap());
        assert!(db.set_setup_link("second", 60).unwrap());
        assert!(!db.setup_link_fits("first").unwrap(), "a new link replaces the old one");
        assert!(!db.setup_link_fits("").unwrap() && !db.setup_link_fits("secon").unwrap());
        assert_eq!(db.claim_setup_link("first", "x", "h", "domain").unwrap(), None);
        assert!(db.setup_link_fits("second").unwrap(), "a wrong code does not use it up");

        assert!(db.set_setup_link("late", -1).unwrap());
        assert!(!db.setup_link_fits("late").unwrap(), "its time is up");
        assert_eq!(db.claim_setup_link("late", "x", "h", "domain").unwrap(), None);
        assert_eq!(db.get_setting(SETUP_STEP).unwrap(), None);

        assert!(db.set_setup_link("good", 60).unwrap());
        let id = db.claim_setup_link("good", "owner", "h", "domain").unwrap();
        assert_eq!(db.user_by_name("owner").unwrap().map(|(u, _)| u.id), id);
        assert_eq!(db.get_setting(SETUP_STEP).unwrap().as_deref(), Some("domain"));
        assert_eq!(db.claim_setup_link("good", "other", "h", "domain").unwrap(), None, "it works once");
        assert!(!db.set_setup_link("more", 60).unwrap(), "an owner exists");
        assert_eq!(db.user_count().unwrap(), 1);
    }

    #[test]
    fn creating_a_user_on_the_command_line_ends_the_setup_link() {
        let db = Db::open_test().unwrap();
        db.set_setup_link("code", 60).unwrap();
        db.create_user("admin", "h").unwrap();
        assert_eq!(db.claim_setup_link("code", "stranger", "h", "domain").unwrap(), None);
        // Even if a link was made in the same moment as the user.
        db.set_setting(SETUP_LINK, &format!("code {}", now() + 60)).unwrap();
        assert_eq!(db.claim_setup_link("code", "stranger", "h", "domain").unwrap(), None);
        assert_eq!(db.user_count().unwrap(), 1);
    }

    /// Several processes on one file, which is what the server and `rhinoserve init` are.
    #[test]
    fn many_claims_at_once_make_one_owner() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..10 {
            let path = dir.path().join(format!("{round}.db"));
            Db::open(&path).unwrap().set_setup_link("code", 60).unwrap();
            let start = std::sync::Barrier::new(6);
            let owners: usize = std::thread::scope(|s| {
                let claims: Vec<_> = (0..6)
                    .map(|i| {
                        let (path, start) = (&path, &start);
                        s.spawn(move || {
                            let db = Db::open(path).unwrap();
                            start.wait();
                            db.claim_setup_link("code", &format!("user{i}"), "h", "domain").unwrap().is_some()
                        })
                    })
                    .collect();
                claims.into_iter().map(|c| usize::from(c.join().unwrap())).sum()
            });
            assert_eq!((owners, Db::open(&path).unwrap().user_count().unwrap()), (1, 1), "round {round}");
        }
    }

    #[test]
    fn domains_are_unique_across_projects() {
        let db = Db::open_test().unwrap();
        let a = db.create_project("a", "/r", "main").unwrap();
        let b = db.create_project("b", "/r", "main").unwrap();
        db.set_project_domains(a, &["x.example.com".into(), "y.example.com".into()]).unwrap();
        let err = db.set_project_domains(b, &["z.example.com".into(), "x.example.com".into()]).unwrap_err();
        assert!(err.to_string().contains("already used by project `a`"), "{err}");
        assert!(db.project_domains(b).unwrap().is_empty(), "failed save changes nothing");

        // Saving the same set again, or a subset, is fine for the owner.
        db.set_project_domains(a, &["y.example.com".into()]).unwrap();
        assert_eq!(db.project_domains(a).unwrap(), vec!["y.example.com"]);
        db.set_project_domains(b, &["x.example.com".into()]).unwrap();
        assert_eq!(db.all_domains().unwrap().len(), 2);

        db.delete_project(a).unwrap();
        assert_eq!(db.all_domains().unwrap(), vec![("x.example.com".to_string(), b)]);
    }

    #[test]
    fn auto_deploys_are_deduplicated_atomically() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        let sha = |c: char| c.to_string().repeat(40);

        // The poller never starts a project's first deploy; a webhook may.
        assert!(matches!(db.create_auto_deploy(p, "main", &sha('a'), "poll", false).unwrap(), AutoTrigger::Skipped(_)));
        let first = match db.create_auto_deploy(p, "main", &sha('a'), "webhook", true).unwrap() {
            AutoTrigger::Created(id) => id,
            other => panic!("{other:?}"),
        };
        assert_eq!(db.get_deploy(first).unwrap().unwrap().commit_sha.as_deref(), Some(sha('a').as_str()),
            "the commit is recorded at trigger time");

        // The same push again (webhook redelivery, or the poller racing the webhook).
        assert!(matches!(db.create_auto_deploy(p, "main", &sha('a'), "poll", false).unwrap(), AutoTrigger::Skipped(_)));
        // Still queued: a newer commit just updates the queued row instead of stacking another.
        assert!(matches!(db.create_auto_deploy(p, "main", &sha('b'), "webhook", true).unwrap(), AutoTrigger::Skipped(_)));
        assert_eq!(db.get_deploy(first).unwrap().unwrap().commit_sha.as_deref(), Some(sha('b').as_str()));
        assert_eq!(db.list_deploys(p, 10).unwrap().len(), 1);

        // Once it is running, a new commit needs its own deploy.
        db.set_deploy_status(first, status::CLONING).unwrap();
        let second = match db.create_auto_deploy(p, "main", &sha('c'), "webhook", true).unwrap() {
            AutoTrigger::Created(id) => id,
            other => panic!("{other:?}"),
        };
        assert_ne!(first, second);

        // A deploy that failed before cloning still remembers its commit: no retry storm.
        db.fail_deploy(second, "bad variables").unwrap();
        for _ in 0..3 {
            assert!(matches!(db.create_auto_deploy(p, "main", &sha('c'), "poll", false).unwrap(), AutoTrigger::Skipped(_)));
        }
        assert_eq!(db.list_deploys(p, 10).unwrap().len(), 2);

        // Other branches are independent.
        assert!(matches!(db.create_auto_deploy(p, "dev", &sha('c'), "webhook", true).unwrap(), AutoTrigger::Created(_)));
    }

    #[test]
    fn previews_belong_to_their_parent() {
        let db = Db::open_test().unwrap();
        let parent = db.create_project("shop", "/r", "main").unwrap();
        let a = db.create_preview(parent, "shop-feature-a", "/r", "feature/a").unwrap();
        let b = db.create_preview(parent, "shop-feature-b", "/r", "feature/b").unwrap();
        assert!(db.create_preview(parent, "shop-feature-a", "/r", "x").is_err(), "names stay unique");
        assert_eq!(db.list_top_level_projects().unwrap().len(), 1);
        assert_eq!(db.list_projects().unwrap().len(), 3);
        assert_eq!(db.preview_for_branch(parent, "feature/b").unwrap().unwrap().id, b);
        assert!(db.preview_for_branch(parent, "feature/zzz").unwrap().is_none());
        assert!(db.get_project(a).unwrap().unwrap().auto_deploy);

        // Least recently active first. Timestamps are whole seconds, so age `b` explicitly
        // instead of relying on the clock ticking between two inserts.
        db.with(|c| Ok(c.execute("UPDATE projects SET created_at = created_at - 100 WHERE id = ?1", [b])?))
            .unwrap();
        db.create_deploy(a, "feature/a", "manual").unwrap();
        let order: Vec<i64> = db.previews_of(parent).unwrap().iter().map(|p| p.id).collect();
        assert_eq!(order, vec![b, a], "b has had no activity, so it is evicted first");
        // Fresh activity on `b` moves it to the back.
        db.create_deploy(b, "feature/b", "manual").unwrap();
        db.with(|c| Ok(c.execute("UPDATE deploys SET created_at = created_at - 50 WHERE project_id = ?1", [a])?))
            .unwrap();
        let order: Vec<i64> = db.previews_of(parent).unwrap().iter().map(|p| p.id).collect();
        assert_eq!(order, vec![a, b], "a deploy on b makes a the eviction candidate");

        db.delete_project(parent).unwrap();
        assert!(db.get_project(a).unwrap().is_none(), "previews are removed with their parent");
    }

    #[test]
    fn the_webhook_secret_never_serializes() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        db.set_webhook_secret(p, "super-secret-value").unwrap();
        db.set_preview_settings(p, true, Some("pv.example.com"), 5, "KEY=preview-only-secret", true).unwrap();
        let project = db.get_project(p).unwrap().unwrap();
        assert_eq!(project.webhook_secret.as_deref(), Some("super-secret-value"));
        let json = serde_json::to_string(&project).unwrap();
        assert!(!json.contains("super-secret-value") && !json.contains("preview-only-secret"), "{json}");
        assert!(json.contains("previews_enabled"));
    }

    #[test]
    fn at_most_one_alert_fires_per_kind_and_scope() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        let scope = format!("p:{p}");
        let first = db.open_alert("down", &scope, Some(p), "api is down").unwrap().expect("new");
        assert_eq!(first.state, "firing");
        for _ in 0..3 {
            assert!(db.open_alert("down", &scope, Some(p), "still down").unwrap().is_none(), "already open");
        }
        assert!(db.open_alert("down", "p:999", None, "another project").unwrap().is_some(), "other scopes are independent");
        assert!(db.open_alert("disk_high", "host", None, "disk").unwrap().is_some(), "other kinds too");
        assert_eq!(db.firing_alerts().unwrap().len(), 3);

        let resolved = db.resolve_alert("down", &scope).unwrap().expect("was firing");
        assert_eq!((resolved.id, resolved.state.as_str()), (first.id, "resolved"));
        assert!(resolved.resolved_at.is_some());
        assert!(db.resolve_alert("down", &scope).unwrap().is_none(), "resolving twice does nothing");
        // After it resolved, the same problem can fire again as a new alert.
        let again = db.open_alert("down", &scope, Some(p), "down again").unwrap().expect("new again");
        assert_ne!(again.id, first.id);
        assert_eq!(db.recent_alerts(10).unwrap().len(), 4);

        db.set_alert_delivery_error(again.id, Some("connection refused")).unwrap();
        assert_eq!(db.recent_alerts(1).unwrap()[0].last_delivery_error.as_deref(), Some("connection refused"));
    }

    fn sample(ts: i64, cpu: Option<f64>, mem: Option<i64>) -> MetricPoint {
        MetricPoint { ts, cpu, mem_bytes: mem, ..Default::default() }
    }

    #[test]
    fn metrics_roll_up_into_15_minute_averages_idempotently() {
        let db = Db::open_test().unwrap();
        let day = 86_400;
        let t0 = 1_000_000_i64 / 900 * 900; // a bucket boundary
        // Bucket A (t0..t0+900): four raw samples, one with no CPU reading.
        for (i, cpu) in [Some(10.0), Some(20.0), None, Some(30.0)].iter().enumerate() {
            db.record_metric("p:1", &sample(t0 + i as i64 * 60, *cpu, Some(100 + i as i64 * 100))).unwrap();
        }
        // Bucket B: one sample for another scope. Bucket C: recent, must stay raw.
        db.record_metric("host", &MetricPoint { ts: t0 + 900 + 5, load_pct: Some(40.0), disk_pct: Some(61.0), ..Default::default() }).unwrap();
        let recent = t0 + 3 * day;
        db.record_metric("p:1", &sample(recent, Some(99.0), Some(1))).unwrap();

        let now = t0 + 2 * day + 7 * 3600; // 24h+ after the first buckets, before `recent`
        assert_eq!(db.rollup_metrics(now, day).unwrap(), 5, "five raw rows were folded");
        let all = db.metrics_since("p:1", 0).unwrap();
        assert_eq!(all.len(), 2, "one 15-minute row plus the untouched recent sample");
        assert_eq!(all[0].ts, t0, "keyed by the bucket start");
        assert_eq!(all[0].cpu, Some(20.0), "AVG ignores the missing reading: (10+20+30)/3");
        assert_eq!(all[0].mem_bytes, Some(400), "the most memory it used, not the average");
        assert_eq!(db.memory_peaks(0).unwrap(), [("p:1".to_string(), (400, t0))].into(), "folded and raw samples together, and none for the host");
        assert_eq!(db.memory_peaks(t0 + 1).unwrap()["p:1"], (1, recent), "older samples do not count");
        assert_eq!(all[1], sample(recent, Some(99.0), Some(1)));
        let host = db.metrics_since("host", 0).unwrap();
        assert_eq!((host.len(), host[0].load_pct, host[0].disk_pct, host[0].cpu), (1, Some(40.0), Some(61.0), None));

        // Running it again changes nothing: no double counting, nothing lost.
        assert_eq!(db.rollup_metrics(now, day).unwrap(), 0);
        assert_eq!(db.metrics_since("p:1", 0).unwrap(), all);

        // A bucket still inside the raw window is not touched, even though part of it is older
        // than the cutoff: the cutoff is aligned down to a bucket boundary.
        let db2 = Db::open_test().unwrap();
        db2.record_metric("p:1", &sample(t0 + 10, Some(1.0), None)).unwrap();
        db2.record_metric("p:1", &sample(t0 + 600, Some(3.0), None)).unwrap();
        assert_eq!(db2.rollup_metrics(t0 + 400 + day, day).unwrap(), 0, "the bucket is not complete yet");
        assert_eq!(db2.metrics_since("p:1", 0).unwrap().len(), 2);

        // Two builds and one that ran out of memory, all as old as what is deleted now.
        for (scope, ts, bytes) in [("b:1", t0 - 1800, 900), ("b:1", t0, 700), ("o:2", t0, 500)] {
            db.record_metric(scope, &sample(ts, None, Some(bytes))).unwrap();
        }
        db.rollup_metrics(now, day).unwrap();
        assert_eq!(db.memory_peaks(recent).unwrap()["b:1"], (900, t0 - 1800), "a build counts however old it is");

        assert_eq!(db.prune_metrics(t0 - 1800).unwrap(), 0, "nothing is older than the oldest bucket");
        assert_eq!(db.prune_metrics(t0 + 901).unwrap(), 3, "old 15-minute rows can be pruned");
        let builds = |db: &Db| { let p = db.memory_peaks(recent).unwrap(); (p.get("b:1").copied(), p.get("o:2").copied()) };
        assert_eq!(builds(&db), (Some((700, t0)), Some((500, t0))), "but not the newest of a build");
        assert_eq!(db.prune_metrics(t0 + 901).unwrap(), 0);
        db.delete_metrics("p:1").unwrap();
        assert!(db.metrics_since("p:1", 0).unwrap().is_empty());
    }

    #[test]
    fn request_counters_roll_up_as_sums_and_worst_p95_and_totals_come_from_one_query() {
        let db = Db::open_test().unwrap();
        let t0 = 1_000_000_i64 / 900 * 900;
        let req = |ts: i64, req: i64, errs: i64, limited: i64, p50: f64, p95: f64| MetricPoint {
            ts, req: Some(req), s2xx: Some(req - errs - limited), s4xx: Some(limited), s5xx: Some(errs),
            limited: Some(limited), bytes_out: Some(req * 100), span_s: Some(60.0), p50_ms: Some(p50), p95_ms: Some(p95),
            ..Default::default()
        };
        db.record_metrics(&[
            ("p:1".into(), req(t0, 100, 2, 10, 4.0, 20.0)),
            ("p:2".into(), req(t0, 50, 0, 0, 2.0, 9.0)),
        ]).unwrap();
        db.record_metrics(&[("p:1".into(), req(t0 + 60, 300, 6, 0, 6.0, 80.0))]).unwrap();
        db.record_metric("host", &MetricPoint { ts: t0, load_pct: Some(1.0), ..Default::default() }).unwrap();

        // Totals from raw rows, in one query, and only for projects.
        let totals = db.request_totals(0).unwrap();
        assert_eq!(totals.len(), 2, "the host scope is not a project: {totals:?}");
        let p1 = totals.iter().find(|t| t.scope == "p:1").unwrap();
        assert_eq!((p1.req, p1.s5xx, p1.limited, p1.bytes_out, p1.span_s, p1.worst_p95_ms), (400, 8, 10, 40_000, 120.0, Some(80.0)));

        // After a rollup the totals are the same: counts are sums, so nothing is lost or doubled.
        db.rollup_metrics(t0 + 2 * 86_400, 86_400).unwrap();
        let rolled = db.metrics_since("p:1", 0).unwrap();
        assert_eq!(rolled.len(), 1);
        assert_eq!((rolled[0].req, rolled[0].s5xx, rolled[0].span_s), (Some(400), Some(8), Some(120.0)));
        assert_eq!(rolled[0].p95_ms, Some(80.0), "p95 of a bucket is the worst p95 inside it, never an average");
        assert_eq!(rolled[0].p50_ms, Some(5.0), "p50 is averaged");
        assert_eq!(db.request_totals(0).unwrap().iter().find(|t| t.scope == "p:1").unwrap(), p1);
        // The window applies: nothing is that recent.
        assert!(db.request_totals(t0 + 10 * 86_400).unwrap().is_empty());
    }

    #[test]
    fn bulk_dashboard_queries_agree_with_the_per_project_ones() {
        let db = Db::open_test().unwrap();
        let a = db.create_project("a", "/r", "main").unwrap();
        let b = db.create_project("b", "/r", "main").unwrap();
        let prev = db.create_preview(a, "a-x", "/r", "x").unwrap();
        db.set_project_domains(a, &["z.example.com".into(), "a.example.com".into()]).unwrap();
        let d1 = db.create_deploy(a, "main", "manual").unwrap();
        let d2 = db.create_deploy(a, "main", "manual").unwrap();
        let d3 = db.create_deploy(b, "main", "manual").unwrap();
        db.record_check(a, true, Some(200), Some(3)).unwrap();
        db.record_check(a, false, None, None).unwrap();
        db.record_check(b, true, Some(200), Some(1)).unwrap();

        let latest = db.latest_deploy_per_project().unwrap();
        assert_eq!((latest[&a].id, latest[&b].id), (d2, d3), "the newest deploy of each project, not the first");
        assert_eq!(latest.len(), 2);
        assert_eq!(db.deploys_by_ids(&[d1, d3]).unwrap().len(), 2);
        assert!(db.deploys_by_ids(&[]).unwrap().is_empty());
        assert_eq!(db.domains_by_project().unwrap()[&a], vec!["a.example.com", "z.example.com"]);
        assert_eq!(db.preview_counts().unwrap()[&a], 1);
        assert!(!db.preview_counts().unwrap().contains_key(&b) && prev > 0);
        let checks = db.last_checks().unwrap();
        assert_eq!(checks.len(), 2);
        assert!(checks[&b].ok);

        // Traffic: two projects at the same tick add up; per-minute rates use each row's span.
        let row = |ts: i64, req: i64, s5: i64| MetricPoint { ts, req: Some(req), s5xx: Some(s5), span_s: Some(30.0), ..Default::default() };
        db.record_metrics(&[("p:1".into(), row(100, 30, 3)), ("p:2".into(), row(100, 60, 0))]).unwrap();
        db.record_metrics(&[("p:1".into(), row(130, 15, 0))]).unwrap();
        let series = db.traffic_series(0).unwrap();
        assert_eq!(series.len(), 2);
        assert_eq!((series[0].0, series[0].1, series[0].2), (100, 180.0, 6.0), "(30+60) in 30s = 180/min, 3 errors in 30s = 6/min");
        assert_eq!(series[1].1, 30.0);
        assert!(db.traffic_series(1_000).unwrap().is_empty());
        // One project's totals use the same data as the all-project query.
        let one = db.request_totals_of("p:1", 0).unwrap().unwrap();
        assert_eq!(one, db.request_totals(0).unwrap().into_iter().find(|t| t.scope == "p:1").unwrap());
        assert_eq!((one.req, one.s5xx), (45, 3));
        assert!(db.request_totals_of("p:9", 0).unwrap().is_none());
    }

    #[test]
    fn one_row_per_scope_per_tick_keeps_every_column() {
        // The failure this guards against: two inserts for the same (scope, ts), the second
        // replacing the first and wiping its columns.
        let db = Db::open_test().unwrap();
        let both = MetricPoint { ts: 500, cpu: Some(12.0), mem_bytes: Some(1000), req: Some(7), s2xx: Some(7), ..Default::default() };
        db.record_metrics(&[("p:1".into(), both)]).unwrap();
        let got = db.metrics_since("p:1", 0).unwrap();
        assert_eq!((got[0].cpu, got[0].mem_bytes, got[0].req), (Some(12.0), Some(1000), Some(7)), "resources and requests together");
        // A project with no process stats (a static site in dev mode) still gets a request row.
        db.record_metrics(&[("p:2".into(), MetricPoint { ts: 500, req: Some(3), ..Default::default() })]).unwrap();
        let got = db.metrics_since("p:2", 0).unwrap();
        assert_eq!((got[0].cpu, got[0].req), (None, Some(3)));
    }

    #[test]
    fn recent_metrics_are_newest_first_and_ranges_respect_since() {
        let db = Db::open_test().unwrap();
        for i in 0..5 {
            db.record_metric("host", &MetricPoint { ts: 1000 + i * 60, load_pct: Some(i as f64), ..Default::default() }).unwrap();
        }
        let r = db.recent_metrics("host", 3).unwrap();
        assert_eq!(r.iter().map(|p| p.load_pct.unwrap() as i64).collect::<Vec<_>>(), vec![4, 3, 2]);
        assert_eq!(db.metrics_since("host", 1000 + 120).unwrap().len(), 3);
        // Same timestamp twice replaces rather than duplicating.
        db.record_metric("host", &MetricPoint { ts: 1000, load_pct: Some(99.0), ..Default::default() }).unwrap();
        assert_eq!(db.metrics_since("host", 0).unwrap().len(), 5);
    }

    #[test]
    fn checks_and_uptime_counts() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        for ok in [true, true, false, true] {
            db.record_check(p, ok, ok.then_some(200), Some(12)).unwrap();
        }
        assert_eq!(db.uptime_counts(p, 0).unwrap(), (4, 3));
        assert_eq!(db.uptime_counts(p, i64::MAX).unwrap(), (0, 0));
        let recent = db.recent_checks(p, 2).unwrap();
        assert_eq!(recent.len(), 2);
        assert!(recent[0].ok && !recent[1].ok, "newest first: the failure was third");
        assert_eq!(db.prune_checks(i64::MAX).unwrap(), 4);
        // Checks go with their project.
        db.record_check(p, true, Some(200), None).unwrap();
        db.delete_project(p).unwrap();
        assert!(db.recent_checks(p, 10).unwrap().is_empty());
    }

    #[test]
    fn settings_upsert() {
        let db = Db::open_test().unwrap();
        assert_eq!(db.get_setting("k").unwrap(), None);
        db.set_setting("k", "1").unwrap();
        db.set_setting("k", "2").unwrap();
        assert_eq!(db.get_setting("k").unwrap().as_deref(), Some("2"));
        db.delete_setting("k").unwrap();
        assert_eq!(db.get_setting("k").unwrap(), None);
    }

    #[test]
    fn audit_log_records_pages_and_prunes() {
        let db = Db::open_test().unwrap();
        for i in 0..5 {
            db.audit("admin", "10.0.0.1", "deploy.trigger", &format!("app-{i}"), "manual").unwrap();
        }
        db.audit(&"x".repeat(500), "", "a", &"t".repeat(900), &"d".repeat(2000)).unwrap();
        let all = db.recent_audit(100, None).unwrap();
        assert_eq!(all.len(), 6);
        assert_eq!(all[0].actor.len(), 64, "fields are capped");
        assert_eq!(all[0].target.len(), 200);
        assert_eq!(all[0].detail.len(), 500);
        assert_eq!(all[1].target, "app-4", "newest first");
        // Paging back with `before`.
        let page = db.recent_audit(2, Some(all[1].id)).unwrap();
        assert_eq!(page.iter().map(|e| e.target.as_str()).collect::<Vec<_>>(), vec!["app-3", "app-2"]);
        // Count cap: keep only the newest 3.
        assert_eq!(db.prune_audit(0, 3).unwrap(), 3);
        assert_eq!(db.recent_audit(100, None).unwrap().len(), 3);
        // Age cap.
        assert_eq!(db.prune_audit(i64::MAX, 1000).unwrap(), 3);
        assert!(db.recent_audit(100, None).unwrap().is_empty());
    }

    #[test]
    fn sessions_expire() {
        let db = Db::open_test().unwrap();
        let u = db.create_user("admin", "hash").unwrap();
        db.create_session("live", u, 3600).unwrap();
        db.create_session("dead", u, -10).unwrap();
        assert_eq!(db.user_for_session("live").unwrap().unwrap().username, "admin");
        assert!(db.user_for_session("dead").unwrap().is_none());
        assert!(db.create_user("ADMIN", "x").is_err(), "usernames are case-insensitive");
    }

    #[test]
    fn a_new_password_ends_every_session_but_the_one_it_was_changed_in() {
        let db = Db::open_test().unwrap();
        let (u, other) = (db.create_user("admin", "old").unwrap(), db.create_user("bob", "x").unwrap());
        for (token, user) in [("here", u), ("elsewhere", u), ("bobs", other)] {
            db.create_session(token, user, 3600).unwrap();
        }
        assert!(db.set_password(u, None, "new", Some("here")).unwrap());
        assert_eq!(db.user_by_id(u).unwrap().unwrap().1, "new");
        let alive = |t: &str| db.user_for_session(t).unwrap().is_some();
        assert_eq!((alive("here"), alive("elsewhere"), alive("bobs")), (true, false, true));
        db.set_password(u, None, "newer", None).unwrap();
        assert!(!alive("here") && alive("bobs"));
        assert!(!db.set_password(999, None, "x", None).unwrap(), "no such user");
    }

    fn stale<T: std::fmt::Debug>(result: Result<T>) -> bool {
        result.unwrap_err().is::<CredentialsChanged>()
    }

    #[test]
    fn a_password_that_was_changed_since_it_was_checked_gets_nobody_in_and_changes_nothing() {
        let db = Db::open_test().unwrap();
        let u = db.create_user("admin", "old").unwrap();
        db.sign_in("before", u, 3600, "old", false).unwrap();
        db.set_password(u, None, "new", None).unwrap();

        assert!(stale(db.sign_in("late", u, 3600, "old", false)));
        assert!(stale(db.sign_in("late", u, 3600, "old", true)));
        assert!(stale(db.sign_in("late", 999, 3600, "old", false)), "no such user");
        assert!(stale(db.set_password(u, Some("old"), "of the thief", None)));
        assert!(stale(db.enable_two_factor(u, "old", "5ec2e7", 1, &["a".into()], "late")));
        assert!(stale(db.replace_recovery_codes(u, "old", &["a".into()])));
        assert!(stale(db.create_api_token(u, "old", "ci", "token", None, None)));
        for token in ["before", "late"] {
            assert!(db.user_for_session(token).unwrap().is_none(), "{token}");
        }
        assert_eq!(db.user_by_id(u).unwrap().unwrap().1, "new");
        assert!(db.two_factor(u).unwrap().is_none() && db.api_tokens(u).unwrap().is_empty());

        db.enable_two_factor(u, "new", "5ec2e7", 1, &["a".into()], "none").unwrap();
        assert!(stale(db.disable_two_factor(u, Some("old"))));
        assert!(db.two_factor_on(u).unwrap());
        db.sign_in("now", u, 3600, "new", true).unwrap();
        assert!(db.user_for_session("now").unwrap().is_some());
    }

    #[test]
    fn the_password_alone_does_not_get_in_once_two_factor_is_on() {
        let db = Db::open_test().unwrap();
        let u = db.create_user("admin", "h").unwrap();
        db.enable_two_factor(u, "h", "5ec2e7", 1, &[], "none").unwrap();
        assert!(stale(db.sign_in("password only", u, 3600, "h", false)));
        assert!(db.user_for_session("password only").unwrap().is_none());
        db.sign_in("with a code", u, 3600, "h", true).unwrap();
        db.disable_two_factor(u, Some("h")).unwrap();
        db.sign_in("password only", u, 3600, "h", false).unwrap();
    }

    /// `rhinoserve user reset-password` is another process, so its change can be under way, and not
    /// visible yet, while someone signs in here.
    #[test]
    fn a_sign_in_waits_for_a_password_change_that_is_under_way_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.db");
        let test = Db::open_test().unwrap();
        // Two connections to one database.
        let (here, elsewhere) = match test.is_postgres() {
            true => {
                let schema: String = test.with(|c| Ok(c.query_row("SELECT current_schema()::text", (), |r| r.get(0))?)).unwrap();
                let url = std::env::var("RHINOSERVE_TEST_DATABASE_URL").unwrap();
                let second = Db::connect(&format!("{url}{}options=-csearch_path%3D{schema}", if url.contains('?') { '&' } else { '?' })).unwrap();
                (test, second)
            }
            false => (Db::open(&file).unwrap(), Db::open(&file).unwrap()),
        };
        let u = here.create_user("admin", "old").unwrap();
        let (changing, changed) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                elsewhere
                    .with(|c| {
                        c.transaction(|tx| {
                            tx.execute("UPDATE users SET password_hash = 'new' WHERE id = ?1", [u])?;
                            changing.send(()).unwrap();
                            std::thread::sleep(std::time::Duration::from_millis(300));
                            Ok(tx.execute("DELETE FROM sessions WHERE user_id = ?1", [u])?)
                        })
                    })
                    .unwrap();
            });
            changed.recv().unwrap();
            assert!(stale(here.sign_in("late", u, 3600, "old", false)));
        });
        assert!(here.user_for_session("late").unwrap().is_none());
    }

    #[test]
    fn two_factor_is_stored_encrypted_and_each_code_works_once() {
        let db = Db::open_test().unwrap();
        let u = db.create_user("admin", "h").unwrap();
        db.create_session("here", u, 3600).unwrap();
        db.create_session("elsewhere", u, 3600).unwrap();
        assert!(db.two_factor(u).unwrap().is_none());
        db.enable_two_factor(u, "h", "5ec2e7", 100, &["a".into(), "b".into()], "here").unwrap();
        let on = db.two_factor(u).unwrap().unwrap();
        assert_eq!((on.secret.as_str(), on.codes_left), ("5ec2e7", 2));
        let stored: String = db.with(|c| Ok(c.query_row("SELECT totp_secret FROM users", (), |r| r.get(0))?)).unwrap();
        assert!(secrets::is_sealed(&stored) && !stored.contains("5ec2e7"));
        assert!(db.user_for_session("elsewhere").unwrap().is_none() && db.user_for_session("here").unwrap().is_some());

        // Turning it on again must not replace the secret the owner's phone has.
        assert!(db.enable_two_factor(u, "h", "0bad", 1, &[], "here").is_err());
        assert_eq!(db.two_factor(u).unwrap().unwrap().codes_left, 2);

        assert!(!db.use_totp_step(u, 100).unwrap(), "the code it was turned on with");
        assert!(db.use_totp_step(u, 101).unwrap());
        assert!(!db.use_totp_step(u, 101).unwrap() && !db.use_totp_step(u, 99).unwrap());

        assert!(db.use_recovery_code(u, "a").unwrap());
        assert!(!db.use_recovery_code(u, "a").unwrap());
        db.replace_recovery_codes(u, "h", &["c".into()]).unwrap();
        assert!(!db.use_recovery_code(u, "b").unwrap() && db.use_recovery_code(u, "c").unwrap());

        assert!(db.disable_two_factor(u, None).unwrap());
        assert!(!db.disable_two_factor(u, None).unwrap());
        assert!(db.two_factor(u).unwrap().is_none());
    }

    #[test]
    fn api_tokens_expire_record_their_use_and_go_with_their_project() {
        let db = Db::open_test().unwrap();
        let (u, other) = (db.create_user("admin", "h").unwrap(), db.create_user("bob", "h").unwrap());
        let p = db.create_project("api", "/r", "main").unwrap();
        let all = db.create_api_token(u, "h", "ci", "h-all", None, None).unwrap();
        db.create_api_token(u, "h", "one", "h-one", Some(p), Some(now() + 60)).unwrap();
        db.create_api_token(u, "h", "old", "h-old", None, Some(now() - 1)).unwrap();
        assert!(db.create_api_token(u, "h", "ci", "h2", None, None).unwrap_err().to_string().contains("already have"));
        assert!(db.create_api_token(other, "h", "ci", "h3", None, None).is_ok(), "names are per user");

        let (user, token) = db.user_for_api_token("h-one").unwrap().unwrap();
        assert_eq!((user.username.as_str(), token.project_id, token.last_used_at), ("admin", Some(p), None));
        assert!(db.user_for_api_token("h-one").unwrap().unwrap().1.last_used_at.is_some());
        assert!(db.user_for_api_token("h-old").unwrap().is_none(), "expired");
        assert!(db.user_for_api_token("nope").unwrap().is_none());

        assert_eq!(db.delete_api_token(other, all).unwrap(), None, "someone else's token");
        assert_eq!(db.delete_api_token(u, all).unwrap().as_deref(), Some("ci"));
        assert!(db.user_for_api_token("h-all").unwrap().is_none());

        db.delete_project(p).unwrap();
        assert!(db.user_for_api_token("h-one").unwrap().is_none(), "never widened to every project");
        assert_eq!(db.api_tokens(u).unwrap().iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["old"]);
    }

    #[test]
    fn a_push_is_deployed_although_an_upload_is_waiting() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/tmp/r", "main").unwrap();
        let upload = db.create_upload_deploy(p, "main", Some("aaaaaaaa"), None).unwrap();
        let Ok(AutoTrigger::Created(push)) = db.create_auto_deploy(p, "main", "bbbbbbbb", "webhook", true) else { panic!("no deploy for the push") };
        // The next push joins the one before it, not the upload.
        assert!(matches!(db.create_auto_deploy(p, "main", "cccccccc", "webhook", true), Ok(AutoTrigger::Skipped(_))));
        let commit = |id| db.get_deploy(id).unwrap().unwrap().commit_sha.unwrap();
        assert_eq!((commit(upload), commit(push)), ("aaaaaaaa".into(), "cccccccc".into()));
    }

    #[test]
    fn an_upload_is_not_replaced_by_a_branch_that_has_not_changed() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/tmp/r", "main").unwrap();
        let look = |sha: &str| matches!(db.create_auto_deploy(p, "main", sha, "poll", false).unwrap(), AutoTrigger::Created(_));
        let upload = |sha| db.promote_deploy(p, db.create_upload_deploy(p, "main", sha, None).unwrap()).unwrap();
        upload(None);
        assert!(!look("aaaaaaaa"), "nothing was ever built from the branch");
        let built = db.create_deploy(p, "main", "manual").unwrap();
        db.set_deploy_commit(built, "aaaaaaaa").unwrap();
        db.promote_deploy(p, built).unwrap();
        upload(None);
        assert!(!look("aaaaaaaa"), "no push since the last build");
        upload(Some("bbbbbbbb"));
        assert!(!look("bbbbbbbb"), "the upload was built from this push");
        assert!(look("cccccccc"), "a new push");
    }

    #[test]
    fn unfinished_deploys_are_listed_oldest_first() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/tmp/r", "main").unwrap();
        let ids: Vec<i64> = (0..6).map(|_| db.create_deploy(p, "main", "manual").unwrap()).collect();
        db.set_deploy_status(ids[0], status::BUILDING).unwrap();
        db.fail_deploy(ids[1], "x").unwrap();
        db.cancel_deploy(ids[2]).unwrap();
        db.promote_deploy(p, ids[3]).unwrap();
        db.set_deploy_status(ids[5], status::STARTING).unwrap();
        let left: Vec<_> = db.unfinished_deploys().unwrap().into_iter().map(|d| (d.id, d.status)).collect();
        assert_eq!(left, vec![(ids[0], status::BUILDING.into()), (ids[4], status::QUEUED.into()), (ids[5], status::STARTING.into())]);
    }

    #[test]
    fn new_projects_get_a_memory_limit_and_previews_none_of_their_own() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        let preview = db.create_preview(p, "api-x", "/r", "x").unwrap();
        let limit = |id| db.get_project(id).unwrap().unwrap().memory_limit_mb;
        assert_eq!((limit(p), limit(preview)), (Some(512), None));
        db.set_memory_limit(p, Some(1024)).unwrap();
        assert_eq!(limit(p), Some(1024));
        db.set_memory_limit(p, None).unwrap();
        assert_eq!(limit(p), None);
    }

    fn route_sample(route: &str, ts: i64, req: i64, served: i64, e404: i64, limited: i64, e5xx: i64) -> RouteSample {
        RouteSample {
            route: route.into(), ts, span_s: 60.0, req, s2xx: served, s3xx: 0,
            s4xx: e404 + limited, s5xx: e5xx, limited, upstream_errors: e5xx.min(1), bytes_out: served * 100,
            p50_ms: Some(2.0), p95_ms: Some(10.0 + ts as f64),
        }
    }

    #[test]
    fn route_totals_split_served_from_not_served_and_order_by_traffic() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/tmp/r", "main").unwrap();
        let q = db.create_project("web", "/tmp/s", "main").unwrap();
        db.record_route_metrics(&[
            (p, route_sample("GET /orders/:id", 100, 50, 40, 6, 3, 1)),
            (p, route_sample("GET /health", 100, 10, 10, 0, 0, 0)),
            (q, route_sample("GET /", 100, 7, 7, 0, 0, 0)),
        ])
        .unwrap();
        db.record_route_metrics(&[(p, route_sample("GET /orders/:id", 160, 30, 30, 0, 0, 0))]).unwrap();

        let totals = db.route_totals(p, 0, 10).unwrap();
        assert_eq!(totals.iter().map(|t| t.route.as_str()).collect::<Vec<_>>(), ["GET /orders/:id", "GET /health"]);
        let orders = &totals[0];
        assert_eq!((orders.req, orders.served, orders.client_errors, orders.limited, orders.s5xx), (80, 70, 6, 3, 1));
        assert_eq!(orders.served + orders.client_errors + orders.limited + orders.s5xx, orders.req, "every request is in exactly one bucket");
        assert_eq!(orders.p50_ms, Some(2.0));
        assert_eq!(orders.p95_ms, Some(170.0), "the worst interval p95");
        assert_eq!(orders.bytes_out, 7000);

        // Windows, limits and project isolation.
        assert_eq!(db.route_totals(p, 150, 10).unwrap().len(), 1, "only the later interval is in the window");
        assert_eq!(db.route_totals(p, 0, 1).unwrap().len(), 1);
        assert_eq!(db.route_totals(q, 0, 10).unwrap()[0].route, "GET /");
        assert!(db.route_totals(999, 0, 10).unwrap().is_empty());

        // Re-recording the same tick replaces it rather than doubling it.
        db.record_route_metrics(&[(q, route_sample("GET /", 100, 9, 9, 0, 0, 0))]).unwrap();
        assert_eq!(db.route_totals(q, 0, 10).unwrap()[0].req, 9);
    }

    #[test]
    fn route_samples_are_pruned_and_removed_with_their_project() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/tmp/r", "main").unwrap();
        db.record_route_metrics(&[(p, route_sample("GET /a", 100, 1, 1, 0, 0, 0)), (p, route_sample("GET /a", 500, 1, 1, 0, 0, 0))]).unwrap();
        assert_eq!(db.prune_route_metrics(300).unwrap(), 1);
        assert_eq!(db.route_totals(p, 0, 10).unwrap()[0].req, 1);
        db.delete_project(p).unwrap();
        assert!(db.route_totals(p, 0, 10).unwrap().is_empty(), "history goes with the project");
    }
    #[test]
    fn doppler_tokens_are_stored_cleared_and_never_serialized() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        let get = || db.get_project(p).unwrap().unwrap();
        assert_eq!((get().doppler_token, get().doppler_preview_token), (None, None));
        db.set_doppler_tokens(p, Some("  dp.st.prd.secretvalue  "), Some("dp.st.dev.other")).unwrap();
        assert_eq!(get().doppler_token.as_deref(), Some("dp.st.prd.secretvalue"), "trimmed");
        assert_eq!(get().doppler_preview_token.as_deref(), Some("dp.st.dev.other"));
        // None leaves a token alone; an empty string removes it.
        db.set_doppler_tokens(p, None, Some("")).unwrap();
        assert_eq!(get().doppler_token.as_deref(), Some("dp.st.prd.secretvalue"));
        assert_eq!(get().doppler_preview_token, None);
        let json = serde_json::to_string(&get()).unwrap();
        assert!(!json.contains("secretvalue") && !json.contains("doppler"), "{json}");
    }
    #[test]
    fn custom_commands_are_stored_cleared_and_default_to_unset() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        let get = || db.get_project(p).unwrap().unwrap();
        assert_eq!((get().install_command, get().build_commands, get().start_command, get().health_path), (None, None, None, None));
        db.set_commands(p, &crate::config::CommandOverrides {
            install: Some("  true ".into()),
            build: Some("go build -o app .\nchmod +x app".into()),
            start: Some("./app".into()),
            health: Some("/healthz".into()),
        }).unwrap();
        let g = get();
        assert_eq!(g.install_command.as_deref(), Some("true"), "trimmed");
        assert_eq!(g.build_commands.as_deref(), Some("go build -o app .\nchmod +x app"));
        assert_eq!((g.start_command.as_deref(), g.health_path.as_deref()), (Some("./app"), Some("/healthz")));
        // Blank means "use the detected one" again.
        db.set_commands(p, &crate::config::CommandOverrides { build: Some("  \n ".into()), ..Default::default() }).unwrap();
        let g = get();
        assert_eq!((g.install_command, g.build_commands, g.start_command, g.health_path), (None, None, None, None));
    }
    #[test]
    fn a_project_without_a_repository_is_never_polled_and_can_get_one_later() {
        let db = Db::open_in_memory().unwrap();
        let id = db.create_project("api", "", "main").unwrap();
        db.set_auto_deploy(id, true).unwrap();
        assert!(!db.get_project(id).unwrap().unwrap().has_repo());
        assert!(db.list_auto_deploy_projects().unwrap().is_empty());

        let preview = db.create_preview(id, "api-x", "", "x").unwrap();
        db.set_repo_url(id, "git@github.com:a/b.git").unwrap();
        assert_eq!(db.list_auto_deploy_projects().unwrap().len(), 2);
        assert_eq!(db.get_project(preview).unwrap().unwrap().repo_url, "git@github.com:a/b.git", "previews follow");
    }

    #[test]
    fn a_deploy_key_is_encrypted_never_serialized_and_can_be_removed() {
        let db = Db::open_in_memory().unwrap();
        let id = db.create_project("api", "git@example.com:a/b.git", "main").unwrap();
        db.set_deploy_key(id, Some(("PRIVATE-HALF", "ssh-ed25519 AAAA"))).unwrap();
        db.set_repo_host_keys(id, Some("example.com ssh-ed25519 BBBB")).unwrap();
        let p = db.get_project(id).unwrap().unwrap();
        assert_eq!((p.deploy_key.as_deref(), p.deploy_key_public.as_deref()), (Some("PRIVATE-HALF"), Some("ssh-ed25519 AAAA")));
        assert_eq!(p.repo_host_keys.as_deref(), Some("example.com ssh-ed25519 BBBB"));
        assert!(!serde_json::to_string(&p).unwrap().contains("PRIVATE"));
        let stored: String = db.with(|c| Ok(c.query_row("SELECT deploy_key FROM projects", (), |r| r.get(0))?)).unwrap();
        assert!(!stored.contains("PRIVATE"), "{stored}");

        db.set_deploy_key(id, None).unwrap();
        db.set_repo_host_keys(id, Some("")).unwrap();
        let p = db.get_project(id).unwrap().unwrap();
        assert!(p.deploy_key.is_none() && p.deploy_key_public.is_none() && p.repo_host_keys.is_none());
    }

    #[test]
    fn an_uploaded_deploy_keeps_what_its_sender_said() {
        let db = Db::open_in_memory().unwrap();
        let id = db.create_project("api", "", "main").unwrap();
        let d = db.create_upload_deploy(id, "main", Some("abc1234"), Some("Fix login")).unwrap();
        let d = db.get_deploy(d).unwrap().unwrap();
        assert!(d.is_upload() && d.status == status::QUEUED);
        assert_eq!((d.commit_sha.as_deref(), d.commit_message.as_deref()), (Some("abc1234"), Some("Fix login")));
    }

    #[test]
    fn a_public_port_belongs_to_one_project_and_can_be_cleared() {
        let db = Db::open_test().unwrap();
        let (a, b) = (db.create_project("a", "/r", "main").unwrap(), db.create_project("b", "/r", "main").unwrap());
        assert_eq!(db.get_project(a).unwrap().unwrap().public_port, None);
        db.set_public_port(a, Some(9090)).unwrap();
        assert_eq!(db.get_project(a).unwrap().unwrap().public_port, Some(9090));
        let err = db.set_public_port(b, Some(9090)).unwrap_err().to_string();
        assert!(err.contains("already the public port of project `a`"), "{err}");
        db.set_public_port(a, Some(9090)).unwrap(); // saving the same value again is fine
        db.set_public_port(b, Some(9091)).unwrap();
        assert_eq!(db.public_ports().unwrap(), vec![(a, 9090), (b, 9091)]);
        db.set_public_port(a, None).unwrap();
        db.set_public_port(b, Some(9090)).unwrap(); // freed ports can be reused
        assert_eq!(db.public_ports().unwrap(), vec![(b, 9090)]);
    }

    #[test]
    fn a_job_runs_once_at_a_time_and_its_history_is_kept_short() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        let other = db.create_project("web", "/r", "main").unwrap();
        let first = db.start_job_run(p, 7, "nightly", Some(100)).unwrap().unwrap();
        assert_eq!(db.start_job_run(p, 7, "nightly", Some(160)).unwrap(), None, "still running");
        assert!(db.start_job_run(p, 7, "hourly", None).unwrap().is_some(), "another job");
        assert!(db.start_job_run(other, 8, "nightly", None).unwrap().is_some(), "another project");
        db.skip_job_run(p, "nightly", 160).unwrap();
        assert!(db.job_was_handled(p, "nightly", 160, 200).unwrap());
        assert!(!db.job_was_handled(p, "nightly", 161, 200).unwrap());
        assert!(!db.job_was_handled(p, "nightly", 50, 99).unwrap(), "a time in the future, from before the clock was put right, does not count");
        db.finish_job_run(first, Some("exited with code 3")).unwrap();
        db.finish_job_run(first, None).unwrap();
        let run = db.get_job_run(first).unwrap().unwrap();
        assert_eq!((run.ok, run.detail.as_deref(), run.skipped), (Some(false), Some("exited with code 3"), 1), "the first result stands");
        assert_eq!(db.running_job_runs().unwrap().len(), 2);

        for _ in 0..4 {
            let id = db.start_job_run(p, 7, "nightly", None).unwrap().unwrap();
            db.finish_job_run(id, None).unwrap();
        }
        let gone = db.prune_job_runs(p, "nightly", 3).unwrap();
        assert!(gone.len() == 1 && !gone.contains(&first), "the last one that was due stays, or it would run again");
        assert_eq!(db.job_runs(p, 50).unwrap().iter().filter(|r| r.job == "nightly").count(), 4);
        assert!(db.job_was_handled(p, "nightly", 160, 200).unwrap());
        db.delete_project(other).unwrap();
        assert_eq!(db.running_job_runs().unwrap().len(), 1);
    }

    #[test]
    fn background_settings_are_stored_and_damaged_ones_are_not_taken_for_none() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        assert_eq!(db.get_project(p).unwrap().unwrap().background, Default::default());
        let mut settings = crate::background::BackgroundSettings { previews: true, ..Default::default() };
        settings.set.keep = vec!["data".into()];
        db.set_background(p, &settings).unwrap();
        assert_eq!(db.get_project(p).unwrap().unwrap().background, settings);
        db.with(|c| Ok(c.execute("UPDATE projects SET background = '{' WHERE id = ?1", [p])?)).unwrap();
        assert!(db.get_project(p).unwrap_err().to_string().contains("kept folders"));
        assert!(db.find_project(p).unwrap().unwrap().unreadable.is_some() && db.list_projects().unwrap().len() == 1);
    }
}
