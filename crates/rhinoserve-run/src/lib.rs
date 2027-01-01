//! Process execution and supervision.
//!
//! [`Runner`] is the seam between the deploy pipeline and whatever keeps an app alive.
//! Milestone 2 ships only [`DevRunner`] (plain child processes, works on macOS). A systemd
//! implementation arrives in milestone 3 behind the same trait.

pub mod dev;
pub mod exec;
pub mod fetch;
pub mod health;
pub mod stats;
pub mod staticsite;
pub mod systemd;

use anyhow::Result;
use async_trait::async_trait;
use rhinoserve_core::models::RunKind;
use std::path::PathBuf;
use std::time::Duration;

pub use dev::DevRunner;
pub use stats::{HostSample, InstanceStats, MachineMemory};
pub use systemd::SystemdRunner;

/// Everything needed to start one instance of a release.
#[derive(Debug)]
pub struct StartSpec {
    /// Unique per running instance. The deploy id is used.
    pub instance: i64,
    pub project: i64,
    /// The release directory.
    pub cwd: PathBuf,
    pub port: PortReservation,
    pub env: Vec<(String, String)>,
    pub kind: RunKind,
    /// Where the app's stdout/stderr go.
    pub log: PathBuf,
    /// Stop the app if it uses more memory than this. Not enforced in dev mode.
    pub memory_mb: Option<u32>,
    /// The project's kept folders: outside the release, and the app can write to them. Nobody but root
    /// may be able to change the directory they are in.
    pub kept: Vec<PathBuf>,
}

/// One command of a build, run to its end as the project's user.
#[derive(Clone, Debug)]
pub struct BuildStep {
    /// The deploy being built. Its steps run one after the other, never at the same time.
    pub deploy: i64,
    pub project: i64,
    /// The release directory.
    pub cwd: PathBuf,
    /// A shell command line.
    pub script: String,
    /// The build's first step: what earlier builds left in their temporary directory goes before it.
    pub first: bool,
    pub env: Vec<(String, String)>,
    /// Output is appended here.
    pub log: PathBuf,
    pub timeout: Duration,
}

/// A process of a release besides its app: a worker, or one run of a scheduled job.
#[derive(Clone, Debug)]
pub struct ProcessSpec {
    /// Unique: `worker-<project>-<deploy>-<name>` or `job-<project>-<run>-<name>`.
    pub name: String,
    pub project: i64,
    /// The release directory.
    pub cwd: PathBuf,
    /// A shell command line.
    pub script: String,
    pub env: Vec<(String, String)>,
    /// See [`StartSpec::kept`].
    pub kept: Vec<PathBuf>,
    pub log: PathBuf,
    pub memory_mb: Option<u32>,
    /// How long a job may take. `None` for a worker, which is started again whenever it ends.
    pub timeout: Option<Duration>,
}

/// See [`Runner::project_memory`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProjectMemory {
    pub bytes: u64,
    /// What of it the workers and jobs need. Unlike the app, they never run twice during a deploy.
    pub background: u64,
    /// Two releases run, or the command before a deploy: for a moment that is more than it needs.
    pub deploying: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessStatus {
    pub name: String,
    pub state: ProcessState,
    /// How often a worker was started again after it ended by itself.
    pub restarts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessState {
    Running,
    /// A worker that ended and will be started again in a moment.
    Restarting,
    /// A job that is over.
    Ended(StepEnd),
    /// A job whose command could not be run at all.
    NotStarted,
}

/// A job for [`fetch`], prepared in `dir`.
pub struct FetchStep {
    /// Names the unit, so only one of these can run at a time: see [`fetch_name`].
    pub name: String,
    /// Holds the job and takes the result. Its parent must be closed to everybody else.
    pub dir: PathBuf,
    pub rights: fetch::Rights,
    /// A private SSH key. Only the fetch itself can read it.
    pub key: Option<String>,
    /// Output is appended here.
    pub log: PathBuf,
    pub timeout: Duration,
    /// For one that needs less memory than a build may use.
    pub memory_mb: Option<u32>,
}

/// The fetch that belongs to a deploy. [`Runner::stop_build`] stops it with the rest of the deploy.
pub fn fetch_name(deploy: i64) -> String {
    format!("d{deploy}")
}

/// One run of the program that installs tools (Node.js, Python, Go) for a deploy.
#[derive(Clone, Debug)]
pub struct ToolStep {
    pub deploy: i64,
    /// Just made, and closed to everyone else. The only place the program can write; its home is `work` in here.
    pub dir: PathBuf,
    /// An absolute path and its arguments. No shell reads them.
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Output is appended here.
    pub log: PathBuf,
    pub timeout: Duration,
}

/// How a command that was run to its end finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepEnd {
    Success,
    /// Its exit code, when not 0.
    Exited(i32),
    /// The signal that ended it.
    Killed(i32),
    TimedOut,
    OutOfMemory,
}

