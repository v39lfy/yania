//! Local [`YaniaDao`] implementation backed by [`FileSystem`], [`WikiCatalog`],
//! [`LanceStore`], and [`Embedder`].

use std::sync::Arc;

use async_trait::async_trait;

use crate::auth::policy::ReadScopeFilter;
use crate::catalog::{CatalogTreeNode, WikiCatalog, strip_md_ext};
use crate::config::SearchMode;
use crate::dao::{FileContent, FileRecord, MoveRequest, MovedNode, YaniaDao};
use crate::embedder::Embedder;
use crate::error::{Result, YaniaError};
use crate::fs::{FileEntry, FileMeta, FileSystem, normalize_rel_path};
use crate::store::LanceStore;
use crate::store::repo::{IndexedFileSummary, SearchHit};

#[derive(Clone)]
struct LocalSearchBackend {
    store: LanceStore,
    embedder: Arc<dyn Embedder>,
}

/// Default single-node DAO combining a pluggable [`FileSystem`], DB-backed [`WikiCatalog`],
/// embedded [`LanceStore`], and [`Embedder`].
pub struct LocalDao {
    fs: Arc<dyn FileSystem>,
    catalog: Arc<WikiCatalog>,
    search: Option<LocalSearchBackend>,
}

impl LocalDao {
    /// Construct a full DAO with file, catalog, vector encoding, and search capabilities.
    pub fn new(
        fs: Arc<dyn FileSystem>,
        catalog: Arc<WikiCatalog>,
        store: LanceStore,
        embedder: Arc<dyn Embedder>,
    ) -> Self {
        Self {
            fs,
            catalog,
            search: Some(LocalSearchBackend { store, embedder }),
        }
    }

    /// Construct a filesystem + catalog DAO (useful for unit tests without an embedder/LanceDB).
    pub fn fs_only(fs: Arc<dyn FileSystem>, catalog: Arc<WikiCatalog>) -> Self {
        Self {
            fs,
            catalog,
            search: None,
        }
    }

    fn search_backend(&self) -> Result<&LocalSearchBackend> {
        self.search.as_ref().ok_or_else(|| {
            YaniaError::Unsupported("vector search backend is not configured".to_string())
        })
    }
}

#[async_trait]
impl YaniaDao for LocalDao {
    fn display_root(&self) -> String {
        self.fs.display_root()
    }

    fn writable(&self) -> bool {
        self.fs.writable()
    }

    async fn get_tree(&self) -> Result<Vec<CatalogTreeNode>> {
        self.catalog.reconcile_with_fs(self.fs.as_ref()).await?;
        Ok(self.catalog.build_tree().await)
    }

    async fn resolve_id_by_path(&self, rel_path: &str) -> Result<Option<i64>> {
        if let Some(id) = self.catalog.get_id_by_path(rel_path).await {
            return Ok(Some(id));
        }
        let norm = normalize_rel_path(rel_path)?;
        if self.fs.stat(&norm).await?.is_some() {
            let node = self.catalog.ensure_file(&norm).await?;
            return Ok(Some(node.id));
        }
        Ok(None)
    }

    async fn resolve_path_by_id(&self, id: i64) -> Result<Option<String>> {
        Ok(self.catalog.get_by_id(id).await.map(|n| n.rel_path))
    }

    async fn read_by_id(&self, id: i64) -> Result<FileRecord> {
        let node = self
            .catalog
            .get_by_id(id)
            .await
            .ok_or_else(|| YaniaError::NotFound(format!("wiki page id={id}")))?;
        if node.kind != "file" {
            return Err(YaniaError::InvalidPath(
                node.rel_path,
                "cannot read a directory node as a file".to_string(),
            ));
        }
        let content = self.fs.read_text(&node.rel_path).await?;
        Ok(FileRecord {
            id: node.id,
            path: node.rel_path,
            content,
            version: "local-v1".to_string(),
        })
    }

    async fn write_by_id(
        &self,
        id: i64,
        content: &str,
        _expected_version: Option<&str>,
    ) -> Result<FileRecord> {
        let node = self
            .catalog
            .get_by_id(id)
            .await
            .ok_or_else(|| YaniaError::NotFound(format!("wiki page id={id}")))?;
        if node.kind != "file" {
            return Err(YaniaError::InvalidPath(
                node.rel_path,
                "cannot write to a directory node".to_string(),
            ));
        }
        self.fs.write_text(&node.rel_path, content).await?;
        Ok(FileRecord {
            id: node.id,
            path: node.rel_path,
            content: content.to_string(),
            version: "local-v1".to_string(),
        })
    }

