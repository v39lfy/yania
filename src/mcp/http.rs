//! Loopback Streamable HTTP transport, OAuth 2.1 endpoints and MCP session binding.
//!
//! rmcp's [`StreamableHttpService`] is a `tower::Service`, so it is hosted directly on hyper —
//! hyper/hyper-util/http-body-util are already in the dependency tree via lancedb + rmcp, which
//! keeps this lighter than pulling in axum.
//!
//! Routes (loopback only; no `/ui` and no `/api/*`):
//! - `POST/GET/DELETE /mcp` — MCP JSON-RPC (Streamable HTTP), Bearer-authenticated
//! - `GET /health` — fixed `{"status":"ok"}` probe
//! - `GET /.well-known/oauth-protected-resource[/mcp]` — RFC 9728 metadata
//! - `GET /.well-known/oauth-authorization-server` — RFC 8414 metadata
//! - `POST /oauth/register` — RFC 7591 dynamic client registration (rate-limited)
//! - `GET /oauth/authorize` — minimal waiting page + native-consent wake-up
//! - `GET /oauth/authorize/status` — browser polling endpoint
//! - `POST /oauth/token` — authorization-code + refresh-token exchange
//! - `POST /oauth/revoke` — RFC 7009 revocation
//!
//! `stdout` carries no traffic here; all logs go to `stderr`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tower_service::Service;
use tracing::{debug, info, warn};

use crate::auth::consent::ConsentRequest;
use crate::auth::oauth::{parse_form, urldecode};
use crate::auth::{AuthService, RequestPrincipal};
use crate::catalog::{WikiCatalog, spawn_catalog_watcher};
use crate::dao::{LocalDao, YaniaDao};
use crate::embedder::Embedder;
use crate::error::{Result, YaniaError};
use crate::fs::FileSystem;
use crate::indexer::IndexerHandle;
use crate::mcp::tools::YaniaMcpServer;
use crate::mcp::wait_for_shutdown_signal;
use crate::store::LanceStore;

pub const MCP_PATH: &str = "/mcp";
pub const HEALTH_PATH: &str = "/health";
pub const PROTECTED_RESOURCE_PATH: &str = "/.well-known/oauth-protected-resource";
pub const AUTHORIZATION_SERVER_PATH: &str = "/.well-known/oauth-authorization-server";

/// Maximum accepted body for OAuth/DCR endpoints.
const MAX_OAUTH_BODY: usize = 16 * 1024 * 1024;

/// HTTP transport settings for the desktop daemon.
#[derive(Debug, Clone)]
pub struct HttpOptions {
    pub bind: SocketAddr,
    /// When `false` (tests / explicit config), `/mcp` treats every caller as `LocalOwner`.
    /// Loopback is still enforced either way.
    pub require_auth: bool,
    /// Prefer `application/json` responses over SSE for simple request/response tools.
    pub json_response: bool,
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            bind: crate::config::defaults::BIND
                .parse()
                .expect("default bind address is a valid SocketAddr"),
            require_auth: crate::config::defaults::MCP_REQUIRE_AUTH,
            json_response: true,
        }
    }
}

/// Serve MCP over Streamable HTTP until SIGINT/SIGTERM.
pub async fn serve_http(
    fs: Arc<dyn FileSystem>,
    store: LanceStore,
    embedder: Arc<dyn Embedder>,
    indexer: IndexerHandle,
    auth: Arc<AuthService>,
    opts: HttpOptions,
) -> Result<()> {
    let listener = TcpListener::bind(opts.bind).await.map_err(|e| {
        YaniaError::Config(format!(
            "failed to bind HTTP listener on {}: {e}",
            opts.bind
        ))
    })?;
    serve_http_on(
        listener,
        fs,
        store,
        embedder,
        indexer,
        auth,
        opts,
        CancellationToken::new(),
    )
    .await
}

