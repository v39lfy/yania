pub mod scanner;
pub mod worker;

use std::sync::{Arc, RwLock};

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::chunker::ChunkConfig;
use crate::config::YaniaConfig;
use crate::embedder::Embedder;
use crate::error::{Result, YaniaError};
use crate::fs::{FileSystem, FsEvent, WatchHandle};
use crate::indexer::worker::{IndexerActor, IndexerCommand, IndexerStatus, ReconcileStats};
use crate::store::LanceStore;

const COMMAND_CHANNEL_CAPACITY: usize = 512;
const FS_EVENT_CHANNEL_CAPACITY: usize = 512;

/// Cloneable handle used by MCP tools and CLI to query status, trigger reindex, or stop the engine.
#[derive(Clone)]
pub struct IndexerHandle {
    cmd_tx: mpsc::Sender<IndexerCommand>,
    status: Arc<RwLock<IndexerStatus>>,
}

impl IndexerHandle {
    pub fn status(&self) -> IndexerStatus {
        let mut st = self
            .status
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone());
        st.pending_events = COMMAND_CHANNEL_CAPACITY.saturating_sub(self.cmd_tx.capacity());
        st
    }

    pub async fn trigger_reindex(&self, rel_path: Option<String>) -> Result<ReconcileStats> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let cmd = match rel_path {
            Some(path) => IndexerCommand::ReindexPath {
                rel_path: path,
                reply: reply_tx,
            },
            None => IndexerCommand::RescanAll {
                reply: Some(reply_tx),
            },
        };
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| YaniaError::ActorClosed)?;
        reply_rx.await.map_err(|_| YaniaError::ActorClosed)?
    }

    pub async fn request_shutdown(&self) {
        let _ = self.cmd_tx.send(IndexerCommand::Shutdown).await;
    }
}

/// Running background indexing service (watcher + forwarder + Single-Writer actor).
pub struct RunningIndexer {
    pub handle: IndexerHandle,
    watch_handle: Option<Box<dyn WatchHandle>>,
    forwarder_task: Option<JoinHandle<()>>,
    actor_task: JoinHandle<()>,
}

impl RunningIndexer {
    /// Gracefully shut down: stop receiving new FS events first, then let the Single-Writer
    /// actor finish its current micro-batch commit before returning.
    pub async fn shutdown(mut self) {
        // 1. Drop watcher handle so no further FS events are produced.
        drop(self.watch_handle.take());
        // 2. Wait for forwarder to exit once fs_rx closes.
        if let Some(fwd) = self.forwarder_task.take() {
            let _ = fwd.await;
        }
        // 3. Tell actor to stop after draining current work.
        self.handle.request_shutdown().await;
        let _ = self.actor_task.await;
    }
}

/// Start the live incremental indexing engine with **Zero Startup Gap**:
/// 1. Start `FileSystem::watch()` first (events buffer in bounded channel).
/// 2. Load Manifest from LanceDB.
/// 3. Run initial startup reconciliation.
/// 4. Hand off to background `IndexerActor` to drain buffered + live events.
pub async fn start_live_indexer(
    fs: Arc<dyn FileSystem>,
    store: LanceStore,
    embedder: Arc<dyn Embedder>,
    cfg: &YaniaConfig,
) -> Result<(RunningIndexer, ReconcileStats)> {
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
    let (fs_tx, mut fs_rx) = mpsc::channel(FS_EVENT_CHANNEL_CAPACITY);

    // Step 1: Start watcher BEFORE initial scan so zero changes are missed during startup.
    let watch_handle = fs.watch(fs_tx)?;
    info!(fs_kind = fs.kind(), root = %fs.display_root(), "started filesystem watcher");

    // Step 2: Load single-source-of-truth Manifest from LanceDB.
    let manifest = store.load_manifest().await?;

    let status = Arc::new(RwLock::new(IndexerStatus {
        fs_kind: fs.kind().to_string(),
        root: fs.display_root(),
        db_path: store.db_path().to_string_lossy().into_owned(),
        model_name: embedder.model_name().to_string(),
        indexed_files: manifest.len(),
        indexed_chunks: manifest.values().map(|f| f.chunks.len()).sum(),
        indexing_in_progress: true,
        watcher_active: true,
        pending_events: 0,
        last_sync_ms: None,
        last_optimize_ms: None,
        commits_since_optimize: 0,
        total_chunks_embedded: 0,
        total_chunks_reused: 0,
    }));

    let chunk_cfg = ChunkConfig {
        max_chunk_chars: cfg.max_chunk_chars,
        overlap_chars: cfg.overlap_chars,
    };

    let mut actor = IndexerActor::new(
        Arc::clone(&fs),
        store,
        embedder,
        chunk_cfg,
        manifest,
        Arc::clone(&status),
        cfg.optimize_commit_threshold,
        cfg.optimize_idle_secs,
        cfg.vector_index_min_rows,
        cfg.vector_index_kind,
    );

    // Step 3: Startup reconciliation while watcher buffers any concurrent edits.
    let initial_stats = actor.run_full_reconcile().await?;

    // Step 4: Forward buffered + live FS events into the Single-Writer actor.
    let fwd_tx = cmd_tx.clone();
    let forwarder_task = tokio::spawn(async move {
        while let Some(ev) = fs_rx.recv().await {
            let cmd = match ev {
                FsEvent::DirtyPath(p) => IndexerCommand::DirtyPath(p),
                FsEvent::RescanAll => IndexerCommand::RescanAll { reply: None },
            };
            if fwd_tx.send(cmd).await.is_err() {
                warn!("indexer command channel closed; stopping fs event forwarder");
                break;
            }
        }
    });

    let actor_task = tokio::spawn(actor.run_loop(cmd_rx));

    let handle = IndexerHandle { cmd_tx, status };
    let running = RunningIndexer {
        handle,
        watch_handle: Some(watch_handle),
        forwarder_task: Some(forwarder_task),
        actor_task,
    };

    Ok((running, initial_stats))
}

/// Run a single one-shot incremental reconciliation and return immediately (used by `yania index`).
pub async fn run_one_shot_index(
    fs: Arc<dyn FileSystem>,
    store: LanceStore,
    embedder: Arc<dyn Embedder>,
    cfg: &YaniaConfig,
) -> Result<ReconcileStats> {
    let manifest = store.load_manifest().await?;
    let status = Arc::new(RwLock::new(IndexerStatus {
        fs_kind: fs.kind().to_string(),
        root: fs.display_root(),
        db_path: store.db_path().to_string_lossy().into_owned(),
        model_name: embedder.model_name().to_string(),
        indexed_files: manifest.len(),
        indexed_chunks: manifest.values().map(|f| f.chunks.len()).sum(),
        indexing_in_progress: true,
        watcher_active: false,
        pending_events: 0,
        last_sync_ms: None,
        last_optimize_ms: None,
        commits_since_optimize: 0,
        total_chunks_embedded: 0,
        total_chunks_reused: 0,
    }));

    let chunk_cfg = ChunkConfig {
        max_chunk_chars: cfg.max_chunk_chars,
        overlap_chars: cfg.overlap_chars,
    };

    let mut actor = IndexerActor::new(
        fs,
        store,
        embedder,
        chunk_cfg,
        manifest,
        status,
        cfg.optimize_commit_threshold,
        cfg.optimize_idle_secs,
        cfg.vector_index_min_rows,
        cfg.vector_index_kind,
    );

    actor.run_full_reconcile().await
}
