use std::sync::Arc;

use rmcp::ErrorData as McpError;
use rmcp::RoleServer;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::RequestContext;
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::auth::{AuthService, Principal, RequestPrincipal};
use crate::config::SearchMode;
use crate::dao::{AuthorizedDao, YaniaDao};
use crate::error::YaniaError;
use crate::fs::normalize_rel_path;
use crate::indexer::IndexerHandle;
use crate::indexer::worker::{IndexerStatus, ReconcileStats};
use crate::store::repo::{IndexedFileSummary, SearchHit};

const DEFAULT_TOP_N: usize = 5;
const MAX_TOP_N: usize = 50;
const DEFAULT_LIST_LIMIT: usize = 100;
const MAX_LIST_LIMIT: usize = 500;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchMarkdownParams {
    /// Natural language query or keywords to search across indexed Markdown documents.
    pub query: String,
    /// Number of top matching chunks to return (default: 5, max: 50).
    pub top_n: Option<usize>,
    /// Optional relative directory or file path prefix filter (e.g. "docs/design").
    pub path_prefix: Option<String>,
    /// Search mode: "vector" (semantic, default), "fts" (keyword BM25), or "hybrid" (RRF).
    pub mode: Option<SearchMode>,
}

#[derive(Debug, Serialize)]
pub struct SearchMarkdownOutput {
    pub query: String,
    pub mode: SearchMode,
    pub indexing_in_progress: bool,
    pub total_hits: usize,
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadMarkdownParams {
    /// Relative POSIX path of the Markdown file inside the configured root (e.g. "docs/guide.md").
    pub rel_path: String,
    /// Optional 1-based inclusive starting line number.
    pub start_line: Option<usize>,
    /// Optional 1-based inclusive ending line number.
    pub end_line: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ReadMarkdownOutput {
    pub rel_path: String,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteMarkdownParams {
    /// Relative POSIX path of the Markdown file to create or overwrite (e.g. "notes/new.md").
    pub rel_path: String,
    /// Full Markdown content to write.
    pub content: String,
    /// Optional optimistic-concurrency version returned by a previous read (local backend ignores it).
    pub expected_version: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WriteMarkdownOutput {
    pub rel_path: String,
    pub version: String,
    pub bytes_written: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteMarkdownParams {
    /// Relative POSIX path of the Markdown file to delete.
    pub rel_path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListIndexedFilesParams {
    /// Optional relative path prefix filter (e.g. "notes/2026").
    pub path_prefix: Option<String>,
    /// Maximum number of files to return (default: 100, max: 500).
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ListIndexedFilesOutput {
    pub total_returned: usize,
    pub files: Vec<IndexedFileSummary>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TriggerReindexParams {
    /// Optional relative path to reindex a single file. Omit to run a full incremental reconciliation.
    pub rel_path: Option<String>,
}

/// MCP server with optional per-request authentication.
///
/// Three modes:
/// - `new` — no credential layer configured: every caller is the local owner.
/// - `with_auth` — HTTP mode: the principal is read from the request context injected by the
///   transport middleware (a missing principal is rejected).
/// - `with_fixed_principal` — stdio: one pre-authenticated identity (`LocalOwner` by default,
///   `--as-bot` for a restricted bot).
#[derive(Clone)]
pub struct YaniaMcpServer {
    dao: Arc<dyn YaniaDao>,
    indexer: IndexerHandle,
    auth: Option<Arc<AuthService>>,
    fixed_principal: Option<Principal>,
}

impl YaniaMcpServer {
    pub fn new(dao: Arc<dyn YaniaDao>, indexer: IndexerHandle) -> Self {
        Self {
            dao,
            indexer,
            auth: None,
            fixed_principal: None,
        }
    }

    pub fn with_auth(
        dao: Arc<dyn YaniaDao>,
        indexer: IndexerHandle,
        auth: Arc<AuthService>,
    ) -> Self {
        Self {
            dao,
            indexer,
            auth: Some(auth),
            fixed_principal: None,
        }
    }

    pub fn with_fixed_principal(
        dao: Arc<dyn YaniaDao>,
        indexer: IndexerHandle,
        auth: Option<Arc<AuthService>>,
        principal: Principal,
    ) -> Self {
        Self {
            dao,
            indexer,
            auth,
            fixed_principal: Some(principal),
        }
    }

    fn json_result<T: Serialize>(value: &T) -> Result<CallToolResult, McpError> {
        let text = serde_json::to_string_pretty(value).map_err(|e| {
            McpError::internal_error(format!("failed to serialize tool response: {e}"), None)
        })?;
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    fn tool_error(err: YaniaError) -> McpError {
        match &err {
            YaniaError::Forbidden(_) | YaniaError::Unauthorized(_) => {
                McpError::invalid_request(err.to_string(), None)
            }
            YaniaError::NotFound(_)
            | YaniaError::InvalidPath(_, _)
            | YaniaError::PathOutOfBounds(_) => McpError::invalid_params(err.to_string(), None),
            _ => McpError::internal_error(err.to_string(), None),
        }
    }

    /// Resolve the caller for this invocation.
    fn principal(&self, ctx: &RequestContext<RoleServer>) -> Result<Principal, McpError> {
        if let Some(principal) = &self.fixed_principal {
            return Ok(principal.clone());
        }
        if self.auth.is_none() {
            // No credential layer configured: behave like the in-process GUI.
            return Ok(Principal::LocalOwner);
        }
        ctx.extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<RequestPrincipal>())
            .map(|p| p.0.clone())
            .ok_or_else(|| McpError::invalid_request("authentication required", None))
    }

    /// Wrap the DAO in the ACL-enforcing decorator when auth is configured.
    fn dao_for(&self, principal: Principal) -> Arc<dyn YaniaDao> {
        match &self.auth {
            Some(auth) => Arc::new(AuthorizedDao::new(
                Arc::clone(&self.dao),
                Arc::clone(auth),
                principal,
            )),
            None => Arc::clone(&self.dao),
        }
    }

    fn require_local_owner(&self, principal: &Principal) -> Result<(), McpError> {
        if !principal.is_local_owner() {
            return Err(McpError::invalid_request(
                "access denied: local owner required",
                None,
            ));
        }
        Ok(())
    }
}

#[tool_router]
impl YaniaMcpServer {
    #[tool(
        name = "search_markdown",
        description = "Search indexed Markdown knowledge base and return TopN ranked chunks with file path, heading breadcrumb, line range, and score. Results are restricted to the caller's ACL."
    )]
    pub async fn search_markdown(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(params): Parameters<SearchMarkdownParams>,
    ) -> Result<CallToolResult, McpError> {
        let query = params.query.trim().to_string();
        if query.is_empty() {
            return Err(McpError::invalid_params("query must not be empty", None));
        }
        let top_n = params.top_n.unwrap_or(DEFAULT_TOP_N).clamp(1, MAX_TOP_N);
        let mode = params.mode.unwrap_or_default();
        let prefix = params.path_prefix.as_deref();
        let dao = self.dao_for(self.principal(&ctx)?);

        let hits = dao
            .search(&query, mode, top_n, prefix, None)
            .await
            .map_err(Self::tool_error)?;

        let status = self.indexer.status();
        let out = SearchMarkdownOutput {
            query,
            mode,
            indexing_in_progress: status.indexing_in_progress,
            total_hits: hits.len(),
            hits,
        };
        Self::json_result(&out)
    }

    #[tool(
        name = "read_markdown",
        description = "Read the latest raw Markdown content (or a 1-based line range) from the configured document filesystem. Requires read permission on the path."
    )]
    pub async fn read_markdown(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(params): Parameters<ReadMarkdownParams>,
    ) -> Result<CallToolResult, McpError> {
        let normalized = normalize_rel_path(&params.rel_path)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let dao = self.dao_for(self.principal(&ctx)?);

        let file = dao.read_text(&normalized).await.map_err(Self::tool_error)?;
        let raw = file.content;

        let lines: Vec<&str> = raw.lines().collect();
        let total_lines = lines.len();

        let (start_line, end_line, content) = if total_lines == 0 {
            (0, 0, String::new())
        } else {
            let s = params.start_line.unwrap_or(1).max(1).min(total_lines);
            let e = params
                .end_line
                .unwrap_or(total_lines)
                .max(s)
                .min(total_lines);
            let slice = lines[(s - 1)..e].join("\n");
            (s, e, slice)
        };

        let out = ReadMarkdownOutput {
            rel_path: normalized,
            total_lines,
            start_line,
            end_line,
            content,
        };
        Self::json_result(&out)
    }

    #[tool(
        name = "write_markdown",
        description = "Create or overwrite a Markdown document. Requires write permission on the target path; the indexer picks up the change automatically via the filesystem watcher."
    )]
    pub async fn write_markdown(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(params): Parameters<WriteMarkdownParams>,
    ) -> Result<CallToolResult, McpError> {
        let normalized = normalize_rel_path(&params.rel_path)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let dao = self.dao_for(self.principal(&ctx)?);
        let version = dao
            .write_text(
                &normalized,
                &params.content,
                params.expected_version.as_deref(),
            )
            .await
            .map_err(Self::tool_error)?;
        let out = WriteMarkdownOutput {
            rel_path: normalized,
            version,
            bytes_written: params.content.len(),
        };
        Self::json_result(&out)
    }

    #[tool(
        name = "delete_markdown",
        description = "Delete a Markdown document. Requires delete permission on the target path; the indexer removes its chunks automatically."
    )]
    pub async fn delete_markdown(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(params): Parameters<DeleteMarkdownParams>,
    ) -> Result<CallToolResult, McpError> {
        let normalized = normalize_rel_path(&params.rel_path)
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let dao = self.dao_for(self.principal(&ctx)?);
        dao.delete_file(&normalized)
            .await
            .map_err(Self::tool_error)?;
        Self::json_result(&serde_json::json!({ "rel_path": normalized, "deleted": true }))
    }