    async fn create_page(&self, rel_path: &str, content: &str) -> Result<FileRecord> {
        self.fs.write_text(rel_path, content).await?;
        let norm = normalize_rel_path(rel_path)?;
        let node = self.catalog.ensure_file(&norm).await?;
        Ok(FileRecord {
            id: node.id,
            path: node.rel_path,
            content: content.to_string(),
            version: "local-v1".to_string(),
        })
    }

    async fn delete_by_id(&self, id: i64) -> Result<()> {
        let node = self
            .catalog
            .get_by_id(id)
            .await
            .ok_or_else(|| YaniaError::NotFound(format!("wiki page id={id}")))?;
        if node.kind != "file" {
            return Err(YaniaError::InvalidPath(
                node.rel_path,
                "cannot delete a directory node directly".to_string(),
            ));
        }
        self.fs.delete_file(&node.rel_path).await?;
        self.catalog.remove_file_by_id(id).await?;
        Ok(())
    }

    async fn move_by_id(&self, req: &MoveRequest) -> Result<Vec<MovedNode>> {
        if !self.fs.writable() {
            return Err(YaniaError::Unsupported(format!(
                "`{}` backend is read-only",
                self.fs.kind()
            )));
        }

        self.catalog.reconcile_with_fs(self.fs.as_ref()).await?;

        let src_node = self
            .catalog
            .get_by_id(req.from_id)
            .await
            .ok_or_else(|| YaniaError::NotFound(format!("wiki node id={}", req.from_id)))?;

        // Resolve destination directory path + DB parent_id.
        let (to_dir_path, to_parent_id): (String, Option<i64>) = match req.to_dir_id {
            None => (String::new(), None),
            Some(dir_id) => {
                let target = self
                    .catalog
                    .get_by_id(dir_id)
                    .await
                    .ok_or_else(|| YaniaError::NotFound(format!("target node id={dir_id}")))?;
                if target.kind == "dir" {
                    (target.rel_path, Some(target.id))
                } else {
                    // Dropping onto a file creates/uses its same-named folder.
                    let folder = strip_md_ext(&target.rel_path).to_string();
                    let folder_id = self.catalog.get_id_by_path(&folder).await;
                    (folder, folder_id)
                }
            }
        };

        let position = req.position.as_deref().unwrap_or("inside");

        // Same-directory reorder: only update `sort_order` in DB without touching files on disk.
        if matches!(position, "before" | "after") && src_node.parent_id == to_parent_id {
            if let Some(target_id) = req.target_id {
                if target_id == src_node.id {
                    return Ok(Vec::new());
                }
                self.catalog
                    .apply_move_updates(
                        &[],
                        Some((to_parent_id, src_node.id, Some(target_id), position)),
                    )
                    .await?;
            }
            return Ok(Vec::new());
        }

        if src_node.kind == "file" {
            let dest = if to_dir_path.is_empty() {
                src_node.name.clone()
            } else {
                format!("{to_dir_path}/{}", src_node.name)
            };
            if dest == src_node.rel_path {
                return Ok(Vec::new());
            }
            if self.fs.stat(&dest).await?.is_some() {
                return Err(YaniaError::InvalidPath(
                    dest.clone(),
                    format!("target already exists: {dest}"),
                ));
            }
            let content = self.fs.read_text(&src_node.rel_path).await?;
            self.fs.write_text(&dest, &content).await?;
            self.fs.delete_file(&src_node.rel_path).await?;

            let moved_pair = vec![(src_node.rel_path.clone(), dest.clone())];
            let resolved_parent = if to_dir_path.is_empty() {
                None
            } else {
                self.catalog.get_id_by_path(&to_dir_path).await
            };
            let reorder = if matches!(position, "before" | "after") {
                Some((resolved_parent, src_node.id, req.target_id, position))
            } else {
                None
            };
            self.catalog
                .apply_move_updates(&moved_pair, reorder)
                .await?;

            return Ok(vec![MovedNode {
                id: src_node.id,
                from_path: src_node.rel_path,
                to_path: dest,
            }]);
        }

        // Moving a directory group (`src_node.kind == "dir"`).
        let from_dir = src_node.rel_path.clone();
        if to_dir_path == from_dir || to_dir_path.starts_with(&format!("{from_dir}/")) {
            return Err(YaniaError::InvalidPath(
                to_dir_path,
                "cannot move a group into itself".to_string(),
            ));
        }
        let dest_dir = if to_dir_path.is_empty() {
            src_node.name.clone()
        } else {
            format!("{to_dir_path}/{}", src_node.name)
        };
        if dest_dir == from_dir {
            return Ok(Vec::new());
        }

        let prefix = format!("{from_dir}/");
        let from_md = format!("{from_dir}.md").to_ascii_lowercase();
        let from_markdown = format!("{from_dir}.markdown").to_ascii_lowercase();

        let entries = self.fs.list_markdown_files().await?;
        let mut plan = Vec::new();
        for entry in entries {
            let rel = entry.rel_path;
            let lower = rel.to_ascii_lowercase();
            if let Some(rest) = rel.strip_prefix(&prefix) {
                plan.push((rel.clone(), format!("{dest_dir}/{rest}")));
            } else if lower == from_md {
                plan.push((rel, format!("{dest_dir}.md")));
            } else if lower == from_markdown {
                plan.push((rel, format!("{dest_dir}.markdown")));
            }
        }
        if plan.is_empty() {
            return Err(YaniaError::NotFound(from_dir));
        }

        for (_, dst) in &plan {
            if self.fs.stat(dst).await?.is_some() {
                return Err(YaniaError::InvalidPath(
                    dst.clone(),
                    format!("target already exists: {dst}"),
                ));
            }
        }

        let mut moved_nodes = Vec::with_capacity(plan.len());
        let mut moved_pairs = Vec::with_capacity(plan.len());
        for (src, dst) in plan {
            let content = self.fs.read_text(&src).await?;
            self.fs.write_text(&dst, &content).await?;
            self.fs.delete_file(&src).await?;
            let id = self.catalog.get_id_by_path(&src).await.unwrap_or(0);
            moved_pairs.push((src.clone(), dst.clone()));
            moved_nodes.push(MovedNode {
                id,
                from_path: src,
                to_path: dst,
            });
        }

        self.catalog.move_dir_node(src_node.id, &dest_dir).await?;
        let reorder = if matches!(position, "before" | "after") {
            let resolved_parent = if to_dir_path.is_empty() {
                None
            } else {
                self.catalog.get_id_by_path(&to_dir_path).await
            };
            Some((resolved_parent, src_node.id, req.target_id, position))
        } else {
            None
        };
        self.catalog
            .apply_move_updates(&moved_pairs, reorder)
            .await?;

        Ok(moved_nodes)
    }

