//! [`AuthorizedDao`] — decorator that wraps any [`YaniaDao`] and enforces the [`PolicyEngine`]
//! for a single [`Principal`] (`architecture.md` §3, §6.2).
//!
//! The Desktop GUI and every MCP tool go through this wrapper, so directory-tree
//! visibility, search pre-filtering, reads, writes, deletes and moves all share one policy
//! implementation. Default deny: with no matching ACL rule the operation fails with 403.

use std::sync::Arc;

use async_trait::async_trait;

use crate::auth::policy::{Action, PolicyEngine, ReadScopeFilter};
use crate::auth::{AuthService, Principal};
use crate::catalog::{CatalogTreeNode, strip_md_ext};
use crate::config::SearchMode;
use crate::dao::{FileContent, FileRecord, MoveRequest, MovedNode, YaniaDao};
use crate::error::{Result, YaniaError};
use crate::fs::{FileEntry, FileMeta, normalize_rel_path};
use crate::store::repo::{IndexedFileSummary, SearchHit};

/// Policy-enforcing decorator around a raw [`YaniaDao`].
pub struct AuthorizedDao {
    inner: Arc<dyn YaniaDao>,
    auth: Arc<AuthService>,
    principal: Principal,
}

impl AuthorizedDao {
    pub fn new(inner: Arc<dyn YaniaDao>, auth: Arc<AuthService>, principal: Principal) -> Self {
        Self {
            inner,
            auth,
            principal,
        }
    }

    pub fn principal(&self) -> &Principal {
        &self.principal
    }

    pub fn inner(&self) -> &Arc<dyn YaniaDao> {
        &self.inner
    }

    fn require(&self, rel_path: &str, action: Action) -> Result<String> {
        let norm = normalize_rel_path(rel_path)?;
        if !self.auth.can(&self.principal, &norm, action) {
            return Err(YaniaError::Forbidden(format!(
                "no {} permission for '{norm}'",
                action.as_str()
            )));
        }
        Ok(norm)
    }

    fn can_read(&self, rel_path: &str) -> bool {
        self.auth.can(&self.principal, rel_path, Action::Read)
    }

    /// Catalog kind (`"file"` / `"group"`) for an ID, used to mirror `LocalDao`'s move
    /// destination resolution exactly (a group moves under its own directory name; dropping onto
    /// a file targets the file's same-named folder).
    async fn node_kind(&self, id: i64) -> Result<Option<String>> {
        fn find(nodes: &[CatalogTreeNode], id: i64) -> Option<String> {
            for node in nodes {
                if node.id == id {
                    return Some(node.kind.to_string());
                }
                if let Some(kind) = find(&node.children, id) {
                    return Some(kind);
                }
            }
            None
        }
        let nodes = self.inner.get_tree().await?;
        Ok(find(&nodes, id))
    }