    #[tool(
        name = "list_indexed_files",
        description = "List indexed Markdown files along with their titles, chunk counts, sizes, and modification timestamps. Only files readable by the caller are returned."
    )]
    pub async fn list_indexed_files(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(params): Parameters<ListIndexedFilesParams>,
    ) -> Result<CallToolResult, McpError> {
        let limit = params
            .limit
            .unwrap_or(DEFAULT_LIST_LIMIT)
            .clamp(1, MAX_LIST_LIMIT);
        let dao = self.dao_for(self.principal(&ctx)?);
        let files = dao
            .list_indexed_files(params.path_prefix.as_deref(), limit)
            .await
            .map_err(Self::tool_error)?;

        let out = ListIndexedFilesOutput {
            total_returned: files.len(),
            files,
        };
        Self::json_result(&out)
    }

    #[tool(
        name = "index_status",
        description = "Return live status of the Yania incremental indexer, watcher, LanceDB path, file/chunk counts, and cache reuse stats. Requires local-owner (native GUI/stdio) privileges."
    )]
    pub async fn index_status(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.require_local_owner(&self.principal(&ctx)?)?;
        let status: IndexerStatus = self.indexer.status();
        Self::json_result(&status)
    }

    #[tool(
        name = "trigger_reindex",
        description = "Manually trigger an incremental reconciliation for a single relative file path or the entire configured root. Requires local-owner (native GUI/stdio) privileges."
    )]
    pub async fn trigger_reindex(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(params): Parameters<TriggerReindexParams>,
    ) -> Result<CallToolResult, McpError> {
        self.require_local_owner(&self.principal(&ctx)?)?;
        if let Some(ref p) = params.rel_path {
            normalize_rel_path(p).map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        }
        let stats: ReconcileStats = self
            .indexer
            .trigger_reindex(params.rel_path)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Self::json_result(&stats)
    }
}

#[tool_handler]
impl ServerHandler for YaniaMcpServer {
    fn get_info(&self) -> ServerConfig {
        let mut cfg = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        cfg.server_info = Implementation::new("yania", env!("CARGO_PKG_VERSION"));
        cfg.instructions = Some(
            "Yania is a lightweight Markdown knowledge base indexer backed by embedded LanceDB and ONNX Runtime. \
             Use `search_markdown` to retrieve TopN relevant sections, `read_markdown` to inspect full source context, \
             `write_markdown` / `delete_markdown` to modify documents (ACL-checked), `list_indexed_files` to browse \
             available documents, `index_status` for sync state, and `trigger_reindex` to force reconciliation."
                .to_string(),
        );
        cfg
    }
}
