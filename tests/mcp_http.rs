//! End-to-end tests for the loopback Streamable HTTP transport.
//!
//! These speak raw HTTP/1.1 + JSON-RPC over a TCP socket (no MCP client crate), so the actual
//! wire protocol is exercised. A deterministic hash embedder keeps the suite offline.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use yania::auth::AuthService;
use yania::auth::store::auth_db_path;
use yania::config::{EmbedderConfig, YaniaConfig};
use yania::embedder::Embedder;
use yania::error::Result;
use yania::fs::{FileSystem, LocalFileSystem};
use yania::indexer::start_live_indexer;
use yania::mcp::http::{HttpOptions, serve_http_on};
use yania::store::LanceStore;

const DIM: usize = 8;
const PROTOCOL: &str = "2025-11-25";

#[cfg(feature = "local-embedder")]
fn placeholder_embedder_config() -> EmbedderConfig {
    EmbedderConfig::Local {
        model: "unused-in-tests".into(),
        cache_dir: std::env::temp_dir(),
        intra_threads: 1,
    }
}

#[cfg(all(not(feature = "local-embedder"), feature = "remote-embedder"))]
fn placeholder_embedder_config() -> EmbedderConfig {
    EmbedderConfig::Remote {
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: None,
        model: "unused-in-tests".into(),
        dim: DIM,
    }
}

#[cfg(not(any(feature = "local-embedder", feature = "remote-embedder")))]
fn placeholder_embedder_config() -> EmbedderConfig {
    EmbedderConfig::Unavailable
}

struct HashEmbedder;

#[async_trait]
impl Embedder for HashEmbedder {
    fn model_name(&self) -> &str {
        "test-hash-embedder"
    }

    fn dim(&self) -> usize {
        DIM
    }

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts
            .iter()
            .map(|t| {
                let hash = blake3::hash(t.as_bytes());
                let bytes = hash.as_bytes();
                let mut v: Vec<f32> = (0..DIM).map(|i| (bytes[i] as f32 / 255.0) - 0.5).collect();
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm > 0.0 {
                    for x in &mut v {
                        *x /= norm;
                    }
                }
                v
            })
            .collect())
    }
}

struct Daemon {
    _root_dir: TempDir,
    _db_dir: TempDir,
    addr: std::net::SocketAddr,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<()>>,
    running: yania::indexer::RunningIndexer,
    token_a: String,
    token_b: String,
}

impl Daemon {
    async fn start(require_auth: bool) -> Self {
        let root_dir = TempDir::new().unwrap();
        let db_dir = TempDir::new().unwrap();
        let root: PathBuf = root_dir.path().to_path_buf();
        let db_path = db_dir.path().join("lancedb");

        std::fs::create_dir_all(root.join("design")).unwrap();
        std::fs::write(
            root.join("design.md"),
            "# 设计总览\n\n这是 design 分组的首页笔记。\n",
        )
        .unwrap();
        std::fs::write(
            root.join("design/incremental.md"),
            "# 增量索引设计\n\n## 防抖窗口\n\n防抖窗口把编辑器的连续写入合并为一次脏路径提示。\n",
        )
        .unwrap();
        std::fs::write(
            root.join("guide.md"),
            "# 指南\n\n## stdio 纯净度\n\nstdout 只能承载 JSON-RPC。\n",
        )
        .unwrap();

        let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::new(&root, 100).unwrap());
        let store = LanceStore::open(&db_path, DIM).await.unwrap();
        let mut cfg = YaniaConfig::with_defaults(
            root.clone(),
            db_dir.path().to_path_buf(),
            placeholder_embedder_config(),
        );
        cfg.db_path = db_path.clone();
        cfg.debounce_ms = 100;
        let embedder: Arc<dyn Embedder> = Arc::new(HashEmbedder);
        let (running, _stats) =
            start_live_indexer(Arc::clone(&fs), store.clone(), Arc::clone(&embedder), &cfg)
                .await
                .unwrap();
        let indexer = running.handle.clone();