/// Same as [`serve_http`] but with a pre-bound listener and an explicit shutdown token.
///
/// Tests bind port 0 first to discover the assigned port and drive graceful shutdown.
#[allow(clippy::too_many_arguments)]
pub async fn serve_http_on(
    listener: TcpListener,
    fs: Arc<dyn FileSystem>,
    store: LanceStore,
    embedder: Arc<dyn Embedder>,
    indexer: IndexerHandle,
    auth: Arc<AuthService>,
    opts: HttpOptions,
    shutdown: CancellationToken,
) -> Result<()> {
    let local_addr = listener
        .local_addr()
        .map_err(|e| YaniaError::Internal(format!("failed to read listener address: {e}")))?;

    // Hard security invariant: this listener may only ever bind a loopback address.
    if !local_addr.ip().is_loopback() {
        return Err(YaniaError::Config(format!(
            "refusing to serve MCP on non-loopback address {local_addr}"
        )));
    }

    let catalog = Arc::new(WikiCatalog::open(store.db_path()).await?);
    let _catalog_watcher =
        spawn_catalog_watcher((*catalog).clone(), Arc::clone(&fs), shutdown.child_token());
    let dao: Arc<dyn YaniaDao> = Arc::new(LocalDao::new(fs, catalog, store, embedder));

    serve_http_dao_loop(listener, dao, indexer, auth, opts, shutdown, true).await
}

/// In-process MCP server used by the native GUI.
///
/// The desktop app already owns a shared [`YaniaDao`] (and therefore a single `WikiCatalog` and
/// filesystem watcher); this variant reuses it instead of opening a second database/watcher. It
/// listens only for the supplied shutdown token and never installs a process-wide signal handler,
/// so the settings panel can stop/restart MCP at runtime without stealing Ctrl-C from the app.
pub async fn serve_http_with_dao(
    listener: TcpListener,
    dao: Arc<dyn YaniaDao>,
    indexer: IndexerHandle,
    auth: Arc<AuthService>,
    opts: HttpOptions,
    shutdown: CancellationToken,
) -> Result<()> {
    serve_http_dao_loop(listener, dao, indexer, auth, opts, shutdown, false).await
}

