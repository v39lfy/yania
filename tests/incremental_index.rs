//! Integration tests for the incremental indexing engine.
//!
//! These use a deterministic hash-based [`Embedder`] instead of real ONNX inference so the
//! tests can assert *exactly* how many chunks were embedded vs. reused, and run offline.

// An embedder variant must exist for `YaniaConfig` to be constructible at all.
#![cfg(any(feature = "local-embedder", feature = "remote-embedder"))]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use tempfile::TempDir;
use yania::chunker::{ChunkConfig, format_embedding_input, parse_and_chunk};
use yania::config::{EmbedderConfig, VectorIndexKind, YaniaConfig};
use yania::embedder::Embedder;
use yania::error::Result;
use yania::fs::{FileSystem, LocalFileSystem};
use yania::indexer::worker::ReconcileStats;
use yania::indexer::{run_one_shot_index, start_live_indexer};
use yania::store::LanceStore;

const DIM: usize = 8;

// The indexing engine is embedder-agnostic and these tests inject their own `Embedder`,
// so `YaniaConfig::embedder` is only a placeholder. Use whichever variant this build has.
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

/// Deterministic stand-in for the ONNX embedder: counts inference calls and derives
/// stable unit vectors from the input text, so identical text yields identical vectors.
struct HashEmbedder {
    calls: Arc<AtomicUsize>,
    texts_embedded: Arc<AtomicUsize>,
}

