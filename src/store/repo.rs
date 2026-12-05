use std::collections::HashMap;

use arrow_array::cast::AsArray;
use arrow_array::types::Float32Type;
use arrow_array::{Array, RecordBatch};
use futures::TryStreamExt;
use lancedb::DistanceType;
use lancedb::index::Index;
use lancedb::index::scalar::{FtsIndexBuilder, FullTextSearchQuery};
use lancedb::query::{ExecutableQuery, QueryBase, Select};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::error::Result;
use crate::store::{
    ChunkRecord, LanceStore, build_path_prefix_filter, build_record_batch, escape_sql_string,
};

/// Candidate multiplier applied when an ANN index is active, so PQ's approximate distances get
/// re-ranked against exact vectors before the TopN cut.
const ANN_REFINE_FACTOR: u32 = 5;

/// Scalar columns every search projects.
const SEARCH_COLUMNS: &[&str] = &[
    "chunk_id",
    "rel_path",
    "prev_chunk_hash",
    "next_chunk_hash",
    "title",
    "heading_path",
    "tags",
    "start_line",
    "end_line",
    "content",
];

/// Projection for a search, with its score column requested **explicitly**.
///
/// Lance's "scoring autoprojection" adds `_distance` / `_score` even when unrequested, but that
/// behaviour is deprecated: today it logs a warning on every single query (unacceptable noise for
/// a long-running daemon), and in a future release it stops adding the column at all — which
/// would silently turn every score into `0.0` and destroy result ordering. Asking for the column
/// by name is correct under both behaviours.
fn search_projection(score_column: &str) -> Vec<String> {
    let mut cols: Vec<String> = SEARCH_COLUMNS.iter().map(|c| c.to_string()).collect();
    cols.push(score_column.to_string());
    cols
}