#[allow(clippy::too_many_arguments)]
async fn serve_http_dao_loop(
    listener: TcpListener,
    dao: Arc<dyn YaniaDao>,
    indexer: IndexerHandle,
    auth: Arc<AuthService>,
    opts: HttpOptions,
    shutdown: CancellationToken,
    install_signal_handler: bool,
) -> Result<()> {
    let local_addr = listener
        .local_addr()
        .map_err(|e| YaniaError::Internal(format!("failed to read listener address: {e}")))?;

    // Hard security invariant: this listener may only ever bind a loopback address.
    if !local_addr.ip().is_loopback() {
        return Err(YaniaError::Config(format!(
            "refusing to serve MCP on non-loopback address {local_addr}"
        )));
    }

    let base = format!("http://{local_addr}");
    let mut http_config = StreamableHttpServerConfig::default();
    http_config.cancellation_token = shutdown.child_token();
    http_config.json_response = opts.json_response;

    let mcp_dao = Arc::clone(&dao);
    let mcp_auth = Arc::clone(&auth);
    let mcp_indexer = indexer.clone();
    let mcp_service = StreamableHttpService::new(
        move || {
            Ok(YaniaMcpServer::with_auth(
                Arc::clone(&mcp_dao),
                mcp_indexer.clone(),
                Arc::clone(&mcp_auth),
            ))
        },
        Arc::new(LocalSessionManager::default()),
        http_config,
    );

    // `Mcp-Session-Id` ownership: a session belongs to the principal that created it, so a
    // token from another bot can never hijack an existing session.
    let sessions: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));

    info!(
        %local_addr,
        mcp = %format!("{base}{MCP_PATH}"),
        health = %format!("{base}{HEALTH_PATH}"),
        auth_required = opts.require_auth,
        "Yania MCP daemon listening on loopback (Streamable HTTP)"
    );

    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        warn!(error = %err, "HTTP accept failed");
                        continue;
                    }
                }
            }
            _ = shutdown.cancelled() => break,
            _ = async {
                if install_signal_handler {
                    wait_for_shutdown_signal().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                info!("shutdown signal received; stopping HTTP listener");
                shutdown.cancel();
                break;
            }
        };

        let mcp = mcp_service.clone();
        let auth = Arc::clone(&auth);
        let sessions = Arc::clone(&sessions);
        let conn_shutdown = shutdown.child_token();
        let base = base.clone();
        let require_auth = opts.require_auth;

        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |mut req: Request<Incoming>| {
                let mut mcp = mcp.clone();
                let auth = Arc::clone(&auth);
                let sessions = Arc::clone(&sessions);
                let base = base.clone();
                async move {
                    let path = req.uri().path().to_string();
                    let method = req.method().clone();

                    if path == HEALTH_PATH {
                        return Ok::<_, Infallible>(
                            json_response(StatusCode::OK, &json!({"status": "ok"})).into(),
                        );
                    }

                    if path == PROTECTED_RESOURCE_PATH
                        || path == format!("{PROTECTED_RESOURCE_PATH}/mcp")
                    {
                        return Ok(protected_resource_metadata(&base).into());
                    }
                    if path == AUTHORIZATION_SERVER_PATH {
                        return Ok(authorization_server_metadata(&base).into());
                    }

                    if path == MCP_PATH {
                        let headers = req.headers().clone();
                        let principal = if require_auth {
                            match bearer_principal(&auth, &headers) {
                                Ok(principal) => principal,
                                Err(resp) => return Ok(resp.into()),
                            }
                        } else {
                            // Explicitly disabled for tests/dev on loopback only.
                            crate::auth::Principal::LocalOwner
                        };
                        let owner = principal.key();
                        let session_id = headers
                            .get("mcp-session-id")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        if let Some(sid) = &session_id {
                            let map = sessions.lock().await;
                            if let Some(existing) = map.get(sid)
                                && existing != &owner
                            {
                                return Ok(text_response(
                                    StatusCode::FORBIDDEN,
                                    "Mcp-Session-Id belongs to another principal\n",
                                )
                                .into());
                            }
                        }
                        let is_delete = method == Method::DELETE;
                        req.extensions_mut().insert(RequestPrincipal(principal));
                        let resp = match mcp.call(req).await {
                            Ok(resp) => resp,
                            Err(err) => match err {},
                        };
                        if is_delete {
                            if let Some(sid) = &session_id {
                                sessions.lock().await.remove(sid);
                            }
                            return Ok(resp);
                        }
                        // Only a successful response that actually returns a session id may
                        // create a binding. Echoing a client-supplied header on a failed request
                        // must never reserve another principal's session id.
                        if resp.status().is_success()
                            && let Some(new_id) = resp
                                .headers()
                                .get("mcp-session-id")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string)
                        {
                            sessions.lock().await.insert(new_id, owner);
                        }
                        return Ok(resp);
                    }

                    if path == "/oauth/register"
                        || path == "/oauth/token"
                        || path == "/oauth/revoke"
                    {
                        return Ok(
                            handle_oauth_post(&auth, &method, &path, req, peer.ip(), &base)
                                .await
                                .into(),
                        );
                    }
                    if path == "/oauth/authorize" {
                        return Ok(handle_authorize(&auth, &method, req, &base).into());
                    }
                    if path == "/oauth/authorize/status" {
                        return Ok(handle_authorize_status(&auth, &method, req).into());
                    }

                    Ok(not_found().into())
                }
            });

            let io = TokioIo::new(stream);
            let conn = hyper::server::conn::http1::Builder::new().serve_connection(io, service);
            tokio::pin!(conn);
            tokio::select! {
                res = conn.as_mut() => {
                    if let Err(err) = res {
                        debug!(error = %err, %peer, "HTTP connection ended with error");
                    }
                }
                _ = conn_shutdown.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
        });
    }

    shutdown.cancel();
    info!("HTTP listener stopped");
    Ok(())
}

// ---------------------------------------------------------------------------
// Authentication helpers
// ---------------------------------------------------------------------------

