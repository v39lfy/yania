//! Cross-platform native UI contract.
//!
//! **Threading invariant:** only the OS main thread touches native windows/controls. Every
//! filesystem, SQLite, LanceDB, ONNX and HTTP operation runs on the background Tokio runtime and
//! communicates through a bounded `UiCommand` channel. Results are pushed into a mutex-protected
//! [`EventQueue`] and the platform wake primitive ([`UiNotifier::wake`]) tells the main thread to
//! drain it — `dispatch_async_f` on macOS, `PostMessageW(WM_APP_UI_WAKE)` on Windows. The main
//! thread never blocks on I/O.

pub mod controller;
pub mod markdown;

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::auth::policy::AclRule;
use crate::catalog::CatalogTreeNode;
use crate::config::{SearchMode, YaniaConfig};
use crate::dao::{FileRecord, MoveRequest};
use crate::error::Result;
use crate::indexer::worker::IndexerStatus;
use crate::store::repo::SearchHit;
use crate::updater::UpdateInfo;

/// Bound on queued UI work; posting from the background never blocks the runtime indefinitely.
pub const COMMAND_CHANNEL_CAPACITY: usize = 128;

/// Default loopback MCP port, parsed from the single source of truth in `config::defaults`.
pub(crate) fn default_mcp_port() -> u16 {
    crate::config::defaults::BIND
        .parse::<SocketAddr>()
        .map(|bind| bind.port())
        .unwrap_or(3920)
}

// ---------------------------------------------------------------------------
// Pure display / path helpers shared by both native frontends
// ---------------------------------------------------------------------------

/// Strip one trailing Markdown extension (`.md` / `.markdown`, ASCII case-insensitive) for
/// display. A name that would become empty (e.g. `".md"`) is returned unchanged.
pub fn display_node_name(name: &str) -> &str {
    for ext in [".markdown", ".md"] {
        if name.len() > ext.len() && name.is_char_boundary(name.len() - ext.len()) {
            let (stem, suffix) = name.split_at(name.len() - ext.len());
            if suffix.eq_ignore_ascii_case(ext) {
                return stem;
            }
        }
    }
    name
}

/// Directory in which a child page created from `node_path` belongs.
///
/// Groups use their own directory; files use the file stem, so adding a child to
/// `public/welcome.md` creates `public/welcome/<name>.md` (a sibling of the page as a group)
/// instead of dropping the new page next to the file.
pub fn child_page_dir(kind: &str, node_path: &str) -> String {
    let trimmed = node_path.trim_matches('/');
    if kind == "group" {
        return trimmed.to_string();
    }
    for ext in [".markdown", ".md"] {
        if trimmed.len() > ext.len() && trimmed.is_char_boundary(trimmed.len() - ext.len()) {
            let (stem, suffix) = trimmed.split_at(trimmed.len() - ext.len());
            if suffix.eq_ignore_ascii_case(ext) {
                return stem.to_string();
            }
        }
    }
    trimmed.to_string()
}

/// Same-named home page for a group directory: `design` → `design.md`, `a/design` → `a/design.md`.
pub fn group_home_page_path(group_dir: &str) -> String {
    format!("{}.md", group_dir.trim_matches('/'))
}

/// Current Unix time in seconds.
pub fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Format a Unix **seconds** timestamp as `YYYY-MM-DD HH:MM` (UTC). `<= 0` renders as `—`.
pub fn format_unix_secs(secs: i64) -> String {
    if secs <= 0 {
        return "—".to_string();
    }
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    // Civil-from-days conversion (Howard Hinnant), UTC.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
}

/// Format a Unix **milliseconds** timestamp (e.g. `bot_secret_keys.created_at`).
pub fn format_unix_ms(ms: i64) -> String {
    if ms <= 0 {
        return "—".to_string();
    }
    format_unix_secs(ms.div_euclid(1_000))
}

/// High-level update state shared by both native frontends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateUiPhase {
    #[default]
    Idle,
    Checking,
    Downloading,
    Ready,
}

