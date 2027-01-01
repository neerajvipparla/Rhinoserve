mod client;
mod install;
mod owner;
mod service;
mod serveit;
mod swap;
mod sys;
#[cfg(test)]
mod testing;
mod uninstall;
mod update;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use rhinoserve_core::db::Db;
use rhinoserve_core::paths::Paths;
use rhinoserve_core::auth;
use rhinoserve_proxy::Proxy;
use rhinoserve_run::{DevRunner, Runner, SystemdRunner};
use rhinoserve_web::state::{AppState, Opts};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "rhinoserve", version, about = "Light, Docker-free deploys and a dashboard for your backends", after_help = "For AI agents: `rhinoserve help --agents`")]
struct Cli {
    /// Where rhinoserve keeps its database, repos, releases and logs.
    /// Defaults to ./.rhinoserve with --dev, otherwise /srv/rhinoserve.
    #[arg(long, global = true, env = "RHINOSERVE_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Local development: keep data in ./.rhinoserve and supervise apps as plain child processes.
    #[arg(long, global = true)]
    dev: bool,

    /// Keep rhinoserve's own data (projects, deploys, users, metrics) in PostgreSQL instead of a
    /// local SQLite file, e.g. `postgresql://user:password@host:5432/postgres`. Works with
    /// Supabase, Neon, RDS and any other PostgreSQL. Prefer the environment variable or
    /// --database-url-file: command-line arguments are visible to other users in `ps`.
    #[arg(long, global = true, env = "RHINOSERVE_DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,

    /// Read the database URL from this file (first line), so it never appears in the environment
    /// or a process list.
    #[arg(long, global = true, env = "RHINOSERVE_DATABASE_URL_FILE")]
    database_url_file: Option<PathBuf>,

    /// The key that encrypts the secrets in the database, created at the first start.
    /// Defaults to <data dir>/secret.key with --dev, otherwise /etc/rhinoserve/secret.key.
    #[arg(long, global = true, env = "RHINOSERVE_SECRET_KEY_FILE")]
    secret_key_file: Option<PathBuf>,

