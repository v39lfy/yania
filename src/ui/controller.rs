//! Background application controller.
//!
//! Owns the active workspace (filesystem + catalog + LanceDB + indexer), the Bot/OAuth service and
//! the in-process MCP HTTP server. It runs on the Tokio multi-thread runtime and is the *only*
//! code that touches I/O; the native UI sends [`UiCommand`]s and receives [`UiEvent`]s.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::auth::oauth::BotChoice;
use crate::auth::policy::AclRule;
use crate::auth::{AuthService, ConsentDecision};
use crate::catalog::{WikiCatalog, spawn_catalog_watcher};
use crate::config::{self, SearchMode, YaniaConfig, default_data_dir, defaults};
use crate::dao::{LocalDao, YaniaDao};
use crate::embedder::{Embedder, build_embedder};
use crate::error::{Result, YaniaError};
use crate::fs::{FileSystem, LocalFileSystem};
use crate::indexer::{IndexerHandle, RunningIndexer, start_live_indexer};
use crate::mcp::http::{HttpOptions, serve_http_with_dao};
use crate::store::LanceStore;
use crate::updater::{self, UpdateError, UpdateInfo};

use super::{
    BotDetail, BotInfo, ConsentBotInfo, ConsentPromptData, EventQueue, McpRuntimeStatus,
    OauthTokenInfo, SecretKeyInfo, UiBotChoice, UiCommand, UiEvent, UiNotifier, now_unix_secs,
};

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(220);
const MCP_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Fully opened workspace resources. The GUI and MCP share this exact DAO instance.
pub struct Workspace {
    pub config: YaniaConfig,
    pub catalog: Arc<WikiCatalog>,
    pub dao: Arc<dyn YaniaDao>,
    pub auth: Arc<AuthService>,
    pub indexer: Arc<IndexerHandle>,
    running: Option<RunningIndexer>,
    catalog_shutdown: CancellationToken,
    catalog_watcher: tokio::task::JoinHandle<()>,
    consent_shutdown: CancellationToken,
    consent_task: tokio::task::JoinHandle<()>,
}

impl Workspace {
    pub async fn shutdown(mut self) {
        self.consent_shutdown.cancel();
        self.catalog_shutdown.cancel();
        let _ = self.consent_task.await;
        let _ = self.catalog_watcher.await;
        if let Some(running) = self.running.take() {
            running.shutdown().await;
        }
    }
}

/// Opens a workspace for a given root/config. Pluggable so controller tests can supply an offline
/// deterministic embedder without downloading ONNX models.
#[async_trait]
pub trait WorkspaceProvider: Send + Sync + 'static {
    async fn open(&self, cfg: &YaniaConfig, notifier: UiNotifier) -> Result<Workspace>;
}

/// Production provider: real fastembed/remote embedder, LanceDB, catalog, indexer and auth DB.
pub struct NativeWorkspaceProvider;

#[async_trait]
impl WorkspaceProvider for NativeWorkspaceProvider {
    async fn open(&self, cfg: &YaniaConfig, notifier: UiNotifier) -> Result<Workspace> {
        let embedder = build_embedder(&cfg.embedder)?;
        open_workspace(cfg, embedder, notifier).await
    }
}

