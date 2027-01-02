use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use storage::{
    CenvyRepository, ProxyCipher, SqlExecutor, SqliteExecutor, StorageError, run_migrations,
};
use telegram_bot::{ReqwestTelegramClient, TelegramApi};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::app::{HttpResponse, RuntimeApp};
use crate::config::{DEFAULT_BIND_ADDR, MAX_WEBHOOK_BODY_BYTES, RuntimeConfig};
use crate::error::RuntimeError;
use crate::logging::log;
use crate::security::check_webhook_secret;

const WEBHOOK_SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";
const DEFAULT_CRON_INTERVAL_SECS: u64 = 900;
const WEBHOOK_REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on one tick. It stays above a full batch of slow sends (25 messages at the
/// 30-second client timeout) and below the 15-minute outbox lease, so a tick is never cut off
/// halfway and its messages are never picked up again while it is still running.
const SCHEDULED_TICK_TIMEOUT: Duration = Duration::from_secs(14 * 60);
pub(crate) const SHUTDOWN_CRON_TIMEOUT: Duration = Duration::from_secs(10);
/// How long open connections get to finish once the server is told to stop. A client that stopped
/// halfway through its request would otherwise hold it up forever.
const SHUTDOWN_CONNECTIONS_TIMEOUT: Duration = Duration::from_secs(5);

/// Options controlling the native Axum HTTP listener and optional background scheduler.
#[derive(Debug, Clone)]
pub struct NativeServerOptions {
    pub bind_addr: String,
    pub cron_interval_secs: u64,
}

impl Default for NativeServerOptions {
    fn default() -> Self {
        Self {
            bind_addr: DEFAULT_BIND_ADDR.to_owned(),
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
    /// Awaits the server task if it exits before a shutdown signal arrives.
    pub async fn wait(&mut self) -> Result<(), RuntimeError> {
        (&mut self.join_handle)
            .await
            .map_err(|err| RuntimeError::Io(format!("server task join failed: {err}")))?
    }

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

/// What the HTTP handlers share.
struct ServerState<E: SqlExecutor, A: TelegramApi> {
    app: Arc<RuntimeApp<E, A>>,
    /// Telegram can deliver several updates at once. They are handled one after the other, as they
    /// are when polling, so that two quick taps never work on the same numbers.
    turn: Arc<Mutex<()>>,
}

impl<E: SqlExecutor, A: TelegramApi> Clone for ServerState<E, A> {
    fn clone(&self) -> Self {
        Self {
            app: Arc::clone(&self.app),
            turn: Arc::clone(&self.turn),
        }
    }
}

/// Builds the router for `GET /health` and `POST /webhook`.
pub fn build_router<E, A>(app: Arc<RuntimeApp<E, A>>) -> Router
where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    build_router_with_turn(app, Arc::new(Mutex::new(())))
}

fn build_router_with_turn<E, A>(app: Arc<RuntimeApp<E, A>>, turn: Arc<Mutex<()>>) -> Router
where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    Router::new()
        .route("/health", get(health_handler::<E, A>))
        .route("/webhook", post(webhook_handler::<E, A>))
        .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES))
        .with_state(ServerState { app, turn })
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

    let turn = Arc::new(Mutex::new(()));
    let router = build_router_with_turn(Arc::clone(&app), Arc::clone(&turn));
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

        let (closing_tx, closing_rx) = oneshot::channel::<()>();
        let server = axum::serve(listener, router).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
            let _ = cron_stop_tx.send(());
            let _ = closing_tx.send(());
        });
        let server_result = tokio::select! {
            result = server => {
                result.map_err(|err| RuntimeError::Io(format!("server error: {err}")))
            }
            Ok(()) = async {
                closing_rx.await?;
                tokio::time::sleep(SHUTDOWN_CONNECTIONS_TIMEOUT).await;
                Ok::<(), oneshot::error::RecvError>(())
            } => Ok(()),
        };

        // Drain any in-flight webhook handler that outlived a client disconnect before exiting.
        let _ = tokio::time::timeout(WEBHOOK_REQUEST_TIMEOUT, turn.lock()).await;

        if let Some(mut handle) = cron_handle
            && tokio::time::timeout(SHUTDOWN_CRON_TIMEOUT, &mut handle)
                .await
                .is_err()
        {
            handle.abort();
        }

        server_result
    });

    Ok(NativeServerHandle {
        local_addr,
        shutdown_tx: Some(shutdown_tx),
        join_handle,
    })
}