fn bearer_principal(
    auth: &AuthService,
    headers: &http::HeaderMap,
) -> std::result::Result<crate::auth::Principal, Resp> {
    let token = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let Some(token) = token else {
        return Err(unauthorized(auth_base(headers)));
    };
    auth.authenticate_bearer(token)
        .map_err(|_| unauthorized(auth_base(headers)))
}

/// The client sends the authenticated resource URL; derive the realm base from the Host header so
/// the metadata pointer matches the address the client actually reached.
fn auth_base(headers: &http::HeaderMap) -> String {
    let host = headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    format!("http://{host}")
}

fn unauthorized(base: String) -> Resp {
    let mut resp = text_response(StatusCode::UNAUTHORIZED, "authentication required\n");
    let value =
        format!("Bearer realm=\"yania\", resource_metadata=\"{base}{PROTECTED_RESOURCE_PATH}\"");
    if let Ok(value) = http::HeaderValue::from_str(&value) {
        resp.headers.push(("WWW-Authenticate".into(), value));
    }
    resp
}

// ---------------------------------------------------------------------------
// Discovery (RFC 9728 / RFC 8414)
// ---------------------------------------------------------------------------

fn protected_resource_metadata(base: &str) -> Resp {
    json_response(
        StatusCode::OK,
        &json!({
            "resource": format!("{base}{MCP_PATH}"),
            "authorization_servers": [base],
            "bearer_methods_supported": ["header"],
            "scopes_supported": ["mcp"],
            "resource_name": "Yania"
        }),
    )
}

fn authorization_server_metadata(base: &str) -> Resp {
    json_response(
        StatusCode::OK,
        &json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "registration_endpoint": format!("{base}/oauth/register"),
            "revocation_endpoint": format!("{base}/oauth/revoke"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": ["mcp"],
            "resource": format!("{base}{MCP_PATH}")
        }),
    )
}

// ---------------------------------------------------------------------------
// OAuth routes
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RegisterRequest {
    client_name: String,
    redirect_uris: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_method: Option<String>,
}

async fn handle_oauth_post(
    auth: &AuthService,
    method: &Method,
    path: &str,
    req: Request<Incoming>,
    peer_ip: IpAddr,
    _base: &str,
) -> Resp {
    if method != Method::POST {
        return oauth_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "invalid_request",
            "POST required",
        );
    }
    let body = match collect_limited(req).await {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let peer_key = peer_ip.to_string();

    match path {
        "/oauth/register" => {
            if let Err(retry) = auth.register_limiter().check_and_record(&peer_key) {
                return rate_limited(retry, "too many client registrations");
            }
            let parsed: RegisterRequest = match serde_json::from_slice(&body) {
                Ok(parsed) => parsed,
                Err(err) => {
                    return oauth_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_client_metadata",
                        &format!("invalid JSON: {err}"),
                    );
                }
            };
            match auth.register_oauth_client(
                &parsed.client_name,
                &parsed.redirect_uris,
                parsed.token_endpoint_auth_method.as_deref(),
            ) {
                Ok(client) => json_response(
                    StatusCode::CREATED,
                    &json!({
                        "client_id": client.client_id,
                        "client_name": client.client_name,
                        "redirect_uris": client.redirect_uris,
                        "grant_types": client.grant_types,
                        "token_endpoint_auth_method": client.token_endpoint_auth_method,
                        "client_id_issued_at": client.created_at / 1000,
                    }),
                ),
                Err(YaniaError::Forbidden(_)) => oauth_error(
                    StatusCode::FORBIDDEN,
                    "invalid_client_metadata",
                    "maximum number of OAuth clients reached",
                ),
                Err(err) => oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_client_metadata",
                    &err.to_string(),
                ),
            }
        }
        "/oauth/token" => {
            let form = parse_form(&body);
            let get = |key: &str| form.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
            let grant_type = get("grant_type").unwrap_or("");
            let result = auth.oauth_token_exchange(
                grant_type,
                get("code"),
                get("redirect_uri"),
                get("client_id").unwrap_or(""),
                get("code_verifier"),
                get("refresh_token"),
                &peer_key,
            );
            match result {
                Ok(tokens) => {
                    let mut resp =
                        json_response(StatusCode::OK, &serde_json::to_value(tokens).unwrap());
                    resp.headers.push((
                        "Cache-Control".into(),
                        http::HeaderValue::from_static("no-store"),
                    ));
                    resp.headers
                        .push(("Pragma".into(), http::HeaderValue::from_static("no-cache")));
                    resp
                }
                Err(YaniaError::RateLimited {
                    retry_after,
                    message,
                }) => rate_limited(retry_after, &message),
                Err(YaniaError::Unauthorized(_)) => {
                    oauth_error(StatusCode::UNAUTHORIZED, "invalid_grant", "grant rejected")
                }
                Err(YaniaError::Forbidden(_)) => {
                    oauth_error(StatusCode::FORBIDDEN, "invalid_grant", "grant rejected")
                }
                Err(err) => {
                    oauth_error(StatusCode::BAD_REQUEST, "invalid_request", &err.to_string())
                }
            }
        }
        "/oauth/revoke" => {
            let form = parse_form(&body);
            let token = form
                .iter()
                .find(|(k, _)| k == "token")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            if token.is_empty() {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", "token required");
            }
            match auth.oauth_revoke(token) {
                Ok(()) => Resp::empty(StatusCode::OK),
                Err(err) => oauth_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server_error",
                    &err.to_string(),
                ),
            }
        }
        _ => not_found(),
    }
}