    /// Verify every affected source file and destination path grants `Write` before a move and
    /// return the exact destination layout the raw DAO will produce.
    async fn authorize_move(&self, req: &MoveRequest) -> Result<MovePlan> {
        let Some(src_path) = self.inner.resolve_path_by_id(req.from_id).await? else {
            return Err(YaniaError::NotFound(format!(
                "wiki node id={}",
                req.from_id
            )));
        };
        let Some(src_kind) = self.node_kind(req.from_id).await? else {
            return Err(YaniaError::NotFound(format!(
                "wiki node id={}",
                req.from_id
            )));
        };
        let source_is_dir = src_kind != "file";

        let to_dir_path = match req.to_dir_id {
            None => String::new(),
            Some(dir_id) => {
                let target_path = self
                    .inner
                    .resolve_path_by_id(dir_id)
                    .await?
                    .ok_or_else(|| YaniaError::NotFound(format!("target node id={dir_id}")))?;
                match self.node_kind(dir_id).await? {
                    Some(kind) if kind == "file" => strip_md_ext(&target_path).to_string(),
                    Some(_) => target_path,
                    None => {
                        return Err(YaniaError::NotFound(format!("target node id={dir_id}")));
                    }
                }
            }
        };

        let entries = self.inner.list_files().await?;
        let mut affected: Vec<(String, String)> = Vec::new();
        let dest_dir;

        if !source_is_dir {
            let name = src_path.rsplit('/').next().unwrap_or(&src_path);
            let dest = if to_dir_path.is_empty() {
                name.to_string()
            } else {
                format!("{to_dir_path}/{name}")
            };
            dest_dir = to_dir_path;
            affected.push((src_path.clone(), dest));
        } else {
            // Mirrors `LocalDao::move_by_id`: the group directory itself is renamed to
            // `<target>/<group-name>`, and every descendant follows under that new prefix.
            let group_name = src_path.rsplit('/').next().unwrap_or(&src_path);
            dest_dir = if to_dir_path.is_empty() {
                group_name.to_string()
            } else {
                format!("{to_dir_path}/{group_name}")
            };
            let prefix = format!("{src_path}/");
            let from_md = format!("{src_path}.md").to_ascii_lowercase();
            let from_markdown = format!("{src_path}.markdown").to_ascii_lowercase();
            for entry in entries {
                let rel = entry.rel_path;
                let lower = rel.to_ascii_lowercase();
                if let Some(rest) = rel.strip_prefix(&prefix) {
                    let dest = format!("{dest_dir}/{rest}");
                    affected.push((rel, dest));
                } else if lower == from_md {
                    affected.push((rel, format!("{dest_dir}.md")));
                } else if lower == from_markdown {
                    affected.push((rel, format!("{dest_dir}.markdown")));
                }
            }
        }

        for (src, dst) in &affected {
            self.require(src, Action::Write)?;
            self.require(dst, Action::Write)?;
        }
        Ok(MovePlan {
            source_path: src_path,
            source_is_dir,
            dest_dir,
        })
    }
}

/// Destination layout computed by [`AuthorizedDao::authorize_move`].
struct MovePlan {
    source_path: String,
    source_is_dir: bool,
    dest_dir: String,
}

#[async_trait]
impl YaniaDao for AuthorizedDao {
    fn display_root(&self) -> String {
        self.inner.display_root()
    }

    fn writable(&self) -> bool {
        self.inner.writable()
    }

    async fn get_tree(&self) -> Result<Vec<CatalogTreeNode>> {
        let nodes = self.inner.get_tree().await?;
        if self.principal.is_local_owner() {
            return Ok(nodes);
        }
        Ok(PolicyEngine::prune_tree(nodes, &|p| self.can_read(p)))
    }

    async fn resolve_id_by_path(&self, rel_path: &str) -> Result<Option<i64>> {
        let norm = self.require(rel_path, Action::Read)?;
        self.inner.resolve_id_by_path(&norm).await
    }

    async fn resolve_path_by_id(&self, id: i64) -> Result<Option<String>> {
        let Some(path) = self.inner.resolve_path_by_id(id).await? else {
            return Ok(None);
        };
        self.require(&path, Action::Read)?;
        Ok(Some(path))
    }

    async fn read_by_id(&self, id: i64) -> Result<FileRecord> {
        // Resolve the path first and enforce the policy before any file content is read.
        let path = self
            .inner
            .resolve_path_by_id(id)
            .await?
            .ok_or_else(|| YaniaError::NotFound(format!("wiki page id={id}")))?;
        self.require(&path, Action::Read)?;
        self.inner.read_by_id(id).await
    }

    async fn write_by_id(
        &self,
        id: i64,
        content: &str,
        expected_version: Option<&str>,
    ) -> Result<FileRecord> {
        let path = self
            .inner
            .resolve_path_by_id(id)
            .await?
            .ok_or_else(|| YaniaError::NotFound(format!("wiki page id={id}")))?;
        self.require(&path, Action::Write)?;
        self.inner.write_by_id(id, content, expected_version).await
    }

    async fn create_page(&self, rel_path: &str, content: &str) -> Result<FileRecord> {
        let norm = self.require(rel_path, Action::Write)?;
        self.inner.create_page(&norm, content).await
    }

