use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serveit_core::db::Db;
use serveit_core::paths::Paths;
use serveit_core::auth;
use serveit_proxy::Proxy;
use serveit_run::{DevRunner, Runner, SystemdRunner};
use serveit_web::state::{AppState, Opts};
use std::io::{IsTerminal, Read};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "serveit", version, about = "Light, Docker-free deploys and a dashboard for your backends")]
struct Cli {
    /// Where serveit keeps its database, repos, releases and logs.
    /// Defaults to ./.serveit with --dev, otherwise /srv/serveit.
    #[arg(long, global = true, env = "SERVEIT_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Local development: keep data in ./.serveit and supervise apps as plain child processes.
    #[arg(long, global = true)]
    dev: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create the first admin user.
    Init {
        #[arg(long)]
        username: String,
        /// Read the password from stdin instead of prompting (for scripts).
        #[arg(long)]
        password_stdin: bool,
    },
    /// Internal: serve a directory of static files (run by systemd as the project's user).
    #[command(name = "static-server", hide = true)]
    StaticServer {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        port: u16,
        #[arg(long)]
        spa: bool,
    },
    /// Run the dashboard and deploy engine.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080", env = "SERVEIT_BIND")]
        bind: SocketAddr,
        /// Mark the session cookie Secure. Only enable when serving over HTTPS.
        #[arg(long)]
        secure_cookies: bool,
        /// Run the host-routed reverse proxy for your apps on this address (e.g. 0.0.0.0:80).
        #[arg(long, env = "SERVEIT_PROXY_BIND")]
        proxy_bind: Option<SocketAddr>,
        /// Also serve the dashboard through the proxy on this hostname.
        #[arg(long, env = "SERVEIT_DASHBOARD_HOST", requires = "proxy_bind")]
        dashboard_host: Option<String>,
        /// Seconds between checks of auto-deploy projects' remotes for new commits (0 = never).
        /// A fallback for repositories that cannot send webhooks.
        #[arg(long, default_value_t = 60, env = "SERVEIT_POLL_INTERVAL")]
        poll_interval: u64,
        /// Seconds between housekeeping passes (log rotation, pruning, metrics samples).
        #[arg(long, default_value_t = 60, env = "SERVEIT_MONITOR_INTERVAL", value_parser = clap::value_parser!(u64).range(1..))]
        monitor_interval: u64,
        /// Rotate an app's log once it exceeds this many megabytes (the last quarter is kept).
        #[arg(long, default_value_t = 10, env = "SERVEIT_LOG_MAX_MB", value_parser = clap::value_parser!(u64).range(1..))]
        log_max_mb: u64,
        /// Seconds between uptime checks of each live app (0 = never).
        #[arg(long, default_value_t = 60, env = "SERVEIT_CHECK_INTERVAL")]
        check_interval: u64,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,serveit=info".into()),
        )
        .init();

    let cli = Cli::parse();
    if let Command::StaticServer { dir, port, spa } = &cli.command {
        // No data dir, no database: this runs as an unprivileged project user.
        return serveit_run::staticsite::serve(dir, *port, *spa)
            .await
            .context("static server");
    }
    if !cli.dev {
        // Everything serveit creates (database, git mirrors, env files) is private to root by
        // default; directories project users must traverse are opened explicitly.
        // SAFETY: umask has no preconditions and we have not spawned threads that depend on it.
        unsafe { libc::umask(0o077) };
    }
    let data_dir = cli.data_dir.unwrap_or_else(|| {
        if cli.dev { PathBuf::from("./.serveit") } else { PathBuf::from("/srv/serveit") }
    });
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("creating data dir {}", data_dir.display()))?;
    let data_dir = data_dir.canonicalize()?;
    let paths = Paths::new(data_dir);
    let db = Db::open(&paths.db())?;

    match cli.command {
        Command::Init { username, password_stdin } => init(&db, &username, password_stdin),
        Command::StaticServer { .. } => unreachable!("handled above"),
        Command::Serve { bind, secure_cookies, proxy_bind, dashboard_host, poll_interval, monitor_interval, log_max_mb, check_interval } => {
            let dashboard_host = dashboard_host
                .map(|h| serveit_core::util::normalize_domain(&h))
                .transpose()
                .map_err(anyhow::Error::msg)?;
            let runner: Arc<dyn Runner> = if cli.dev {
                Arc::new(DevRunner::new())
            } else {
                restrict_db_permissions(&paths)?;
                Arc::new(SystemdRunner::new(paths.root().to_path_buf())?)
            };
            let state = AppState::new(
                db,
                paths,
                runner,
                Proxy::new("http"),
                Opts {
                    secure_cookies,
                    proxy_bind,
                    dashboard_host,
                    poll_interval: (poll_interval > 0).then(|| std::time::Duration::from_secs(poll_interval)),
                    monitor_interval: std::time::Duration::from_secs(monitor_interval),
                    log_max_bytes: log_max_mb * 1024 * 1024,
                    check_interval: (check_interval > 0).then(|| std::time::Duration::from_secs(check_interval)),
                },
            );
            serveit_web::serve(state, bind).await
        }
    }
}

/// Project users must not be able to read the database (password hashes, other projects'
/// variables). Files created under the umask are already 0600; this fixes older ones.
fn restrict_db_permissions(paths: &Paths) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let db = paths.db();
    for suffix in ["", "-wal", "-shm"] {
        let mut name = db.clone().into_os_string();
        name.push(suffix);
        let file = PathBuf::from(name);
        if file.exists() {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

fn init(db: &Db, username: &str, password_stdin: bool) -> Result<()> {
    let username = username.trim();
    if username.is_empty() || username.len() > 64 || username.chars().any(char::is_whitespace) {
        bail!("username must be 1-64 characters with no whitespace");
    }
    let password = if password_stdin {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        s.trim_end_matches(['\n', '\r']).to_string()
    } else if std::io::stdin().is_terminal() {
        let first = rpassword::prompt_password("Password: ")?;
        let second = rpassword::prompt_password("Repeat password: ")?;
        if first != second {
            bail!("passwords do not match");
        }
        first
    } else {
        bail!("no terminal to prompt on; pass --password-stdin and pipe the password in");
    };
    if password.len() < 8 {
        bail!("password must be at least 8 characters");
    }
    db.create_user(username, &auth::hash_password(&password)?)?;
    println!("created user `{username}`");
    Ok(())
}
