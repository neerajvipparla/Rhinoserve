//! Public ports: a project can ask the proxy to also listen on a fixed port, so a cloud firewall
//! rule can name it. Apps keep getting a fresh internal port on every deploy (`$PORT`); this one
//! never changes and forwards to whatever release is live, so zero-downtime swaps still work.
//!
//! The listener binds on the same IP as `--proxy-bind` (so `0.0.0.0:80` publishes on every
//! interface and `127.0.0.1:80` keeps it local). A bind that fails (port in use, no permission) is
//! reported to whoever asked, never leaves a half-saved setting behind and never closes a port
//! that was open.

use crate::state::AppState;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

struct Listener {
    project: i64,
    addr: SocketAddr,
    /// Shared with the task that serves it, so the open socket can be handed to another project.
    socket: Arc<TcpListener>,
    task: JoinHandle<()>,
}

/// What the project page shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortStatus {
    /// No public port configured.
    Off,
    Listening(SocketAddr),
    /// Configured, but the listener could not start.
    Failed(String),
}

#[derive(Default)]
pub struct PublicPorts {
    running: Mutex<HashMap<u16, Listener>>,
    failed: Mutex<HashMap<i64, String>>,
    /// Held while ports are opened and closed: two changes at once would fight over them.
    changing: tokio::sync::Mutex<()>,
}

impl PublicPorts {
    fn running(&self) -> MutexGuard<'_, HashMap<u16, Listener>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn failed(&self) -> MutexGuard<'_, HashMap<i64, String>> {
        self.failed.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self, state: &AppState, project: i64) -> PortStatus {
        let configured = state.db.get_project(project).ok().flatten().and_then(|p| p.public_port);
        let Some(port) = configured else { return PortStatus::Off };
        if let Some(l) = self.running().get(&port).filter(|l| l.project == project) {
            return PortStatus::Listening(l.addr);
        }
        let why = self.failed().get(&project).cloned();
        PortStatus::Failed(why.unwrap_or_else(|| "not listening".into()))
    }

    /// Whether this port is open for this project, and not just saved in its settings.
    pub fn is_open(&self, port: u16, project: i64) -> bool {
        self.running().get(&port).is_some_and(|l| l.project == project)
    }

    /// Ports currently open, for tests.
    pub fn open(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = self.running().keys().copied().collect();
        ports.sort_unstable();
        ports
    }
}

/// Close a listener and wait until its socket is really gone, so the port can be bound again
/// straight away. Its open connections finish their request and close on their own.
async fn stop(l: Listener) {
    l.task.abort();
    let _ = l.task.await;
}

fn start(state: &AppState, project: i64, addr: SocketAddr, socket: Arc<TcpListener>) {
    tracing::info!("project {project} is also served on http://{addr}");
    let (proxy, listener) = (state.proxy.clone(), socket.clone());
    let task = tokio::spawn(async move {
        if let Err(e) = proxy.serve_project(project, listener, std::future::pending()).await {
            tracing::error!("public port {}: {e}", addr.port());
        }
    });
    state.public_ports.running().insert(addr.port(), Listener { project, addr, socket, task });
    state.public_ports.failed().remove(&project);
}

/// Make the open listeners match the database: start the ones that are missing, stop the ones
/// that are no longer wanted or whose project changed. Returns a message for every project whose
/// listener could not be started. Does nothing (and says so) if the proxy is off.
///
/// New ports are opened before old ones are closed, and a project whose new port cannot be opened
/// keeps the one it had.
///
/// This and [`change`] run in a task of their own, so they are finished even if whoever asked has
/// closed the page: half a change could leave a wanted port closed, or a failed setting saved.
pub async fn sync(state: &AppState) -> Vec<(i64, String)> {
    let ours = state.clone();
    let work = async move {
        let _one_at_a_time = ours.public_ports.changing.lock().await;
        sync_locked(&ours).await.unwrap_or_else(|e| {
            tracing::error!("reading public ports: {e:#}");
            Vec::new()
        })
    };
    tokio::spawn(work).await.unwrap_or_else(|crash| after_crash(state, &crash))
}

/// What [`sync`] says if it crashed half way: every wanted port that did not get opened.
fn after_crash(state: &AppState, crash: &tokio::task::JoinError) -> Vec<(i64, String)> {
    tracing::error!("opening and closing public ports: {crash}");
    let wanted = state.db.public_ports().unwrap_or_default();
    let missing = wanted.into_iter().filter(|(project, port)| !state.public_ports.is_open(*port, *project));
    missing.map(|(project, port)| (project, format!("port {port} was not opened: {crash}"))).collect()
}