        let auth = AuthService::open(&auth_db_path(&db_path), 900, 3600, 128).unwrap();
        let bot_a = auth.create_bot("bot-a", "").unwrap();
        auth.set_bot_acl(
            bot_a.id,
            &[yania::auth::policy::AclRule::new(
                yania::auth::policy::ScopeType::All,
                true,
                false,
                false,
            )],
        )
        .unwrap();
        let (token_a, _) = auth.create_secret_key(bot_a.id, "test").unwrap();
        let bot_b = auth.create_bot("bot-b", "").unwrap();
        let (token_b, _) = auth.create_secret_key(bot_b.id, "test").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let opts = HttpOptions {
            bind: addr,
            require_auth,
            json_response: true,
        };
        let task = tokio::spawn(serve_http_on(
            listener,
            fs,
            store,
            embedder,
            indexer,
            auth,
            opts,
            shutdown.clone(),
        ));

        Self {
            _root_dir: root_dir,
            _db_dir: db_dir,
            addr,
            shutdown,
            task,
            running,
            token_a,
            token_b,
        }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), self.task)
            .await
            .expect("HTTP server did not stop within 10s")
            .expect("HTTP server task panicked");
        res.expect("HTTP server returned an error");
        self.running.shutdown().await;
    }
}

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json(&self) -> Value {
        let text = String::from_utf8_lossy(&self.body);
        let trimmed = text.trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            return serde_json::from_str(trimmed)
                .unwrap_or_else(|e| panic!("invalid JSON body: {e}\n{text}"));
        }
        for line in trimmed.lines() {
            if let Some(payload) = line.strip_prefix("data:") {
                let payload = payload.trim();
                if payload.starts_with('{') {
                    return serde_json::from_str(payload)
                        .unwrap_or_else(|e| panic!("invalid SSE JSON: {e}\n{text}"));
                }
            }
        }
        panic!("no JSON payload found in body:\n{text}");
    }
}

async fn request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let payload = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
         Accept: application/json, text/event-stream\r\n"
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(payload);

    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response had no header terminator");
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body_raw = &raw[split + 4..];

    let mut lines = head.lines();
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        dechunk(body_raw)
    } else {
        body_raw.to_vec()
    };

    HttpResponse {
        status,
        headers,
        body,
    }
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&raw[..pos]).to_string();
        let size_str = size_str.split(';').next().unwrap_or("").trim().to_string();
        let Ok(size) = usize::from_str_radix(&size_str, 16) else {
            break;
        };
        if size == 0 {
            break;
        }
        let start = pos + 2;
        if start + size > raw.len() {
            break;
        }
        out.extend_from_slice(&raw[start..start + size]);
        raw = &raw[(start + size).min(raw.len())..];
        if raw.starts_with(b"\r\n") {
            raw = &raw[2..];
        }
    }
    out
}

async fn initialize(addr: std::net::SocketAddr, token: Option<&str>) -> HttpResponse {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": "http-test", "version": "0"}
        }
    })
    .to_string();
    let mut headers = Vec::new();
    let bearer;
    if let Some(token) = token {
        bearer = format!("Bearer {token}");
        headers.push(("Authorization", bearer.as_str()));
    }
    request(
        addr,
        "POST",
        "/mcp",
        &addr.to_string(),
        &headers,
        Some(&body),
    )
    .await
}

async fn rpc(
    addr: std::net::SocketAddr,
    token: Option<&str>,
    session: Option<&str>,
    id: u64,
    method: &str,
    params: Value,
) -> HttpResponse {
    let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
    let mut headers: Vec<(&str, &str)> = Vec::new();
    let bearer;
    if let Some(token) = token {
        bearer = format!("Bearer {token}");
        headers.push(("Authorization", bearer.as_str()));
    }
    if let Some(sid) = session {
        headers.push(("mcp-session-id", sid));
    }
    request(
        addr,
        "POST",
        "/mcp",
        &addr.to_string(),
        &headers,
        Some(&body),
    )
    .await
}

