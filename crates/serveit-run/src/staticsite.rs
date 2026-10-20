//! Serving a directory of static files. Shared by the dev runner (in-process) and the hidden
//! `serveit static-server` command that systemd runs as the project's own user.

use axum::Router;
use std::path::Path;
use tower_http::services::{ServeDir, ServeFile};

pub fn router(root: &Path, spa: bool) -> Router {
    if spa {
        // Unknown paths fall back to the app shell with a 200, as single-page apps expect.
        let index = ServeFile::new(root.join("index.html"));
        Router::new().fallback_service(ServeDir::new(root).fallback(index))
    } else {
        Router::new().fallback_service(ServeDir::new(root))
    }
}

/// Serve `root` on `127.0.0.1:port` until the process is killed.
pub async fn serve(root: &Path, port: u16, spa: bool) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    axum::serve(listener, router(root, spa)).await
}