/// Opens the database, brings it up to date, and connects it to Telegram.
///
/// Fails if the encryption key is not the one the stored PayNow details were saved with.
pub async fn build_native_app(
    config: &RuntimeConfig,
) -> Result<Arc<RuntimeApp<SqliteExecutor, ReqwestTelegramClient>>, RuntimeError> {
    let api = ReqwestTelegramClient::with_base_url(&config.bot_token, &config.telegram_api_url);
    build_native_app_with_client(config, api).await
}

/// Same as [`build_native_app`], reusing an already-initialized [`ReqwestTelegramClient`].
pub async fn build_native_app_with_client(
    config: &RuntimeConfig,
    api: ReqwestTelegramClient,
) -> Result<Arc<RuntimeApp<SqliteExecutor, ReqwestTelegramClient>>, RuntimeError> {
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
    repo.check_encryption_key().await.map_err(|err| match err {
        StorageError::Crypto => RuntimeError::Config(format!(
            "PROXY_ENCRYPTION_KEY_B64 is not the key that {} was saved with. Put the old key back, or the PayNow details in it cannot be read.",
            config.db_path
        )),
        err => err.into(),
    })?;
    Ok(Arc::new(RuntimeApp::new(
        repo,
        api,
        config.webhook_secret.clone(),
        config.bot_username.clone().unwrap_or_default(),
        config.cron_batch_limit,
        config.billing_hour_sgt,
    )))
}

/// Builds the app and starts the webhook server and the scheduler.
pub async fn start_native_server(
    config: &RuntimeConfig,
    cron_interval_secs: u64,
) -> Result<NativeServerHandle, RuntimeError> {
    check_webhook_secret(&config.webhook_secret)?;
    let app = build_native_app(config).await?;

    start_server_with_app(
        app,
        NativeServerOptions {
            bind_addr: config.bind_addr.clone(),
            cron_interval_secs,
        },
    )
    .await
}

/// Builds the app reusing `api` and starts the webhook server and scheduler.
pub async fn start_native_server_with_client(
    config: &RuntimeConfig,
    api: ReqwestTelegramClient,
    cron_interval_secs: u64,
) -> Result<NativeServerHandle, RuntimeError> {
    check_webhook_secret(&config.webhook_secret)?;
    let app = build_native_app_with_client(config, api).await?;

    start_server_with_app(
        app,
        NativeServerOptions {
            bind_addr: config.bind_addr.clone(),
            cron_interval_secs,
        },
    )
    .await
}

