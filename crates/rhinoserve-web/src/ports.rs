//! Public ports: a project can ask the proxy to also listen on a fixed port, so a cloud firewall
//! rule can name it. Apps keep getting a fresh internal port on every deploy (`$PORT`); this one
//! never changes and forwards to whatever release is live, so zero-downtime swaps still work.
//!
//! The listener binds on the same IP as `--proxy-bind` (so `0.0.0.0:80` publishes on every
//! interface and `127.0.0.1:80` keeps it local). A bind that fails (port in use, no permission) is
//! reported to whoever asked and never leaves a half-saved setting behind.

use crate::state::AppState;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

struct Listener {
    project: i64,
    addr: SocketAddr,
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
}

impl PublicPorts {
    pub fn status(&self, state: &AppState, project: i64) -> PortStatus {
        let configured = state.db.get_project(project).ok().flatten().and_then(|p| p.public_port);
        let Some(port) = configured else { return PortStatus::Off };
        if let Some(l) = self.running.lock().unwrap_or_else(|e| e.into_inner()).get(&port).filter(|l| l.project == project) {
            return PortStatus::Listening(l.addr);
        }
        let why = self.failed.lock().unwrap_or_else(|e| e.into_inner()).get(&project).cloned();
        PortStatus::Failed(why.unwrap_or_else(|| "not listening".into()))
    }

    /// Ports currently open, for tests.
    pub fn open(&self) -> Vec<u16> {
        let mut ports: Vec<u16> = self.running.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
        ports.sort_unstable();
        ports
    }
}

/// Close a listener and wait until its socket is really gone, so the port can be bound again
/// straight away. Connections already being served finish on their own.
async fn stop(l: Listener) {
    l.task.abort();
    let _ = l.task.await;
}

/// Listen on `addr`. A port closed a moment ago, such as one that is opened again because its
/// replacement was refused, can still be held by a child process that is just being started and has
/// a copy of the old socket. So a port in use gets a moment to become free.
pub async fn bind(addr: SocketAddr) -> std::io::Result<TcpListener> {
    for _ in 0..10 {
        match TcpListener::bind(addr).await {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            done => return done,
        }
    }
    TcpListener::bind(addr).await
}

/// Make the open listeners match the database: start the ones that are missing, stop the ones
/// that are no longer wanted or whose project changed. Returns a message for every project whose
/// listener could not be started. Does nothing (and says so) if the proxy is off.
pub async fn sync(state: &AppState) -> Vec<(i64, String)> {
    let ports = &state.public_ports;
    let wanted: Vec<(i64, u16)> = match state.db.public_ports() {
        Ok(w) => w,
        Err(e) => {
            tracing::error!("reading public ports: {e:#}");
            return Vec::new();
        }
    };
    let stale: Vec<(u16, Listener)> = {
        let mut running = ports.running.lock().unwrap_or_else(|e| e.into_inner());
        let gone: Vec<u16> = running
            .iter()
            .filter(|(port, l)| !wanted.contains(&(l.project, **port)))
            .map(|(port, _)| *port)
            .collect();
        gone.into_iter().filter_map(|port| running.remove(&port).map(|l| (port, l))).collect()
    };
    for (port, l) in stale {
        tracing::info!("closing public port {port}");
        stop(l).await;
    }
    ports.failed.lock().unwrap_or_else(|e| e.into_inner()).retain(|project, _| wanted.iter().any(|(p, _)| p == project));

    let Some(proxy_bind) = state.opts.proxy_bind else {
        let msg = "the proxy is off; start rhinoserve with --proxy-bind to use public ports".to_string();
        let mut failed = ports.failed.lock().unwrap_or_else(|e| e.into_inner());
        return wanted
            .iter()
            .map(|(project, _)| {
                failed.insert(*project, msg.clone());
                (*project, msg.clone())
            })
            .collect();
    };

    let mut errors = Vec::new();
    for (project, port) in wanted {
        if ports.running.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&port) {
            continue;
        }
        let addr = SocketAddr::new(proxy_bind.ip(), port);
        match bind(addr).await {
            Ok(listener) => {
                tracing::info!("project {project} is also served on http://{addr}");
                let proxy = state.proxy.clone();
                let task = tokio::spawn(async move {
                    if let Err(e) = proxy.serve_project(project, listener, std::future::pending()).await {
                        tracing::error!("public port {port}: {e}");
                    }
                });
                ports.running.lock().unwrap_or_else(|e| e.into_inner()).insert(port, Listener { project, addr, task });
                ports.failed.lock().unwrap_or_else(|e| e.into_inner()).remove(&project);
            }
            Err(e) => {
                let why = match e.kind() {
                    std::io::ErrorKind::AddrInUse => format!("port {port} is already in use on this machine"),
                    std::io::ErrorKind::PermissionDenied => format!("not allowed to listen on port {port} (ports below 1024 need root)"),
                    _ => format!("could not listen on {addr}: {e}"),
                };
                tracing::error!("project {project}: {why}");
                ports.failed.lock().unwrap_or_else(|e| e.into_inner()).insert(project, why.clone());
                errors.push((project, why));
            }
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{closes, test_port, test_state};
    use rhinoserve_proxy::Upstream;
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
