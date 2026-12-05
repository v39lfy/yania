use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::chunker::{
    ChunkConfig, MarkdownChunk, format_embedding_input_with_title, parse_and_chunk,
};
use crate::config::VectorIndexKind;
use crate::embedder::Embedder;
use crate::error::{Result, YaniaError};
use crate::fs::{FileSystem, normalize_rel_path};
use crate::indexer::scanner::compute_reconcile_plan;
use crate::store::ChunkRecord;
use crate::store::LanceStore;
use crate::store::repo::{IndexManifest, IndexedChunkInfo, IndexedFileState};

const MICROBATCH_WINDOW: Duration = Duration::from_millis(100);
const MICROBATCH_MAX_PATHS: usize = 16;
const RECENT_VECTOR_CACHE_CAPACITY: usize = 1024;
const EMBED_BATCH_SIZE: usize = 32;

/// Summary of an indexing / reconciliation pass.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ReconcileStats {
    pub files_upserted: usize,
    pub files_deleted: usize,
    pub files_skipped_fast_path: usize,
    pub files_skipped_same_hash: usize,
    pub chunks_embedded: usize,
    pub chunks_reused: usize,
}

/// Live status snapshot exposed by `index_status` and `search_markdown`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexerStatus {
    pub fs_kind: String,
    pub root: String,
    pub db_path: String,
    pub model_name: String,
    pub indexed_files: usize,
    pub indexed_chunks: usize,
    pub indexing_in_progress: bool,
    pub watcher_active: bool,
    pub pending_events: usize,
    pub last_sync_ms: Option<i64>,
    pub last_optimize_ms: Option<i64>,
    pub commits_since_optimize: usize,
    pub total_chunks_embedded: u64,
    pub total_chunks_reused: u64,
}

/// Commands accepted by the Single-Writer [`IndexerActor`].
pub enum IndexerCommand {
    DirtyPath(String),
    RescanAll {
        reply: Option<oneshot::Sender<Result<ReconcileStats>>>,
    },
    ReindexPath {
        rel_path: String,
        reply: oneshot::Sender<Result<ReconcileStats>>,
    },
    Shutdown,
}

/// Bounded cache of recently deleted/seen `(chunk_hash -> vector)` entries so renaming or
/// moving a Markdown file reuses existing vectors with zero embedding cost.
pub struct RecentVectorCache {
    capacity: usize,
    map: HashMap<String, Vec<f32>>,
    order: VecDeque<String>,
}

impl RecentVectorCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn insert(&mut self, chunk_hash: String, vector: Vec<f32>) {
        if self.map.contains_key(&chunk_hash) {
            self.map.insert(chunk_hash, vector);
            return;
        }
        while self.map.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(chunk_hash.clone());
        self.map.insert(chunk_hash, vector);
    }

    pub fn extend_from_map(&mut self, entries: HashMap<String, Vec<f32>>) {
        for (k, v) in entries {
            self.insert(k, v);
        }
    }

    pub fn get(&self, chunk_hash: &str) -> Option<&Vec<f32>> {
        self.map.get(chunk_hash)
    }
}

/// Single-Writer Actor owning all LanceDB writes, chunk diffing, embedding batching, and compaction.
pub struct IndexerActor {
    fs: Arc<dyn FileSystem>,
    store: LanceStore,
    embedder: Arc<dyn Embedder>,
    chunk_cfg: ChunkConfig,
    manifest: IndexManifest,
    recent_vectors: RecentVectorCache,
    status: Arc<RwLock<IndexerStatus>>,
    commits_since_optimize: usize,
    last_commit_at: Option<Instant>,
    optimize_commit_threshold: usize,
    optimize_idle_duration: Duration,
    vector_index_min_rows: usize,
    vector_index_kind: VectorIndexKind,
}

