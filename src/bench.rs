//! Benchmark harness: generates a synthetic Markdown corpus and measures the timings
//! architecture.md §8 asks for — cold-start full index, warm no-op reconciliation,
//! single-file incremental update, and query latency.
//!
//! Run via `yania bench`. Resident memory is deliberately **not** measured in-process: there is no
//! portable way to read peak RSS without adding a platform-specific dependency, so measure it
//! externally (see RUN.md §5.3).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::YaniaConfig;
use crate::embedder::Embedder;
use crate::error::{Result, YaniaError};
use crate::fs::{FileSystem, LocalFileSystem};
use crate::indexer::run_one_shot_index;
use crate::store::LanceStore;

/// One synthetic document's section count; keeps each file around 1–2 KB.
const SECTIONS_PER_DOC: usize = 5;

#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub corpus_files: usize,
    pub corpus_bytes: u64,
    pub indexed_files: usize,
    pub indexed_chunks: usize,
    pub cold_index: Timing,
    pub warm_reconcile: Timing,
    pub single_file_update: Timing,
    pub search: SearchTiming,
}

#[derive(Debug, Clone, Serialize)]
pub struct Timing {
    pub total_ms: u64,
    pub files_per_sec: f64,
    pub chunks_per_sec: f64,
    pub files_upserted: usize,
    pub chunks_embedded: usize,
    pub chunks_reused: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchTiming {
    pub queries: usize,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

/// Options for a benchmark run.
pub struct BenchOptions {
    /// Directory to generate the corpus in (existing files are left alone).
    pub corpus_dir: PathBuf,
    /// Directory for the throwaway LanceDB used by the benchmark.
    pub db_dir: PathBuf,
    /// Number of synthetic documents to generate.
    pub files: usize,
    /// Number of search queries to time.
    pub queries: usize,
    /// TopN per search query.
    pub top_n: usize,
}

/// Generate `files` deterministic Markdown documents under `root`.
///
/// Deterministic so repeated runs produce identical content — that matters because the warm
/// reconcile and chunk-reuse numbers are only meaningful when nothing actually changed.
pub fn generate_corpus(root: &Path, files: usize) -> Result<(usize, u64)> {
    if files == 0 {
        return Err(YaniaError::Config("--files must be > 0".into()));
    }
    std::fs::create_dir_all(root)?;

    let mut written = 0usize;
    let mut bytes = 0u64;
    for i in 0..files {
        // Spread across a few subdirectories so the walker and grouping are exercised.
        let sub = format!("group_{:02}", i % 8);
        let dir = root.join(&sub);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("doc_{i:05}.md"));
        let content = render_doc(i);
        bytes += content.len() as u64;
        std::fs::write(&path, content)?;
        written += 1;
    }
    Ok((written, bytes))
}

fn render_doc(i: usize) -> String {
    let mut out = String::with_capacity(2048);
    out.push_str("---\n");
    out.push_str(&format!("title: 合成文档 {i}\n"));
    out.push_str(&format!("tags: [bench, doc{i}]\n"));
    out.push_str("---\n\n");
    out.push_str(&format!("# 合成文档 {i}\n\n"));
    out.push_str(&format!(
        "这是用于基准测试的第 {i} 篇文档，内容完全由生成器决定，因此可复现。\n\n"
    ));

    for s in 0..SECTIONS_PER_DOC {
        out.push_str(&format!("## 第 {s} 节：增量索引要点\n\n"));
        out.push_str(&format!(
            "文档 {i} 的第 {s} 节讨论了防抖窗口、原子保存与向量复用之间的关系。\
             当 chunk_hash 命中旧记录时可以直接复用向量，避免重复推理。\n\n"
        ));
        if s == 1 {
            out.push_str("```rust\n");
            out.push_str(&format!("let chunk_hash = blake3::hash(b\"{i}-{s}\");\n"));
            out.push_str("```\n\n");
        }
        if s == 2 {
            out.push_str("| 字段 | 类型 |\n| :--- | :--- |\n");
            out.push_str(&format!("| doc | {i} |\n"));
            out.push_str(&format!("| section | {s} |\n\n"));
        }
    }
    out
}

/// Run the full benchmark suite and return a machine-readable report.
pub async fn run(
    opts: BenchOptions,
    cfg_template: &YaniaConfig,
    embedder: Arc<dyn Embedder>,
) -> Result<BenchReport> {
    std::fs::create_dir_all(&opts.corpus_dir)?;
    std::fs::create_dir_all(&opts.db_dir)?;

    let (corpus_files, corpus_bytes) = generate_corpus(&opts.corpus_dir, opts.files)?;

    // The benchmark owns a throwaway DB so it never disturbs a real index.
    let db_path = opts.db_dir.join("bench-lancedb");
    let _ = std::fs::remove_dir_all(&db_path);

    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::new(
        &opts.corpus_dir,
        cfg_template.debounce_ms,
    )?);