impl HashEmbedder {
    fn new() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            texts_embedded: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl Embedder for HashEmbedder {
    fn model_name(&self) -> &str {
        "test-hash-embedder"
    }

    fn dim(&self) -> usize {
        DIM
    }

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.texts_embedded.fetch_add(texts.len(), Ordering::SeqCst);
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

struct Fixture {
    _root_dir: TempDir,
    _db_dir: TempDir,
    root: PathBuf,
    cfg: YaniaConfig,
    fs: Arc<dyn FileSystem>,
    store: LanceStore,
}

impl Fixture {
    async fn new() -> Self {
        let root_dir = TempDir::new().unwrap();
        let db_dir = TempDir::new().unwrap();
        let root = root_dir.path().to_path_buf();
        let db_path = db_dir.path().join("lancedb");

        let fs = Arc::new(LocalFileSystem::new(&root, 100).unwrap());
        let store = LanceStore::open(&db_path, DIM).await.unwrap();
        let mut cfg = YaniaConfig::with_defaults(
            root.clone(),
            db_dir.path().to_path_buf(),
            placeholder_embedder_config(),
        );
        cfg.db_path = db_path;
        cfg.debounce_ms = 100;

        Self {
            _root_dir: root_dir,
            _db_dir: db_dir,
            root,
            cfg,
            fs,
            store,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    /// Simulate a fresh process: reload the manifest from LanceDB and reconcile once.
    async fn reconcile(&self, embedder: &Arc<HashEmbedder>) -> ReconcileStats {
        run_one_shot_index(
            Arc::clone(&self.fs),
            self.store.clone(),
            Arc::clone(&embedder) as Arc<dyn Embedder>,
            &self.cfg,
        )
        .await
        .unwrap()
    }
}

fn three_section_doc(last_section: &str) -> String {
    format!(
        "# Guide\n\nIntro paragraph about indexing.\n\n## Engine\n\nDetails about the watcher.\n\n## Diff\n\n{last_section}\n"
    )
}

#[tokio::test]
async fn new_files_are_indexed_and_unchanged_files_hit_fast_path() {
    let fx = Fixture::new().await;
    fx.write("a.md", "# A\n\nAlpha content.\n");
    fx.write("notes/b.markdown", "# B\n\nBeta content.\n");

    let embedder = Arc::new(HashEmbedder::new());
    let first = fx.reconcile(&embedder).await;
    assert_eq!(first.files_upserted, 2);
    assert!(first.chunks_embedded >= 2);
    assert_eq!(fx.store.count_rows().await.unwrap(), first.chunks_embedded);

    // Second pass with no disk changes: mtime+size fast path must skip both files entirely.
    let second = fx.reconcile(&embedder).await;
    assert_eq!(second.files_upserted, 0);
    assert_eq!(second.files_deleted, 0);
    assert_eq!(second.files_skipped_fast_path, 2);
    assert_eq!(second.chunks_embedded, 0);
}

#[tokio::test]
async fn partial_edit_reuses_unchanged_chunk_vectors() {
    let fx = Fixture::new().await;
    fx.write("doc.md", &three_section_doc("Original tail section."));

    let embedder = Arc::new(HashEmbedder::new());
    let first = fx.reconcile(&embedder).await;
    assert_eq!(first.files_upserted, 1);
    let total_chunks = first.chunks_embedded;
    assert!(
        total_chunks >= 3,
        "expected >= 3 chunks, got {total_chunks}"
    );

    // Change only the last section.
    fx.write("doc.md", &three_section_doc("Rewritten tail section."));
    let second = fx.reconcile(&embedder).await;

    assert_eq!(second.files_upserted, 1);
    assert_eq!(
        second.chunks_embedded, 1,
        "only the edited chunk should be embedded"
    );
    assert_eq!(second.chunks_reused, total_chunks - 1);
    assert_eq!(fx.store.count_rows().await.unwrap(), total_chunks);
}

#[tokio::test]
async fn touch_without_content_change_only_refreshes_metadata() {
    let fx = Fixture::new().await;
    fx.write("doc.md", "# T\n\nStable content.\n");

    let embedder = Arc::new(HashEmbedder::new());
    fx.reconcile(&embedder).await;
    let before = embedder.texts_embedded.load(Ordering::SeqCst);

    // Bump mtime without touching bytes (like `touch` or `git checkout`).
    let path = fx.root.join("doc.md");
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    drop(file);

    let second = fx.reconcile(&embedder).await;
    assert_eq!(second.files_skipped_same_hash, 1);
    assert_eq!(second.files_upserted, 0);
    assert_eq!(second.chunks_embedded, 0);
    assert_eq!(embedder.texts_embedded.load(Ordering::SeqCst), before);
}

#[tokio::test]
async fn atomic_save_via_temp_rename_updates_content() {
    let fx = Fixture::new().await;
    fx.write("doc.md", "# Atomic\n\nBefore save.\n");

    let embedder = Arc::new(HashEmbedder::new());
    fx.reconcile(&embedder).await;

    // Editor-style atomic save: write a temp file, then rename over the target.
    let tmp = fx.root.join("doc.md.tmp");
    std::fs::write(&tmp, "# Atomic\n\nAfter save.\n").unwrap();
    std::fs::rename(&tmp, fx.root.join("doc.md")).unwrap();

    let second = fx.reconcile(&embedder).await;
    assert_eq!(second.files_upserted, 1);

    let manifest = fx.store.load_manifest().await.unwrap();
    let state = manifest.get("doc.md").expect("doc.md still indexed");
    let expected_hash = blake3::hash(b"# Atomic\n\nAfter save.\n")
        .to_hex()
        .to_string();
    assert_eq!(state.file_hash, expected_hash);
    // The temp file must never have been indexed.
    assert!(!manifest.contains_key("doc.md.tmp"));
}

#[tokio::test]
async fn rename_reuses_vectors_with_zero_embedding() {
    let fx = Fixture::new().await;
    fx.write("old.md", &three_section_doc("Tail."));

    let embedder = Arc::new(HashEmbedder::new());
    let first = fx.reconcile(&embedder).await;
    let total_chunks = first.chunks_embedded;
    let calls_before = embedder.calls.load(Ordering::SeqCst);

    std::fs::create_dir_all(fx.root.join("moved")).unwrap();
    std::fs::rename(fx.root.join("old.md"), fx.root.join("moved/new.md")).unwrap();

    let second = fx.reconcile(&embedder).await;
    assert_eq!(second.files_deleted, 1);
    assert_eq!(second.files_upserted, 1);
    assert_eq!(second.chunks_reused, total_chunks);
    assert_eq!(second.chunks_embedded, 0, "rename must not re-embed");
    assert_eq!(
        embedder.calls.load(Ordering::SeqCst),
        calls_before,
        "no inference call should happen for a pure rename"
    );

    let manifest = fx.store.load_manifest().await.unwrap();
    assert!(!manifest.contains_key("old.md"));
    assert!(manifest.contains_key("moved/new.md"));
}

#[tokio::test]
async fn deleting_file_removes_its_chunks() {
    let fx = Fixture::new().await;
    fx.write("gone.md", "# Gone\n\nWill be deleted.\n");
    fx.write("stays.md", "# Stays\n\nKept.\n");

    let embedder = Arc::new(HashEmbedder::new());
    fx.reconcile(&embedder).await;
    let rows_before = fx.store.count_rows().await.unwrap();

    std::fs::remove_file(fx.root.join("gone.md")).unwrap();
    let second = fx.reconcile(&embedder).await;

    assert_eq!(second.files_deleted, 1);
    let manifest = fx.store.load_manifest().await.unwrap();
    assert!(!manifest.contains_key("gone.md"));
    assert!(manifest.contains_key("stays.md"));
    assert!(fx.store.count_rows().await.unwrap() < rows_before);
}

#[tokio::test]
async fn deleting_directory_prunes_all_descendants() {
    let fx = Fixture::new().await;
    fx.write("notes/a.md", "# A\n\nNested one.\n");
    fx.write("notes/sub/b.md", "# B\n\nNested two.\n");
    fx.write("top.md", "# Top\n\nOutside the removed tree.\n");

    let embedder = Arc::new(HashEmbedder::new());
    fx.reconcile(&embedder).await;

    std::fs::remove_dir_all(fx.root.join("notes")).unwrap();
    let second = fx.reconcile(&embedder).await;

    assert_eq!(second.files_deleted, 2);
    let manifest = fx.store.load_manifest().await.unwrap();
    assert_eq!(manifest.len(), 1);
    assert!(manifest.contains_key("top.md"));
}

#[tokio::test]
async fn offline_changes_are_reconciled_on_restart() {
    let fx = Fixture::new().await;
    fx.write("edit.md", &three_section_doc("v1"));
    fx.write("delete.md", "# D\n\nOffline delete.\n");

    let embedder = Arc::new(HashEmbedder::new());
    fx.reconcile(&embedder).await;

    // Changes made while "the process was offline".
    fx.write("edit.md", &three_section_doc("v2"));
    std::fs::remove_file(fx.root.join("delete.md")).unwrap();
    fx.write("added.md", "# New\n\nCreated offline.\n");
    std::fs::rename(fx.root.join("edit.md"), fx.root.join("renamed.md")).unwrap();

    let second = fx.reconcile(&embedder).await;
    assert_eq!(second.files_deleted, 2, "delete.md + edit.md (moved away)");
    assert_eq!(second.files_upserted, 2, "added.md + renamed.md");

    let manifest = fx.store.load_manifest().await.unwrap();
    let mut paths: Vec<&str> = manifest.keys().map(String::as_str).collect();
    paths.sort_unstable();
    assert_eq!(paths, vec!["added.md", "renamed.md"]);
}

#[tokio::test]
async fn vector_search_returns_relevant_chunk_with_line_range() {
    let fx = Fixture::new().await;
    let alpha_text = "# Alpha\n\nThe debounce window merges editor writes.\n";
    fx.write("alpha.md", alpha_text);
    fx.write("beta.md", "# Beta\n\nTotally unrelated cooking recipe.\n");

    let embedder = Arc::new(HashEmbedder::new());
    fx.reconcile(&embedder).await;

    // The hash embedder yields pseudo-random vectors, so the query must reproduce the exact
    // embedding input used at index time to guarantee a distance-0 match.
    let doc = parse_and_chunk(alpha_text, ChunkConfig::default());
    let chunk = &doc.chunks[0];
    let input = format_embedding_input("alpha.md", &chunk.heading_path, &chunk.content);
    let qvec = embedder.embed_query(&input).await.unwrap();

    let hits = fx.store.search_vector(&qvec, 3, None).await.unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].rel_path, "alpha.md");
    assert_eq!(hits[0].heading_path, "Alpha");
    assert!(hits[0].start_line >= 1 && hits[0].end_line >= hits[0].start_line);

    // Path prefix filter must exclude the other file.
    let filtered = fx
        .store
        .search_vector(&qvec, 5, Some("beta"))
        .await
        .unwrap();
    assert!(filtered.iter().all(|h| h.rel_path.starts_with("beta")));
}

#[tokio::test]
async fn live_watcher_indexes_create_modify_and_delete() {
    let fx = Fixture::new().await;
    let embedder = Arc::new(HashEmbedder::new());

    let (running, _initial) = start_live_indexer(
        Arc::clone(&fx.fs),
        fx.store.clone(),
        Arc::clone(&embedder) as Arc<dyn Embedder>,
        &fx.cfg,
    )
    .await
    .unwrap();

    // Create.
    fx.write("live.md", "# Live\n\nFirst version.\n");
    wait_until(&fx.store, "live.md", true).await;

    // Modify (partial edit).
    fx.write("live.md", "# Live\n\nSecond version.\n");
    wait_for_content(&fx.store, "live.md", "# Live\n\nSecond version.\n").await;

    // Delete.
    std::fs::remove_file(fx.root.join("live.md")).unwrap();
    wait_until(&fx.store, "live.md", false).await;

    running.shutdown().await;
}

#[tokio::test]
async fn live_watcher_prunes_removed_subdirectory() {
    let fx = Fixture::new().await;
    fx.write("tree/a.md", "# A\n\nOne.\n");
    fx.write("tree/deep/b.md", "# B\n\nTwo.\n");

    let embedder = Arc::new(HashEmbedder::new());
    let (running, initial) = start_live_indexer(
        Arc::clone(&fx.fs),
        fx.store.clone(),
        Arc::clone(&embedder) as Arc<dyn Embedder>,
        &fx.cfg,
    )
    .await
    .unwrap();
    assert_eq!(initial.files_upserted, 2);

    std::fs::remove_dir_all(fx.root.join("tree")).unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if fx.store.count_rows().await.unwrap() == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "subdirectory removal was not pruned from the index"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    running.shutdown().await;
}

async fn wait_until(store: &LanceStore, rel_path: &str, present: bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let manifest = store.load_manifest().await.unwrap();
        if manifest.contains_key(rel_path) == present {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {rel_path} present={present}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_for_content(store: &LanceStore, rel_path: &str, expected_full_text: &str) {
    let expected_hash = blake3::hash(expected_full_text.as_bytes())
        .to_hex()
        .to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(manifest) = store.load_manifest().await {
            if manifest
                .get(rel_path)
                .is_some_and(|state| state.file_hash == expected_hash)
            {
                return;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {rel_path} to be reindexed with new content"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Guard against a path helper regression: `.yania` and the DB directory must never be indexed.
#[tokio::test]
async fn db_inside_root_is_never_self_indexed() {
    let root_dir = TempDir::new().unwrap();
    let root = root_dir.path().to_path_buf();
    let db_path = root.join(".yania").join("lancedb");

    std::fs::create_dir_all(root.join(".yania")).unwrap();
    std::fs::write(root.join(".yania/notes.md"), "# internal\n").unwrap();
    std::fs::write(root.join("real.md"), "# Real\n\nIndex me.\n").unwrap();

    let fs = Arc::new(LocalFileSystem::new(&root, 100).unwrap());
    let store = LanceStore::open(&db_path, DIM).await.unwrap();
    let mut cfg = YaniaConfig::with_defaults(
        root.clone(),
        root.join(".yania"),
        placeholder_embedder_config(),
    );
    cfg.db_path = db_path.clone();
    cfg.debounce_ms = 100;

    let embedder = Arc::new(HashEmbedder::new());
    let stats = run_one_shot_index(
        fs as Arc<dyn FileSystem>,
        store.clone(),
        Arc::clone(&embedder) as Arc<dyn Embedder>,
        &cfg,
    )
    .await
    .unwrap();

    assert_eq!(stats.files_upserted, 1);
    let manifest = store.load_manifest().await.unwrap();
    assert_eq!(manifest.len(), 1);
    assert!(manifest.contains_key("real.md"));
}

// ---------------------------------------------------------------------------
// Scale-adaptive ANN vector index (architecture.md §4.2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn vector_index_is_skipped_below_threshold_and_when_disabled() {
    let fx = Fixture::new().await;
    fx.write("a.md", "# A\n\nAlpha content.\n");

    let embedder = Arc::new(HashEmbedder::new());
    fx.reconcile(&embedder).await;
    assert!(!fx.store.has_vector_index().await.unwrap());

    // Corpus is far below the default 10k threshold: brute-force exact scan stays in use.
    assert!(
        !fx.store
            .ensure_vector_index(10_000, VectorIndexKind::IvfPq)
            .await
            .unwrap()
    );
    assert!(!fx.store.has_vector_index().await.unwrap());
    assert!(!fx.store.vector_index_active());

    // Explicitly disabled: never builds even with the threshold satisfied.
    assert!(
        !fx.store
            .ensure_vector_index(1, VectorIndexKind::None)
            .await
            .unwrap()
    );
    assert!(!fx.store.has_vector_index().await.unwrap());
}

#[tokio::test]
async fn vector_index_builds_once_and_search_stays_accurate() {
    let fx = Fixture::new().await;
    // One helper for both the fixture and the expectation below, so the expected text can never
    // drift from what was actually written (a hand-retyped string silently breaks this test).
    let body = |i: usize| format!("# Doc {i}\n\n独特标记 marker_{i} 用于检索验证。\n");
    let rel = |i: usize| format!("notes/d{i:02}.md");
    for i in 0..48 {
        fx.write(&rel(i), &body(i));
    }

    let embedder = Arc::new(HashEmbedder::new());
    fx.reconcile(&embedder).await;
    let rows = fx.store.count_rows().await.unwrap();
    assert!(rows >= 48, "expected >= 48 chunks, got {rows}");

    // Threshold of 1 forces the index to build now, exercising the real code path.
    assert!(
        fx.store
            .ensure_vector_index(1, VectorIndexKind::IvfPq)
            .await
            .unwrap(),
        "index should have been built"
    );
    assert!(fx.store.has_vector_index().await.unwrap());
    assert!(
        fx.store.vector_index_active(),
        "cached flag must flip so search applies ANN refinement"
    );

    // Second call is a no-op: rebuilding on every commit would be far too expensive.
    assert!(
        !fx.store
            .ensure_vector_index(1, VectorIndexKind::IvfPq)
            .await
            .unwrap()
    );

    // Exact-match query must still find the right chunk with the ANN index active.
    let doc = parse_and_chunk(&body(7), ChunkConfig::default());
    let chunk = &doc.chunks[0];
    let input = format_embedding_input(&rel(7), &chunk.heading_path, &chunk.content);
    let qvec = embedder.embed_query(&input).await.unwrap();

    let hits = fx.store.search_vector(&qvec, 1, None).await.unwrap();
    assert!(!hits.is_empty(), "ANN search returned nothing");
    assert_eq!(hits[0].rel_path, "notes/d07.md");

    // A matching directory prefix must survive ANN refinement...
    let filtered = fx
        .store
        .search_vector(&qvec, 5, Some("notes"))
        .await
        .unwrap();
    assert!(!filtered.is_empty());
    assert!(filtered.iter().all(|h| h.rel_path.starts_with("notes/")));

    // ...and a non-matching one must return nothing rather than silently ignoring the filter.
    let other = fx
        .store
        .search_vector(&qvec, 5, Some("elsewhere"))
        .await
        .unwrap();
    assert!(other.is_empty(), "prefix filter did not exclude: {other:?}");
}

#[tokio::test]
async fn vector_index_state_survives_reopen() {
    // Uses HnswSq so the suite covers both index kinds, not just the default.
    let fx = Fixture::new().await;
    for i in 0..24 {
        fx.write(&format!("r{i:02}.md"), &format!("# R {i}\n\n内容 {i}。\n"));
    }
    let embedder = Arc::new(HashEmbedder::new());
    fx.reconcile(&embedder).await;
    assert!(
        fx.store
            .ensure_vector_index(1, VectorIndexKind::HnswSq)
            .await
            .unwrap()
    );

    // A freshly opened store must detect the existing index rather than silently dropping
    // the ANN refinement that recall depends on.
    let reopened = LanceStore::open(fx.store.db_path(), DIM).await.unwrap();
    assert!(reopened.vector_index_active());
    assert!(reopened.has_vector_index().await.unwrap());
    assert!(
        !reopened
            .ensure_vector_index(1, VectorIndexKind::HnswSq)
            .await
            .unwrap()
    );
}