/// Give a project this public port, or none, and open or close it. If that fails the old setting
/// is put back and its port stays open. The error says everything that went wrong.
pub async fn change(state: &AppState, project: i64, wanted: Option<u16>) -> Result<(), String> {
    let state = state.clone();
    tokio::spawn(async move { change_now(&state, project, wanted).await }).await.unwrap_or_else(|e| Err(format!("the change was interrupted: {e}")))
}

async fn change_now(state: &AppState, project: i64, wanted: Option<u16>) -> Result<(), String> {
    let _one_at_a_time = state.public_ports.changing.lock().await;
    let before = state.db.get_project(project).map_err(|e| format!("{e:#}"))?.and_then(|p| p.public_port);
    state.db.set_public_port(project, wanted).map_err(|e| format!("{e:#}"))?;
    let attempt = || async {
        let errors = sync_locked(state).await.map_err(|e| format!("could not read the saved ports: {e:#}"))?;
        errors.into_iter().find(|(p, _)| *p == project).map_or(Ok(()), |(_, why)| Err(why))
    };
    let Err(why) = attempt().await else { return Ok(()) };
    let back = match state.db.set_public_port(project, before) {
        Ok(()) => attempt().await,
        Err(e) => Err(format!("the old setting could not be saved: {e:#}")),
    };
    Err(match back {
        Ok(()) => why,
        Err(also) => format!("{why}. Going back to the previous setting failed too: {also}"),
    })
}