fn parse_query(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(query) = query {
        for pair in query.split('&').filter(|s| !s.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            map.insert(urldecode(k), urldecode(v));
        }
    }
    map
}

fn handle_authorize(
    auth: &AuthService,
    method: &Method,
    req: Request<Incoming>,
    _base: &str,
) -> Resp {
    if method != Method::GET {
        return oauth_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "invalid_request",
            "GET required",
        );
    }
    let query = parse_query(req.uri().query());
    let request = match auth.verify_authorize_request(
        query.get("response_type").map(String::as_str).unwrap_or(""),
        query.get("client_id").map(String::as_str).unwrap_or(""),
        query.get("redirect_uri").map(String::as_str).unwrap_or(""),
        query.get("code_challenge").map(String::as_str),
        query.get("code_challenge_method").map(String::as_str),
        query.get("state").map(String::as_str),
        query.get("scope").map(String::as_str),
    ) {
        Ok(Some(request)) => request,
        Ok(None) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "unknown client_id or unregistered redirect_uri",
            );
        }
        Err(err) => {
            return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", &err.to_string());
        }
    };

    let consent_id = crate::auth::crypto::random_hex_16();
    auth.consents().insert(ConsentRequest {
        consent_id: consent_id.clone(),
        client_id: request.client_id,
        client_name: request.client_name,
        redirect_uri: request.redirect_uri,
        state: request.state,
        code_challenge: request.code_challenge,
        suggested_scopes: request.suggested_scopes,
        created: Instant::now(),
    });

    html_response(StatusCode::OK, waiting_page(&consent_id))
}

fn waiting_page(consent_id: &str) -> String {
    let id = html_escape(consent_id);
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Yania authorization</title></head>
<body style="font-family:system-ui,sans-serif;max-width:32rem;margin:4rem auto;padding:0 1rem;line-height:1.5">
<h1>Waiting for Yania</h1>
<p>This client is requesting access to your Markdown knowledge base.</p>
<p>Confirm or deny the request in the Yania desktop window. If the window is not visible,
open Yania from the system tray.</p>
<p id="state">Pending&hellip;</p>
<script>
const consentId = {id_json};
async function poll() {{
  try {{
    const r = await fetch('/oauth/authorize/status?consent_id=' + encodeURIComponent(consentId));
    const j = await r.json();
    if (j.redirect_url) {{ location.replace(j.redirect_url); return; }}
    document.getElementById('state').textContent = j.state;
  }} catch (e) {{
    document.getElementById('state').textContent = 'Connection lost; retrying…';
  }}
  setTimeout(poll, 1000);
}}
poll();
</script></body></html>"#,
        id_json = serde_json::to_string(&id).unwrap_or_else(|_| "\"\"".into())
    )
}