/// One-line progress text, e.g. `正在下载 v0.2.0… 18.4 / 48.2 MB (38%)`.
pub fn format_download_progress(version: &str, downloaded: u64, total: Option<u64>) -> String {
    const MB: f64 = 1_048_576.0;
    match total.filter(|total| *total > 0) {
        Some(total) => {
            let percent = ((downloaded as f64 / total as f64) * 100.0).clamp(0.0, 100.0);
            format!(
                "正在下载 v{version}… {:.1} / {:.1} MB ({percent:.0}%)",
                downloaded as f64 / MB,
                total as f64 / MB
            )
        }
        None => format!("正在下载 v{version}… {:.1} MB", downloaded as f64 / MB),
    }
}

/// Display label for an OAuth token's client column: `Name (short-client-id)` when the client
/// registration carries a name, otherwise the raw client id.
pub fn oauth_client_label(client_name: Option<&str>, client_id: &str) -> String {
    let short: String = client_id.chars().take(8).collect();
    match client_name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("{name} ({short})"),
        None => client_id.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Shared data transfer objects
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotInfo {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretKeyInfo {
    pub id: i64,
    pub name: String,
    pub key_prefix: String,
    pub revoked: bool,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OauthTokenInfo {
    pub id: i64,
    pub client_id: String,
    /// Human-readable OAuth client name from `oauth_clients`, when the registration is known.
    pub client_name: Option<String>,
    pub access_expires_at: i64,
    pub refresh_expires_at: Option<i64>,
    pub revoked: bool,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotDetail {
    pub bot: BotInfo,
    pub rules: Vec<AclRule>,
    pub secret_keys: Vec<SecretKeyInfo>,
    pub tokens: Vec<OauthTokenInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentBotInfo {
    pub bot: BotInfo,
    pub rules: Vec<AclRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentPromptData {
    pub consent_id: String,
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub state: Option<String>,
    pub suggested_scopes: Vec<String>,
    /// Every active bot with its full existing ACL, so choosing an existing bot can echo rules
    /// instead of clearing them.
    pub bots: Vec<ConsentBotInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpRuntimeStatus {
    pub running: bool,
    pub bind: Option<SocketAddr>,
    pub indexed_files: usize,
    pub indexed_chunks: usize,
}

impl McpRuntimeStatus {
    pub fn stopped(indexed_files: usize, indexed_chunks: usize) -> Self {
        Self {
            running: false,
            bind: None,
            indexed_files,
            indexed_chunks,
        }
    }
}

/// Which bot an OAuth authorization should bind to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiBotChoice {
    Existing(i64),
    New { name: String, description: String },
}

// ---------------------------------------------------------------------------
// UiCommand (UI -> background)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum UiCommand {
    /// Switch the knowledge-base root (also recreates the per-root data directory).
    OpenWorkspace(PathBuf),
    /// Reload the catalog tree from SQLite.
    LoadTree,
    /// Open a page by catalog id.
    OpenPage(i64),
    /// Open a page and move the preview/editor to a line (search hit jump).
    OpenPageAt {
        id: i64,
        line: Option<u32>,
    },
    SavePage {
        id: i64,
        content: String,
    },
    CreatePage {
        rel_path: String,
    },
    DeletePage(i64),
    MoveNode(MoveRequest),
    Search {
        query: String,
        mode: SearchMode,
    },
    ToggleMcpServer(bool),
    UpdateMcpPort(u16),
    SetMcpAutoStart(bool),
    LoadBots,
    LoadBotDetail(i64),
    CreateBot {
        name: String,
        description: String,
    },
    UpdateBot {
        bot_id: i64,
        name: Option<String>,
        description: Option<String>,
        disabled: Option<bool>,
    },
    DeleteBot(i64),
    SaveBotAcl {
        bot_id: i64,
        rules: Vec<AclRule>,
    },
    CreateBotKey {
        bot_id: i64,
        name: String,
    },
    RevokeBotKey {
        bot_id: i64,
        key_id: i64,
    },
    RevokeBotToken {
        bot_id: i64,
        token_id: i64,
    },
    ResolveOAuthConsent {
        consent_id: String,
        approve: bool,
        bot_choice: UiBotChoice,
        /// Rules edited in the consent sheet. For an existing bot an empty list means
        /// "preserve the original rules" rather than "clear them".
        rules: Vec<AclRule>,
    },
    TriggerReindex,
    /// Check GitHub Releases. `manual` distinguishes an explicit user request (errors and
    /// "up to date" are shown) from the silent startup check.
    CheckForUpdates {
        manual: bool,
    },
    /// Download and verify the selected release in the background.
    DownloadUpdate(UpdateInfo),
    CancelUpdateDownload,
    /// Ask the platform helper to replace the app and relaunch.
    InstallDownloadedUpdate,
    /// Persist `[update].ignored_version`.
    IgnoreUpdateVersion(String),
    /// Persist `[update].auto_check`.
    SetAutoCheckUpdate(bool),
    /// Internal debounce wake-up; carries the query generation it belongs to.
    RunSearch {
        query: String,
        mode: SearchMode,
        generation: u64,
    },
    Shutdown,
}

// ---------------------------------------------------------------------------
// UiEvent (background -> UI)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum UiEvent {
    /// No usable knowledge-base root was available at startup. The UI should explain why and offer
    /// a native directory picker; the window stays open even if the user declines.
    WorkspaceRequired {
        reason: Option<String>,
    },
    WorkspaceReady {
        root: PathBuf,
        data_dir: PathBuf,
    },
    TreeUpdated(Vec<CatalogTreeNode>),
    PageLoaded {
        record: FileRecord,
        line: Option<u32>,
    },
    PageSaved {
        id: i64,
    },
    SearchResults {
        query: String,
        hits: Vec<SearchHit>,
    },
    McpStatusChanged(McpRuntimeStatus),
    IndexStatusChanged(IndexerStatus),
    BotsLoaded(Vec<BotInfo>),
    BotDetailLoaded(BotDetail),
    SecretKeyCreated {
        bot_id: i64,
        plaintext: String,
    },
    OAuthConsentRequested(ConsentPromptData),
    Toast {
        message: String,
        is_error: bool,
    },
    UpdateCheckStarted {
        manual: bool,
    },
    UpdateAvailable {
        info: UpdateInfo,
        manual: bool,
    },
    UpdateUpToDate {
        current: String,
        manual: bool,
    },
    UpdateCheckFailed {
        message: String,
        manual: bool,
    },
    UpdateDownloadProgress {
        version: String,
        downloaded: u64,
        total: Option<u64>,
    },
    UpdateReadyToInstall {
        version: String,
        installer_path: PathBuf,
    },
    UpdateDownloadCancelled,
    UpdateInstallFailed {
        message: String,
    },
    /// Background cleanup (indexer, MCP, watchers) has finished; the platform may now terminate.
    ShutdownComplete,
}

// ---------------------------------------------------------------------------
// Event queue + platform wake primitive
// ---------------------------------------------------------------------------

/// Thread-safe queue drained only on the OS main thread.
#[derive(Debug, Default)]
pub struct EventQueue {
    events: Mutex<VecDeque<UiEvent>>,
}

impl EventQueue {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn push(&self, event: UiEvent) {
        let mut guard = match self.events.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Keep a bounded backlog; the newest state matters more than stale intermediate frames.
        if guard.len() >= 4096 {
            guard.pop_front();
        }
        guard.push_back(event);
    }

    pub fn drain(&self) -> Vec<UiEvent> {
        let mut guard = match self.events.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.drain(..).collect()
    }

    pub fn len(&self) -> usize {
        self.events.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Posts events and wakes the platform main thread without blocking the background runtime.
#[derive(Clone)]
pub struct UiNotifier {
    queue: Arc<EventQueue>,
    wake_impl: Arc<dyn Fn() + Send + Sync>,
}

impl UiNotifier {
    pub fn new(queue: Arc<EventQueue>, wake_impl: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { queue, wake_impl }
    }

    /// Test / headless notifier: events are still queued, but nothing is woken.
    pub fn headless(queue: Arc<EventQueue>) -> Self {
        Self::new(queue, Arc::new(|| {}))
    }

    /// Queue one event and wake the OS main thread exactly once.
    pub fn post(&self, event: UiEvent) {
        self.queue.push(event);
        self.wake();
    }

    /// Platform-specific main-thread wake primitive.
    pub fn wake(&self) {
        (self.wake_impl)();
    }

    pub fn queue(&self) -> &Arc<EventQueue> {
        &self.queue
    }
}

impl std::fmt::Debug for UiNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiNotifier")
            .field("queued_events", &self.queue.len())
            .finish()
    }
}

/// Launch the native desktop application and run its OS event loop on this (main) thread.
///
/// The background Tokio runtime is created and owned by the platform layer for the lifetime of
/// the event loop. `config_path` is the file preference saves must go to (an explicit
/// `--config` path when one was given), and `initial_root_reason` explains why no workspace could
/// be opened yet.
pub fn run_native_app(
    initial_config: YaniaConfig,
    config_path: PathBuf,
    initial_root_reason: Option<String>,
) -> Result<()> {
    platform::run_native_app(initial_config, config_path, initial_root_reason)
}

/// Shared controller/bootstrap pieces used by each platform entry point.
#[allow(dead_code)]
pub(crate) struct Background {
    pub runtime: tokio::runtime::Runtime,
    pub commands: mpsc::Sender<UiCommand>,
    pub queue: Arc<EventQueue>,
    pub notifier: UiNotifier,
}

pub(crate) fn spawn_background(
    initial_config: YaniaConfig,
    config_path: PathBuf,
    initial_root_reason: Option<String>,
) -> Result<Background> {
    let queue = EventQueue::new();
    let notifier = platform::make_notifier(Arc::clone(&queue));
    let (commands, command_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            crate::error::YaniaError::Internal(format!("failed to start Tokio runtime: {e}"))
        })?;
    let controller = controller::AppController::new(
        initial_config,
        notifier.clone(),
        Arc::new(controller::NativeWorkspaceProvider),
    )
    .with_config_path(config_path)
    .with_initial_root_reason(initial_root_reason);
    runtime.spawn(controller.run_with_runtime(command_rx));
    Ok(Background {
        runtime,
        commands,
        queue,
        notifier,
    })
}

#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use super::*;

    pub fn make_notifier(queue: Arc<EventQueue>) -> UiNotifier {
        UiNotifier::headless(queue)
    }

    pub fn run_native_app(
        _initial_config: YaniaConfig,
        _config_path: PathBuf,
        _initial_root_reason: Option<String>,
    ) -> Result<()> {
        Err(crate::error::YaniaError::Unsupported(
            "the native desktop UI is implemented for macOS (AppKit) and Windows (Win32) only"
                .into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_node_name_strips_markdown_suffix() {
        assert_eq!(display_node_name("welcome.md"), "welcome");
        assert_eq!(display_node_name("README.MARKDOWN"), "README");
        assert_eq!(display_node_name("notes/today.MD"), "notes/today");
        assert_eq!(display_node_name("plain"), "plain");
        assert_eq!(display_node_name(".md"), ".md");
        assert_eq!(display_node_name("x.markdown.bak"), "x.markdown.bak");
    }

    #[test]
    fn child_page_dir_uses_group_or_file_stem() {
        assert_eq!(child_page_dir("group", "design"), "design");
        assert_eq!(child_page_dir("group", "/a/design/"), "a/design");
        assert_eq!(
            child_page_dir("file", "public/welcome.md"),
            "public/welcome"
        );
        assert_eq!(child_page_dir("file", "guide.MARKDOWN"), "guide");
        assert_eq!(child_page_dir("file", ".md"), ".md");
    }

    #[test]
    fn group_home_page_path_trims_slashes() {
        assert_eq!(group_home_page_path("design"), "design.md");
        assert_eq!(group_home_page_path("a/design"), "a/design.md");
        assert_eq!(group_home_page_path("/a/design/"), "a/design.md");
    }

    #[test]
    fn unix_time_formatting_respects_unit() {
        assert_eq!(format_unix_secs(0), "—");
        assert_eq!(format_unix_secs(1_700_000_000), "2023-11-14 22:13");
        // The same instant expressed in milliseconds must format identically.
        assert_eq!(
            format_unix_ms(1_700_000_000_000),
            format_unix_secs(1_700_000_000)
        );
        assert_eq!(format_unix_ms(1_700_000_000), "1970-01-20 16:13");
    }

    #[test]
    fn oauth_client_label_prefers_registered_name() {
        assert_eq!(
            oauth_client_label(Some("Cursor"), "abcdef0123456789"),
            "Cursor (abcdef01)"
        );
        assert_eq!(
            oauth_client_label(None, "abcdef0123456789"),
            "abcdef0123456789"
        );
    }
}