    /// For the commands that talk to a server (`login`, `deploy`, ...): print one JSON object.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum DbCommand {
    /// Connect to the configured database and show where rhinoserve's data is kept.
    Check,
    /// Copy everything from the local SQLite file into the configured PostgreSQL database
    /// (which must be empty). The SQLite file is left as it was.
    ImportSqlite {
        /// The SQLite file to read. Defaults to the one in the data directory.
        #[arg(long)]
        from: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Client(client::Command),
    /// Set up this server: run Rhino Serve as a service that starts by itself. Safe to run again.
    Install(install::Args),
    /// Update to the newest version, and go back by itself if that one does not start.
    Update(update::Args),
    /// Remove Rhino Serve from this server. Your data stays unless you say otherwise.
    Uninstall(uninstall::Args),
    /// Internal: what another version needs to know before it installs this one.
    #[command(hide = true)]
    ReleaseInfo,
    /// Create the first admin user.
    Init {
        #[arg(long)]
        username: String,
        /// Read the password from stdin instead of prompting (for scripts).
        #[arg(long)]
        password_stdin: bool,
    },
    /// Print a new link for setting up Rhino Serve in the browser. It makes the first account, works
    /// once and for an hour, and replaces any earlier link.
    SetupLink {
        /// Where the dashboard listens (`serve --bind`). Defaults to what the installed service uses,
        /// otherwise 127.0.0.1:8080.
        #[arg(long, env = "RHINOSERVE_BIND")]
        bind: Option<SocketAddr>,
    },
    /// Print a Caddyfile that puts HTTPS (Let's Encrypt certificates) in front of rhinoserve.
    CaddyConfig {
        /// rhinoserve's dashboard address (`serve --bind`); Caddy asks it which domains are valid.
        #[arg(long, default_value = "127.0.0.1:8080")]
        dashboard: String,
        /// rhinoserve's proxy address (`serve --proxy-bind`); Caddy forwards requests here. Use a port
        /// below 1024: any program on this machine can take a higher one while rhinoserve restarts.
        #[arg(long, default_value = "127.0.0.1:480")]
        upstream: String,
        /// Contact address for Let's Encrypt expiry notices.
        #[arg(long)]
        email: Option<String>,
        /// Use Caddy's own private CA instead of Let's Encrypt (testing, private networks).
        #[arg(long)]
        internal: bool,
        /// Caddy's HTTP port, if not 80.
        #[arg(long)]
        http_port: Option<u16>,
        /// Caddy's HTTPS port, if not 443.
        #[arg(long)]
        https_port: Option<u16>,
        /// Cloudflare is in front: trust its address ranges (downloaded now) for the visitor's
        /// address, and do not redirect HTTP to HTTPS here.
        #[arg(long)]
        cloudflare: bool,
    },
    /// Inspect or move rhinoserve's database.
    Db {
        #[command(subcommand)]
        command: DbCommand,
    },
    /// Get a user back in: reset a password, or turn off two-factor sign-in.
    User {
        #[command(subcommand)]
        command: owner::UserCommand,
    },
    /// Save or restore the key that encrypts the secrets in the database.
    Key {
        #[command(subcommand)]
        command: owner::KeyCommand,
    },
    /// Fetch a repository or unpack an upload, with hardly any rights. Started by rhinoserve itself.
    #[command(name = "fetch-worker", hide = true)]
    FetchWorker { dir: PathBuf },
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
        #[arg(long, default_value = "127.0.0.1:8080", env = "RHINOSERVE_BIND")]
        bind: SocketAddr,
        /// Mark the session cookie Secure. Only enable when serving over HTTPS.
        #[arg(long, env = "RHINOSERVE_SECURE_COOKIES", value_parser = clap::builder::FalseyValueParser::new())]
        secure_cookies: bool,
        /// Run the host-routed reverse proxy for your apps on this address (e.g. 0.0.0.0:80).
        #[arg(long, env = "RHINOSERVE_PROXY_BIND")]
        proxy_bind: Option<SocketAddr>,
        /// Also serve the dashboard through the proxy on this hostname.
        #[arg(long, env = "RHINOSERVE_DASHBOARD_HOST", requires = "proxy_bind")]
        dashboard_host: Option<String>,
        /// Seconds between checks of auto-deploy projects' remotes for new commits (0 = never).
        /// A fallback for repositories that cannot send webhooks.
        #[arg(long, default_value_t = 60, env = "RHINOSERVE_POLL_INTERVAL")]
        poll_interval: u64,
        /// Seconds between housekeeping passes (log rotation, pruning, metrics samples).
        #[arg(long, default_value_t = 60, env = "RHINOSERVE_MONITOR_INTERVAL", value_parser = clap::value_parser!(u64).range(1..))]
        monitor_interval: u64,
        /// Rotate an app's log once it exceeds this many megabytes (the last quarter is kept).
        #[arg(long, default_value_t = 10, env = "RHINOSERVE_LOG_MAX_MB", value_parser = clap::value_parser!(u64).range(1..))]
        log_max_mb: u64,
        /// The most memory one build may use, in MB. Defaults to half of the machine's. Builds run one
        /// at a time.
        #[arg(long, env = "RHINOSERVE_BUILD_MEMORY_MB", value_parser = clap::value_parser!(u32).range(32..))]
        build_memory_mb: Option<u32>,
        /// Seconds between uptime checks of each live app (0 = never).
        #[arg(long, default_value_t = 60, env = "RHINOSERVE_CHECK_INTERVAL")]
        check_interval: u64,
        /// Suggest the git repositories found in this directory (up to two levels down) on the
        /// new-project form, so you need not type absolute paths. Defaults to your home directory.
        #[arg(long, env = "RHINOSERVE_REPOS_DIR")]
        repos_dir: Option<PathBuf>,
        /// A TLS terminator (Caddy, nginx) runs on this machine in front of rhinoserve: believe the
        /// X-Forwarded-For and X-Forwarded-Proto it sends, but only on connections from this machine.
        /// Without it every visitor looks like 127.0.0.1 (one shared rate limit) and apps are told "http".
        #[arg(long, env = "RHINOSERVE_TRUST_LOCAL_PROXY", value_parser = clap::builder::FalseyValueParser::new())]
        trust_local_proxy: bool,
        /// Do not suggest local repositories on the new-project form.
        #[arg(long, conflicts_with = "repos_dir", env = "RHINOSERVE_NO_REPOS_DIR", value_parser = clap::builder::FalseyValueParser::new())]
        no_repos_dir: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    // A password check needs 19 MB for a moment. After the first one, glibc would serve such blocks
    // from each thread's own heap and keep them; a fixed threshold has it hand them back.
    // SAFETY: mallopt takes the allocator's own lock and changes one number. The runtime's threads
    // are there already, but have nothing to do yet.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20)
    };
    let arguments: Vec<_> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if arguments == ["help", "--agents"] {
        print!("{}", client::AGENTS);
        return Ok(());
    }
    // Refused before anything could repeat it in a message.
    if arguments.iter().any(|a| client::has_token(a)) {
        eprintln!("error: an API token was given as an argument, where other users of this computer can see it. Revoke it on the Account page, and send the new one on standard input: rhinoserve login <address> < token-file");
        std::process::exit(2);
    }
    let cli = Cli::parse();
    // The client needs no log, no data directory and no database.
    if let Command::Client(command) = cli.command {
        std::process::exit(client::run(command, cli.json).await);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,rhinoserve=info".into()),
        )
        .init();