impl IndexerActor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        fs: Arc<dyn FileSystem>,
        store: LanceStore,
        embedder: Arc<dyn Embedder>,
        chunk_cfg: ChunkConfig,
        manifest: IndexManifest,
        status: Arc<RwLock<IndexerStatus>>,
        optimize_commit_threshold: usize,
        optimize_idle_secs: u64,
        vector_index_min_rows: usize,
        vector_index_kind: VectorIndexKind,
    ) -> Self {
        let actor = Self {
            fs,
            store,
            embedder,
            chunk_cfg,
            manifest,
            recent_vectors: RecentVectorCache::new(RECENT_VECTOR_CACHE_CAPACITY),
            status,
            commits_since_optimize: 0,
            last_commit_at: None,
            optimize_commit_threshold: optimize_commit_threshold.max(1),
            optimize_idle_duration: Duration::from_secs(optimize_idle_secs.max(10)),
            vector_index_min_rows: vector_index_min_rows.max(1),
            vector_index_kind,
        };
        actor.refresh_status_counts(false);
        actor
    }

    /// Execute a full incremental reconciliation against the live [`FileSystem`].
    pub async fn run_full_reconcile(&mut self) -> Result<ReconcileStats> {
        self.set_in_progress(true);
        let result = self.run_full_reconcile_inner().await;
        self.refresh_status_counts(false);
        result
    }

    async fn run_full_reconcile_inner(&mut self) -> Result<ReconcileStats> {
        let plan = compute_reconcile_plan(self.fs.as_ref(), &self.manifest).await?;
        let mut stats = ReconcileStats {
            files_skipped_fast_path: plan.skipped_fast_path,
            files_skipped_same_hash: plan.skipped_same_hash,
            ..Default::default()
        };

        // Refresh metadata-only entries (content hash unchanged, mtime/size changed).
        for (rel_path, mtime_ns, file_size) in plan.metadata_only_updates {
            if let Err(err) = self
                .store
                .update_file_metadata(&rel_path, mtime_ns, file_size)
                .await
            {
                warn!(rel_path = %rel_path, error = %err, "failed to refresh scalar metadata");
            } else if let Some(entry) = self.manifest.get_mut(&rel_path) {
                entry.mtime_ns = mtime_ns;
                entry.file_size = file_size;
            }
        }

        // First cache vectors from files about to be deleted (handles offline renames/moves!).
        if !plan.to_delete.is_empty() {
            for rel_path in &plan.to_delete {
                if let Ok(old_vecs) = self.store.fetch_vectors_for_path(rel_path).await {
                    self.recent_vectors.extend_from_map(old_vecs);
                }
            }
            self.store.delete_paths(&plan.to_delete).await?;
            for rel_path in &plan.to_delete {
                self.manifest.remove(rel_path);
            }
            stats.files_deleted = plan.to_delete.len();
            self.record_commit();
        }

        // Upsert new/modified files in micro-batches so memory stays bounded and MCP queries
        // see incremental progress.
        for batch_paths in plan.to_upsert.chunks(MICROBATCH_MAX_PATHS) {
            let batch_stats = self.upsert_paths_batch(batch_paths).await?;
            stats.files_upserted += batch_stats.files_upserted;
            stats.files_deleted += batch_stats.files_deleted;
            stats.files_skipped_same_hash += batch_stats.files_skipped_same_hash;
            stats.chunks_embedded += batch_stats.chunks_embedded;
            stats.chunks_reused += batch_stats.chunks_reused;
        }

        self.mark_synced();
        self.maybe_optimize(false).await;
        info!(
            upserted = stats.files_upserted,
            deleted = stats.files_deleted,
            fast_skip = stats.files_skipped_fast_path,
            hash_skip = stats.files_skipped_same_hash,
            embedded = stats.chunks_embedded,
            reused = stats.chunks_reused,
            "reconciliation finished"
        );
        Ok(stats)
    }

    /// Run the Single-Writer event loop until `Shutdown` or channel close.
    pub async fn run_loop(mut self, mut rx: mpsc::Receiver<IndexerCommand>) {
        let mut idle_tick = tokio::time::interval(Duration::from_secs(30));
        idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                maybe_cmd = rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        debug!("indexer command channel closed; stopping actor");
                        break;
                    };

                    match cmd {
                        IndexerCommand::Shutdown => {
                            info!("indexer actor received shutdown signal");
                            break;
                        }
                        IndexerCommand::RescanAll { reply } => {
                            let res = self.run_full_reconcile().await;
                            if let Some(tx) = reply {
                                let _ = tx.send(res);
                            } else if let Err(err) = res {
                                warn!(error = %err, "background full rescan failed");
                            }
                        }
                        IndexerCommand::ReindexPath { rel_path, reply } => {
                            let res = match normalize_rel_path(&rel_path) {
                                Ok(norm) => self.process_dirty_paths(vec![norm]).await,
                                Err(err) => Err(err),
                            };
                            let _ = reply.send(res);
                        }
                        IndexerCommand::DirtyPath(first_path) => {
                            let mut dirty = BTreeSet::new();
                            dirty.insert(first_path);

                            let mut pending_rescan: Vec<Option<oneshot::Sender<Result<ReconcileStats>>>> = Vec::new();
                            let mut pending_reindex: Vec<(String, oneshot::Sender<Result<ReconcileStats>>)> = Vec::new();
                            let mut shutdown_after = false;

                            // Coalesce burst events within a short micro-batch window.
                            let deadline = tokio::time::Instant::now() + MICROBATCH_WINDOW;
                            while dirty.len() < MICROBATCH_MAX_PATHS {
                                match tokio::time::timeout_at(deadline, rx.recv()).await {
                                    Ok(Some(IndexerCommand::DirtyPath(p))) => {
                                        dirty.insert(p);
                                    }
                                    Ok(Some(IndexerCommand::RescanAll { reply })) => {
                                        pending_rescan.push(reply);
                                        break;
                                    }
                                    Ok(Some(IndexerCommand::ReindexPath { rel_path, reply })) => {
                                        pending_reindex.push((rel_path, reply));
                                        break;
                                    }
                                    Ok(Some(IndexerCommand::Shutdown)) => {
                                        shutdown_after = true;
                                        break;
                                    }
                                    Ok(None) => {
                                        shutdown_after = true;
                                        break;
                                    }
                                    Err(_) => break, // micro-batch window elapsed
                                }
                            }

                            let paths: Vec<String> = dirty.into_iter().collect();
                            if let Err(err) = self.process_dirty_paths(paths).await {
                                warn!(error = %err, "failed to process dirty path micro-batch");
                            }

                            for (rel_path, reply) in pending_reindex {
                                let res = match normalize_rel_path(&rel_path) {
                                    Ok(norm) => self.process_dirty_paths(vec![norm]).await,
                                    Err(err) => Err(err),
                                };
                                let _ = reply.send(res);
                            }

                            if !pending_rescan.is_empty() {
                                let res = self.run_full_reconcile().await;
                                for maybe_tx in pending_rescan {
                                    if let Some(tx) = maybe_tx {
                                        let _ = tx.send(match &res {
                                            Ok(s) => Ok(s.clone()),
                                            Err(e) => Err(YaniaError::Internal(e.to_string())),
                                        });
                                    }
                                }
                            }

                            if shutdown_after {
                                info!("indexer actor drained final micro-batch before shutdown");
                                break;
                            }
                        }
                    }
                }
                _ = idle_tick.tick() => {
                    self.maybe_optimize(true).await;
                }
            }
        }

        // Flush a final optimize if there were significant uncommitted compactions? Keep shutdown fast.
        if let Ok(mut st) = self.status.write() {
            st.watcher_active = false;
            st.indexing_in_progress = false;
        }
    }

    /// Reconcile a set of dirty path hints against live `FileSystem::stat`.
    ///
    /// Never trusts OS event semantics (Create/Modify/Rename/Delete) — always resolves
    /// truth via `fs.stat(path)`, supporting atomic editor saves, moves, and subtree deletion.
    pub async fn process_dirty_paths(&mut self, paths: Vec<String>) -> Result<ReconcileStats> {
        if paths.is_empty() {
            return Ok(ReconcileStats::default());
        }

        self.set_in_progress(true);
        let result = self.process_dirty_paths_inner(paths).await;
        self.refresh_status_counts(false);
        result
    }

    async fn process_dirty_paths_inner(&mut self, paths: Vec<String>) -> Result<ReconcileStats> {
        let mut to_upsert: BTreeSet<String> = BTreeSet::new();
        let mut to_delete: BTreeSet<String> = BTreeSet::new();

        for raw in paths {
            let Ok(rel_path) = normalize_rel_path(&raw) else {
                continue;
            };

            match self.fs.stat(&rel_path).await {
                Ok(Some(_meta)) => {
                    to_upsert.insert(rel_path);
                }
                Ok(None) | Err(YaniaError::NotFound(_)) => {
                    // Exact file removal?
                    if self.manifest.contains_key(&rel_path) {
                        to_delete.insert(rel_path.clone());
                    }
                    // Whole directory removed or moved out? Clean up all indexed descendants.
                    let prefix = format!("{rel_path}/");
                    for existing in self.manifest.keys() {
                        if existing.starts_with(&prefix) {
                            to_delete.insert(existing.clone());
                        }
                    }
                }
                Err(YaniaError::PathOutOfBounds(_)) => {
                    if self.manifest.contains_key(&rel_path) {
                        to_delete.insert(rel_path);
                    }
                }
                Err(err) => {
                    warn!(rel_path = %rel_path, error = %err, "stat failed for dirty path");
                }
            }
        }

        // Remove any path that exists from delete set.
        for p in &to_upsert {
            to_delete.remove(p);
        }

        let mut stats = ReconcileStats::default();

        // Delete FIRST and cache their vectors in RecentVectorCache so same-batch renames/moves
        // reuse 100% of chunk embeddings with zero inference.
        if !to_delete.is_empty() {
            let delete_vec: Vec<String> = to_delete.into_iter().collect();
            for rel_path in &delete_vec {
                if let Ok(old_vecs) = self.store.fetch_vectors_for_path(rel_path).await {
                    self.recent_vectors.extend_from_map(old_vecs);
                }
            }
            self.store.delete_paths(&delete_vec).await?;
            for rel_path in &delete_vec {
                self.manifest.remove(rel_path);
            }
            stats.files_deleted = delete_vec.len();
            self.record_commit();
        }

        if !to_upsert.is_empty() {
            let upsert_vec: Vec<String> = to_upsert.into_iter().collect();
            let up_stats = self.upsert_paths_batch(&upsert_vec).await?;
            stats.files_upserted += up_stats.files_upserted;
            stats.files_deleted += up_stats.files_deleted;
            stats.files_skipped_same_hash += up_stats.files_skipped_same_hash;
            stats.chunks_embedded += up_stats.chunks_embedded;
            stats.chunks_reused += up_stats.chunks_reused;
        }

        self.mark_synced();
        self.maybe_optimize(false).await;
        Ok(stats)
    }

    /// Upsert a micro-batch of existing Markdown paths using Chunk-level Diff + vector reuse.
    async fn upsert_paths_batch(&mut self, paths: &[String]) -> Result<ReconcileStats> {
        struct PendingFile {
            rel_path: String,
            file_hash: String,
            mtime_ns: i64,
            file_size: i64,
            title: Option<String>,
            tags: String,
            chunks: Vec<MarkdownChunk>,
            /// Indexed by chunk position: Some(vec) if reused, None if needs embedding.
            resolved_vectors: Vec<Option<Vec<f32>>>,
        }

        let mut stats = ReconcileStats::default();
        let mut pending_files: Vec<PendingFile> = Vec::new();
        let mut paths_to_delete_in_db: Vec<String> = Vec::new();
        let mut embed_texts: Vec<String> = Vec::new();
        let mut embed_targets: Vec<(usize, usize)> = Vec::new(); // (file_idx, chunk_pos)

        for rel_path in paths {
            let meta = match self.fs.stat(rel_path).await? {
                Some(m) => m,
                None => {
                    if self.manifest.contains_key(rel_path) {
                        if let Ok(old_vecs) = self.store.fetch_vectors_for_path(rel_path).await {
                            self.recent_vectors.extend_from_map(old_vecs);
                        }
                        paths_to_delete_in_db.push(rel_path.clone());
                        self.manifest.remove(rel_path);
                        stats.files_deleted += 1;
                    }
                    continue;
                }
            };

            let bytes = match self.fs.read_bytes(rel_path).await {
                Ok(b) => b,
                Err(YaniaError::NotFound(_)) => continue,
                Err(err) => {
                    warn!(rel_path = %rel_path, error = %err, "failed to read file bytes");
                    continue;
                }
            };

            let file_hash = blake3::hash(&bytes).to_hex().to_string();

            if let Some(existing) = self.manifest.get(rel_path) {
                if existing.file_hash == file_hash {
                    stats.files_skipped_same_hash += 1;
                    if existing.mtime_ns != meta.mtime_ns || existing.file_size != meta.file_size {
                        if self
                            .store
                            .update_file_metadata(rel_path, meta.mtime_ns, meta.file_size)
                            .await
                            .is_ok()
                        {
                            if let Some(m) = self.manifest.get_mut(rel_path) {
                                m.mtime_ns = meta.mtime_ns;
                                m.file_size = meta.file_size;
                            }
                        }
                    }
                    continue;
                }
            }

            let text = match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(e) => String::from_utf8_lossy(&e.into_bytes()).into_owned(),
            };

            let parsed = parse_and_chunk(&text, self.chunk_cfg);
            let existed_in_db = self.manifest.contains_key(rel_path);
            let old_vectors = if existed_in_db {
                self.store.fetch_vectors_for_path(rel_path).await?
            } else {
                HashMap::new()
            };

            if existed_in_db {
                paths_to_delete_in_db.push(rel_path.clone());
            }

            // If file became completely empty, simply delete its old chunks.
            if parsed.chunks.is_empty() {
                if existed_in_db {
                    self.recent_vectors.extend_from_map(old_vectors);
                    self.manifest.remove(rel_path);
                    stats.files_deleted += 1;
                }
                continue;
            }

            let file_idx = pending_files.len();
            let mut resolved_vectors = Vec::with_capacity(parsed.chunks.len());

            for (chunk_pos, chunk) in parsed.chunks.iter().enumerate() {
                if let Some(vec) = old_vectors
                    .get(&chunk.chunk_hash)
                    .or_else(|| self.recent_vectors.get(&chunk.chunk_hash))
                {
                    resolved_vectors.push(Some(vec.clone()));
                    stats.chunks_reused += 1;
                } else {
                    resolved_vectors.push(None);
                    embed_texts.push(format_embedding_input_with_title(
                        rel_path,
                        parsed.title.as_deref(),
                        &chunk.heading_path,
                        &chunk.content,
                    ));
                    embed_targets.push((file_idx, chunk_pos));
                }
            }

            // Preserve any un-reused old vectors in RecentVectorCache in case another file in the
            // same or upcoming batch absorbed those sections.
            if !old_vectors.is_empty() {
                self.recent_vectors.extend_from_map(old_vectors);
            }

            pending_files.push(PendingFile {
                rel_path: rel_path.clone(),
                file_hash,
                mtime_ns: meta.mtime_ns,
                file_size: meta.file_size,
                title: parsed.title,
                tags: parsed.tags.join(","),
                chunks: parsed.chunks,
                resolved_vectors,
            });
        }

        // Batch-embed only the truly new/modified chunks.
        if !embed_texts.is_empty() {
            let mut all_new_vecs = Vec::with_capacity(embed_texts.len());
            for slice in embed_texts.chunks(EMBED_BATCH_SIZE) {
                let vecs = self.embedder.embed_batch(slice).await?;
                all_new_vecs.extend(vecs);
            }
            if all_new_vecs.len() != embed_targets.len() {
                return Err(YaniaError::Embedder(format!(
                    "expected {} embeddings, got {}",
                    embed_targets.len(),
                    all_new_vecs.len()
                )));
            }
            for ((file_idx, chunk_pos), vec) in embed_targets.into_iter().zip(all_new_vecs) {
                let hash = pending_files[file_idx].chunks[chunk_pos].chunk_hash.clone();
                self.recent_vectors.insert(hash, vec.clone());
                pending_files[file_idx].resolved_vectors[chunk_pos] = Some(vec);
                stats.chunks_embedded += 1;
            }
        }

        let now_ms = current_unix_ms();
        let mut new_records: Vec<ChunkRecord> = Vec::new();
        let mut new_manifest_entries: Vec<IndexedFileState> =
            Vec::with_capacity(pending_files.len());

        for pf in pending_files {
            let mut chunk_infos = Vec::with_capacity(pf.chunks.len());
            let chunk_hashes: Vec<String> =
                pf.chunks.iter().map(|c| c.chunk_hash.clone()).collect();
            let total_chunks = chunk_hashes.len();
            for (idx, (chunk, maybe_vec)) in pf
                .chunks
                .into_iter()
                .zip(pf.resolved_vectors.into_iter())
                .enumerate()
            {
                let vector = maybe_vec.ok_or_else(|| {
                    YaniaError::Internal(format!(
                        "missing resolved vector for {}#{}",
                        pf.rel_path, chunk.chunk_index
                    ))
                })?;
                let prev_chunk_hash = if idx > 0 {
                    Some(chunk_hashes[idx - 1].clone())
                } else {
                    None
                };
                let next_chunk_hash = if idx + 1 < total_chunks {
                    Some(chunk_hashes[idx + 1].clone())
                } else {
                    None
                };
                let short_hash = &chunk.chunk_hash[..12.min(chunk.chunk_hash.len())];
                let chunk_id = format!("{}#{}:{}", pf.rel_path, chunk.chunk_index, short_hash);
                chunk_infos.push(IndexedChunkInfo {
                    chunk_id: chunk_id.clone(),
                    chunk_index: chunk.chunk_index,
                    chunk_hash: chunk.chunk_hash.clone(),
                });
                new_records.push(ChunkRecord {
                    chunk_id,
                    rel_path: pf.rel_path.clone(),
                    file_hash: pf.file_hash.clone(),
                    mtime_ns: pf.mtime_ns,
                    file_size: pf.file_size,
                    chunk_index: chunk.chunk_index,
                    chunk_hash: chunk.chunk_hash,
                    prev_chunk_hash,
                    next_chunk_hash,
                    title: pf.title.clone(),
                    heading_path: chunk.heading_path,
                    tags: pf.tags.clone(),
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    content: chunk.content,
                    updated_at: now_ms,
                    vector,
                });
            }

            new_manifest_entries.push(IndexedFileState {
                rel_path: pf.rel_path,
                file_hash: pf.file_hash,
                mtime_ns: pf.mtime_ns,
                file_size: pf.file_size,
                chunks: chunk_infos,
            });
        }

        if !paths_to_delete_in_db.is_empty() || !new_records.is_empty() {
            self.store
                .replace_files_batch(&paths_to_delete_in_db, &new_records)
                .await?;
            stats.files_upserted = new_manifest_entries.len();
            for entry in new_manifest_entries {
                self.manifest.insert(entry.rel_path.clone(), entry);
            }
            self.record_commit();
        }

        if let Ok(mut st) = self.status.write() {
            st.total_chunks_embedded += stats.chunks_embedded as u64;
            st.total_chunks_reused += stats.chunks_reused as u64;
        }

        Ok(stats)
    }

    fn record_commit(&mut self) {
        self.commits_since_optimize += 1;
        self.last_commit_at = Some(Instant::now());
        if let Ok(mut st) = self.status.write() {
            st.commits_since_optimize = self.commits_since_optimize;
        }
    }

    async fn maybe_optimize(&mut self, idle_check: bool) {
        if self.commits_since_optimize == 0 {
            return;
        }

        let hit_threshold = self.commits_since_optimize >= self.optimize_commit_threshold;
        let hit_idle = idle_check
            && self
                .last_commit_at
                .is_some_and(|t| t.elapsed() >= self.optimize_idle_duration);

        if hit_threshold || hit_idle {
            match self.store.optimize_all().await {
                Ok(()) => {
                    self.commits_since_optimize = 0;
                    self.last_commit_at = None;
                    if let Ok(mut st) = self.status.write() {
                        st.commits_since_optimize = 0;
                        st.last_optimize_ms = Some(current_unix_ms());
                    }
                    // Build the ANN index right after compaction: fragments are merged, so
                    // training sees the corpus in its cleanest state. No-op unless the row
                    // count has crossed the threshold and no index exists yet.
                    if let Err(err) = self
                        .store
                        .ensure_vector_index(self.vector_index_min_rows, self.vector_index_kind)
                        .await
                    {
                        warn!(error = %err, "failed to build ANN vector index");
                    }
                }
                Err(err) => {
                    warn!(error = %err, "automatic LanceDB optimize failed");
                }
            }
        }
    }

    fn set_in_progress(&self, active: bool) {
        if let Ok(mut st) = self.status.write() {
            st.indexing_in_progress = active;
        }
    }

    fn mark_synced(&self) {
        if let Ok(mut st) = self.status.write() {
            st.last_sync_ms = Some(current_unix_ms());
        }
    }

    fn refresh_status_counts(&self, in_progress: bool) {
        let indexed_files = self.manifest.len();
        let indexed_chunks: usize = self.manifest.values().map(|f| f.chunks.len()).sum();
        if let Ok(mut st) = self.status.write() {
            st.indexed_files = indexed_files;
            st.indexed_chunks = indexed_chunks;
            st.indexing_in_progress = in_progress;
            st.commits_since_optimize = self.commits_since_optimize;
        }
    }
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}
