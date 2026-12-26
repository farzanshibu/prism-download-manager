//! Prism as a server: the download manager of the app (`prism-core`) and its own interface in a
//! browser. The interface is the app's, unchanged: `web/bridge.js` stands in for Tauri and sends
//! its commands here (see `commands`), `web/host.js` for the desktop its windows open on.

mod auth;
mod commands;
mod files;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::Stream;
use prism_core::events::CoreEvent;
use prism_core::manager::{Core, CoreOptions};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;

pub struct Server {
    core: Core,
    auth: auth::Auth,
    data_dir: PathBuf,
    /// The app's index.html, with the bridge in front of its own script.
    app_page: String,
}

type Shared = State<Arc<Server>>;

const CSP: &str = "default-src 'self'; img-src 'self' data: blob: https: http:; \
    style-src 'self' 'unsafe-inline'; font-src 'self' data:; media-src 'self' data: blob:; \
    object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'self'";

fn env_path(name: &str, default: &str) -> PathBuf {
    std::env::var_os(name).map_or_else(|| default.into(), PathBuf::from)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        None => serve(),
        Some("health") => healthy(),
        // The app's commands for scripts and AI agents, in the running container.
        Some("mcp") => return ExitCode::from(prism_native_host::mcp::run() as u8),
        Some(_) => return ExitCode::from(prism_native_host::cli::run(&args) as u8),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn listen_address() -> String {
    std::env::var("PRISM_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into())
}

/// For the container's health check.
fn healthy() -> anyhow::Result<()> {
    use std::io::{Read, Write};
    let address = listen_address();
    let port = address.rsplit(':').next().unwrap_or_default();
    let mut stream = std::net::TcpStream::connect(format!("127.0.0.1:{port}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    anyhow::ensure!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    Ok(())
}

/// Says what to do about a folder Prism can't write to, the usual trouble with mounted ones.
fn check_writable(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .and_then(|()| tempfile::tempfile_in(dir))
        .map(|_| ())
        .with_context(|| {
            format!(
                "cannot write to {}: its owner on the host must be the user Prism runs as (PUID, PGID)",
                dir.display()
            )
        })
}

#[tokio::main]
async fn serve() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,librqbit=warn".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let data_dir = prism_core::paths::data_dir();
    let ui_dir = env_path("PRISM_UI_DIR", "/usr/share/prism/ui");
    let listen = listen_address();
    let page = std::fs::read_to_string(ui_dir.join("index.html"))
        .with_context(|| format!("the interface isn't in {}", ui_dir.display()))?;
    anyhow::ensure!(page.contains("<head>"), "unexpected index.html");

    check_writable(&data_dir)?;
    let first_start = !data_dir.join("prism.db").exists();
    let core = Core::start(CoreOptions {
        data_dir: data_dir.clone(),
        ipc: true,
        clipboard: false,
    })
    .await?;
    if first_start {
        let downloads = env_path("PRISM_DOWNLOAD_DIR", "/downloads");
        check_writable(&downloads)?;
        core.update_settings(&json!({
            // A server goes on after a restart by itself; the welcome tour is about the app.
            "downloads": {"defaultDir": downloads, "continueOnStart": true},
            "onboardingDone": true,
        }))?;
    }
    // "What's new" is about the app and its browser extension.
    core.update_settings(&json!({"lastSeenVersion": prism_core::APP_VERSION}))?;
    core.arm_wake_timers();
    tokio::spawn(tidy_list(core.clone()));

    let server = Arc::new(Server {
        auth: auth::Auth::from_env(&data_dir)?,
        core: core.clone(),
        data_dir,
        app_page: page.replacen("<head>", "<head><script src=\"/bridge.js\"></script>", 1),
    });
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("cannot listen on {listen}"))?;
    tracing::info!("Prism {} on http://{listen}", prism_core::APP_VERSION);

    let app = router(server, ServeDir::new(ui_dir).precompressed_gzip());
    tokio::select! {
        r = axum::serve(listener, app) => r?,
        () = stop_signal() => {}
    }
    tracing::info!("stopping");
    if core.settings().downloads.continue_on_start {
        core.shutdown_for_restart().await;
    } else {
        core.shutdown().await;
    }
    Ok(())
}

fn router(server: Arc<Server>, ui: ServeDir) -> Router {
    let private = Router::new()
        .route("/", get(async || Html(include_str!("../web/index.html"))))
        .route("/app", get(async |s: Shared| Html(s.app_page.clone())))
        .route("/api/server", get(about))
        .route("/api/events", get(events))
        .route("/api/invoke/{command}", post(commands::invoke))
        .route("/api/item/{id}/file", get(files::item))
        .route("/api/file", get(files::file))
        .route("/api/fs", get(files::list))
        .route("/api/fs/folder", post(files::create_folder))
        .route("/api/fs/upload", post(files::upload))
        .fallback_service(ui)
        .layer(axum::middleware::from_fn_with_state(
            server.clone(),
            auth::guard,
        ));
    let fixed = |name, value| {
        SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        )
    };
    Router::new()
        .route("/health", get(async || "ok"))
        .route("/api/login", post(auth::login))
        .route("/logout", get(auth::logout))
        .route(
            "/host.js",
            get(async || script(include_str!("../web/host.js"))),
        )
        .route(
            "/bridge.js",
            get(async || script(include_str!("../web/bridge.js"))),
        )
        .route(
            "/login.js",
            get(async || script(include_str!("../web/login.js"))),
        )
        .route(
            "/host.css",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/host.css"),
                )
            }),
        )
        .merge(private)
        .layer(fixed("content-security-policy", CSP))
        .layer(fixed("x-content-type-options", "nosniff"))
        .layer(fixed("referrer-policy", "same-origin"))
        .layer(axum::middleware::from_fn(cache))
        .with_state(server)
}

fn script(text: &'static str) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        text,
    )
}

/// The interface's files have their hash in the name; everything else is asked for again.
async fn cache(req: Request, next: axum::middleware::Next) -> Response {
    let hashed = req.uri().path().starts_with("/assets/");
    let mut res = next.run(req).await;
    let value = if hashed && res.status() == StatusCode::OK {
        "private, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    res.headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static(value));
    res
}

async fn about(State(s): Shared) -> impl IntoResponse {
    let settings = s.core.settings();
    axum::Json(json!({
        "downloads": settings.downloads.default_dir,
        "general": settings.general,
    }))
}

/// The core's events, as the app's windows get them.
async fn events(State(s): Shared) -> Sse<impl Stream<Item = Result<Event, axum::Error>>> {
    let start = (s.core.subscribe(), s);
    let stream = futures_util::stream::unfold(start, async |(mut rx, s)| {
        let event = match rx.recv().await {
            Ok(e) => e,
            // Too slow: the whole list again, as the app does for its windows.
            Err(RecvError::Lagged(_)) => CoreEvent::ItemsAdded(s.core.bootstrap().items),
            Err(RecvError::Closed) => return None,
        };
        Some((Event::default().json_data(&event), (rx, s)))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// "Remove finished downloads from the list: as soon as they finish".
async fn tidy_list(core: Core) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        core.remove_just_finished(|_| false).await;
    }
}

async fn stop_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

/// An error as the interface shows it: its text.
pub struct Failure(StatusCode, String);

impl Failure {
    fn bad(e: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_REQUEST, e.to_string())
    }
    fn missing(what: &str) -> Self {
        Self(StatusCode::NOT_FOUND, what.into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, axum::Json(self.1)).into_response()
    }
}
