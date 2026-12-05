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
/// the event loop.
pub fn run_native_app(initial_config: YaniaConfig) -> Result<()> {
    platform::run_native_app(initial_config)
}

/// Shared controller/bootstrap pieces used by each platform entry point.
#[allow(dead_code)]
pub(crate) struct Background {
    pub runtime: tokio::runtime::Runtime,
    pub commands: mpsc::Sender<UiCommand>,
    pub queue: Arc<EventQueue>,
    pub notifier: UiNotifier,
}

pub(crate) fn spawn_background(initial_config: YaniaConfig) -> Result<Background> {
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
    );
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

    pub fn run_native_app(_initial_config: YaniaConfig) -> Result<()> {
        Err(crate::error::YaniaError::Unsupported(
            "the native desktop UI is implemented for macOS (AppKit) and Windows (Win32) only"
                .into(),
        ))
    }
}