/// Aborts a spawned task if the enclosing future is cancelled/dropped before completion.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) async fn run_scheduler_loop<E, A>(
    app: Arc<RuntimeApp<E, A>>,
    interval_secs: u64,
    mut shutdown_rx: oneshot::Receiver<()>,
) where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    if interval_secs == 0 {
        return;
    }

    let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // The first tick comes at once, and catches up on what was due while the bot was off.
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            _ = interval.tick() => {
                let tick_app = Arc::clone(&app);
                // Each tick runs in its own task so a panic is logged and the next tick still runs.
                let mut tick = AbortOnDrop(tokio::spawn(async move {
                    tokio::time::timeout(
                        SCHEDULED_TICK_TIMEOUT,
                        tick_app.handle_scheduled(current_unix_secs()),
                    )
                    .await
                }));
                match (&mut tick.0).await {
                    Ok(Ok(Ok(_))) => {}
                    Ok(Ok(Err(err))) => log(format_args!("scheduled tick failed: {err}")),
                    Ok(Err(_)) => log(format_args!(
                        "scheduled tick timed out after {}s",
                        SCHEDULED_TICK_TIMEOUT.as_secs()
                    )),
                    Err(err) => log(format_args!("scheduled tick stopped unexpectedly: {err}")),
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

async fn health_handler<E, A>(State(state): State<ServerState<E, A>>) -> Response
where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    let resp = tokio::time::timeout(HEALTH_CHECK_TIMEOUT, state.app.handle_health())
        .await
        .unwrap_or_else(|_| {
            HttpResponse::json(503, r#"{"ok":false,"service":"cenvy","db":"timeout"}"#)
        });
    into_axum_response(resp)
}

async fn webhook_handler<E, A>(State(state): State<ServerState<E, A>>, req: Request) -> Response
where
    E: SqlExecutor + Send + Sync + 'static,
    A: TelegramApi + Send + Sync + 'static,
{
    // Verify a single webhook secret header before reading or buffering the request body.
    let authorized = {
        let mut secret_headers = req.headers().get_all(WEBHOOK_SECRET_HEADER).iter();
        let secret_header = match (secret_headers.next(), secret_headers.next()) {
            (Some(value), None) => value.to_str().ok(),
            _ => None,
        };
        state.app.verify_webhook_secret(secret_header)
    };
    if !authorized {
        return into_axum_response(HttpResponse::json(
            401,
            r#"{"ok":false,"error":"unauthorized"}"#,
        ));
    }

    let result = tokio::time::timeout(WEBHOOK_REQUEST_TIMEOUT, async move {
        let body = match Bytes::from_request(req, &()).await {
            Ok(bytes) => bytes,
            Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                return HttpResponse::json(413, r#"{"ok":false,"error":"payload_too_large"}"#);
            }
            Err(_) => {
                return HttpResponse::json(400, r#"{"ok":false,"error":"invalid_body"}"#);
            }
        };

        // Acquire the turn lock *before* spawning so requests that time out waiting in line
        // never leave zombie tasks queued in memory. Once handling begins, it runs in its own
        // task so a client disconnect does not abort halfway between a ledger write and its reply.
        let turn = Arc::clone(&state.turn).lock_owned().await;
        tokio::spawn(async move {
            let _turn = turn;
            state
                .app
                .handle_webhook_verified(&body, current_unix_secs())
                .await
        })
        .await
        .unwrap_or_else(|err| {
            log(format_args!("webhook task stopped unexpectedly: {err}"));
            HttpResponse::json(500, r#"{"ok":false,"error":"internal_error"}"#)
        })
    })
    .await;

    let resp = result
        .unwrap_or_else(|_| HttpResponse::json(504, r#"{"ok":false,"error":"request_timeout"}"#));
    into_axum_response(resp)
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

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use telegram_bot::{
        AnswerCallbackQueryRequest, EditMessageTextRequest, SendDocumentRequest,
        SendMessageRequest, SendPhotoFileIdRequest, SendPhotoRequest, TelegramApiError,
        TelegramChat, TelegramMessage,
    };

    use super::*;
    use crate::config::{DEFAULT_BILLING_HOUR_SGT, DEFAULT_CRON_BATCH_LIMIT};

    struct NoopApi;

    impl NoopApi {
        fn fake_message(chat_id: i64) -> TelegramMessage {
            TelegramMessage {
                document: None,
                message_thread_id: None,
                is_topic_message: false,
                contact: None,
                new_chat_members: Vec::new(),
                left_chat_member: None,
                message_id: 1,
                ephemeral_message_id: None,
                from: None,
                chat: TelegramChat {
                    id: chat_id,
                    chat_type: "private".to_owned(),
                    title: None,
                    username: None,
                },
                text: None,
                caption: None,
                photo: Vec::new(),
                reply_to_message: None,
                entities: Vec::new(),
                users_shared: None,
                migrate_to_chat_id: None,
            }
        }
    }

    impl TelegramApi for NoopApi {
        async fn send_message(
            &self,
            _req: SendMessageRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(Self::fake_message(0))
        }

        async fn send_photo(
            &self,
            _req: SendPhotoRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(Self::fake_message(0))
        }

        async fn send_photo_file_id(
            &self,
            _req: SendPhotoFileIdRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(Self::fake_message(0))
        }

        async fn send_document(
            &self,
            _req: SendDocumentRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(Self::fake_message(0))
        }

        async fn edit_message_text(
            &self,
            _req: EditMessageTextRequest,
        ) -> Result<TelegramMessage, TelegramApiError> {
            Ok(Self::fake_message(0))
        }

        async fn answer_callback_query(
            &self,
            _req: AnswerCallbackQueryRequest,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }

        async fn delete_message(
            &self,
            _chat_id: &str,
            _message_id: i64,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }

        async fn raw_call(
            &self,
            _method: &str,
            _payload: &serde_json::Value,
        ) -> Result<serde_json::Value, TelegramApiError> {
            Ok(serde_json::json!(true))
        }
    }

    #[tokio::test]
    async fn run_scheduler_loop_returns_immediately_when_interval_is_zero() {
        let sqlite = SqliteExecutor::open_in_memory().expect("open sqlite");
        let cipher = ProxyCipher::from_base64_key(&STANDARD.encode([0x42_u8; 32])).expect("cipher");
        let app = Arc::new(RuntimeApp::new(
            CenvyRepository::new(sqlite, cipher),
            NoopApi,
            "secret",
            "CenvyBot",
            DEFAULT_CRON_BATCH_LIMIT,
            DEFAULT_BILLING_HOUR_SGT,
        ));
        let (_tx, rx) = oneshot::channel();
        run_scheduler_loop(app, 0, rx).await;
    }
}