    async fn list_files(&self) -> Result<Vec<FileEntry>> {
        self.fs.list_markdown_files().await
    }

    async fn stat_file(&self, rel_path: &str) -> Result<Option<FileMeta>> {
        self.fs.stat(rel_path).await
    }

    async fn read_text(&self, rel_path: &str) -> Result<FileContent> {
        let content = self.fs.read_text(rel_path).await?;
        Ok(FileContent {
            content,
            version: "local-v1".to_string(),
        })
    }

    async fn write_text(
        &self,
        rel_path: &str,
        content: &str,
        _expected_version: Option<&str>,
    ) -> Result<String> {
        self.fs.write_text(rel_path, content).await?;
        if let Ok(norm) = normalize_rel_path(rel_path) {
            let _ = self.catalog.ensure_file(&norm).await;
        }
        Ok("local-v1".to_string())
    }

    async fn delete_file(&self, rel_path: &str) -> Result<()> {
        let id = self.catalog.get_id_by_path(rel_path).await;
        self.fs.delete_file(rel_path).await?;
        if let Some(id) = id {
            let _ = self.catalog.remove_file_by_id(id).await;
        }
        Ok(())
    }

    fn embedding_dim(&self) -> usize {
        self.search.as_ref().map(|b| b.embedder.dim()).unwrap_or(0)
    }

    async fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        self.search_backend()?.embedder.embed_query(query).await
    }

    async fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.search_backend()?.embedder.embed_batch(texts).await
    }

    async fn search(
        &self,
        query: &str,
        mode: SearchMode,
        top_n: usize,
        path_prefix: Option<&str>,
        acl_filter: Option<&ReadScopeFilter>,
    ) -> Result<Vec<SearchHit>> {
        if acl_filter.is_some_and(|f| f.deny_all) {
            return Ok(Vec::new());
        }
        let acl_predicate = acl_filter.and_then(|f| f.predicate.as_deref());
        let backend = self.search_backend()?;
        match mode {
            SearchMode::Vector => {
                let qvec = backend.embedder.embed_query(query).await?;
                backend
                    .store
                    .search_vector_scoped(&qvec, top_n, path_prefix, acl_predicate)
                    .await
            }
            SearchMode::Fts => {
                backend
                    .store
                    .search_fts_scoped(query, top_n, path_prefix, acl_predicate)
                    .await
            }
            SearchMode::Hybrid => {
                let qvec = backend.embedder.embed_query(query).await?;
                backend
                    .store
                    .search_hybrid_scoped(query, &qvec, top_n, path_prefix, acl_predicate)
                    .await
            }
        }
    }

    async fn list_indexed_files(
        &self,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<IndexedFileSummary>> {
        let backend = self.search_backend()?;
        backend
            .store
            .list_indexed_files(path_prefix, Some(limit))
            .await
    }
}
