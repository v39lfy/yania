//! Data Access Object (DAO) abstraction for Yania.
//!
//! Unifies all storage, directory catalog/ordering, vector encoding/decoding, and search
//! operations behind [`YaniaDao`]. The Desktop GUI and every MCP tool talk exclusively to this
//! trait so swapping to another backend (S3, SQL/NoSQL DB, external vector engine) only requires
//! providing another `YaniaDao` implementation.

pub mod authorized;
pub mod local;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::auth::policy::ReadScopeFilter;
use crate::catalog::CatalogTreeNode;
use crate::config::SearchMode;
use crate::error::Result;
use crate::fs::{FileEntry, FileMeta};
use crate::store::repo::{IndexedFileSummary, SearchHit};

pub use authorized::AuthorizedDao;
pub use local::LocalDao;

/// Request payload for moving or reordering a Wiki page or group by ID.
#[derive(Debug, Clone, Deserialize)]
pub struct MoveRequest {
    pub from_id: i64,
    #[serde(default)]
    pub to_dir_id: Option<i64>,
    #[serde(default)]
    pub target_id: Option<i64>,
    #[serde(default)]
    pub position: Option<String>,
}

/// Source -> destination mapping for a moved node returned by [`YaniaDao::move_by_id`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MovedNode {
    pub id: i64,
    pub from_path: String,
    pub to_path: String,
}

/// Document text paired with an optimistic-concurrency version token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileContent {
    pub content: String,
    /// Opaque version token (e.g. S3 ETag, DB row version, or dummy value in [`LocalDao`]).
    pub version: String,
}

/// Full Wiki page record returned by ID-based DAO operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileRecord {
    pub id: i64,
    pub path: String,
    pub content: String,
    pub version: String,
}

/// Unified Data Access Object trait for ID-based Wiki operations, vector encoding,
/// and semantic/hybrid search.
#[async_trait]
pub trait YaniaDao: Send + Sync + 'static {
    // --- ID-based Wiki Page & Catalog Operations ---

    fn display_root(&self) -> String;
    fn writable(&self) -> bool;

    async fn get_tree(&self) -> Result<Vec<CatalogTreeNode>>;
    async fn resolve_id_by_path(&self, rel_path: &str) -> Result<Option<i64>>;
    /// Resolve an ID back to its normalized relative path (used for ID-based authorization).
    async fn resolve_path_by_id(&self, id: i64) -> Result<Option<String>>;

    async fn read_by_id(&self, id: i64) -> Result<FileRecord>;
    async fn write_by_id(
        &self,
        id: i64,
        content: &str,
        expected_version: Option<&str>,
    ) -> Result<FileRecord>;
    async fn create_page(&self, rel_path: &str, content: &str) -> Result<FileRecord>;
    async fn delete_by_id(&self, id: i64) -> Result<()>;
    async fn move_by_id(&self, req: &MoveRequest) -> Result<Vec<MovedNode>>;

    // --- Path-based File Operations (for MCP read_markdown & compatibility) ---

    async fn list_files(&self) -> Result<Vec<FileEntry>>;
    async fn stat_file(&self, rel_path: &str) -> Result<Option<FileMeta>>;
    async fn read_text(&self, rel_path: &str) -> Result<FileContent>;
    async fn write_text(
        &self,
        rel_path: &str,
        content: &str,
        expected_version: Option<&str>,
    ) -> Result<String>;
    async fn delete_file(&self, rel_path: &str) -> Result<()>;

    // --- Vector Encoding / Decoding ---

    fn embedding_dim(&self) -> usize;
    async fn embed_query(&self, query: &str) -> Result<Vec<f32>>;
    async fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;

    // --- Search & Index Metadata ---

    async fn search(
        &self,
        query: &str,
        mode: SearchMode,
        top_n: usize,
        path_prefix: Option<&str>,
        acl_filter: Option<&ReadScopeFilter>,
    ) -> Result<Vec<SearchHit>>;

    async fn list_indexed_files(
        &self,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<IndexedFileSummary>>;
}