    if let Command::CaddyConfig { dashboard, upstream, email, internal, http_port, https_port, cloudflare } = &cli.command {
        let options = rhinoserve_web::caddy::CaddyOptions {
            dashboard: dashboard.clone(),
            upstream: upstream.clone(),
            email: email.clone(),
            internal: *internal,
            http_port: *http_port,
            https_port: *https_port,
            cloudflare: if *cloudflare { Some(rhinoserve_web::domaincheck::fetch_cloudflare_ranges().await?) } else { None },
            ..Default::default()
        };
        print!("{}", rhinoserve_web::caddy::caddyfile(&options).map_err(anyhow::Error::msg)?);
        return Ok(());
    }
    if let Command::StaticServer { dir, port, spa } = &cli.command {
        // No data dir, no database: this runs as an unprivileged project user.
        return rhinoserve_run::staticsite::serve(dir, *port, *spa)
            .await
            .context("static server");
    }
    if let Command::FetchWorker { dir } = &cli.command {
        return rhinoserve_run::fetch::main(dir);
    }
    if !cli.dev {
        // Everything rhinoserve creates (database, git mirrors, env files) is private to root by
        // default; directories project users must traverse are opened explicitly.
        // SAFETY: umask has no preconditions and we have not spawned threads that depend on it.
        unsafe { libc::umask(0o077) };
    }
    let sys = sys::Sys::real();
    let mut data = install::Data { dir: cli.data_dir, url: cli.database_url, url_file: cli.database_url_file, key_file: cli.secret_key_file };
    let another = data.names_database();
    match &cli.command {
        Command::Install(args) => return install::run(&sys, args, &data, &std::env::current_exe()?),
        Command::Update(args) => return update::run(&sys, args),
        Command::Uninstall(args) => return uninstall::run(&sys, args),
        Command::ReleaseInfo => {
            print!("{}", service::Release::this().describe());
            return Ok(());
        }
        // On an installed server these work on the service's data, wherever its settings say that is.
        // Otherwise `init` could create the admin in a database nobody looks at.
        Command::Init { .. } | Command::SetupLink { .. } | Command::Db { .. } | Command::User { .. } | Command::Key { .. } if !cli.dev => {
            data = data.or_installed(&sys).context("run this as root (sudo)")?;
        }
        _ => {}
    }
    let data_dir = data.dir.unwrap_or_else(|| {
        if cli.dev { PathBuf::from("./.rhinoserve") } else { PathBuf::from("/srv/rhinoserve") }
    });
    let database_url = database_url(data.url.as_deref(), data.url_file.as_deref())?;
    if database_url.is_none() && serveit::left_behind(&sys, &data_dir) {
        bail!("{}", serveit::refusal(&data_dir, cli.dev));
    }
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("creating data dir {}", data_dir.display()))?;
    let data_dir = data_dir.canonicalize()?;
    let paths = Paths::new(data_dir);
    let secret_key_file = data.key_file.unwrap_or_else(|| paths.secret_key(cli.dev));
    if let Command::Key { command: owner::KeyCommand::Export } = &cli.command {
        return owner::export_key(&secret_key_file);
    }
    if let Command::Db { command } = &cli.command {
        return db_command(command, database_url.as_deref(), &paths);
    }
    let db = match &database_url {
        Some(url) => Db::connect(url)?,
        None => Db::open(&paths.db())?,
    };

    match cli.command {
        Command::Db { .. } | Command::Client(_) => unreachable!("handled above"),
        Command::Init { username, password_stdin } => init(&db, &username, password_stdin),
        Command::SetupLink { bind } => {
            let bind = match bind {
                Some(bind) => bind,
                // Not the installed service's data, so not its address either.
                None if cli.dev || another => sys::Settings::default().bind()?,
                None => sys::Settings::load(&sys).context("run this as root (sudo)")?.unwrap_or_default().bind()?,
            };
            println!("{}", owner::setup_link(&db, bind)?);
            Ok(())
        }
        Command::User { command } => owner::user(&db, command),
        Command::Key { command: owner::KeyCommand::ClearUnreadable { delete, key_is_lost } } => {
            owner::clear_unreadable(&db, &secret_key_file, delete, key_is_lost)
        }
        Command::Key { .. } => owner::import_key(&db, &secret_key_file),
        Command::StaticServer { .. } | Command::FetchWorker { .. } | Command::CaddyConfig { .. } | Command::Install(_) | Command::Update(_) | Command::Uninstall(_) | Command::ReleaseInfo => unreachable!("handled above"),
        Command::Serve { bind, secure_cookies, proxy_bind, dashboard_host, poll_interval, monitor_interval, log_max_mb, build_memory_mb, check_interval, repos_dir, trust_local_proxy, no_repos_dir } => {
            // An explicit directory must exist; the home default is used only if it can be read.
            let repos_dir = match repos_dir {
                Some(d) => Some(d.canonicalize().with_context(|| format!("--repos-dir {}", d.display()))?),
                None if no_repos_dir => None,
                None => std::env::var_os("HOME").map(PathBuf::from).and_then(|h| h.canonicalize().ok()),
            };
            let dashboard_host = dashboard_host
                .map(|h| rhinoserve_core::util::normalize_domain(&h))
                .transpose()
                .map_err(anyhow::Error::msg)?;
            // Two servers sharing one PostgreSQL database would fight over deploys and ports.
            db.lock_instance()?;
            tracing::info!("data in {}", db.describe());
            let runner: Arc<dyn Runner> = if cli.dev {
                Arc::new(DevRunner::new())
            } else {
                if !db.is_postgres() {
                    restrict_db_permissions(&paths)?;
                }
                Arc::new(SystemdRunner::new(paths.root().to_path_buf(), build_memory_mb)?)
            };
            let (db, notes) = db.unlock(&secret_key_file)?;
            for note in notes {
                tracing::warn!("{note}");
            }
            let proxy = Proxy::new("http");
            let state = AppState::new(
                db,
                paths,
                runner,
                proxy,
                Opts {
                    secure_cookies,
                    proxy_bind,
                    dashboard_bind: bind,
                    trust_local_proxy,
                    dev_mode: cli.dev,
                    dashboard_host,
                    poll_interval: (poll_interval > 0).then(|| std::time::Duration::from_secs(poll_interval)),
                    monitor_interval: std::time::Duration::from_secs(monitor_interval),
                    log_max_bytes: log_max_mb * 1024 * 1024,
                    check_interval: (check_interval > 0).then(|| std::time::Duration::from_secs(check_interval)),
                    repos_dir,
                },
            );
            rhinoserve_web::serve(state, bind).await
        }
    }
}

