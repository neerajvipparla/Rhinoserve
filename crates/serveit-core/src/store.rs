//! Queries. All of them are plain functions on [`Db`] so callers never see SQL.

use crate::db::Db;
use crate::models::{Deploy, Project, User, status};
use crate::util::now;
use anyhow::{Result, bail};
use rusqlite::{OptionalExtension, Row, params};

const PROJECT_COLS: &str = "id,name,repo_url,branch,auto_deploy,env,current_deploy_id,created_at,\
    webhook_secret,parent_id,previews_enabled,preview_domain,max_previews,preview_env,\
    preview_inherit_env";
const DEPLOY_COLS: &str = "id,project_id,branch,commit_sha,status,port,pid,error,plan,source,\
                           created_at,started_at,finished_at";

fn project_row(r: &Row) -> rusqlite::Result<Project> {
    Ok(Project {
        id: r.get(0)?,
        name: r.get(1)?,
        repo_url: r.get(2)?,
        branch: r.get(3)?,
        auto_deploy: r.get::<_, i64>(4)? != 0,
        env: r.get(5)?,
        current_deploy_id: r.get(6)?,
        created_at: r.get(7)?,
        webhook_secret: r.get(8)?,
        parent_id: r.get(9)?,
        previews_enabled: r.get::<_, i64>(10)? != 0,
        preview_domain: r.get(11)?,
        max_previews: r.get(12)?,
        preview_env: r.get(13)?,
        preview_inherit_env: r.get::<_, i64>(14)? != 0,
    })
}

/// What an automatic trigger (webhook or poll) did.
#[derive(Debug, PartialEq, Eq)]
pub enum AutoTrigger {
    Created(i64),
    Skipped(&'static str),
}

fn deploy_row(r: &Row) -> rusqlite::Result<Deploy> {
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
    })
}

impl Db {
    // ---- users and sessions ----

    pub fn create_user(&self, username: &str, password_hash: &str) -> Result<i64> {
        self.with(|c| {
            let exists: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM users WHERE username = ?1)",
                [username],
                |r| r.get(0),
            )?;
            if exists {
                bail!("user `{username}` already exists");
            }
            c.execute(
                "INSERT INTO users (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
                params![username, password_hash, now()],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    pub fn user_count(&self) -> Result<i64> {
        self.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?))
    }