    async fn delete_by_id(&self, id: i64) -> Result<()> {
        let path = self
            .inner
            .resolve_path_by_id(id)
            .await?
            .ok_or_else(|| YaniaError::NotFound(format!("wiki page id={id}")))?;
        self.require(&path, Action::Delete)?;
        self.inner.delete_by_id(id).await
    }

    async fn move_by_id(&self, req: &MoveRequest) -> Result<Vec<MovedNode>> {
        let plan = self.authorize_move(req).await?;
        let moved = self.inner.move_by_id(req).await?;
        if !moved.is_empty() {
            let mut pairs: Vec<(String, String)> = moved
                .iter()
                .map(|m| (m.from_path.clone(), m.to_path.clone()))
                .collect();
            if plan.source_is_dir {
                // The group directory itself is not a Markdown file, so it never appears in
                // `moved`; migrate `ScopeType::Group("a/design")` -> `Group("b/design")` too.
                pairs.push((plan.source_path, plan.dest_dir));
            }
            // ACL scopes follow renamed paths inside the Desktop GUI; external moves are matched
            // against the live on-disk path (architecture.md §3.3).
            self.auth.store().migrate_acl_paths(&pairs)?;
            self.auth.reload_all_acl()?;
        }
        Ok(moved)
    }

    async fn list_files(&self) -> Result<Vec<FileEntry>> {
        let entries = self.inner.list_files().await?;
        if self.principal.is_local_owner() {
            return Ok(entries);
        }
        Ok(entries
            .into_iter()
            .filter(|e| self.can_read(&e.rel_path))
            .collect())
    }

    async fn stat_file(&self, rel_path: &str) -> Result<Option<FileMeta>> {
        let norm = self.require(rel_path, Action::Read)?;
        self.inner.stat_file(&norm).await
    }

    async fn read_text(&self, rel_path: &str) -> Result<FileContent> {
        let norm = self.require(rel_path, Action::Read)?;
        self.inner.read_text(&norm).await
    }

    async fn write_text(
        &self,
        rel_path: &str,
        content: &str,
        expected_version: Option<&str>,
    ) -> Result<String> {
        let norm = self.require(rel_path, Action::Write)?;
        self.inner
            .write_text(&norm, content, expected_version)
            .await
    }

    async fn delete_file(&self, rel_path: &str) -> Result<()> {
        let norm = self.require(rel_path, Action::Delete)?;
        self.inner.delete_file(&norm).await
    }

    fn embedding_dim(&self) -> usize {
        self.inner.embedding_dim()
    }

    async fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        self.inner.embed_query(query).await
    }

    async fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.inner.embed_documents(texts).await
    }

    async fn search(
        &self,
        query: &str,
        mode: SearchMode,
        top_n: usize,
        path_prefix: Option<&str>,
        _acl_filter: Option<&ReadScopeFilter>,
    ) -> Result<Vec<SearchHit>> {
        // The wrapper computes its own scope. A caller-supplied filter is deliberately ignored:
        // it could otherwise widen the caller's own read scope.
        let scope = self.auth.read_scope(&self.principal);
        if scope.deny_all {
            return Ok(Vec::new());
        }
        let hits = self
            .inner
            .search(query, mode, top_n, path_prefix, Some(&scope))
            .await?;
        if self.principal.is_local_owner() {
            return Ok(hits);
        }
        // Defense in depth: re-verify every returned path in memory.
        Ok(hits
            .into_iter()
            .filter(|h| self.can_read(&h.rel_path))
            .collect())
    }

    async fn list_indexed_files(
        &self,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<IndexedFileSummary>> {
        // Ask for a wider window so filtering cannot starve the requested limit.
        let fetch = if self.principal.is_local_owner() {
            limit
        } else {
            limit.saturating_mul(4).max(limit.saturating_add(50))
        };
        let files = self.inner.list_indexed_files(path_prefix, fetch).await?;
        if self.principal.is_local_owner() {
            return Ok(files.into_iter().take(limit).collect());
        }
        Ok(files
            .into_iter()
            .filter(|f| self.can_read(&f.rel_path))
            .take(limit)
            .collect())
    }
}