/// Shared opening routine (also used by tests with a [`crate::embedder::Embedder`] mock).
pub async fn open_workspace(
    cfg: &YaniaConfig,
    embedder: Arc<dyn Embedder>,
    notifier: UiNotifier,
) -> Result<Workspace> {
    std::fs::create_dir_all(&cfg.data_dir)?;
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::new(&cfg.root, cfg.debounce_ms)?);
    let store = LanceStore::open(&cfg.db_path, embedder.dim()).await?;
    let catalog = Arc::new(WikiCatalog::open(&cfg.db_path).await?);

    let (running, stats) =
        start_live_indexer(Arc::clone(&fs), store.clone(), Arc::clone(&embedder), cfg).await?;
    tracing::info!(?stats, root = %cfg.root.display(), "GUI workspace indexer started");

    let catalog_shutdown = CancellationToken::new();
    let catalog_watcher = spawn_catalog_watcher(
        (*catalog).clone(),
        Arc::clone(&fs),
        catalog_shutdown.child_token(),
    );

    let auth = AuthService::open(
        &crate::auth::store::auth_db_path(&cfg.db_path),
        cfg.mcp.access_token_ttl_secs,
        cfg.mcp.refresh_token_ttl_secs,
        cfg.mcp.max_oauth_clients,
    )?;

    let dao: Arc<dyn YaniaDao> = Arc::new(LocalDao::new(
        Arc::clone(&fs),
        Arc::clone(&catalog),
        store,
        Arc::clone(&embedder),
    ));
    let indexer = Arc::new(running.handle.clone());

    // OAuth consent events are forwarded to the OS main thread as soon as they are requested.
    let consent_shutdown = CancellationToken::new();
    let consent_task = {
        let auth = Arc::clone(&auth);
        let notifier = notifier.clone();
        let shutdown = consent_shutdown.child_token();
        tokio::spawn(async move {
            let mut events = auth.consents().subscribe();
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    received = events.recv() => match received {
                        Ok(crate::auth::consent::ConsentEvent::Requested(req)) => {
                            let mut bots = Vec::new();
                            if let Ok(list) = auth.list_bots() {
                                for bot in list {
                                    let rules = auth.get_bot_acl(bot.id).unwrap_or_default();
                                    bots.push(ConsentBotInfo { bot: bot_info(&bot), rules });
                                }
                            }
                            notifier.post(UiEvent::OAuthConsentRequested(ConsentPromptData {
                                consent_id: req.consent_id,
                                client_id: req.client_id,
                                client_name: req.client_name,
                                redirect_uri: req.redirect_uri,
                                state: req.state,
                                suggested_scopes: req.suggested_scopes,
                                bots,
                            }));
                        }
                        Ok(crate::auth::consent::ConsentEvent::Resolved { .. }) => {}
                        Ok(crate::auth::consent::ConsentEvent::BotTokensChanged { bot_id }) => {
                            if let Ok(list) = auth.list_bots() {
                                notifier.post(UiEvent::BotsLoaded(
                                    list.iter().map(bot_info).collect(),
                                ));
                            }
                            if let Ok(detail) = build_bot_detail(&auth, bot_id) {
                                notifier.post(UiEvent::BotDetailLoaded(detail));
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        })
    };

    Ok(Workspace {
        config: cfg.clone(),
        catalog,
        dao,
        auth,
        indexer,
        running: Some(running),
        catalog_shutdown,
        catalog_watcher,
        consent_shutdown,
        consent_task,
    })
}

fn bot_info(bot: &crate::auth::BotView) -> BotInfo {
    BotInfo {
        id: bot.id,
        name: bot.name.clone(),
        description: bot.description.clone(),
        disabled: bot.disabled,
    }
}

struct McpTask {
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<()>>,
    bind: SocketAddr,
}

/// Native application controller.
pub struct AppController {
    config_template: YaniaConfig,
    config_path: PathBuf,
    /// Why no workspace could be opened at startup (shown by the native workspace picker).
    initial_root_reason: Option<String>,
    notifier: UiNotifier,
    provider: Arc<dyn WorkspaceProvider>,
    workspace: Option<Workspace>,
    mcp: Option<McpTask>,
    selected: Option<i64>,
    search_generation: u64,
    /// Download task currently running, so a cancel command can stop it.
    update_download: Option<CancellationToken>,
    /// Version + deterministic installer path for the latest download attempt.
    pending_install: Option<(String, PathBuf)>,
    /// Set when a detached helper will replace the app; the loop then shuts down gracefully.
    pending_restart: bool,
}

impl AppController {
    pub fn new(
        initial_config: YaniaConfig,
        notifier: UiNotifier,
        provider: Arc<dyn WorkspaceProvider>,
    ) -> Self {
        Self {
            config_template: initial_config,
            config_path: config::default_config_path(),
            initial_root_reason: None,
            notifier,
            provider,
            workspace: None,
            mcp: None,
            selected: None,
            search_generation: 0,
            update_download: None,
            pending_install: None,
            pending_restart: false,
        }
    }

    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = path;
        self
    }

    /// Explain why the initial root is unusable (e.g. "first use" or "the old folder vanished").
    pub fn with_initial_root_reason(mut self, reason: Option<String>) -> Self {
        self.initial_root_reason = reason;
        self
    }

    pub fn notifier(&self) -> &UiNotifier {
        &self.notifier
    }

    pub fn events(&self) -> &Arc<EventQueue> {
        self.notifier.queue()
    }

    pub fn is_mcp_running(&self) -> bool {
        self.mcp.is_some()
    }

    /// Open the initial workspace (called by the platform entry point before the event loop).
    ///
    /// A missing or unusable root is not fatal: the controller announces
    /// [`UiEvent::WorkspaceRequired`] so the native UI can offer a directory picker. An empty root
    /// is never persisted; preferences are only written once a workspace actually opens.
    pub async fn initialize(&mut self) {
        let root = self.config_template.root.clone();
        if !root.as_os_str().is_empty() && root.is_dir() {
            // Keep an explicitly configured data directory (CLI `--data-dir`); only derive the
            // per-root default when the bootstrap left it empty.
            let cfg = if self.config_template.data_dir.as_os_str().is_empty() {
                self.config_for_root(&root)
            } else {
                self.config_template.clone()
            };
            self.open_workspace(cfg).await;
            if self.workspace.is_some() {
                return;
            }
            // The directory exists but could not be opened (permissions, corrupt data, ...).
            // Fall through to the picker instead of leaving an empty window behind.
            self.notifier.post(UiEvent::WorkspaceRequired {
                reason: Some(format!(
                    "无法打开知识库目录，请重新选择：{}",
                    root.display()
                )),
            });
            return;
        }
        let reason = self.initial_root_reason.clone().unwrap_or_else(|| {
            if root.as_os_str().is_empty() {
                "首次使用，请选择本地 Markdown 知识库目录".to_string()
            } else {
                format!(
                    "上次的知识库目录已不存在，请重新选择目录：{}",
                    root.display()
                )
            }
        });
        self.notifier.post(UiEvent::WorkspaceRequired {
            reason: Some(reason),
        });
    }

    fn toast(&self, message: impl Into<String>, is_error: bool) {
        self.notifier.post(UiEvent::Toast {
            message: message.into(),
            is_error,
        });
    }

    fn index_counts(&self) -> (usize, usize) {
        self.workspace
            .as_ref()
            .map(|w| {
                let st = w.indexer.status();
                (st.indexed_files, st.indexed_chunks)
            })
            .unwrap_or((0, 0))
    }

    fn status_event(&self) -> UiEvent {
        let (files, chunks) = self.index_counts();
        match &self.mcp {
            Some(mcp) => UiEvent::McpStatusChanged(McpRuntimeStatus {
                running: true,
                bind: Some(mcp.bind),
                indexed_files: files,
                indexed_chunks: chunks,
            }),
            None => UiEvent::McpStatusChanged(McpRuntimeStatus::stopped(files, chunks)),
        }
    }

    fn config_for_root(&self, root: &std::path::Path) -> YaniaConfig {
        let mut cfg = self.config_template.clone();
        cfg.root = root.to_path_buf();
        cfg.data_dir = default_data_dir(root);
        cfg.db_path = cfg.data_dir.join("lancedb");
        cfg
    }

    async fn open_workspace(&mut self, cfg: YaniaConfig) {
        if !cfg.root.is_dir() {
            self.toast(format!("无法打开目录: {}", cfg.root.display()), true);
            return;
        }
        self.stop_mcp().await;
        if let Some(old) = self.workspace.take() {
            old.shutdown().await;
        }
        match self.provider.open(&cfg, self.notifier.clone()).await {
            Ok(ws) => {
                let root = cfg.root.clone();
                let data_dir = cfg.data_dir.clone();
                let auto_start = cfg.mcp.auto_start;
                let bind = cfg.mcp.bind;
                self.config_template = cfg;
                self.selected = None;
                self.workspace = Some(ws);
                self.notifier.post(UiEvent::WorkspaceReady {
                    root: root.clone(),
                    data_dir,
                });
                self.notifier.post(self.status_event());
                self.reload_tree().await;
                self.post_bots();
                self.notifier.post(self.status_event());
                self.save_preferences(root, bind, auto_start);
                if auto_start {
                    if let Err(err) = self.start_mcp().await {
                        tracing::warn!(error = %err, "MCP auto-start failed");
                        self.toast(format!("MCP 启动失败: {err}"), true);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "opening GUI workspace failed");
                self.toast(format!("打开知识库失败: {err}"), true);
            }
        }
    }

    fn save_preferences(&self, root: PathBuf, bind: SocketAddr, auto_start: bool) {
        if let Err(err) = config::save_preferences(&self.config_path, &root, bind, auto_start) {
            self.toast(format!("保存设置失败: {err}"), true);
        }
    }

    fn post_bots(&self) {
        if let Some(ws) = self.workspace.as_ref() {
            match ws.auth.list_bots() {
                Ok(bots) => self
                    .notifier
                    .post(UiEvent::BotsLoaded(bots.iter().map(bot_info).collect())),
                Err(err) => self.toast(format!("读取 Bot 失败: {err}"), true),
            }
        }
    }

    async fn reload_tree(&mut self) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        // Keep SQLite in lock-step with the filesystem even if the watcher's debounce has not
        // fired yet (e.g. immediately after switching roots).
        let local_fs = match crate::fs::LocalFileSystem::new(&ws.config.root, 0) {
            Ok(fs) => fs,
            Err(err) => {
                self.toast(format!("目录无效: {err}"), true);
                return;
            }
        };
        if let Err(err) = ws.catalog.reconcile_with_fs(&local_fs).await {
            tracing::warn!(error = %err, "catalog reconcile failed");
        }
        match ws.dao.get_tree().await {
            Ok(tree) => self.notifier.post(UiEvent::TreeUpdated(tree)),
            Err(err) => self.toast(format!("加载目录树失败: {err}"), true),
        }
    }

    // ------------------------------------------------------------------
    // Command dispatch
    // ------------------------------------------------------------------

    /// Execute one command immediately. The event loop normally calls this; tests may call it
    /// directly for deterministic sequencing.
    pub async fn dispatch(&mut self, command: UiCommand) {
        match command {
            UiCommand::OpenWorkspace(root) => {
                let canonical = match std::fs::canonicalize(&root) {
                    Ok(p) if p.is_dir() => p,
                    _ => {
                        self.toast(format!("目录无效: {}", root.display()), true);
                        return;
                    }
                };
                let cfg = self.config_for_root(&canonical);
                self.open_workspace(cfg).await;
            }
            UiCommand::LoadTree => self.reload_tree().await,
            UiCommand::OpenPage(id) => self.open_page(id, None).await,
            UiCommand::OpenPageAt { id, line } => self.open_page(id, line).await,
            UiCommand::SavePage { id, content } => self.save_page(id, content).await,
            UiCommand::CreatePage { rel_path } => self.create_page(&rel_path).await,
            UiCommand::DeletePage(id) => self.delete_page(id).await,
            UiCommand::MoveNode(req) => self.move_node(req).await,
            UiCommand::Search { query, mode } => self.execute_search(query, mode).await,
            UiCommand::RunSearch { .. } => {}
            UiCommand::ToggleMcpServer(true) => {
                if let Err(err) = self.start_mcp().await {
                    self.toast(format!("MCP 启动失败: {err}"), true);
                    self.notifier.post(self.status_event());
                }
            }
            UiCommand::ToggleMcpServer(false) => {
                self.stop_mcp().await;
                self.notifier.post(self.status_event());
            }
            UiCommand::UpdateMcpPort(port) => self.update_mcp_port(port).await,
            UiCommand::SetMcpAutoStart(auto_start) => self.set_mcp_auto_start(auto_start),
            UiCommand::LoadBots => self.post_bots(),
            UiCommand::LoadBotDetail(bot_id) => self.post_bot_detail(bot_id),
            UiCommand::CreateBot { name, description } => self.create_bot(&name, &description),
            UiCommand::UpdateBot {
                bot_id,
                name,
                description,
                disabled,
            } => self.update_bot(bot_id, name, description, disabled),
            UiCommand::DeleteBot(bot_id) => self.delete_bot(bot_id),
            UiCommand::SaveBotAcl { bot_id, rules } => self.save_acl(bot_id, rules),
            UiCommand::CreateBotKey { bot_id, name } => self.create_bot_key(bot_id, &name),
            UiCommand::RevokeBotKey { bot_id, key_id } => self.revoke_bot_key(bot_id, key_id),
            UiCommand::RevokeBotToken { bot_id, token_id } => {
                self.revoke_bot_token(bot_id, token_id)
            }
            UiCommand::ResolveOAuthConsent {
                consent_id,
                approve,
                bot_choice,
                rules,
            } => self.resolve_consent(&consent_id, approve, bot_choice, rules),
            UiCommand::TriggerReindex => self.trigger_reindex().await,
            UiCommand::CheckForUpdates { manual } => {
                self.begin_update_check(manual, Duration::ZERO)
            }
            UiCommand::DownloadUpdate(info) => self.begin_update_download(info),
            UiCommand::CancelUpdateDownload => {
                if let Some(token) = self.update_download.take() {
                    token.cancel();
                }
            }
            UiCommand::InstallDownloadedUpdate => self.install_downloaded_update(),
            UiCommand::IgnoreUpdateVersion(version) => {
                self.config_template.update.ignored_version = Some(version);
                if let Some(ws) = self.workspace.as_mut() {
                    ws.config.update.ignored_version =
                        self.config_template.update.ignored_version.clone();
                }
                self.persist_update_preferences();
                self.toast("已忽略该版本，不再自动提醒", false);
            }
            UiCommand::SetAutoCheckUpdate(enabled) => {
                self.config_template.update.auto_check = enabled;
                if let Some(ws) = self.workspace.as_mut() {
                    ws.config.update.auto_check = enabled;
                }
                self.persist_update_preferences();
                self.toast(
                    if enabled {
                        "已开启启动时自动检查更新"
                    } else {
                        "已关闭启动时自动检查更新"
                    },
                    false,
                );
            }
            UiCommand::Shutdown => {}
        }
    }

    /// Run the command loop. Debounces searches and owns shutdown ordering.
    pub async fn run_with_runtime(mut self, mut commands: mpsc::Receiver<UiCommand>) {
        self.initialize().await;
        self.maybe_schedule_auto_check();
        let (search_tx, mut search_rx) = mpsc::channel::<UiCommand>(16);
        loop {
            let command = tokio::select! {
                received = commands.recv() => match received {
                    Some(cmd) => cmd,
                    None => break,
                },
                Some(cmd) = search_rx.recv() => cmd,
            };

            match command {
                UiCommand::Search { query, mode } => {
                    if !query.trim().is_empty() {
                        self.search_generation = self.search_generation.wrapping_add(1);
                        let generation = self.search_generation;
                        let tx = search_tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(SEARCH_DEBOUNCE).await;
                            let _ = tx
                                .send(UiCommand::RunSearch {
                                    query,
                                    mode,
                                    generation,
                                })
                                .await;
                        });
                    }
                }
                UiCommand::RunSearch {
                    query,
                    mode,
                    generation,
                } => {
                    if generation == self.search_generation {
                        self.execute_search(query, mode).await;
                    }
                }
                UiCommand::Shutdown => break,
                other => {
                    self.dispatch(other).await;
                    if self.pending_restart {
                        // A detached helper is waiting for this PID; run the normal graceful
                        // shutdown so SQLite/LanceDB/MCP flush before the process exits.
                        break;
                    }
                }
            }
        }
        self.stop_mcp().await;
        if let Some(ws) = self.workspace.take() {
            ws.shutdown().await;
        }
        self.notifier.post(UiEvent::ShutdownComplete);
    }

    // ------------------------------------------------------------------
    // Pages / tree
    // ------------------------------------------------------------------

    async fn open_page(&mut self, id: i64, line: Option<u32>) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.dao.read_by_id(id).await {
            Ok(record) => {
                self.selected = Some(id);
                self.notifier.post(UiEvent::PageLoaded { record, line });
            }
            Err(err) => self.toast(format!("打开页面失败: {err}"), true),
        }
    }

    async fn save_page(&mut self, id: i64, content: String) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.dao.write_by_id(id, &content, None).await {
            Ok(_) => {
                self.notifier.post(UiEvent::PageSaved { id });
                self.reload_tree().await;
            }
            Err(err) => self.toast(format!("保存失败: {err}"), true),
        }
    }

    async fn create_page(&mut self, rel_path: &str) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.dao.create_page(rel_path, "").await {
            Ok(record) => {
                self.selected = Some(record.id);
                self.notifier
                    .post(UiEvent::PageLoaded { record, line: None });
                self.reload_tree().await;
            }
            Err(err) => self.toast(format!("新建页面失败: {err}"), true),
        }
    }

    async fn delete_page(&mut self, id: i64) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        if let Err(err) = ws.dao.delete_by_id(id).await {
            self.toast(format!("删除失败: {err}"), true);
            return;
        }
        if self.selected == Some(id) {
            self.selected = None;
        }
        self.notifier.post(self.status_event());
        self.reload_tree().await;
    }

    async fn move_node(&mut self, req: crate::dao::MoveRequest) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.dao.move_by_id(&req).await {
            Ok(moved) => {
                if moved.is_empty() {
                    self.toast("移动没有产生任何变化", false);
                }
                self.reload_tree().await;
            }
            Err(err) => self.toast(format!("移动失败: {err}"), true),
        }
    }

    async fn execute_search(&mut self, query: String, mode: SearchMode) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.dao.search(&query, mode, 30, None, None).await {
            Ok(hits) => self.notifier.post(UiEvent::SearchResults { query, hits }),
            Err(err) => self.toast(format!("搜索失败: {err}"), true),
        }
    }

    async fn trigger_reindex(&mut self) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.indexer.trigger_reindex(None).await {
            Ok(_stats) => {
                self.notifier
                    .post(UiEvent::IndexStatusChanged(ws.indexer.status()));
                self.notifier.post(self.status_event());
                let status = ws.indexer.status();
                self.toast(
                    format!(
                        "重建完成: {} 个文件 / {} 个分块",
                        status.indexed_files, status.indexed_chunks
                    ),
                    false,
                );
                self.reload_tree().await;
            }
            Err(err) => self.toast(format!("重建索引失败: {err}"), true),
        }
    }

    // ------------------------------------------------------------------
    // Update check / download / install
    // ------------------------------------------------------------------

    /// Schedule the silent startup check when the cooldown allows it. The actual request runs
    /// three seconds later so first-window setup is never delayed by the network.
    fn maybe_schedule_auto_check(&mut self) {
        if updater::should_auto_check(&self.config_template.update, now_unix_secs()) {
            self.begin_update_check(false, Duration::from_secs(3));
        }
    }

    fn begin_update_check(&mut self, manual: bool, delay: Duration) {
        let now = now_unix_secs();
        self.config_template.update.last_checked_at = now;
        if let Some(ws) = self.workspace.as_mut() {
            ws.config.update.last_checked_at = now;
        }
        let update_cfg = self.config_template.update.clone();
        let ignored = update_cfg.ignored_version.clone();
        let notifier = self.notifier.clone();
        let config_path = self.config_path.clone();
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            // Record the attempt (not just success) so a flaky network cannot cause a check on
            // every launch. The token is never part of this write.
            if let Err(err) = config::save_update_preferences(
                &config_path,
                update_cfg.auto_check,
                ignored.as_deref(),
                now,
            ) {
                tracing::warn!(error = %err, "failed to persist update check timestamp");
            }
            run_update_check(update_cfg, ignored, manual, notifier).await;
        });
    }

    fn begin_update_download(&mut self, info: UpdateInfo) {
        if let Some(token) = self.update_download.take() {
            token.cancel();
        }
        let cancel = CancellationToken::new();
        self.update_download = Some(cancel.clone());
        let version = info.version.clone();
        let expected = updater::expected_install_path(&info);
        self.pending_install = Some((version.clone(), expected));
        let token = updater::resolve_token(&self.config_template.update);
        let notifier = self.notifier.clone();
        tokio::spawn(async move {
            let update_root = updater::default_updates_root();
            let progress_notifier = notifier.clone();
            let progress_version = version.clone();
            let result = updater::download_update(
                &info,
                &update_root,
                token.as_deref(),
                cancel.clone(),
                move |downloaded, total| {
                    progress_notifier.post(UiEvent::UpdateDownloadProgress {
                        version: progress_version.clone(),
                        downloaded,
                        total,
                    });
                },
            )
            .await;
            match result {
                Ok(installer_path) => notifier.post(UiEvent::UpdateReadyToInstall {
                    version,
                    installer_path,
                }),
                Err(UpdateError::Cancelled) => notifier.post(UiEvent::UpdateDownloadCancelled),
                Err(err) => notifier.post(UiEvent::Toast {
                    message: format!("下载更新失败: {err}"),
                    is_error: true,
                }),
            }
        });
    }

    fn install_downloaded_update(&mut self) {
        let Some((version, installer_path)) = self.pending_install.clone() else {
            self.notifier.post(UiEvent::UpdateInstallFailed {
                message: "没有可安装的更新，请先下载".to_string(),
            });
            return;
        };
        if !installer_path.is_file() {
            self.notifier.post(UiEvent::UpdateInstallFailed {
                message: format!("安装包不存在: {}", installer_path.display()),
            });
            return;
        }
        match updater::spawn_apply_and_restart(&installer_path) {
            Ok(updater::ApplyOutcome::Restarting) => {
                self.toast(format!("更新助手已启动，正在重启并安装 v{version}…"), false);
                self.pending_restart = true;
            }
            Ok(updater::ApplyOutcome::OpenedInstaller(message)) => self.toast(message, false),
            Err(err) => self.notifier.post(UiEvent::UpdateInstallFailed {
                message: err.to_string(),
            }),
        }
    }

    fn persist_update_preferences(&self) {
        let update = &self.config_template.update;
        if let Err(err) = config::save_update_preferences(
            &self.config_path,
            update.auto_check,
            update.ignored_version.as_deref(),
            update.last_checked_at,
        ) {
            self.toast(format!("保存更新设置失败: {err}"), true);
        }
    }

    // ------------------------------------------------------------------
    // MCP lifecycle
    // ------------------------------------------------------------------

    async fn start_mcp(&mut self) -> Result<()> {
        if self.mcp.is_some() {
            return Ok(());
        }
        let Some(ws) = self.workspace.as_ref() else {
            return Err(YaniaError::Config("请先打开知识库目录".into()));
        };
        let bind = ws.config.mcp.bind;
        let listener = TcpListener::bind(bind)
            .await
            .map_err(|e| YaniaError::Config(format!("无法监听 {bind}: {e}")))?;
        let actual = listener
            .local_addr()
            .map_err(|e| YaniaError::Internal(format!("无法读取监听地址: {e}")))?;
        if !actual.ip().is_loopback() {
            return Err(YaniaError::Config(format!(
                "MCP 仅允许回环监听，当前为 {actual}"
            )));
        }
        let shutdown = CancellationToken::new();
        let opts = HttpOptions {
            bind: actual,
            require_auth: ws.config.mcp.require_auth,
            json_response: ws.config.mcp.json_response,
        };
        let token = shutdown.clone();
        let dao = Arc::clone(&ws.dao);
        let indexer = Arc::clone(&ws.indexer);
        let auth = Arc::clone(&ws.auth);
        let task = tokio::spawn(async move {
            serve_http_with_dao(listener, dao, (*indexer).clone(), auth, opts, token).await
        });
        self.mcp = Some(McpTask {
            shutdown,
            task,
            bind: actual,
        });
        self.notifier.post(self.status_event());
        Ok(())
    }

    async fn stop_mcp(&mut self) {
        let Some(mut mcp) = self.mcp.take() else {
            return;
        };
        mcp.shutdown.cancel();
        match tokio::time::timeout(MCP_SHUTDOWN_TIMEOUT, &mut mcp.task).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) => tracing::warn!(error = %err, "MCP server exited with error"),
            Ok(Err(join)) => tracing::warn!(error = %join, "MCP server task panicked"),
            Err(_) => {
                tracing::warn!("MCP server did not stop within timeout; aborting task");
                mcp.task.abort();
            }
        }
    }

    fn set_mcp_auto_start(&mut self, auto_start: bool) {
        self.config_template.mcp.auto_start = auto_start;
        if let Some(ws) = self.workspace.as_mut() {
            ws.config.mcp.auto_start = auto_start;
        }
        let root = self.config_template.root.clone();
        let bind = self.config_template.mcp.bind;
        self.save_preferences(root, bind, auto_start);
    }

    async fn update_mcp_port(&mut self, port: u16) {
        let ip = self
            .workspace
            .as_ref()
            .map(|w| w.config.mcp.bind.ip())
            .unwrap_or_else(|| defaults::BIND.parse::<SocketAddr>().unwrap().ip());
        let bind: SocketAddr = match format!("{ip}:{port}").parse() {
            Ok(addr) => addr,
            Err(err) => {
                self.toast(format!("无效端口 {port}: {err}"), true);
                return;
            }
        };
        if !bind.ip().is_loopback() {
            self.toast("MCP 仅允许回环地址", true);
            return;
        }
        let was_running = self.mcp.is_some();
        if was_running {
            self.stop_mcp().await;
        }
        self.config_template.mcp.bind = bind;
        if let Some(ws) = self.workspace.as_mut() {
            ws.config.mcp.bind = bind;
        }
        let root = self.config_template.root.clone();
        let auto_start = self.config_template.mcp.auto_start;
        self.save_preferences(root, bind, auto_start);
        if was_running {
            if let Err(err) = self.start_mcp().await {
                self.toast(format!("切换端口后启动 MCP 失败: {err}"), true);
            }
        }
        self.notifier.post(self.status_event());
    }

    // ------------------------------------------------------------------
    // Bots / ACL / OAuth
    // ------------------------------------------------------------------

    fn post_bot_detail(&self, bot_id: i64) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match build_bot_detail(&ws.auth, bot_id) {
            Ok(detail) => self.notifier.post(UiEvent::BotDetailLoaded(detail)),
            Err(err) => self.toast(format!("读取 Bot 详情失败: {err}"), true),
        }
    }

    fn create_bot(&self, name: &str, description: &str) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.auth.create_bot(name, description) {
            Ok(bot) => {
                self.toast(format!("已创建 Bot {}", bot.name), false);
                self.post_bots();
                self.post_bot_detail(bot.id);
            }
            Err(err) => self.toast(format!("创建 Bot 失败: {err}"), true),
        }
    }

    fn update_bot(
        &self,
        bot_id: i64,
        name: Option<String>,
        description: Option<String>,
        disabled: Option<bool>,
    ) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws
            .auth
            .update_bot(bot_id, name.as_deref(), description.as_deref(), disabled)
        {
            Ok(()) => {
                self.post_bots();
                self.post_bot_detail(bot_id);
            }
            Err(err) => self.toast(format!("更新 Bot 失败: {err}"), true),
        }
    }

    fn delete_bot(&self, bot_id: i64) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.auth.delete_bot(bot_id) {
            Ok(()) => {
                self.toast("Bot 已删除", false);
                self.post_bots();
            }
            Err(err) => self.toast(format!("删除 Bot 失败: {err}"), true),
        }
    }

    fn save_acl(&self, bot_id: i64, rules: Vec<AclRule>) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.auth.set_bot_acl(bot_id, &rules) {
            Ok(()) => {
                self.toast("权限规则已保存", false);
                self.post_bot_detail(bot_id);
            }
            Err(err) => self.toast(format!("保存规则失败: {err}"), true),
        }
    }

    fn create_bot_key(&self, bot_id: i64, name: &str) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.auth.create_secret_key(bot_id, name) {
            Ok((plaintext, _record)) => {
                self.notifier
                    .post(UiEvent::SecretKeyCreated { bot_id, plaintext });
                self.post_bot_detail(bot_id);
            }
            Err(err) => self.toast(format!("创建 Key 失败: {err}"), true),
        }
    }

    fn revoke_bot_key(&self, bot_id: i64, key_id: i64) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.auth.revoke_secret_key(bot_id, key_id) {
            Ok(()) => self.post_bot_detail(bot_id),
            Err(err) => self.toast(format!("吊销 Key 失败: {err}"), true),
        }
    }

    fn revoke_bot_token(&self, bot_id: i64, token_id: i64) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        match ws.auth.revoke_bot_token(bot_id, token_id) {
            Ok(()) => self.post_bot_detail(bot_id),
            Err(err) => self.toast(format!("吊销令牌失败: {err}"), true),
        }
    }

    fn resolve_consent(
        &self,
        consent_id: &str,
        approve: bool,
        bot_choice: UiBotChoice,
        rules: Vec<AclRule>,
    ) {
        let Some(ws) = self.workspace.as_ref() else {
            return;
        };
        let requested_bot = match &bot_choice {
            UiBotChoice::Existing(id) => Some(*id),
            UiBotChoice::New { .. } => None,
        };
        let requested_name = match &bot_choice {
            UiBotChoice::New { name, .. } => Some(name.clone()),
            UiBotChoice::Existing(_) => None,
        };
        let decision = if !approve {
            ConsentDecision::Deny
        } else {
            match bot_choice {
                UiBotChoice::Existing(bot_id) => {
                    // Never silently clear an existing bot's rules: an empty submitted list means
                    // "keep the current ACL" (`None`), not "replace with nothing".
                    let rules = if rules.is_empty() { None } else { Some(rules) };
                    ConsentDecision::Approve {
                        bot: BotChoice::Existing(bot_id),
                        rules,
                    }
                }
                UiBotChoice::New { name, description } => {
                    let _ = description;
                    ConsentDecision::Approve {
                        bot: BotChoice::New { name },
                        rules: if rules.is_empty() { None } else { Some(rules) },
                    }
                }
            }
        };
        match ws.auth.resolve_consent(consent_id, decision) {
            Ok(_url) => {
                self.toast("OAuth 授权请求已处理", false);
                // Push both lists immediately: consent may have created a bot or changed an
                // existing bot's rules, and the browser's token exchange will follow shortly.
                self.post_bots();
                let detail_id = requested_bot.or_else(|| {
                    requested_name.and_then(|name| {
                        ws.auth
                            .list_bots()
                            .ok()?
                            .into_iter()
                            .filter(|bot| bot.name == name)
                            .map(|bot| bot.id)
                            .max()
                    })
                });
                if let Some(detail_id) = detail_id {
                    self.post_bot_detail(detail_id);
                }
            }
            Err(err) => self.toast(format!("处理授权失败: {err}"), true),
        }
    }
}