/// Combine the user-requested `path_prefix` and the ACL predicate with `AND`.
fn combine_filters(path_prefix: Option<&str>, acl_predicate: Option<&str>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(prefix) = path_prefix {
        if let Some(filter) = build_path_prefix_filter(prefix) {
            parts.push(filter);
        }
    }
    if let Some(acl) = acl_predicate.filter(|p| !p.trim().is_empty()) {
        parts.push(acl.to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" AND "))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedChunkInfo {
    pub chunk_id: String,
    pub chunk_index: i32,
    pub chunk_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFileState {
    pub rel_path: String,
    pub file_hash: String,
    pub mtime_ns: i64,
    pub file_size: i64,
    pub chunks: Vec<IndexedChunkInfo>,
}

pub type IndexManifest = HashMap<String, IndexedFileState>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub chunk_id: String,
    pub rel_path: String,
    pub prev_chunk_hash: Option<String>,
    pub next_chunk_hash: Option<String>,
    pub title: Option<String>,
    pub heading_path: String,
    pub tags: String,
    pub start_line: i32,
    pub end_line: i32,
    pub score: f32,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedFileSummary {
    pub rel_path: String,
    pub title: Option<String>,
    pub chunk_count: usize,
    pub file_size: i64,
    pub mtime_ns: i64,
}

impl LanceStore {
    /// Load lightweight scalar-only manifest from LanceDB (Single Source of Truth).
    pub async fn load_manifest(&self) -> Result<IndexManifest> {
        let mut stream = self
            .table
            .query()
            .select(Select::columns(&[
                "rel_path",
                "file_hash",
                "mtime_ns",
                "file_size",
                "chunk_id",
                "chunk_index",
                "chunk_hash",
            ]))
            .execute()
            .await?;

        let mut manifest: IndexManifest = HashMap::new();
        while let Some(batch) = stream.try_next().await? {
            let rel_paths = batch.column_by_name("rel_path").unwrap().as_string::<i32>();
            let file_hashes = batch
                .column_by_name("file_hash")
                .unwrap()
                .as_string::<i32>();
            let mtime_ns = batch
                .column_by_name("mtime_ns")
                .unwrap()
                .as_primitive::<arrow_array::types::Int64Type>();
            let file_sizes = batch
                .column_by_name("file_size")
                .unwrap()
                .as_primitive::<arrow_array::types::Int64Type>();
            let chunk_ids = batch.column_by_name("chunk_id").unwrap().as_string::<i32>();
            let chunk_indices = batch
                .column_by_name("chunk_index")
                .unwrap()
                .as_primitive::<arrow_array::types::Int32Type>();
            let chunk_hashes = batch
                .column_by_name("chunk_hash")
                .unwrap()
                .as_string::<i32>();

            for row in 0..batch.num_rows() {
                let rp = rel_paths.value(row).to_string();
                let entry = manifest
                    .entry(rp.clone())
                    .or_insert_with(|| IndexedFileState {
                        rel_path: rp,
                        file_hash: file_hashes.value(row).to_string(),
                        mtime_ns: mtime_ns.value(row),
                        file_size: file_sizes.value(row),
                        chunks: Vec::new(),
                    });
                entry.chunks.push(IndexedChunkInfo {
                    chunk_id: chunk_ids.value(row).to_string(),
                    chunk_index: chunk_indices.value(row),
                    chunk_hash: chunk_hashes.value(row).to_string(),
                });
            }
        }

        for state in manifest.values_mut() {
            state.chunks.sort_by_key(|c| c.chunk_index);
        }

        Ok(manifest)
    }

    /// Fetch existing `(chunk_hash -> vector)` map for a single file path so unchanged chunks
    /// can reuse their embeddings without invoking ONNX inference.
    pub async fn fetch_vectors_for_path(
        &self,
        rel_path: &str,
    ) -> Result<HashMap<String, Vec<f32>>> {
        let filter = format!("rel_path = '{}'", escape_sql_string(rel_path));
        let mut stream = self
            .table
            .query()
            .only_if(filter)
            .select(Select::columns(&["chunk_hash", "vector"]))
            .execute()
            .await?;

        let mut map = HashMap::new();
        while let Some(batch) = stream.try_next().await? {
            let chunk_hashes = batch
                .column_by_name("chunk_hash")
                .unwrap()
                .as_string::<i32>();
            let vec_col = batch.column_by_name("vector").unwrap().as_fixed_size_list();

            for row in 0..batch.num_rows() {
                let hash = chunk_hashes.value(row).to_string();
                let values = vec_col.value(row);
                let floats = values.as_primitive::<Float32Type>();
                let vec_f32: Vec<f32> = (0..floats.len()).map(|i| floats.value(i)).collect();
                map.insert(hash, vec_f32);
            }
        }

        Ok(map)
    }

    /// Delete all chunks belonging to the specified relative paths.
    pub async fn delete_paths(&self, rel_paths: &[String]) -> Result<()> {
        if rel_paths.is_empty() {
            return Ok(());
        }

        // Batch IN predicates in groups of 100 to keep SQL expressions compact.
        for chunk in rel_paths.chunks(100) {
            let predicate = if chunk.len() == 1 {
                format!("rel_path = '{}'", escape_sql_string(&chunk[0]))
            } else {
                let quoted: Vec<String> = chunk
                    .iter()
                    .map(|p| format!("'{}'", escape_sql_string(p)))
                    .collect();
                format!("rel_path IN ({})", quoted.join(", "))
            };
            self.table.delete(&predicate).await?;
        }
        Ok(())
    }

    /// Replace a micro-batch of files: delete old rows for `paths_to_delete`, then append `new_records`.
    pub async fn replace_files_batch(
        &self,
        paths_to_delete: &[String],
        new_records: &[ChunkRecord],
    ) -> Result<()> {
        if !paths_to_delete.is_empty() {
            self.delete_paths(paths_to_delete).await?;
        }

        if !new_records.is_empty() {
            let batch = build_record_batch(new_records, self.dim)?;
            self.table.add(batch).execute().await?;
        }

        Ok(())
    }

    /// Refresh scalar metadata (`mtime_ns`, `file_size`) for a file whose content hash did not change.
    pub async fn update_file_metadata(
        &self,
        rel_path: &str,
        mtime_ns: i64,
        file_size: i64,
    ) -> Result<()> {
        let predicate = format!("rel_path = '{}'", escape_sql_string(rel_path));
        self.table
            .update()
            .only_if(predicate)
            .column("mtime_ns", mtime_ns.to_string())
            .column("file_size", file_size.to_string())
            .execute()
            .await?;
        Ok(())
    }

    pub async fn count_rows(&self) -> Result<usize> {
        Ok(self.table.count_rows(None).await?)
    }

    /// Dense vector TopN search using cosine distance.
    pub async fn search_vector(
        &self,
        query_vec: &[f32],
        top_n: usize,
        path_prefix: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        self.search_vector_scoped(query_vec, top_n, path_prefix, None)
            .await
    }

    /// Dense vector TopN search with an additional (already-escaped) ACL predicate ANDed in.
    pub async fn search_vector_scoped(
        &self,
        query_vec: &[f32],
        top_n: usize,
        path_prefix: Option<&str>,
        acl_predicate: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        if top_n == 0 || self.count_rows().await? == 0 {
            return Ok(Vec::new());
        }

        let mut query = self
            .table
            .query()
            .nearest_to(query_vec)?
            .distance_type(DistanceType::Cosine)
            .limit(top_n)
            .select(Select::columns(&search_projection("_distance")));

        if let Some(filter) = combine_filters(path_prefix, acl_predicate) {
            query = query.only_if(filter);
        }

        // With an ANN index in place, PQ-compressed distances are approximate. Re-rank several
        // times the requested candidate count against exact vectors to recover recall; below the
        // index threshold the scan is already exact, so refining would only add work.
        if self.vector_index_active() {
            query = query.refine_factor(ANN_REFINE_FACTOR);
        }

        let mut stream = query.execute().await?;
        let mut hits = Vec::new();
        while let Some(batch) = stream.try_next().await? {
            hits.extend(extract_hits_from_batch(&batch, ScoreKind::CosineDistance));
        }

        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(top_n);
        Ok(hits)
    }

    /// Ensure an inverted FTS index exists on `content`.
    pub async fn ensure_fts_index(&self) -> Result<()> {
        if self.count_rows().await? == 0 {
            return Ok(());
        }
        let indices = self.table.list_indices().await?;
        let has_content_fts = indices
            .iter()
            .any(|idx| idx.columns.iter().any(|c| c == "content"));
        if !has_content_fts {
            debug!("creating LanceDB FTS inverted index on `content`");
            self.table
                .create_index(&["content"], Index::FTS(FtsIndexBuilder::default()))
                .replace(true)
                .execute()
                .await?;
        }
        Ok(())
    }

    /// Full-text BM25 TopN search over `content`.
    pub async fn search_fts(
        &self,
        query_text: &str,
        top_n: usize,
        path_prefix: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        self.search_fts_scoped(query_text, top_n, path_prefix, None)
            .await
    }

    /// Full-text BM25 search with an additional ACL predicate ANDed in.
    pub async fn search_fts_scoped(
        &self,
        query_text: &str,
        top_n: usize,
        path_prefix: Option<&str>,
        acl_predicate: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        if top_n == 0 || query_text.trim().is_empty() || self.count_rows().await? == 0 {
            return Ok(Vec::new());
        }

        self.ensure_fts_index().await?;

        let mut query = self
            .table
            .query()
            .full_text_search(FullTextSearchQuery::new(query_text.to_string()))
            .limit(top_n)
            .select(Select::columns(&search_projection("_score")));

        if let Some(filter) = combine_filters(path_prefix, acl_predicate) {
            query = query.only_if(filter);
        }

        let mut stream = query.execute().await?;
        let mut hits = Vec::new();
        while let Some(batch) = stream.try_next().await? {
            hits.extend(extract_hits_from_batch(&batch, ScoreKind::Bm25Score));
        }

        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(top_n);
        Ok(hits)
    }

    /// Hybrid search combining dense vector similarity and BM25 FTS via Reciprocal Rank Fusion (RRF).
    pub async fn search_hybrid(
        &self,
        query_text: &str,
        query_vec: &[f32],
        top_n: usize,
        path_prefix: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        self.search_hybrid_scoped(query_text, query_vec, top_n, path_prefix, None)
            .await
    }

    /// Hybrid search with an additional ACL predicate ANDed into both branches.
    pub async fn search_hybrid_scoped(
        &self,
        query_text: &str,
        query_vec: &[f32],
        top_n: usize,
        path_prefix: Option<&str>,
        acl_predicate: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        if top_n == 0 || self.count_rows().await? == 0 {
            return Ok(Vec::new());
        }

        let candidate_k = (top_n * 3).clamp(15, 150);
        let vec_hits = self
            .search_vector_scoped(query_vec, candidate_k, path_prefix, acl_predicate)
            .await?;

        let fts_hits = match self
            .search_fts_scoped(query_text, candidate_k, path_prefix, acl_predicate)
            .await
        {
            Ok(hits) => hits,
            Err(err) => {
                warn!(error = %err, "FTS branch failed during hybrid search, falling back to vector results");
                Vec::new()
            }
        };

        if fts_hits.is_empty() {
            let mut out = vec_hits;
            out.truncate(top_n);
            return Ok(out);
        }

        const RRF_K: f32 = 60.0;
        let mut fused: HashMap<String, (f32, SearchHit)> = HashMap::new();

        for (rank, hit) in vec_hits.into_iter().enumerate() {
            let contrib = 1.0 / (RRF_K + (rank + 1) as f32);
            fused.insert(hit.chunk_id.clone(), (contrib, hit));
        }

        for (rank, hit) in fts_hits.into_iter().enumerate() {
            let contrib = 1.0 / (RRF_K + (rank + 1) as f32);
            fused
                .entry(hit.chunk_id.clone())
                .and_modify(|(score, _)| *score += contrib)
                .or_insert((contrib, hit));
        }

        let mut results: Vec<SearchHit> = fused
            .into_values()
            .map(|(score, mut hit)| {
                hit.score = score;
                hit
            })
            .collect();

        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(top_n);
        Ok(results)
    }

    /// List indexed Markdown files with chunk counts and metadata.
    pub async fn list_indexed_files(
        &self,
        path_prefix: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<IndexedFileSummary>> {
        self.list_indexed_files_scoped(path_prefix, limit, None)
            .await
    }

    /// List indexed files with an additional ACL predicate ANDed in.
    pub async fn list_indexed_files_scoped(
        &self,
        path_prefix: Option<&str>,
        limit: Option<usize>,
        acl_predicate: Option<&str>,
    ) -> Result<Vec<IndexedFileSummary>> {
        let mut query = self.table.query().select(Select::columns(&[
            "rel_path",
            "title",
            "file_size",
            "mtime_ns",
        ]));

        if let Some(filter) = combine_filters(path_prefix, acl_predicate) {
            query = query.only_if(filter);
        }

        let mut stream = query.execute().await?;
        let mut by_path: HashMap<String, IndexedFileSummary> = HashMap::new();

        while let Some(batch) = stream.try_next().await? {
            let rel_paths = batch.column_by_name("rel_path").unwrap().as_string::<i32>();
            let titles = batch.column_by_name("title").unwrap().as_string::<i32>();
            let file_sizes = batch
                .column_by_name("file_size")
                .unwrap()
                .as_primitive::<arrow_array::types::Int64Type>();
            let mtime_ns = batch
                .column_by_name("mtime_ns")
                .unwrap()
                .as_primitive::<arrow_array::types::Int64Type>();

            for row in 0..batch.num_rows() {
                let rp = rel_paths.value(row).to_string();
                let title = if titles.is_null(row) {
                    None
                } else {
                    Some(titles.value(row).to_string())
                };
                let entry = by_path
                    .entry(rp.clone())
                    .or_insert_with(|| IndexedFileSummary {
                        rel_path: rp,
                        title,
                        chunk_count: 0,
                        file_size: file_sizes.value(row),
                        mtime_ns: mtime_ns.value(row),
                    });
                entry.chunk_count += 1;
            }
        }

        let mut list: Vec<IndexedFileSummary> = by_path.into_values().collect();
        list.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        if let Some(max) = limit {
            list.truncate(max);
        }
        Ok(list)
    }
}

#[derive(Clone, Copy)]
enum ScoreKind {
    CosineDistance,
    Bm25Score,
}

fn extract_hits_from_batch(batch: &RecordBatch, kind: ScoreKind) -> Vec<SearchHit> {
    let chunk_ids = batch.column_by_name("chunk_id").unwrap().as_string::<i32>();
    let rel_paths = batch.column_by_name("rel_path").unwrap().as_string::<i32>();
    let prev_hashes = batch
        .column_by_name("prev_chunk_hash")
        .map(|c| c.as_string::<i32>());
    let next_hashes = batch
        .column_by_name("next_chunk_hash")
        .map(|c| c.as_string::<i32>());
    let titles = batch.column_by_name("title").unwrap().as_string::<i32>();
    let heading_paths = batch
        .column_by_name("heading_path")
        .unwrap()
        .as_string::<i32>();
    let tags = batch.column_by_name("tags").unwrap().as_string::<i32>();
    let start_lines = batch
        .column_by_name("start_line")
        .unwrap()
        .as_primitive::<arrow_array::types::Int32Type>();
    let end_lines = batch
        .column_by_name("end_line")
        .unwrap()
        .as_primitive::<arrow_array::types::Int32Type>();
    let contents = batch.column_by_name("content").unwrap().as_string::<i32>();

    let dist_col = batch
        .column_by_name("_distance")
        .map(|c| c.as_primitive::<Float32Type>());
    let score_col = batch
        .column_by_name("_score")
        .map(|c| c.as_primitive::<Float32Type>());

    let mut hits = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        let score = match kind {
            ScoreKind::CosineDistance => dist_col
                .map(|c| (1.0 - c.value(row)).clamp(-1.0, 1.0))
                .unwrap_or(0.0),
            ScoreKind::Bm25Score => score_col.map(|c| c.value(row)).unwrap_or(0.0),
        };

        let title = if titles.is_null(row) {
            None
        } else {
            Some(titles.value(row).to_string())
        };

        let prev_chunk_hash = prev_hashes.and_then(|c| {
            if c.is_null(row) {
                None
            } else {
                Some(c.value(row).to_string())
            }
        });
        let next_chunk_hash = next_hashes.and_then(|c| {
            if c.is_null(row) {
                None
            } else {
                Some(c.value(row).to_string())
            }
        });

        hits.push(SearchHit {
            chunk_id: chunk_ids.value(row).to_string(),
            rel_path: rel_paths.value(row).to_string(),
            prev_chunk_hash,
            next_chunk_hash,
            title,
            heading_path: heading_paths.value(row).to_string(),
            tags: tags.value(row).to_string(),
            start_line: start_lines.value(row),
            end_line: end_lines.value(row),
            score,
            content: contents.value(row).to_string(),
        });
    }
    hits
}
