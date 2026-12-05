pub mod optimize;
pub mod repo;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arrow_array::types::Float32Type;
use arrow_array::{FixedSizeListArray, Int32Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use lancedb::table::NewColumnTransform;
use lancedb::{Connection, Table};
use tracing::info;

use crate::error::{Result, YaniaError};

pub const TABLE_NAME: &str = "md_chunks";

/// A single indexed Markdown chunk ready to be persisted into LanceDB.
#[derive(Debug, Clone)]
pub struct ChunkRecord {
    pub chunk_id: String,
    pub rel_path: String,
    pub file_hash: String,
    pub mtime_ns: i64,
    pub file_size: i64,
    pub chunk_index: i32,
    pub chunk_hash: String,
    pub prev_chunk_hash: Option<String>,
    pub next_chunk_hash: Option<String>,
    pub title: Option<String>,
    pub heading_path: String,
    pub tags: String,
    pub start_line: i32,
    pub end_line: i32,
    pub content: String,
    pub updated_at: i64,
    pub vector: Vec<f32>,
}

/// Build the Arrow schema for the `md_chunks` table with vector dimension `dim`.
pub fn md_chunks_schema(dim: usize) -> SchemaRef {
    let vector_item = Arc::new(Field::new("item", DataType::Float32, true));
    Arc::new(Schema::new(vec![
        Field::new("chunk_id", DataType::Utf8, false),
        Field::new("rel_path", DataType::Utf8, false),
        Field::new("file_hash", DataType::Utf8, false),
        Field::new("mtime_ns", DataType::Int64, false),
        Field::new("file_size", DataType::Int64, false),
        Field::new("chunk_index", DataType::Int32, false),
        Field::new("chunk_hash", DataType::Utf8, false),
        Field::new("prev_chunk_hash", DataType::Utf8, true),
        Field::new("next_chunk_hash", DataType::Utf8, true),
        Field::new("title", DataType::Utf8, true),
        Field::new("heading_path", DataType::Utf8, false),
        Field::new("tags", DataType::Utf8, false),
        Field::new("start_line", DataType::Int32, false),
        Field::new("end_line", DataType::Int32, false),
        Field::new("content", DataType::Utf8, false),
        Field::new("updated_at", DataType::Int64, false),
        Field::new(
            "vector",
            DataType::FixedSizeList(vector_item, dim as i32),
            false,
        ),
    ]))
}

/// Convert a slice of [`ChunkRecord`]s into an Arrow [`RecordBatch`].
pub fn build_record_batch(records: &[ChunkRecord], dim: usize) -> Result<RecordBatch> {
    let schema = md_chunks_schema(dim);
    let n = records.len();

    let mut chunk_ids = Vec::with_capacity(n);
    let mut rel_paths = Vec::with_capacity(n);
    let mut file_hashes = Vec::with_capacity(n);
    let mut mtime_ns = Vec::with_capacity(n);
    let mut file_sizes = Vec::with_capacity(n);
    let mut chunk_indices = Vec::with_capacity(n);
    let mut chunk_hashes = Vec::with_capacity(n);
    let mut prev_chunk_hashes = Vec::with_capacity(n);
    let mut next_chunk_hashes = Vec::with_capacity(n);
    let mut titles = Vec::with_capacity(n);
    let mut heading_paths = Vec::with_capacity(n);
    let mut tags = Vec::with_capacity(n);
    let mut start_lines = Vec::with_capacity(n);
    let mut end_lines = Vec::with_capacity(n);
    let mut contents = Vec::with_capacity(n);
    let mut updated_ats = Vec::with_capacity(n);
    let mut vectors: Vec<Option<Vec<Option<f32>>>> = Vec::with_capacity(n);

    for rec in records {
        if rec.vector.len() != dim {
            return Err(YaniaError::DimensionMismatch {
                expected: dim,
                actual: rec.vector.len(),
            });
        }
        chunk_ids.push(rec.chunk_id.as_str());
        rel_paths.push(rec.rel_path.as_str());
        file_hashes.push(rec.file_hash.as_str());
        mtime_ns.push(rec.mtime_ns);
        file_sizes.push(rec.file_size);
        chunk_indices.push(rec.chunk_index);
        chunk_hashes.push(rec.chunk_hash.as_str());
        prev_chunk_hashes.push(rec.prev_chunk_hash.as_deref());
        next_chunk_hashes.push(rec.next_chunk_hash.as_deref());
        titles.push(rec.title.as_deref());
        heading_paths.push(rec.heading_path.as_str());
        tags.push(rec.tags.as_str());
        start_lines.push(rec.start_line);
        end_lines.push(rec.end_line);
        contents.push(rec.content.as_str());
        updated_ats.push(rec.updated_at);
        vectors.push(Some(rec.vector.iter().copied().map(Some).collect()));
    }

    let vector_array =
        FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(vectors, dim as i32);

    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(chunk_ids)),
            Arc::new(StringArray::from(rel_paths)),
            Arc::new(StringArray::from(file_hashes)),
            Arc::new(Int64Array::from(mtime_ns)),
            Arc::new(Int64Array::from(file_sizes)),
            Arc::new(Int32Array::from(chunk_indices)),
            Arc::new(StringArray::from(chunk_hashes)),
            Arc::new(StringArray::from(prev_chunk_hashes)),
            Arc::new(StringArray::from(next_chunk_hashes)),
            Arc::new(StringArray::from(titles)),
            Arc::new(StringArray::from(heading_paths)),
            Arc::new(StringArray::from(tags)),
            Arc::new(Int32Array::from(start_lines)),
            Arc::new(Int32Array::from(end_lines)),
            Arc::new(StringArray::from(contents)),
            Arc::new(Int64Array::from(updated_ats)),
            Arc::new(vector_array),
        ],
    )?;

    Ok(batch)
}