async fn sync_locked(state: &AppState) -> anyhow::Result<Vec<(i64, String)>> {
    let ports = &state.public_ports;
    let wanted: Vec<(i64, u16)> = state.db.public_ports()?;
    ports.failed().retain(|project, _| wanted.iter().any(|(p, _)| p == project));

    let Some(proxy_bind) = state.opts.proxy_bind else {
        let msg = "the proxy is off; start Rhino Serve with --proxy-bind to use public ports".to_string();
        let errors: Vec<_> = wanted.iter().map(|(project, _)| (*project, msg.clone())).collect();
        ports.failed().extend(errors.iter().cloned());
        return Ok(errors);
    };

    // Open what is missing. Nothing that is open is touched until this is known to have worked.
    let mut errors: HashMap<i64, String> = HashMap::new();
    for &(project, port) in &wanted {
        if ports.running().contains_key(&port) {
            continue;
        }
        let addr = SocketAddr::new(proxy_bind.ip(), port);
        // For a moment, as a child process that is being started can hold a copy of a socket that was
        // just closed.
        match crate::https::listen_within(addr, std::time::Duration::from_millis(200)).await {
            Ok(listener) => start(state, project, addr, Arc::new(listener)),
            Err(e) => {
                let why = match e.kind() {
                    std::io::ErrorKind::AddrInUse => format!("port {port} is already in use on this machine; choose another, or stop the program that uses it"),
                    std::io::ErrorKind::PermissionDenied => format!("not allowed to listen on port {port} (ports below 1024 need root)"),
                    _ => format!("could not listen on {addr}: {e}"),
                };
                errors.insert(project, why);
            }
        }
    }
    // A project that keeps its old port keeps it from whoever was to have it next, who then keeps
    // their own old port, and so on.
    loop {
        let blocked = {
            let running = ports.running();
            wanted.iter().copied().find(|(project, port)| {
                !errors.contains_key(project) && running.get(port).is_some_and(|l| l.project != *project && errors.contains_key(&l.project))
            })
        };
        let Some((project, port)) = blocked else { break };
        errors.insert(project, format!("port {port} is still used by another project, which could not move to its new port"));
    }

    // Now close what nobody wants, and hand over what somebody else does: the socket stays open,
    // so the number cannot be lost on the way.
    let stale: Vec<Listener> = {
        let mut running = ports.running();
        running.extract_if(|port, l| !wanted.contains(&(l.project, *port)) && !errors.contains_key(&l.project)).map(|(_, l)| l).collect()
    };
    for l in stale {
        let (addr, socket) = (l.addr, l.socket.clone());
        stop(l).await;
        match wanted.iter().find(|(_, port)| *port == addr.port()) {
            Some(&(project, _)) => start(state, project, addr, socket),
            None => tracing::info!("closed public port {}", addr.port()),
        }
    }

    for (project, why) in &errors {
        tracing::error!("project {project}: {why}");
        ports.failed().insert(*project, why.clone());
    }
    Ok(errors.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{closes, test_port, test_state};
    use futures_util::FutureExt;
    use rhinoserve_proxy::Upstream;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn state_with_proxy() -> AppState {
        crate::state::test_state_with_proxy("127.0.0.1:0".parse().unwrap())
    }

    async fn get(port: u16) -> String {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: anything\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn a_port_that_is_free_a_moment_later_is_opened() {
        let state = crate::state::test_state_with_proxy("127.0.0.1:0".parse().unwrap());
        let p = state.db.create_project("api", "/r", "main").unwrap();
        let port = test_port();
        let held = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        state.db.set_public_port(p, Some(port)).unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(held);
        });
        assert_eq!(sync(&state).await, []);
        assert_eq!(state.public_ports.open(), [port]);
    }

    #[tokio::test]
    async fn listeners_follow_the_database_and_report_failures() {
        let state = state_with_proxy().await;
        let (a, b) = (state.db.create_project("a", "/r", "main").unwrap(), state.db.create_project("b", "/r", "main").unwrap());
        let app = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app_port = app.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = app.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nhello!").await;
                });
            }
        });
        state.proxy.set_upstream(a, Some(Upstream::new(1, app_port)), None);

        // Nothing configured: nothing open.
        assert!(sync(&state).await.is_empty());
        assert!(state.public_ports.open().is_empty());
        assert_eq!(state.public_ports.status(&state, a), PortStatus::Off);

        // A configured port starts listening and serves its project for any host.
        let pa = test_port();
        state.db.set_public_port(a, Some(pa)).unwrap();
        assert!(sync(&state).await.is_empty());
        assert_eq!(state.public_ports.open(), vec![pa]);
        assert!(matches!(state.public_ports.status(&state, a), PortStatus::Listening(addr) if addr.port() == pa));
        assert!(get(pa).await.ends_with("hello!"));

        // Syncing again changes nothing (and does not try to bind a port it already holds).
        assert!(sync(&state).await.is_empty());

        // Moving the port closes the old one immediately and opens the new one.
        let pa2 = test_port();
        state.db.set_public_port(a, Some(pa2)).unwrap();
        assert!(sync(&state).await.is_empty());
        assert_eq!(state.public_ports.open(), vec![pa2]);
        assert!(closes(pa).await, "the old port is closed");
        assert!(get(pa2).await.ends_with("hello!"));

        // A port something else holds is a clear error for that project only.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = taken.local_addr().unwrap().port();
        state.db.set_public_port(b, Some(busy)).unwrap();
        let errors = sync(&state).await;
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, b);
        assert!(errors[0].1.contains("already in use"), "{errors:?}");
        assert_eq!(state.public_ports.open(), vec![pa2], "project a is unaffected");
        assert!(matches!(state.public_ports.status(&state, b), PortStatus::Failed(m) if m.contains("already in use")));

        // Removing the port, or deleting the project, closes it.
        state.db.set_public_port(a, None).unwrap();
        sync(&state).await;
        assert!(state.public_ports.open().is_empty());
        assert!(closes(pa2).await);
        drop(taken);
        // Re-using the released number would race with other tests grabbing ephemeral ports, so the
        // recovery is shown with a fresh one: a failed project starts as soon as its port is usable.
        state.db.set_public_port(b, Some(test_port())).unwrap();
        assert!(sync(&state).await.is_empty(), "once its port is usable it starts");
        state.db.delete_project(b).unwrap();
        sync(&state).await;
        assert!(state.public_ports.open().is_empty());
    }

    /// A port something else on this machine holds.
    fn busy_port() -> (std::net::TcpListener, u16) {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        (held, port)
    }

    #[tokio::test]
    async fn a_port_that_cannot_move_stays_open_the_whole_time() {
        let state = state_with_proxy().await;
        let p = state.db.create_project("a", "/r", "main").unwrap();
        let old = test_port();
        change(&state, p, Some(old)).await.unwrap();
        let socket = Arc::downgrade(&state.public_ports.running()[&old].socket);

        let (_held, busy) = busy_port();
        let why = change(&state, p, Some(busy)).await.unwrap_err();
        assert!(why.contains("already in use") && !why.contains("Going back"), "{why}");
        assert_eq!(state.db.get_project(p).unwrap().unwrap().public_port, Some(old));
        assert_eq!(state.public_ports.open(), vec![old]);
        assert!(socket.upgrade().is_some(), "the very same socket: it was never closed and opened again");
        assert!(matches!(state.public_ports.status(&state, p), PortStatus::Listening(_)));

        // The same when the setting changed some other way: the page says what is wrong, and what
        // was open stays open.
        state.db.set_public_port(p, Some(busy)).unwrap();
        assert_eq!(sync(&state).await.len(), 1);
        assert!(socket.upgrade().is_some());
        assert!(matches!(state.public_ports.status(&state, p), PortStatus::Failed(_)));
        let new = test_port();
        change(&state, p, Some(new)).await.unwrap();
        assert_eq!(state.public_ports.open(), vec![new], "the old one goes once the new one works");
        assert!(closes(old).await);
    }

    #[tokio::test]
    async fn when_going_back_fails_too_both_reasons_are_given() {
        let state = state_with_proxy().await;
        let p = state.db.create_project("a", "/r", "main").unwrap();
        let ((_held, old), (_held2, new)) = (busy_port(), busy_port());
        state.db.set_public_port(p, Some(old)).unwrap();
        assert_eq!(sync(&state).await.len(), 1, "it was never open");
        let why = change(&state, p, Some(new)).await.unwrap_err();
        assert!(why.contains(&format!("port {new} is already in use")) && why.contains(&format!("port {old} is already in use")), "{why}");
    }

    #[tokio::test]
    async fn a_port_moves_between_projects_without_closing_and_only_if_its_owner_lets_go() {
        let state = state_with_proxy().await;
        let (a, b) = (state.db.create_project("a", "/r", "main").unwrap(), state.db.create_project("b", "/r", "main").unwrap());
        let (one, two) = (test_port(), test_port());
        change(&state, a, Some(one)).await.unwrap();
        change(&state, b, Some(two)).await.unwrap();
        let socket = Arc::downgrade(&state.public_ports.running()[&one].socket);
        let owner = |port: u16| state.public_ports.running().get(&port).map(|l| l.project);

        // They swap.
        state.db.set_public_port(a, None).unwrap();
        state.db.set_public_port(b, Some(one)).unwrap();
        state.db.set_public_port(a, Some(two)).unwrap();
        assert!(sync(&state).await.is_empty());
        assert_eq!((owner(one), owner(two)), (Some(b), Some(a)));
        assert!(socket.upgrade().is_some(), "handed over, not closed and opened again");
        assert!(get(one).await.contains("503"), "and served: b has no release");

        // b is to have a's port, but a cannot move to its new one: both stay where they are.
        let (_held, busy) = busy_port();
        state.db.set_public_port(a, Some(busy)).unwrap();
        state.db.set_public_port(b, Some(two)).unwrap();
        let errors = sync(&state).await;
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!((owner(one), owner(two)), (Some(b), Some(a)));
    }

    #[tokio::test]
    async fn a_change_is_finished_even_if_whoever_asked_has_gone() {
        let state = state_with_proxy().await;
        let (a, b) = (state.db.create_project("a", "/r", "main").unwrap(), state.db.create_project("b", "/r", "main").unwrap());
        let (one, two) = (test_port(), test_port());
        change(&state, a, Some(one)).await.unwrap();
        change(&state, b, Some(two)).await.unwrap();
        state.db.set_public_port(a, None).unwrap();
        state.db.set_public_port(b, Some(one)).unwrap();
        state.db.set_public_port(a, Some(two)).unwrap();

        // The browser is closed as soon as the work has begun.
        assert!(sync(&state).now_or_never().is_none());
        let owner = |port: u16| state.public_ports.running().get(&port).map(|l| l.project);
        let swapped = async {
            while (owner(one), owner(two)) != (Some(b), Some(a)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), swapped).await.expect("the ports were left closed");

        // The same for a setting that turns out not to work, while another port is being closed: the
        // old one is put back.
        let (_held, busy) = busy_port();
        state.db.set_public_port(b, None).unwrap();
        assert!(change(&state, a, Some(busy)).now_or_never().is_none());
        tokio::task::yield_now().await; // it starts, and holds this lock until it is done
        let _done = state.public_ports.changing.lock().await;
        assert_eq!(state.db.get_project(a).unwrap().unwrap().public_port, Some(two));
        assert!(state.public_ports.is_open(two, a) && !state.public_ports.is_open(two, b));
        assert_eq!(state.public_ports.open(), vec![two]);
    }

    #[tokio::test]
    async fn a_crash_while_opening_ports_is_not_called_a_success() {
        let state = state_with_proxy().await;
        let (a, b) = (state.db.create_project("a", "/r", "main").unwrap(), state.db.create_project("b", "/r", "main").unwrap());
        let (open, missing) = (test_port(), test_port());
        change(&state, a, Some(open)).await.unwrap();
        state.db.set_public_port(b, Some(missing)).unwrap();
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        let errors = after_crash(&state, &task.await.unwrap_err());
        assert_eq!(errors.len(), 1, "a's port is open: {errors:?}");
        assert!(errors[0].0 == b && errors[0].1.contains(&format!("port {missing} was not opened")), "{errors:?}");
    }

    #[tokio::test]
    async fn without_the_proxy_a_public_port_is_refused_clearly() {
        let state = test_state(); // proxy_bind: None
        let p = state.db.create_project("a", "/r", "main").unwrap();
        state.db.set_public_port(p, Some(test_port())).unwrap();
        let errors = sync(&state).await;
        assert_eq!(errors.len(), 1);
        assert!(errors[0].1.contains("--proxy-bind"), "{errors:?}");
        assert!(state.public_ports.open().is_empty());
    }
}