    // ---- 1. cold full index into an empty DB ----
    let store = LanceStore::open(&db_path, embedder.dim()).await?;
    let mut cfg = cfg_template.clone();
    cfg.db_path = db_path.clone();
    let started = Instant::now();
    let cold_stats =
        run_one_shot_index(Arc::clone(&fs), store.clone(), Arc::clone(&embedder), &cfg).await?;
    let cold_elapsed = started.elapsed();
    let indexed_chunks = store.count_rows().await?;
    let cold = make_timing(
        cold_elapsed,
        cold_stats.files_upserted,
        indexed_chunks,
        cold_stats.chunks_embedded,
        cold_stats.chunks_reused,
    );

    // ---- 2. warm reconcile: nothing changed, everything should hit the Fast-Path ----
    let started = Instant::now();
    let warm_stats =
        run_one_shot_index(Arc::clone(&fs), store.clone(), Arc::clone(&embedder), &cfg).await?;
    let warm = make_timing(
        started.elapsed(),
        warm_stats.files_upserted,
        0,
        warm_stats.chunks_embedded,
        warm_stats.chunks_reused,
    );
    if warm_stats.files_skipped_fast_path != corpus_files {
        tracing::warn!(
            skipped = warm_stats.files_skipped_fast_path,
            expected = corpus_files,
            "warm reconcile did not Fast-Path every file; timings may include hashing work"
        );
    }

    // ---- 3. single-file incremental update (one modified doc, full reconcile) ----
    let target = opts.corpus_dir.join("group_00").join("doc_00000.md");
    let original = std::fs::read_to_string(&target)?;
    std::fs::write(
        &target,
        format!("{original}\n\n## 追加小节\n\n基准测试修改了这一篇文档。\n"),
    )?;
    let started = Instant::now();
    let single_stats =
        run_one_shot_index(Arc::clone(&fs), store.clone(), Arc::clone(&embedder), &cfg).await?;
    let single = make_timing(
        started.elapsed(),
        single_stats.files_upserted,
        0,
        single_stats.chunks_embedded,
        single_stats.chunks_reused,
    );
    // Restore so repeated runs stay comparable.
    std::fs::write(&target, original)?;

    // ---- 4. query latency ----
    let search = run_search_timing(&store, embedder.as_ref(), opts.queries, opts.top_n).await?;

    let report = BenchReport {
        corpus_files,
        corpus_bytes,
        indexed_files: cold_stats.files_upserted,
        indexed_chunks,
        cold_index: cold,
        warm_reconcile: warm,
        single_file_update: single,
        search,
    };
    Ok(report)
}

fn make_timing(
    elapsed: Duration,
    files_upserted: usize,
    chunks: usize,
    chunks_embedded: usize,
    chunks_reused: usize,
) -> Timing {
    let secs = elapsed.as_secs_f64().max(f64::EPSILON);
    Timing {
        total_ms: elapsed.as_millis() as u64,
        files_per_sec: files_upserted as f64 / secs,
        chunks_per_sec: chunks as f64 / secs,
        files_upserted,
        chunks_embedded,
        chunks_reused,
    }
}

async fn run_search_timing(
    store: &LanceStore,
    embedder: &dyn Embedder,
    queries: usize,
    top_n: usize,
) -> Result<SearchTiming> {
    let queries = queries.max(1);
    let mut samples: Vec<Duration> = Vec::with_capacity(queries);
    for i in 0..queries {
        let text = match i % 4 {
            0 => "防抖窗口如何合并编辑器写入",
            1 => "chunk_hash 向量复用",
            2 => "冷启动全量对账 Fast-Path",
            _ => "LanceDB 碎片压缩 optimize",
        };
        let started = Instant::now();
        let qvec = embedder.embed_query(text).await?;
        store.search_vector(&qvec, top_n, None).await?;
        samples.push(started.elapsed());
    }
    samples.sort();
    let total: Duration = samples.iter().sum();
    let p95_idx = ((samples.len() as f64) * 0.95).ceil() as usize;
    let p95_idx = p95_idx.saturating_sub(1).min(samples.len() - 1);
    Ok(SearchTiming {
        queries: samples.len(),
        avg_ms: total.as_secs_f64() * 1000.0 / samples.len() as f64,
        p95_ms: samples[p95_idx].as_secs_f64() * 1000.0,
        max_ms: samples[samples.len() - 1].as_secs_f64() * 1000.0,
    })
}