#[tokio::test]
async fn health_discovery_and_unknown_paths() {
    let daemon = Daemon::start(false).await;
    let addr = daemon.addr;

    let health = request(addr, "GET", "/health", &addr.to_string(), &[], None).await;
    assert_eq!(health.status, 200);
    assert_eq!(health.json(), json!({"status": "ok"}));

    let prm = request(
        addr,
        "GET",
        "/.well-known/oauth-protected-resource",
        &addr.to_string(),
        &[],
        None,
    )
    .await;
    assert_eq!(prm.status, 200);
    assert_eq!(prm.json()["resource"], format!("http://{addr}/mcp"));
    let with_suffix = request(
        addr,
        "GET",
        "/.well-known/oauth-protected-resource/mcp",
        &addr.to_string(),
        &[],
        None,
    )
    .await;
    assert_eq!(with_suffix.status, 200);

    let asm = request(
        addr,
        "GET",
        "/.well-known/oauth-authorization-server",
        &addr.to_string(),
        &[],
        None,
    )
    .await;
    assert_eq!(asm.status, 200);
    assert_eq!(
        asm.json()["authorization_endpoint"],
        format!("http://{addr}/oauth/authorize")
    );
    assert_eq!(asm.json()["code_challenge_methods_supported"][0], "S256");

    let missing = request(addr, "GET", "/nope", &addr.to_string(), &[], None).await;
    assert_eq!(missing.status, 404);
    // No web UI or REST API may ever be advertised.
    assert_eq!(
        request(addr, "GET", "/ui", &addr.to_string(), &[], None)
            .await
            .status,
        404
    );
    assert_eq!(
        request(addr, "GET", "/api/tree", &addr.to_string(), &[], None)
            .await
            .status,
        404
    );

    daemon.stop().await;
}

#[tokio::test]
async fn tools_list_and_search_with_auth_disabled() {
    let daemon = Daemon::start(false).await;
    let addr = daemon.addr;
    let init = initialize(addr, None).await;
    assert_eq!(init.status, 200);
    let session = init.headers.get("mcp-session-id").cloned();
    let sid = session.as_deref();

    let tools = rpc(addr, None, sid, 2, "tools/list", json!({})).await;
    assert_eq!(tools.status, 200);
    let body = tools.json();
    let mut names: Vec<String> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "delete_markdown",
            "index_status",
            "list_indexed_files",
            "read_markdown",
            "search_markdown",
            "trigger_reindex",
            "write_markdown"
        ]
    );
    for tool in body["result"]["tools"].as_array().unwrap() {
        assert!(tool.get("inputSchema").is_some(), "missing inputSchema");
    }

    let search = rpc(
        addr,
        None,
        sid,
        3,
        "tools/call",
        json!({"name": "search_markdown", "arguments": {"query": "防抖窗口", "top_n": 3}}),
    )
    .await;
    let body = search.json();
    let text = body["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result should carry a text content block");
    let payload: Value = serde_json::from_str(text).unwrap();
    let hits = payload["hits"].as_array().expect("hits array");
    assert!(!hits.is_empty());
    assert!(
        hits.iter()
            .any(|h| h["rel_path"].as_str().unwrap().starts_with("design/"))
    );

    // LocalOwner-only tools work when the caller is the local owner.
    let status = rpc(
        addr,
        None,
        sid,
        4,
        "tools/call",
        json!({"name": "index_status", "arguments": {}}),
    )
    .await;
    assert_eq!(status.status, 200);
    let status_body = status.json();
    assert_ne!(
        status_body["result"]["isError"].as_bool(),
        Some(true),
        "index_status failed: {status_body}"
    );

    daemon.stop().await;
}

#[tokio::test]
async fn traversal_is_rejected() {
    let daemon = Daemon::start(false).await;
    let addr = daemon.addr;
    let init = initialize(addr, None).await;
    let session = init.headers.get("mcp-session-id").cloned();

    let resp = rpc(
        addr,
        None,
        session.as_deref(),
        2,
        "tools/call",
        json!({"name": "read_markdown", "arguments": {"rel_path": "../../etc/passwd"}}),
    )
    .await;
    let body = resp.json();
    let rejected = body.get("error").is_some() || body["result"]["isError"].as_bool() == Some(true);
    assert!(rejected, "path traversal was NOT rejected: {body}");

    daemon.stop().await;
}