fn handle_authorize_status(auth: &AuthService, method: &Method, req: Request<Incoming>) -> Resp {
    if method != Method::GET {
        return oauth_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "invalid_request",
            "GET required",
        );
    }
    let query = parse_query(req.uri().query());
    let Some(id) = query.get("consent_id") else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "consent_id required",
        );
    };
    match auth.consents().get(id) {
        Some(status) => json_response(StatusCode::OK, &serde_json::to_value(status).unwrap()),
        None => oauth_error(
            StatusCode::NOT_FOUND,
            "invalid_request",
            "unknown consent_id",
        ),
    }
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

/// Small response representation used before converting into a hyper body.
pub struct Resp {
    status: StatusCode,
    content_type: &'static str,
    headers: Vec<(&'static str, http::HeaderValue)>,
    body: Vec<u8>,
}

impl Resp {
    fn empty(status: StatusCode) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    fn body(self) -> BoxBody<Bytes, Infallible> {
        Full::new(Bytes::from(self.body)).boxed()
    }
}

fn text_response(status: StatusCode, text: &str) -> Resp {
    Resp {
        status,
        content_type: "text/plain; charset=utf-8",
        headers: Vec::new(),
        body: text.as_bytes().to_vec(),
    }
}

fn json_response(status: StatusCode, value: &Value) -> Resp {
    Resp {
        status,
        content_type: "application/json",
        headers: Vec::new(),
        body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
    }
}

fn html_response(status: StatusCode, html: String) -> Resp {
    Resp {
        status,
        content_type: "text/html; charset=utf-8",
        headers: Vec::new(),
        body: html.into_bytes(),
    }
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> Resp {
    json_response(
        status,
        &json!({"error": error, "error_description": description}),
    )
}

fn rate_limited(retry_after: u64, message: &str) -> Resp {
    let mut resp = oauth_error(StatusCode::TOO_MANY_REQUESTS, "slow_down", message);
    if let Ok(value) = http::HeaderValue::from_str(&retry_after.to_string()) {
        resp.headers.push(("Retry-After".into(), value));
    }
    resp
}

fn not_found() -> Resp {
    text_response(StatusCode::NOT_FOUND, "not found\n")
}

async fn collect_limited(req: Request<Incoming>) -> std::result::Result<Vec<u8>, Resp> {
    let collected = req.into_body().collect().await.map_err(|e| {
        text_response(
            StatusCode::BAD_REQUEST,
            &format!("failed to read request body: {e}\n"),
        )
    })?;
    let bytes = collected.to_bytes();
    if bytes.len() > MAX_OAUTH_BODY {
        return Err(text_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large\n",
        ));
    }
    Ok(bytes.to_vec())
}

fn html_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

impl From<Resp> for Response<BoxBody<Bytes, Infallible>> {
    fn from(resp: Resp) -> Self {
        let mut builder = Response::builder()
            .status(resp.status)
            .header(http::header::CONTENT_TYPE, resp.content_type);
        for (name, value) in resp.headers.iter() {
            builder = builder.header(*name, value);
        }
        match builder.body(resp.body()) {
            Ok(response) => response,
            Err(_) => Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(Full::new(Bytes::from_static(b"invalid response header\n")).boxed())
                .expect("static fallback response is always valid"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_escape_blocks_markup_injection() {
        assert_eq!(
            html_escape("<script>alert('x')</script>"),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"
        );
    }

    #[test]
    fn protected_resource_metadata_points_at_mcp() {
        let resp = protected_resource_metadata("http://127.0.0.1:9");
        let value: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(value["resource"], "http://127.0.0.1:9/mcp");
        assert_eq!(value["authorization_servers"][0], "http://127.0.0.1:9");
    }
}