fn build_bot_detail(auth: &AuthService, bot_id: i64) -> Result<BotDetail> {
    let bot = auth
        .get_bot(bot_id)?
        .ok_or_else(|| YaniaError::NotFound(format!("bot id={bot_id}")))?;
    let rules = auth.get_bot_acl(bot_id)?;
    let secret_keys = auth
        .list_secret_keys(bot_id)?
        .into_iter()
        .map(|k| SecretKeyInfo {
            id: k.id,
            name: k.name,
            key_prefix: k.key_prefix,
            revoked: k.revoked_at.is_some(),
            created_at: k.created_at,
            last_used_at: k.last_used_at,
        })
        .collect();
    let tokens = auth
        .list_bot_tokens(bot_id)?
        .into_iter()
        .map(|t| OauthTokenInfo {
            id: t.id,
            client_id: t.client_id,
            client_name: t.client_name,
            access_expires_at: t.access_expires_at,
            refresh_expires_at: t.refresh_expires_at,
            revoked: t.revoked_at.is_some(),
            last_used_at: t.last_used_at,
        })
        .collect();
    Ok(BotDetail {
        bot: bot_info(&bot),
        rules,
        secret_keys,
        tokens,
    })
}

/// Run one check and post the resulting events. Automatic checks stay silent on errors and on
/// versions the user chose to ignore; manual checks always report.
async fn run_update_check(
    update_cfg: crate::config::UpdateConfig,
    ignored: Option<String>,
    manual: bool,
    notifier: UiNotifier,
) {
    notifier.post(UiEvent::UpdateCheckStarted { manual });
    match updater::check_for_update(&update_cfg).await {
        Ok(Some(info)) => {
            if updater::should_alert(&info, ignored.as_deref(), manual) {
                notifier.post(UiEvent::UpdateAvailable { info, manual });
            }
        }
        Ok(None) => {
            if manual {
                notifier.post(UiEvent::UpdateUpToDate {
                    current: updater::current_version_string().to_string(),
                    manual,
                });
            }
        }
        Err(err) => {
            if manual {
                notifier.post(UiEvent::UpdateCheckFailed {
                    message: err.to_string(),
                    manual,
                });
            } else {
                tracing::debug!(error = %err, "silent update check failed");
            }
        }
    }
}

