use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use storage::{CenvyRepository, ProxyCipher, SqlExecutor, SqliteExecutor, run_migrations};
use telegram_bot::{ReqwestTelegramClient, TelegramApi};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::app::{HttpResponse, RuntimeApp};
use crate::config::{MAX_WEBHOOK_BODY_BYTES, RuntimeConfig};
use crate::error::RuntimeError;

const WEBHOOK_SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";
const DEFAULT_CRON_INTERVAL_SECS: u64 = 900;

/// Options controlling the native Axum HTTP listener and optional background scheduler.
#[derive(Debug, Clone)]
pub struct NativeServerOptions {
    pub bind_addr: String,
    pub cron_interval_secs: u64,
}

impl Default for NativeServerOptions {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:8080".to_owned(),
            cron_interval_secs: DEFAULT_CRON_INTERVAL_SECS,
        }
    }
}

/// Handle to a running native Axum server task supporting graceful shutdown.
pub struct NativeServerHandle {
    pub local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: JoinHandle<Result<(), RuntimeError>>,
}

impl NativeServerHandle {
    /// Signals the HTTP server and background scheduler to stop, then awaits completion.
    pub async fn shutdown(mut self) -> Result<(), RuntimeError> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.join_handle
            .await
            .map_err(|err| RuntimeError::Io(format!("server task join failed: {err}")))?
    }
}

/// Builds the portable Axum router exposing `GET /health` and `POST /webhook`.
pub fn build_router<E, A>(app: Arc<RuntimeApp<E, A>>) -> Router
where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    Router::new()
        .route("/health", get(health_handler::<E, A>))
        .route("/webhook", post(webhook_handler::<E, A>))
        .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES))
        .with_state(app)
}

/// Binds a TCP listener, spawns the Axum server and optional background scheduler, and returns a handle.
pub async fn start_server_with_app<E, A>(
    app: Arc<RuntimeApp<E, A>>,
    options: NativeServerOptions,
) -> Result<NativeServerHandle, RuntimeError>
where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    let listener = TcpListener::bind(&options.bind_addr)
        .await
        .map_err(|err| RuntimeError::Io(format!("failed to bind {}: {err}", options.bind_addr)))?;
    let local_addr = listener
        .local_addr()
        .map_err(|err| RuntimeError::Io(format!("failed to read local address: {err}")))?;

    let router = build_router(Arc::clone(&app));
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let cron_interval_secs = options.cron_interval_secs;

    let join_handle = tokio::spawn(async move {
        let (cron_stop_tx, cron_stop_rx) = oneshot::channel::<()>();
        let cron_handle = if cron_interval_secs > 0 {
            let cron_app = Arc::clone(&app);
            Some(tokio::spawn(async move {
                run_scheduler_loop(cron_app, cron_interval_secs, cron_stop_rx).await;
            }))
        } else {
            drop(cron_stop_rx);
            None
        };

        let server_result = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .map_err(|err| RuntimeError::Io(format!("server error: {err}")));

        let _ = cron_stop_tx.send(());
        if let Some(handle) = cron_handle {
            let _ = handle.await;
        }

        server_result
    });

    Ok(NativeServerHandle {
        local_addr,
        shutdown_tx: Some(shutdown_tx),
        join_handle,
    })
}

/// Opens SQLite, runs migrations, wires the real Telegram client, and starts the native Axum server.
pub async fn start_native_server(
    config: &RuntimeConfig,
    cron_interval_secs: u64,
) -> Result<NativeServerHandle, RuntimeError> {
    let executor = if config.db_path == ":memory:" {
        SqliteExecutor::open_in_memory()?
    } else {
        SqliteExecutor::open_file(&config.db_path)?
    };
    run_migrations(&executor).await?;

    let cipher = ProxyCipher::from_base64_key(&config.proxy_encryption_key_b64).map_err(|_| {
        RuntimeError::Config(
            "invalid PROXY_ENCRYPTION_KEY_B64: expected standard base64-encoded 32-byte key"
                .to_owned(),
        )
    })?;
    let repo = CenvyRepository::new(executor, cipher);
    let api = ReqwestTelegramClient::new(config.bot_token.clone());
    let app = Arc::new(RuntimeApp::new(
        repo,
        api,
        config.webhook_secret.clone(),
        config.bot_username.clone(),
        config.cron_batch_limit,
        config.billing_hour_sgt,
    ));

    start_server_with_app(
        app,
        NativeServerOptions {
            bind_addr: config.bind_addr.clone(),
            cron_interval_secs,
        },
    )
    .await
}

pub(crate) async fn run_scheduler_loop<E, A>(
    app: Arc<RuntimeApp<E, A>>,
    interval_secs: u64,
    mut shutdown_rx: oneshot::Receiver<()>,
) where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Advance past the immediate tick so startup does not trigger a redundant run before the first interval.
    interval.tick().await;

    loop {
        tokio::select! {
            _ = &mut shutdown_rx => break,
            _ = interval.tick() => {
                let now = current_unix_secs();
                if let Err(err) = app.handle_scheduled(now).await {
                    eprintln!("[cenvy] scheduled tick failed: {err}");
                }
            }
        }
    }
}

pub(crate) fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

async fn health_handler<E, A>(State(app): State<Arc<RuntimeApp<E, A>>>) -> Response
where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    into_axum_response(app.handle_health().await)
}

async fn webhook_handler<E, A>(
    State(app): State<Arc<RuntimeApp<E, A>>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response
where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    let secret_header = headers
        .get(WEBHOOK_SECRET_HEADER)
        .and_then(|value| value.to_str().ok());

    let body = match body {
        Ok(bytes) => bytes,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return into_axum_response(HttpResponse {
                status: 413,
                content_type: "application/json",
                body: r#"{"ok":false,"error":"payload_too_large"}"#.to_owned(),
            });
        }
        Err(_) => {
            return into_axum_response(HttpResponse {
                status: 400,
                content_type: "application/json",
                body: r#"{"ok":false,"error":"invalid_body"}"#.to_owned(),
            });
        }
    };

    into_axum_response(
        app.handle_webhook(secret_header, &body, current_unix_secs())
            .await,
    )
}

fn into_axum_response(resp: HttpResponse) -> Response {
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [(header::CONTENT_TYPE, resp.content_type)],
        resp.body,
    )
        .into_response()
}