#[derive(Clone, Debug)]
pub struct Started {
    /// `None` for in-process instances such as static sites.
    pub pid: Option<u32>,
}

/// The unprivileged identity a project's builds and app run as.
#[derive(Clone, Debug)]
pub struct Sandbox {
    pub user: String,
    pub uid: u32,
    pub gid: u32,
    /// Writable home for package caches; also where `TMPDIR` points.
    pub home: PathBuf,
}

#[async_trait]
pub trait Runner: Send + Sync {
    async fn start(&self, spec: StartSpec) -> Result<Started>;
    /// SIGTERM, wait up to `grace`, then SIGKILL. Stopping an unknown instance is a no-op.
    async fn stop(&self, instance: i64, grace: Duration);
    async fn is_running(&self, instance: i64) -> bool;
    async fn stop_all(&self);

    /// Do apps keep running when rhinoserve exits? (True when systemd owns them.)
    fn survives_restart(&self) -> bool {
        false
    }

    /// After rhinoserve restarts: is this instance still running and fine to keep as it is?
    async fn adopt(&self, _instance: i64) -> bool {
        false
    }

    /// Every instance this runner currently has running, to sweep orphans after a crash.
    async fn running_instances(&self) -> Vec<i64> {
        Vec::new()
    }

    /// Create the project's unprivileged user and directories. Builds run as it. `None` means
    /// builds run as rhinoserve's own user (dev mode).
    async fn prepare_project(&self, _project: i64) -> Result<Option<Sandbox>> {
        Ok(None)
    }

    /// What a running instance is using right now. CPU needs two samples to compute, so the
    /// first call for an instance reports memory only. `None` if it is not running or cannot
    /// be measured.
    async fn stats(&self, _instance: i64) -> Option<InstanceStats> {
        None
    }

    /// End every process the project's user still has, wherever it runs. For a project that is being
    /// deleted, after its app was stopped.
    async fn end_processes(&self, _project: i64) {}

    /// The project was deleted, files and all: release whatever `prepare_project` created for it.
    async fn release_project(&self, _project: i64) -> Result<()> {
        Ok(())
    }

    /// Run one build command and wait for it. Under systemd nothing it started is left running.
    /// Dropping the future does not stop the command there: call [`stop_build`](Self::stop_build).
    async fn run_build_step(&self, step: BuildStep) -> Result<StepEnd>;

    /// Fetch or unpack something (see [`fetch`]) and wait for it. This does it on a thread, with our
    /// own rights, for dev mode, where there is nobody to keep anything from. Under systemd it is a
    /// unit like a build step, and has to be stopped like one.
    async fn run_fetch(&self, step: FetchStep) -> Result<StepEnd> {
        fetch::on_a_thread(step).await?;
        Ok(StepEnd::Success)
    }

    /// Where tools are installed for every project to share. `None`: this runner uses what the
    /// machine has.
    fn tools_dir(&self) -> Option<PathBuf> {
        None
    }

    /// Run the tool installer and wait for it, as a user of its own. It counts as the deploy's build
    /// step: [`stop_build`](Self::stop_build) and [`stop_all_builds`](Self::stop_all_builds) stop it.
    async fn run_tool_step(&self, _step: ToolStep) -> Result<StepEnd> {
        anyhow::bail!("this runner does not install tools")
    }