#[allow(dead_code)]
fn _assert_provider_object_safe(_: &dyn WorkspaceProvider) {}

#[allow(dead_code)]
fn _assert_commands_clone(cmd: &UiCommand) -> UiCommand {
    cmd.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::consent::ConsentRequest;
    use crate::auth::crypto::pkce_s256;
    use crate::auth::policy::{AclRule, ScopeType};
    use crate::config::EmbedderConfig;
    use crate::ui::now_unix_secs;
    use std::time::Instant;

    /// Deterministic offline embedder: no model download, no network, fixed dimension.
    struct HashEmbedder;

    #[async_trait]
    impl Embedder for HashEmbedder {
        fn model_name(&self) -> &str {
            "test-hash-16"
        }

        fn dim(&self) -> usize {
            16
        }

        async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|text| {
                    let mut vector = vec![0.0f32; 16];
                    for (index, byte) in text.bytes().enumerate() {
                        vector[index % 16] += byte as f32 + 1.0;
                    }
                    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt().max(1.0);
                    vector.iter().map(|v| v / norm).collect()
                })
                .collect())
        }
    }

    struct OfflineProvider;

    #[async_trait]
    impl WorkspaceProvider for OfflineProvider {
        async fn open(&self, cfg: &YaniaConfig, notifier: UiNotifier) -> Result<Workspace> {
            open_workspace(cfg, Arc::new(HashEmbedder), notifier).await
        }
    }

    fn embedder_config(temp: &std::path::Path) -> EmbedderConfig {
        #[cfg(feature = "local-embedder")]
        {
            EmbedderConfig::Local {
                model: "test/offline".to_string(),
                cache_dir: temp.join("model-cache"),
                intra_threads: 1,
            }
        }
        #[cfg(all(not(feature = "local-embedder"), feature = "remote-embedder"))]
        {
            let _ = temp;
            EmbedderConfig::Remote {
                base_url: "http://127.0.0.1:9/v1".to_string(),
                api_key: None,
                model: "test/offline".to_string(),
                dim: 16,
            }
        }
        #[cfg(not(any(feature = "local-embedder", feature = "remote-embedder")))]
        {
            let _ = temp;
            EmbedderConfig::Unavailable
        }
    }

    fn test_config(temp: &std::path::Path) -> YaniaConfig {
        let root = temp.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let mut config = YaniaConfig::with_defaults(root, temp.join("data"), embedder_config(temp));
        config.debounce_ms = 0;
        config.mcp.auto_start = false;
        config.mcp.bind = "127.0.0.1:0".parse().unwrap();
        config
    }

    fn controller(temp: &std::path::Path) -> (AppController, Arc<EventQueue>) {
        let config = test_config(temp);
        let queue = EventQueue::new();
        let notifier = UiNotifier::headless(Arc::clone(&queue));
        let controller = AppController::new(config, notifier, Arc::new(OfflineProvider))
            .with_config_path(temp.join("config.toml"));
        (controller, queue)
    }

    fn drain(queue: &Arc<EventQueue>) -> Vec<UiEvent> {
        queue.drain()
    }

    fn controller_with(
        config: YaniaConfig,
        config_path: PathBuf,
    ) -> (AppController, Arc<EventQueue>) {
        let queue = EventQueue::new();
        let notifier = UiNotifier::headless(Arc::clone(&queue));
        let controller = AppController::new(config, notifier, Arc::new(OfflineProvider))
            .with_config_path(config_path);
        (controller, queue)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_root_requests_a_workspace_and_never_persists_it() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = YaniaConfig::with_defaults(
            PathBuf::new(),
            temp.path().join("data"),
            embedder_config(temp.path()),
        );
        config.debounce_ms = 0;
        config.mcp.auto_start = false;
        config.mcp.bind = "127.0.0.1:0".parse().unwrap();
        let config_path = temp.path().join("config.toml");
        let (mut controller, queue) = controller_with(config, config_path.clone());
        controller = controller.with_initial_root_reason(Some("请选择你的笔记目录".to_string()));

        controller.initialize().await;

        let events = drain(&queue);
        assert!(
            events.iter().any(|event| matches!(
                event,
                UiEvent::WorkspaceRequired { reason }
                    if reason.as_deref() == Some("请选择你的笔记目录")
            )),
            "initialize must request a workspace, got {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, UiEvent::WorkspaceReady { .. })),
            "no workspace can be ready without a root"
        );
        assert!(
            !config_path.exists(),
            "an empty root must never be written to config.toml"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn existing_root_keeps_an_explicitly_configured_data_dir() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let explicit_data = temp.path().join("explicit-data");
        let mut config = YaniaConfig::with_defaults(
            root.clone(),
            explicit_data.clone(),
            embedder_config(temp.path()),
        );
        config.debounce_ms = 0;
        config.mcp.auto_start = false;
        config.mcp.bind = "127.0.0.1:0".parse().unwrap();
        let config_path = temp.path().join("config.toml");
        let (mut controller, queue) = controller_with(config, config_path);

        controller.initialize().await;

        let events = drain(&queue);
        assert!(
            events.iter().any(|event| matches!(
                event,
                UiEvent::WorkspaceReady { data_dir, .. } if *data_dir == explicit_data
            )),
            "initialize must open the explicit data dir, got {events:?}"
        );
        assert!(
            explicit_data.join("lancedb").is_dir(),
            "the LanceDB directory must live under the explicit data dir"
        );
        assert!(
            !default_data_dir(&root).exists(),
            "the per-root default data dir must not be created when --data-dir is set"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_root_directory_requests_a_workspace_without_writing_config() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("deleted-notes");
        let mut config = YaniaConfig::with_defaults(
            missing,
            temp.path().join("data"),
            embedder_config(temp.path()),
        );
        config.debounce_ms = 0;
        config.mcp.auto_start = false;
        config.mcp.bind = "127.0.0.1:0".parse().unwrap();
        let config_path = temp.path().join("config.toml");
        let (mut controller, queue) = controller_with(config, config_path.clone());

        controller.initialize().await;

        let events = drain(&queue);
        assert!(
            events.iter().any(|event| matches!(
                event,
                UiEvent::WorkspaceRequired { reason }
                    if reason.as_deref().is_some_and(|reason| reason.contains("不存在"))
            )),
            "a deleted root must ask for a new directory, got {events:?}"
        );
        assert!(
            !config_path.exists(),
            "an unusable root must never be written to config.toml"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn choosing_a_directory_after_startup_opens_and_persists_it() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        let mut config = YaniaConfig::with_defaults(
            PathBuf::new(),
            temp.path().join("data"),
            embedder_config(temp.path()),
        );
        config.debounce_ms = 0;
        config.mcp.auto_start = false;
        config.mcp.bind = "127.0.0.1:0".parse().unwrap();
        let (mut controller, queue) = controller_with(config, config_path.clone());
        controller.initialize().await;
        drain(&queue);

        let notes = temp.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        controller
            .dispatch(UiCommand::OpenWorkspace(notes.clone()))
            .await;

        let events = drain(&queue);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, UiEvent::WorkspaceReady { .. })),
            "choosing a directory must open the workspace, got {events:?}"
        );
        let saved = std::fs::read_to_string(&config_path).unwrap();
        assert!(saved.contains("root"));
        assert!(saved.contains("notes"));

        finish(&mut controller).await;
    }

    async fn finish(controller: &mut AppController) {
        if let Some(workspace) = controller.workspace.take() {
            workspace.shutdown().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pages_save_search_and_preferences_end_to_end() {
        let temp = tempfile::tempdir().unwrap();
        let (mut controller, queue) = controller(temp.path());
        controller.initialize().await;

        let ready = drain(&queue);
        assert!(
            ready
                .iter()
                .any(|event| matches!(event, UiEvent::WorkspaceReady { .. }))
        );
        assert!(
            ready
                .iter()
                .any(|event| matches!(event, UiEvent::TreeUpdated(_)))
        );

        controller
            .dispatch(UiCommand::CreatePage {
                rel_path: "notes/hello.md".to_string(),
            })
            .await;
        let created = drain(&queue);
        let id = created
            .iter()
            .find_map(|event| match event {
                UiEvent::PageLoaded { record, .. } => Some(record.id),
                _ => None,
            })
            .expect("CreatePage posts PageLoaded");
        assert!(
            created
                .iter()
                .any(|event| matches!(event, UiEvent::TreeUpdated(_)))
        );

        controller
            .dispatch(UiCommand::SavePage {
                id,
                content: "# Hello\n\nworld from the controller test\n".to_string(),
            })
            .await;
        let saved = drain(&queue);
        assert!(
            saved.iter().any(
                |event| matches!(event, UiEvent::PageSaved { id: saved_id } if *saved_id == id)
            )
        );

        controller.dispatch(UiCommand::OpenPage(id)).await;
        let opened = drain(&queue);
        let loaded = opened
            .iter()
            .find_map(|event| match event {
                UiEvent::PageLoaded { record, .. } => Some(record.clone()),
                _ => None,
            })
            .expect("OpenPage posts PageLoaded");
        assert!(loaded.content.contains("world from the controller test"));

        controller
            .dispatch(UiCommand::Search {
                query: "world".to_string(),
                mode: SearchMode::Hybrid,
            })
            .await;
        let searched = drain(&queue);
        assert!(searched.iter().any(|event| matches!(
            event,
            UiEvent::SearchResults { query, .. } if query == "world"
        )));

        let preferences = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        assert!(preferences.contains("root"));
        controller.dispatch(UiCommand::SetMcpAutoStart(true)).await;
        let preferences = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        assert!(preferences.contains("auto_start = true"));

        finish(&mut controller).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_start_stop_and_port_switch() {
        let temp = tempfile::tempdir().unwrap();
        let (mut controller, queue) = controller(temp.path());
        controller.initialize().await;
        drain(&queue);

        controller.dispatch(UiCommand::ToggleMcpServer(true)).await;
        assert!(controller.is_mcp_running());
        let started = drain(&queue);
        let first_bind = started
            .iter()
            .find_map(|event| match event {
                UiEvent::McpStatusChanged(status) if status.running => status.bind,
                _ => None,
            })
            .expect("running status includes a loopback bind");
        assert!(first_bind.ip().is_loopback());
        assert_ne!(first_bind.port(), 0);

        controller.dispatch(UiCommand::UpdateMcpPort(0)).await;
        assert!(controller.is_mcp_running());
        let switched = drain(&queue);
        let second_bind = switched
            .iter()
            .find_map(|event| match event {
                UiEvent::McpStatusChanged(status) if status.running => status.bind,
                _ => None,
            })
            .expect("port switch restarts the server");
        assert!(second_bind.ip().is_loopback());

        controller.dispatch(UiCommand::ToggleMcpServer(false)).await;
        assert!(!controller.is_mcp_running());
        let stopped = drain(&queue);
        assert!(stopped.iter().any(|event| matches!(
            event,
            UiEvent::McpStatusChanged(status) if !status.running
        )));

        finish(&mut controller).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oauth_consent_event_echoes_and_preserves_existing_acl() {
        let temp = tempfile::tempdir().unwrap();
        let (mut controller, queue) = controller(temp.path());
        controller.initialize().await;
        drain(&queue);

        let (bot_id, rules) = {
            let workspace = controller.workspace.as_ref().unwrap();
            let bot = workspace.auth.create_bot("existing-agent", "test").unwrap();
            let rules = vec![AclRule::new(ScopeType::All, true, false, false)];
            workspace.auth.set_bot_acl(bot.id, &rules).unwrap();
            (bot.id, rules)
        };

        let client = {
            let workspace = controller.workspace.as_ref().unwrap();
            workspace
                .auth
                .register_oauth_client(
                    "Test Client",
                    &["http://127.0.0.1/callback".to_string()],
                    None,
                )
                .unwrap()
        };
        {
            let workspace = controller.workspace.as_ref().unwrap();
            workspace.auth.consents().insert(ConsentRequest {
                consent_id: "consent-test".to_string(),
                client_id: client.client_id.clone(),
                client_name: client.client_name.clone(),
                redirect_uri: "http://127.0.0.1/callback".to_string(),
                state: Some("state-1".to_string()),
                code_challenge: "challenge".to_string(),
                suggested_scopes: vec!["read".to_string()],
                created: Instant::now(),
            });
        }
        tokio::time::sleep(Duration::from_millis(120)).await;

        let events = drain(&queue);
        let prompt = events
            .iter()
            .find_map(|event| match event {
                UiEvent::OAuthConsentRequested(data) => Some(data.clone()),
                _ => None,
            })
            .expect("consent listener posts the prompt");
        assert_eq!(prompt.client_name, "Test Client");
        let echoed = prompt
            .bots
            .iter()
            .find(|entry| entry.bot.id == bot_id)
            .expect("the existing bot is offered");
        assert_eq!(
            echoed.rules, rules,
            "existing ACL must be echoed, not cleared"
        );

        // Approving an existing bot with an empty rule list means "preserve", not "clear".
        controller
            .dispatch(UiCommand::ResolveOAuthConsent {
                consent_id: "consent-test".to_string(),
                approve: true,
                bot_choice: UiBotChoice::Existing(bot_id),
                rules: Vec::new(),
            })
            .await;
        let resolved = drain(&queue);
        assert!(
            resolved.iter().any(|event| matches!(
                event,
                UiEvent::Toast {
                    is_error: false,
                    ..
                }
            )),
            "unexpected events: {resolved:#?}"
        );

        let workspace = controller.workspace.as_ref().unwrap();
        assert_eq!(workspace.auth.get_bot_acl(bot_id).unwrap(), rules);

        finish(&mut controller).await;
    }

    fn query_param(url: &str, key: &str) -> Option<String> {
        let query = url.split_once('?')?.1;
        query.split('&').find_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            (name == key).then(|| value.to_string())
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oauth_token_issue_event_and_revoke_invalidate_old_token() {
        let temp = tempfile::tempdir().unwrap();
        let (mut controller, queue) = controller(temp.path());
        controller.initialize().await;
        drain(&queue);

        let bot_id = {
            let workspace = controller.workspace.as_ref().unwrap();
            let bot = workspace.auth.create_bot("token-agent", "test").unwrap();
            workspace
                .auth
                .set_bot_acl(bot.id, &[AclRule::new(ScopeType::All, true, false, false)])
                .unwrap();
            bot.id
        };
        let client = {
            let workspace = controller.workspace.as_ref().unwrap();
            workspace
                .auth
                .register_oauth_client(
                    "Test Client",
                    &["http://127.0.0.1/callback".to_string()],
                    None,
                )
                .unwrap()
        };
        let verifier = "test-verifier-0123456789";
        {
            let workspace = controller.workspace.as_ref().unwrap();
            workspace.auth.consents().insert(ConsentRequest {
                consent_id: "consent-token".to_string(),
                client_id: client.client_id.clone(),
                client_name: client.client_name.clone(),
                redirect_uri: "http://127.0.0.1/callback".to_string(),
                state: Some("state-2".to_string()),
                code_challenge: pkce_s256(verifier),
                suggested_scopes: vec!["read".to_string()],
                created: Instant::now(),
            });
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        let prompt = drain(&queue)
            .into_iter()
            .find_map(|event| match event {
                UiEvent::OAuthConsentRequested(data) => Some(data),
                _ => None,
            })
            .expect("consent prompt is delivered");
        assert_eq!(prompt.client_name, "Test Client");

        controller
            .dispatch(UiCommand::ResolveOAuthConsent {
                consent_id: "consent-token".to_string(),
                approve: true,
                bot_choice: UiBotChoice::Existing(bot_id),
                rules: Vec::new(),
            })
            .await;
        let resolved = drain(&queue);
        assert!(
            resolved
                .iter()
                .any(|event| matches!(event, UiEvent::BotsLoaded(_))),
            "approval refreshes the bot list: {resolved:#?}"
        );
        assert!(
            resolved.iter().any(|event| matches!(
                event,
                UiEvent::BotDetailLoaded(detail) if detail.bot.id == bot_id
            )),
            "approval refreshes the selected bot detail: {resolved:#?}"
        );

        let redirect_url = {
            let workspace = controller.workspace.as_ref().unwrap();
            workspace
                .auth
                .consents()
                .get("consent-token")
                .and_then(|status| status.redirect_url)
                .expect("consent resolved to a redirect")
        };
        let code = query_param(&redirect_url, "code").expect("redirect carries an auth code");

        let issued = {
            let auth = &controller.workspace.as_ref().unwrap().auth;
            auth.oauth_token_exchange(
                "authorization_code",
                Some(&code),
                Some("http://127.0.0.1/callback"),
                &client.client_id,
                Some(verifier),
                None,
                "test-peer",
            )
            .unwrap()
        };
        assert!(issued.access_token.starts_with("yania_at_"));
        {
            let auth = &controller.workspace.as_ref().unwrap().auth;
            assert!(
                auth.authenticate_bearer(&issued.access_token).is_ok(),
                "freshly exchanged token is valid"
            );
        }

        // The token was minted outside the GUI; the BotTokensChanged broadcast must push a fresh
        // detail event without any manual reload.
        let mut detail_with_token = None;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            for event in drain(&queue) {
                if let UiEvent::BotDetailLoaded(detail) = event
                    && detail.bot.id == bot_id
                    && !detail.tokens.is_empty()
                {
                    detail_with_token = Some(detail);
                }
            }
            if detail_with_token.is_some() {
                break;
            }
        }
        let detail = detail_with_token.expect("background token-change event refreshes the UI");
        let token = detail
            .tokens
            .iter()
            .find(|token| !token.revoked)
            .expect("issued token appears in the detail");
        assert!(
            token.access_expires_at > now_unix_secs(),
            "access expiry is a Unix-seconds timestamp in the future"
        );
        assert_eq!(token.client_name.as_deref(), Some("Test Client"));
        let token_id = token.id;

        controller
            .dispatch(UiCommand::RevokeBotToken { bot_id, token_id })
            .await;

        let mut revoked_detail = None;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            for event in drain(&queue) {
                if let UiEvent::BotDetailLoaded(detail) = event
                    && detail.bot.id == bot_id
                    && detail
                        .tokens
                        .iter()
                        .any(|token| token.id == token_id && token.revoked)
                {
                    revoked_detail = Some(detail);
                }
            }
            if revoked_detail.is_some() {
                break;
            }
        }
        assert!(
            revoked_detail.is_some(),
            "revocation refreshes the detail and marks the token revoked"
        );
        {
            let auth = &controller.workspace.as_ref().unwrap().auth;
            assert!(
                auth.authenticate_bearer(&issued.access_token).is_err(),
                "the old access token must be rejected after revocation"
            );
        }

        finish(&mut controller).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_preferences_persist_and_unknown_keys_survive() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[update]
repo = "owner/repo"
check_interval_hours = 6
token = "never-log-this"
[custom]
keep = "me"
"#,
        )
        .unwrap();
        let (mut controller, queue) = controller(temp.path());

        controller
            .dispatch(UiCommand::SetAutoCheckUpdate(false))
            .await;
        controller
            .dispatch(UiCommand::IgnoreUpdateVersion("0.2.0".to_string()))
            .await;

        let table: toml::Table = std::fs::read_to_string(&config_path)
            .unwrap()
            .parse()
            .unwrap();
        let update = table.get("update").unwrap().as_table().unwrap();
        assert_eq!(
            update.get("auto_check").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(
            update.get("ignored_version").and_then(|v| v.as_str()),
            Some("0.2.0")
        );
        assert_eq!(
            update.get("repo").and_then(|v| v.as_str()),
            Some("owner/repo")
        );
        assert_eq!(
            update
                .get("check_interval_hours")
                .and_then(|v| v.as_integer()),
            Some(6)
        );
        assert_eq!(
            update.get("token").and_then(|v| v.as_str()),
            Some("never-log-this")
        );
        assert_eq!(
            table
                .get("custom")
                .and_then(|v| v.as_table())
                .and_then(|custom| custom.get("keep"))
                .and_then(|v| v.as_str()),
            Some("me")
        );

        controller
            .dispatch(UiCommand::InstallDownloadedUpdate)
            .await;
        let events = drain(&queue);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, UiEvent::UpdateInstallFailed { .. })),
            "installing without a downloaded package reports a clear failure: {events:#?}"
        );

        finish(&mut controller).await;
    }

    #[cfg(not(feature = "update-check"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn offline_build_reports_disabled_manual_update_check() {
        let temp = tempfile::tempdir().unwrap();
        let (mut controller, queue) = controller(temp.path());
        controller
            .dispatch(UiCommand::CheckForUpdates { manual: true })
            .await;

        let mut failure = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(25)).await;
            for event in drain(&queue) {
                if let UiEvent::UpdateCheckFailed { message, manual } = event {
                    failure = Some((message, manual));
                }
            }
            if failure.is_some() {
                break;
            }
        }
        let (message, manual) = failure.expect("offline build reports the disabled feature");
        assert!(manual);
        assert!(message.contains("未启用更新检查"), "{message}");
        finish(&mut controller).await;
    }

    #[test]
    fn cooldown_gate_allows_first_check_then_waits() {
        let mut cfg = crate::config::UpdateConfig::default();
        let now = 2_000_000;
        assert!(crate::updater::should_auto_check(&cfg, now));
        cfg.last_checked_at = now - 60;
        assert!(!crate::updater::should_auto_check(&cfg, now));
        cfg.last_checked_at = now - 24 * 3_600;
        assert!(crate::updater::should_auto_check(&cfg, now));
    }
}
