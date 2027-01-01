use std::path::{Path, PathBuf};

/// Every path rhinoserve touches lives under one root, so `--data-dir` is the only knob.
#[derive(Clone, Debug)]
pub struct Paths {
    root: PathBuf,
}

impl Paths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn db(&self) -> PathBuf {
        self.root.join("rhinoserve.db")
    }

    /// Where the key for the secrets in the database is unless `--secret-key-file` says otherwise:
    /// away from the database, so that a copy of the data directory does not include it.
    pub fn secret_key(&self, dev: bool) -> PathBuf {
        if dev { self.root.join("secret.key") } else { PathBuf::from("/etc/rhinoserve/secret.key") }
    }

    /// The last successful Doppler fetch for a project, kept under a root-only directory so a
    /// Doppler outage cannot stop an app from being restarted or rolled back.
    pub fn doppler_cache(&self, project: i64) -> PathBuf {
        self.root.join("doppler").join(format!("{project}.json"))
    }

    pub fn project_dir(&self, project: i64) -> PathBuf {
        self.root.join("projects").join(project.to_string())
    }

    /// Where older versions kept a copy of the project's repository. Each deploy now fetches only the
    /// commit it needs, so this is only here to be deleted.
    pub fn repo_dir(&self, project: i64) -> PathBuf {
        self.project_dir(project).join("repo.git")
    }

    /// Work on hostile input, each piece in a folder of its own (see `sources.rs` in the web crate).
    pub fn fetch_dir(&self) -> PathBuf {
        self.root.join("fetch")
    }

    pub fn uploads_dir(&self) -> PathBuf {
        self.root.join("uploads")
    }

    /// The archive of a deploy that waits for its turn.
    pub fn upload(&self, deploy: i64) -> PathBuf {
        self.uploads_dir().join(format!("{deploy}.tar.gz"))
    }

    pub fn releases_dir(&self, project: i64) -> PathBuf {
        self.project_dir(project).join("releases")
    }

    pub fn release_dir(&self, project: i64, deploy: i64) -> PathBuf {
        self.releases_dir(project).join(deploy.to_string())
    }

    pub fn logs_dir(&self, project: i64) -> PathBuf {
        self.project_dir(project).join("logs")
    }

    pub fn build_log(&self, project: i64, deploy: i64) -> PathBuf {
        self.logs_dir(project).join(format!("build-{deploy}.log"))
    }

    pub fn app_log(&self, project: i64, deploy: i64) -> PathBuf {
        self.logs_dir(project).join(format!("app-{deploy}.log"))
    }
}