    /// Stop a deploy's fetch or build step, if one is running, with everything it started. An error
    /// means that it may still be running.
    async fn stop_build(&self, _deploy: i64) -> Result<()> {
        Ok(())
    }

    /// Stop every build and fetch, whichever deploy it belongs to: for shutting down, and for what a
    /// crash left running.
    async fn stop_all_builds(&self) -> Result<()> {
        Ok(())
    }

    /// Run the command a release has to run before it goes live, like a build step, so
    /// [`stop_build`](Self::stop_build) stops it too. Unlike a build it may write to the kept folders
    /// and counts towards the project's memory limit.
    async fn run_before_deploy(&self, step: BuildStep, kept: Vec<PathBuf>, memory_mb: Option<u32>) -> Result<StepEnd>;

    /// Start a worker or a job, without waiting for what becomes of it.
    async fn start_process(&self, spec: ProcessSpec) -> Result<()>;

    /// The workers and jobs whose name begins like this. A job is listed until it is stopped, so that
    /// its end can be read later, also after Rhino Serve was restarted.
    async fn processes(&self, prefix: &str) -> Result<Vec<ProcessStatus>>;

    /// Stop these workers and jobs and forget them. An error means that one may still be running.
    async fn stop_processes(&self, names: &[String]) -> Result<()>;

    /// Stop every worker and job that is not one of these: what a crash or a deletion cut short left.
    async fn stop_other_processes(&self, _keep: &[String]) -> Result<()> {
        Ok(())
    }

    /// A project's app, workers and jobs share one memory limit. Starting a release next to the live one
    /// makes room for both; call this when one of them is gone.
    async fn fit_memory(&self, _project: i64) {}

    /// The most memory a build may use. `None` means no limit is enforced.
    fn build_memory_mb(&self) -> Option<u32> {
        None
    }

    /// What a project's app, workers and jobs need together right now. `None`: cannot be measured.
    fn project_memory(&self, _project: i64) -> Option<ProjectMemory> {
        None
    }

    /// What the running build step of a deploy needs right now.
    fn build_memory(&self, _deploy: i64) -> Option<u64> {
        None
    }

    /// The memory of the whole machine.
    fn machine_memory(&self) -> Option<MachineMemory> {
        stats::parse_machine_memory(&std::fs::read_to_string("/proc/meminfo").ok()?)
    }

    /// Was running out of memory what last stopped this instance? Ask before stopping it, which
    /// makes systemd forget.
    async fn ran_out_of_memory(&self, _instance: i64) -> bool {
        false
    }
}

/// A loopback port that stays bound by us until the runner takes it. Holding the socket (rather
/// than closing it and hoping) means two concurrent deploys can never be handed the same port,
/// and a static site can serve on this very socket with no gap at all.
#[derive(Debug)]
pub struct PortReservation {
    listener: std::net::TcpListener,
    port: u16,
}

impl PortReservation {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Give the port back to the OS right before spawning an external process that will bind it.
    pub fn release(self) -> u16 {
        self.port
    }

    /// Serve on the reserved socket itself.
    pub fn into_tokio(self) -> std::io::Result<tokio::net::TcpListener> {
        self.listener.set_nonblocking(true)?;
        tokio::net::TcpListener::from_std(self.listener)
    }
}

/// Reserve a free loopback port. For external processes there is still a small window between
/// `release()` and the app binding it; the health gate catches a lost race.
pub fn alloc_port() -> Result<PortReservation> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    Ok(PortReservation { listener, port })
}

#[cfg(test)]
mod tests {
    #[test]
    fn concurrent_reservations_are_distinct() {
        let handles: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| (0..50).map(|_| super::alloc_port().unwrap()).collect::<Vec<_>>()))
            .collect();
        // Hold every reservation until the end, as concurrent deploys would.
        let held: Vec<_> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        let mut ports: Vec<u16> = held.iter().map(|r| r.port()).collect();
        let total = ports.len();
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports.len(), total);
    }
}