/// The PostgreSQL URL from the flag/environment or a file, if one is configured.
fn database_url(url: Option<&str>, file: Option<&std::path::Path>) -> Result<Option<String>> {
    match (url.map(str::trim).filter(|u| !u.is_empty()), file) {
        (Some(_), Some(_)) => bail!("give either --database-url or --database-url-file, not both"),
        (Some(url), None) => Ok(Some(url.to_string())),
        (None, Some(file)) => {
            let text = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
            let url = text.lines().next().unwrap_or("").trim();
            if url.is_empty() {
                bail!("{} is empty; put the database URL on its first line", file.display());
            }
            Ok(Some(url.to_string()))
        }
        (None, None) => Ok(None),
    }
}

fn db_command(command: &DbCommand, url: Option<&str>, paths: &Paths) -> Result<()> {
    match command {
        DbCommand::Check => {
            let db = match url {
                Some(url) => Db::connect(url)?,
                None => Db::open(&paths.db())?,
            };
            println!("database: {}", db.describe());
            println!("users: {}   projects: {}", db.user_count()?, db.project_count()?);
            Ok(())
        }
        DbCommand::ImportSqlite { from } => {
            let Some(url) = url else {
                bail!("set the PostgreSQL URL first (RHINOSERVE_DATABASE_URL, --database-url or --database-url-file)");
            };
            let from = from.clone().unwrap_or_else(|| paths.db());
            if !from.exists() {
                bail!("no SQLite database at {}", from.display());
            }
            let src = Db::open(&from)?;
            let dst = Db::connect(url)?;
            println!("copying {} -> {}", src.describe(), dst.describe());
            for (table, rows) in rhinoserve_core::copy::copy_all(&src, &dst)? {
                println!("  {table:12} {rows} rows");
            }
            println!("done. Start rhinoserve with the same database URL; keep {} as a backup.", from.display());
            println!("The secrets in it stay encrypted with the same secret key file: on another server, bring that too.");
            Ok(())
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
    auth::check_username(username).map_err(anyhow::Error::msg)?;
    let password = owner::read_password(password_stdin)?;
    db.create_user(username, &auth::hash_password(&password)?)?;
    println!("created user `{username}`");
    Ok(())
}