#[tokio::test]
async fn non_loopback_host_header_is_rejected() {
    let daemon = Daemon::start(false).await;
    let addr = daemon.addr;
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": PROTOCOL, "capabilities": {},
                   "clientInfo": {"name": "evil", "version": "0"}}
    })
    .to_string();
    let resp = request(addr, "POST", "/mcp", "evil.example.com", &[], Some(&body)).await;
    assert!(
        resp.status >= 400,
        "non-loopback Host was accepted (status {})",
        resp.status
    );
    daemon.stop().await;
}

#[tokio::test]
async fn bearer_auth_session_binding_and_bot_tool_limits() {
    let daemon = Daemon::start(true).await;
    let addr = daemon.addr;

    // No token → 401 with the discovery pointer.
    let unauth = initialize(addr, None).await;
    assert_eq!(unauth.status, 401);
    let challenge = unauth.headers.get("www-authenticate").unwrap();
    assert!(challenge.contains("Bearer realm=\"yania\""), "{challenge}");
    assert!(challenge.contains("/.well-known/oauth-protected-resource"));

    let init = initialize(addr, Some(&daemon.token_a)).await;
    assert_eq!(init.status, 200);
    let session = init
        .headers
        .get("mcp-session-id")
        .cloned()
        .expect("authenticated initialize must issue a session id");

    // Bot B reusing bot A's session id must be refused before MCP dispatch.
    let hijack = rpc(
        addr,
        Some(&daemon.token_b),
        Some(&session),
        2,
        "tools/list",
        json!({}),
    )
    .await;
    assert_eq!(hijack.status, 403);

    // The owner of the session can use it.
    let ok = rpc(
        addr,
        Some(&daemon.token_a),
        Some(&session),
        3,
        "tools/list",
        json!({}),
    )
    .await;
    assert_eq!(ok.status, 200);

    // A bot may call read tools, but not LocalOwner-only tools.
    let status = rpc(
        addr,
        Some(&daemon.token_a),
        Some(&session),
        4,
        "tools/call",
        json!({"name": "index_status", "arguments": {}}),
    )
    .await;
    assert_eq!(status.status, 200);
    let body = status.json();
    let denied = body.get("error").is_some() || body["result"]["isError"].as_bool() == Some(true);
    assert!(denied, "bot was allowed to call index_status: {body}");

    daemon.stop().await;
}
#[tokio::test]
async fn non_loopback_listener_is_refused_before_serving() {
    let root_dir = TempDir::new().unwrap();
    let db_dir = TempDir::new().unwrap();
    let root = root_dir.path().to_path_buf();
    let db_path = db_dir.path().join("lancedb");

    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::new(&root, 100).unwrap());
    let store = LanceStore::open(&db_path, DIM).await.unwrap();
    let mut cfg = YaniaConfig::with_defaults(
        root,
        db_dir.path().to_path_buf(),
        placeholder_embedder_config(),
    );
    cfg.db_path = db_path.clone();
    let embedder: Arc<dyn Embedder> = Arc::new(HashEmbedder);
    let (running, _) =
        start_live_indexer(Arc::clone(&fs), store.clone(), Arc::clone(&embedder), &cfg)
            .await
            .unwrap();
    let auth = AuthService::open(&auth_db_path(&db_path), 900, 3600, 128).unwrap();

    // A listener bound to every interface must be rejected even if a caller hands it to us.
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let err = serve_http_on(
        listener,
        fs,
        store,
        embedder,
        running.handle.clone(),
        auth,
        HttpOptions {
            bind: addr,
            require_auth: true,
            json_response: true,
        },
        CancellationToken::new(),
    )
    .await
    .expect_err("non-loopback listener must be refused");
    assert!(
        matches!(err, yania::error::YaniaError::Config(ref m) if m.contains("non-loopback")),
        "{err:?}"
    );
    running.shutdown().await;
}