    /// Returns the user and their password hash.
    pub fn user_by_name(&self, username: &str) -> Result<Option<(User, String)>> {
        self.with(|c| {
            Ok(c.query_row(
                "SELECT id, username, password_hash FROM users WHERE username = ?1",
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

    pub fn create_session(&self, token_hash: &str, user_id: i64, ttl_secs: i64) -> Result<()> {
        self.with(|c| {
            let t = now();
            c.execute("DELETE FROM sessions WHERE expires_at < ?1", [t])?;
            c.execute(
                "INSERT INTO sessions (token_hash, user_id, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![token_hash, user_id, t, t + ttl_secs],
            )?;
            Ok(())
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

    // ---- projects ----

    pub fn create_project(&self, name: &str, repo_url: &str, branch: &str) -> Result<i64> {
        self.with(|c| {
            let exists: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE name = ?1)",
                [name],
                |r| r.get(0),
            )?;
            if exists {
                bail!("a project named `{name}` already exists");
            }
            c.execute(
                "INSERT INTO projects (name, repo_url, branch, created_at) VALUES (?1,?2,?3,?4)",
                params![name, repo_url, branch, now()],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    /// Production projects only; previews are shown under their parent.
    pub fn list_top_level_projects(&self) -> Result<Vec<Project>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {PROJECT_COLS} FROM projects WHERE parent_id IS NULL ORDER BY name"
            ))?;
            Ok(stmt
                .query_map([], project_row)?
                .collect::<rusqlite::Result<_>>()?)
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
                .query_map([parent_id], project_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn preview_for_branch(&self, parent_id: i64, branch: &str) -> Result<Option<Project>> {
        self.with(|c| {
            Ok(c.query_row(
                &format!("SELECT {PROJECT_COLS} FROM projects WHERE parent_id = ?1 AND branch = ?2"),
                params![parent_id, branch],
                project_row,
            )
            .optional()?)
        })
    }

    /// Projects (and previews) that deploy themselves when their branch moves.
    pub fn list_auto_deploy_projects(&self) -> Result<Vec<Project>> {
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {PROJECT_COLS} FROM projects WHERE auto_deploy = 1 ORDER BY id"
            ))?;
            Ok(stmt
                .query_map([], project_row)?
                .collect::<rusqlite::Result<_>>()?)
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
                bail!("a project named `{name}` already exists");
            }
            c.execute(
                "INSERT INTO projects (name, repo_url, branch, auto_deploy, parent_id, created_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5)",
                params![name, repo_url, branch, parent_id, now()],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    pub fn set_auto_deploy(&self, id: i64, enabled: bool) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE projects SET auto_deploy = ?2 WHERE id = ?1", params![id, enabled])?;
            Ok(())
        })
    }

    pub fn set_webhook_secret(&self, id: i64, secret: &str) -> Result<()> {
        self.with(|c| {
            c.execute("UPDATE projects SET webhook_secret = ?2 WHERE id = ?1", params![id, secret])?;
            Ok(())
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
            let tx = c.unchecked_transaction()?;
            let latest: Option<Option<String>> = tx
                .query_row(
                    "SELECT commit_sha FROM deploys WHERE project_id = ?1 AND branch = ?2
                     ORDER BY id DESC LIMIT 1",
                    params![project_id, branch],
                    |r| r.get(0),
                )
                .optional()?;
            match &latest {
                None if !allow_first => {
                    return Ok(AutoTrigger::Skipped("never deployed; deploy it once by hand first"))
                }
                Some(Some(seen)) if seen == sha => {
                    return Ok(AutoTrigger::Skipped("this commit already has a deploy"))
                }
                _ => {}
            }
            // A queued deploy has not cloned yet, so it will pick up the branch tip anyway.
            let queued: Option<i64> = tx
                .query_row(
                    "SELECT id FROM deploys WHERE project_id = ?1 AND branch = ?2 AND status = ?3
                     ORDER BY id DESC LIMIT 1",
                    params![project_id, branch, status::QUEUED],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = queued {
                tx.execute("UPDATE deploys SET commit_sha = ?2 WHERE id = ?1", params![id, sha])?;
                tx.commit()?;
                return Ok(AutoTrigger::Skipped("a deploy is already queued and will pick this up"));
            }
            tx.execute(
                "INSERT INTO deploys (project_id, branch, commit_sha, status, source, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![project_id, branch, sha, status::QUEUED, source, now()],
            )?;
            let id = tx.last_insert_rowid();
            tx.commit()?;
            Ok(AutoTrigger::Created(id))
        })
    }

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        self.with(|c| {
            let mut stmt =
                c.prepare(&format!("SELECT {PROJECT_COLS} FROM projects ORDER BY name"))?;
            Ok(stmt
                .query_map([], project_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn get_project(&self, id: i64) -> Result<Option<Project>> {
        self.with(|c| {
            Ok(c.query_row(
                &format!("SELECT {PROJECT_COLS} FROM projects WHERE id = ?1"),
                [id],
                project_row,
            )
            .optional()?)
        })
    }

    pub fn update_project_settings(&self, id: i64, branch: &str, env: &str) -> Result<()> {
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

    // ---- domains ----

    /// Replace a project's domains. A domain another project already uses is an error that
    /// names the owner; nothing is changed in that case.
    pub fn set_project_domains(&self, project_id: i64, domains: &[String]) -> Result<()> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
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
                    bail!("domain `{d}` is already used by project `{owner}`");
                }
                tx.execute(
                    "INSERT OR IGNORE INTO domains (domain, project_id) VALUES (?1, ?2)",
                    params![d, project_id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn project_domains(&self, project_id: i64) -> Result<Vec<String>> {
        self.with(|c| {
            let mut stmt =
                c.prepare("SELECT domain FROM domains WHERE project_id = ?1 ORDER BY domain")?;
            Ok(stmt
                .query_map([project_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Every (domain, project id) pair, for rebuilding the proxy's route table.
    pub fn all_domains(&self) -> Result<Vec<(String, i64)>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT domain, project_id FROM domains")?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    // ---- deploys ----

    pub fn create_deploy(&self, project_id: i64, branch: &str, source: &str) -> Result<i64> {
        self.with(|c| {
            c.execute(
                "INSERT INTO deploys (project_id, branch, status, source, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![project_id, branch, status::QUEUED, source, now()],
            )?;
            Ok(c.last_insert_rowid())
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
                .collect::<rusqlite::Result<_>>()?)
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
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn set_deploy_status(&self, id: i64, new_status: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE deploys SET status = ?2,
                     started_at = COALESCE(started_at, CASE WHEN ?2 = 'cloning' THEN ?3 END)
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
            let tx = c.unchecked_transaction()?;
            let previous: Option<i64> = tx.query_row(
                "SELECT current_deploy_id FROM projects WHERE id = ?1",
                [project_id],
                |r| r.get(0),
            )?;
            let t = now();
            if let Some(prev) = previous.filter(|p| *p != deploy_id) {
                tx.execute(
                    "UPDATE deploys SET status = ?2, pid = NULL, port = NULL WHERE id = ?1",
                    params![prev, status::SUPERSEDED],
                )?;
            }
            tx.execute(
                "UPDATE deploys SET status = ?2, error = NULL, finished_at = ?3 WHERE id = ?1",
                params![deploy_id, status::LIVE, t],
            )?;
            tx.execute(
                "UPDATE projects SET current_deploy_id = ?2 WHERE id = ?1",
                params![project_id, deploy_id],
            )?;
            tx.commit()?;
            Ok(previous.filter(|p| *p != deploy_id))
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

    /// Deploys that were in flight when serveit last stopped can never finish.
    pub fn fail_interrupted(&self) -> Result<usize> {
        self.with(|c| {
            Ok(c.execute(
                "UPDATE deploys SET status = ?1, error = 'interrupted by serveit restart',
                     finished_at = ?2
                 WHERE status IN ('queued','cloning','building','starting')",
                params![status::FAILED, now()],
            )?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_and_deploy_lifecycle() {
        let db = Db::open_in_memory().unwrap();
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

        db.delete_project(p).unwrap();
        assert!(db.get_deploy(d1).unwrap().is_none(), "deploys cascade");
    }

    #[test]
    fn domains_are_unique_across_projects() {
        let db = Db::open_in_memory().unwrap();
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
        let db = Db::open_in_memory().unwrap();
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
        let db = Db::open_in_memory().unwrap();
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
        let db = Db::open_in_memory().unwrap();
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
    fn sessions_expire() {
        let db = Db::open_in_memory().unwrap();
        let u = db.create_user("admin", "hash").unwrap();
        db.create_session("live", u, 3600).unwrap();
        db.create_session("dead", u, -10).unwrap();
        assert_eq!(db.user_for_session("live").unwrap().unwrap().username, "admin");
        assert!(db.user_for_session("dead").unwrap().is_none());
        assert!(db.create_user("ADMIN", "x").is_err(), "usernames are case-insensitive");
    }

    #[test]
    fn interrupted_deploys_fail() {
        let db = Db::open_in_memory().unwrap();
        let p = db.create_project("api", "/tmp/r", "main").unwrap();
        let d = db.create_deploy(p, "main", "manual").unwrap();
        db.set_deploy_status(d, status::BUILDING).unwrap();
        assert_eq!(db.fail_interrupted().unwrap(), 1);
        assert_eq!(db.get_deploy(d).unwrap().unwrap().status, status::FAILED);
    }
}