/// Strictly escape single quotes for LanceDB SQL string literals.
pub fn escape_sql_string(s: &str) -> String {
    s.replace('\'', "''")
}

/// Build a safe SQL filter matching `rel_path` equal to or under a normalized prefix.
pub fn build_path_prefix_filter(prefix: &str) -> Option<String> {
    let clean = prefix
        .replace('\\', "/")
        .trim()
        .trim_start_matches("./")
        .trim_matches('/')
        .to_string();
    if clean.is_empty() {
        return None;
    }
    let escaped = escape_sql_string(&clean);
    // Exact prefix match via a byte-range predicate instead of `LIKE`, so filenames containing
    // `%` or `_` can never produce false matches. ASCII '0' (0x30) is the immediate successor
    // of '/' (0x2F), so [`p/`, `p0`) covers exactly the descendants of `p`.
    let lower = format!("{escaped}/");
    let upper = format!("{escaped}0");
    Some(format!(
        "(rel_path = '{escaped}' OR (rel_path >= '{lower}' AND rel_path < '{upper}'))"
    ))
}

/// Embedded LanceDB store holding the single-source-of-truth `md_chunks` table.
#[derive(Clone)]
pub struct LanceStore {
    db_path: PathBuf,
    _conn: Connection,
    table: Table,
    dim: usize,
    /// Whether an ANN vector index currently exists on `vector`.
    ///
    /// Cached because vector search tuning depends on it and `list_indices()` reads the manifest.
    /// Wrapped in `Arc` so `LanceStore` stays `Clone` (atomics are not).
    vector_index_active: Arc<AtomicBool>,
}

impl LanceStore {
    pub async fn open(db_path: impl AsRef<Path>, dim: usize) -> Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        tokio::fs::create_dir_all(&db_path).await?;

        let uri = db_path.to_string_lossy().into_owned();
        let conn = lancedb::connect(&uri).execute().await?;

        let existing_tables = conn.table_names().execute().await?;
        let table = if existing_tables.iter().any(|name| name == TABLE_NAME) {
            let table = conn.open_table(TABLE_NAME).execute().await?;
            let schema = table.schema().await?;
            if let Ok(vec_field) = schema.field_with_name("vector") {
                if let DataType::FixedSizeList(_, existing_dim) = vec_field.data_type() {
                    if *existing_dim as usize != dim {
                        return Err(YaniaError::DimensionMismatch {
                            expected: *existing_dim as usize,
                            actual: dim,
                        });
                    }
                }
            }
            let mut new_cols = Vec::new();
            if schema.field_with_name("prev_chunk_hash").is_err() {
                new_cols.push((
                    "prev_chunk_hash".to_string(),
                    "CAST(NULL AS STRING)".to_string(),
                ));
            }
            if schema.field_with_name("next_chunk_hash").is_err() {
                new_cols.push((
                    "next_chunk_hash".to_string(),
                    "CAST(NULL AS STRING)".to_string(),
                ));
            }
            if !new_cols.is_empty() {
                info!(db = %db_path.display(), table = TABLE_NAME, cols = ?new_cols.iter().map(|(c, _)| c).collect::<Vec<_>>(), "migrating LanceDB table schema");
                table
                    .add_columns()
                    .transform(NewColumnTransform::SqlExpressions(new_cols))
                    .execute()
                    .await?;
            }
            info!(db = %db_path.display(), table = TABLE_NAME, dim, "opened existing LanceDB table");
            table
        } else {
            let schema = md_chunks_schema(dim);
            let table = conn
                .create_empty_table(TABLE_NAME, schema)
                .execute()
                .await?;
            info!(db = %db_path.display(), table = TABLE_NAME, dim, "created new LanceDB table");
            table
        };

        // Detect a pre-existing ANN index so search tuning is correct across restarts.
        let vector_index_active = Arc::new(AtomicBool::new(
            table
                .list_indices()
                .await
                .map(|indices| {
                    indices
                        .iter()
                        .any(|i| i.columns.iter().any(|c| c == "vector"))
                })
                .unwrap_or(false),
        ));

        Ok(Self {
            db_path,
            _conn: conn,
            table,
            dim,
            vector_index_active,
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn table(&self) -> &Table {
        &self.table
    }

    /// Whether an ANN vector index is currently active (drives search-time refinement).
    pub fn vector_index_active(&self) -> bool {
        self.vector_index_active.load(Ordering::Relaxed)
    }

    pub(crate) fn mark_vector_index_active(&self, active: bool) {
        self.vector_index_active.store(active, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_escape_handles_quotes() {
        assert_eq!(escape_sql_string("a'b''c.md"), "a''b''''c.md");
    }

    #[test]
    fn prefix_filter_uses_exact_range() {
        let f = build_path_prefix_filter("docs/arch/").unwrap();
        assert_eq!(
            f,
            "(rel_path = 'docs/arch' OR (rel_path >= 'docs/arch/' AND rel_path < 'docs/arch0'))"
        );
    }
}
