//! SQLite-backed Wiki directory catalog (`wiki_catalog.db`, table `wiki_nodes`).
//!
//! Stores every Markdown file and directory with:
//! - Lazily generated `INTEGER PRIMARY KEY AUTOINCREMENT` `id` (`1, 2, 3, ...`)
//! - `parent_id`, `kind` (`"file"` | `"dir"`), `name`, `rel_path`
//! - `sort_order` within `parent_id` (replaces on-disk `.yaidx` files; the database is the
//!   ordering authority so drag/drop reordering never touches the user's Markdown tree)
//!
//! Also runs an independent watcher loop ([`spawn_catalog_watcher`]) that keeps `wiki_nodes`
//! synchronized with external filesystem changes without involving the vector indexer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::error::{Result, YaniaError};
use crate::fs::{FileSystem, FsEvent, normalize_rel_path};

pub const CATALOG_DB_FILE: &str = "wiki_catalog.db";

/// A persisted file or directory entry in SQLite `wiki_nodes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiNode {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub kind: String,
    pub name: String,
    pub rel_path: String,
    pub sort_order: i64,
    pub updated_at: i64,
}

/// Sidebar tree node returned by the GUI, carrying SQLite IDs for all operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CatalogTreeNode {
    pub id: i64,
    /// `"group"` (a directory, possibly with a same-named index note) or `"file"`.
    pub kind: &'static str,
    pub name: String,
    /// Relative path, present for `file` nodes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// SQLite ID of the group's index note (`<dir>.md`), present when that file exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_id: Option<i64>,
    /// Relative path of the group's index note (`<dir>.md`), present when that file exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_path: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<CatalogTreeNode>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn strip_md_ext(name: &str) -> &str {
    name.strip_suffix(".md")
        .or_else(|| name.strip_suffix(".markdown"))
        .or_else(|| name.strip_suffix(".MD"))
        .or_else(|| name.strip_suffix(".MARKDOWN"))
        .unwrap_or(name)
}

fn sqlite_err(err: rusqlite::Error) -> YaniaError {
    YaniaError::Internal(format!("sqlite catalog error: {err}"))
}

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WikiNode> {
    Ok(WikiNode {
        id: row.get(0)?,
        parent_id: row.get(1)?,
        kind: row.get(2)?,
        name: row.get(3)?,
        rel_path: row.get(4)?,
        sort_order: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

fn next_sort_order_tx(
    conn: &Connection,
    parent_id: Option<i64>,
) -> std::result::Result<i64, rusqlite::Error> {
    let max_order: Option<i64> = if let Some(pid) = parent_id {
        conn.query_row(
            "SELECT MAX(sort_order) FROM wiki_nodes WHERE parent_id = ?1",
            params![pid],
            |r| r.get(0),
        )?
    } else {
        conn.query_row(
            "SELECT MAX(sort_order) FROM wiki_nodes WHERE parent_id IS NULL",
            [],
            |r| r.get(0),
        )?
    };
    Ok(max_order.map(|m| m + 1).unwrap_or(0))
}

fn lookup_id_by_path_tx(
    conn: &Connection,
    rel_path: &str,
) -> std::result::Result<Option<i64>, rusqlite::Error> {
    conn.query_row(
        "SELECT id FROM wiki_nodes WHERE rel_path = ?1",
        params![rel_path],
        |r| r.get(0),
    )
    .optional()
}

/// Ensure `rel_path` (and all its ancestor directories) exist in SQLite `wiki_nodes`,
/// lazily generating `AUTOINCREMENT` IDs. Returns `(node_id, changed)`.
fn ensure_path_tx(
    conn: &Connection,
    rel_path: &str,
    kind: &str,
) -> std::result::Result<(i64, bool), rusqlite::Error> {
    if let Some(id) = lookup_id_by_path_tx(conn, rel_path)? {
        return Ok((id, false));
    }

    let segs: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_id: Option<i64> = None;
    let mut cur_path = String::new();
    let mut changed = false;
    let now = now_ms();

    for (i, seg) in segs.iter().enumerate() {
        if !cur_path.is_empty() {
            cur_path.push('/');
        }
        cur_path.push_str(seg);

        let is_last = i + 1 == segs.len();
        let seg_kind = if is_last { kind } else { "dir" };

        if let Some(existing_id) = lookup_id_by_path_tx(conn, &cur_path)? {
            parent_id = Some(existing_id);
            continue;
        }

        // When a standalone `<name>.md` becomes a group `<name>/`, inherit its `sort_order`
        // so it keeps its position in the sidebar.
        let sort_order = if seg_kind == "dir" {
            let md_sibling = format!("{cur_path}.md");
            let markdown_sibling = format!("{cur_path}.markdown");
            let inherited: Option<i64> = conn
                .query_row(
                    "SELECT sort_order FROM wiki_nodes WHERE rel_path = ?1 OR rel_path = ?2 LIMIT 1",
                    params![md_sibling, markdown_sibling],
                    |r| r.get(0),
                )
                .optional()?;
            match inherited {
                Some(ord) => ord,
                None => next_sort_order_tx(conn, parent_id)?,
            }
        } else {
            next_sort_order_tx(conn, parent_id)?
        };

        conn.execute(
            "INSERT INTO wiki_nodes (parent_id, kind, name, rel_path, sort_order, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![parent_id, seg_kind, *seg, cur_path, sort_order, now],
        )?;
        parent_id = Some(conn.last_insert_rowid());
        changed = true;
    }

    Ok((parent_id.unwrap_or(0), changed))
}

fn prune_empty_dirs_tx(conn: &Connection) -> std::result::Result<bool, rusqlite::Error> {
    let mut removed_any = false;
    loop {
        let deleted = conn.execute(
            "DELETE FROM wiki_nodes
             WHERE kind = 'dir'
               AND id NOT IN (SELECT DISTINCT parent_id FROM wiki_nodes WHERE parent_id IS NOT NULL)",
            [],
        )?;
        if deleted == 0 {
            break;
        }
        removed_any = true;
    }
    Ok(removed_any)
}

/// Persistent directory & page catalog backed by embedded SQLite (`wiki_catalog.db`).
#[derive(Clone)]
pub struct WikiCatalog {
    db_file: PathBuf,
    conn: Arc<StdMutex<Connection>>,
}

impl WikiCatalog {
    /// Open or create `wiki_catalog.db`.
    ///
    /// `db_path` is normally the LanceDB directory (`<data_dir>/lancedb`), in which case the
    /// catalog is placed beside it at `<data_dir>/wiki_catalog.db`.
    pub async fn open(db_path: impl AsRef<Path>) -> Result<Self> {
        let base = db_path.as_ref();
        let db_file = if base.file_name().and_then(|s| s.to_str()) == Some("lancedb") {
            base.with_file_name(CATALOG_DB_FILE)
        } else {
            base.join(CATALOG_DB_FILE)
        };

        if let Some(parent) = db_file.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let db_file_clone = db_file.clone();
        let conn = tokio::task::spawn_blocking(move || -> Result<Connection> {
            let conn = Connection::open(&db_file_clone).map_err(sqlite_err)?;
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA foreign_keys = ON;
                 CREATE TABLE IF NOT EXISTS wiki_nodes (
                     id          INTEGER PRIMARY KEY AUTOINCREMENT,
                     parent_id   INTEGER REFERENCES wiki_nodes(id) ON DELETE CASCADE,
                     kind        TEXT NOT NULL CHECK (kind IN ('file', 'dir')),
                     name        TEXT NOT NULL,
                     rel_path    TEXT NOT NULL UNIQUE,
                     sort_order  INTEGER NOT NULL DEFAULT 0,
                     updated_at  INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_wiki_nodes_parent
                     ON wiki_nodes(parent_id, sort_order, id);",
            )
            .map_err(sqlite_err)?;
            Ok(conn)
        })
        .await
        .map_err(|e| YaniaError::Internal(format!("sqlite open task failed: {e}")))??;

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM wiki_nodes", [], |r| r.get(0))
            .map_err(sqlite_err)?;

        info!(
            db = %db_file.display(),
            table = "wiki_nodes",
            nodes = count,
            "opened SQLite wiki catalog"
        );

        Ok(Self {
            db_file,
            conn: Arc::new(StdMutex::new(conn)),
        })
    }

    pub fn db_file(&self) -> &Path {
        &self.db_file
    }

    async fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> std::result::Result<T, rusqlite::Error> + Send + 'static,
        T: Send + 'static,
    {
        let conn_arc = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut conn = conn_arc
                .lock()
                .map_err(|_| YaniaError::Internal("sqlite mutex poisoned".into()))?;
            f(&mut conn).map_err(sqlite_err)
        })
        .await
        .map_err(|e| YaniaError::Internal(format!("sqlite task failed: {e}")))?
    }

    /// Reconcile SQLite `wiki_nodes` against live files on `fs` (lazy ID assignment + prune deleted).
    pub async fn reconcile_with_fs(&self, fs: &dyn FileSystem) -> Result<bool> {
        let mut entries = fs.list_markdown_files().await?;
        entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        let mut live_files: HashSet<String> = HashSet::with_capacity(entries.len());
        let mut live_dirs: HashSet<String> = HashSet::new();
        for e in &entries {
            live_files.insert(e.rel_path.clone());
            let mut cur = e.rel_path.as_str();
            while let Some((parent, _)) = cur.rsplit_once('/') {
                live_dirs.insert(parent.to_string());
                cur = parent;
            }
        }

        let rel_paths: Vec<String> = entries.into_iter().map(|e| e.rel_path).collect();
        let changed = self
            .with_conn(move |conn| {
                let tx = conn.transaction()?;
                let mut changed = false;

                let existing: Vec<(i64, String, String)> = {
                    let mut stmt = tx.prepare("SELECT id, kind, rel_path FROM wiki_nodes")?;
                    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                };

                for (id, kind, rel_path) in existing {
                    let alive = if kind == "file" {
                        live_files.contains(&rel_path)
                    } else {
                        live_dirs.contains(&rel_path)
                    };
                    if !alive {
                        tx.execute("DELETE FROM wiki_nodes WHERE id = ?1", params![id])?;
                        changed = true;
                    }
                }

                for rel in &rel_paths {
                    let (_, added) = ensure_path_tx(&tx, rel, "file")?;
                    if added {
                        changed = true;
                    }
                }

                tx.commit()?;
                Ok(changed)
            })
            .await?;

        if changed {
            debug!("SQLite wiki catalog reconciled with filesystem");
        }
        Ok(changed)
    }

    pub async fn get_by_id(&self, id: i64) -> Option<WikiNode> {
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, parent_id, kind, name, rel_path, sort_order, updated_at
                 FROM wiki_nodes WHERE id = ?1",
                params![id],
                map_row,
            )
            .optional()
        })
        .await
        .ok()
        .flatten()
    }

    pub async fn get_id_by_path(&self, rel_path: &str) -> Option<i64> {
        let norm = normalize_rel_path(rel_path).ok()?;
        self.with_conn(move |conn| lookup_id_by_path_tx(conn, &norm))
            .await
            .ok()
            .flatten()
    }

    /// Ensure `rel_path` has a lazy `AUTOINCREMENT` ID in SQLite `wiki_nodes`.
    pub async fn ensure_file(&self, rel_path: &str) -> Result<WikiNode> {
        let norm = normalize_rel_path(rel_path)?;
        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            let (id, _) = ensure_path_tx(&tx, &norm, "file")?;
            let node = tx.query_row(
                "SELECT id, parent_id, kind, name, rel_path, sort_order, updated_at
                 FROM wiki_nodes WHERE id = ?1",
                params![id],
                map_row,
            )?;
            tx.commit()?;
            Ok(node)
        })
        .await
    }

    /// Remove a file by ID (and prune empty ancestor dir nodes in SQLite).
    pub async fn remove_file_by_id(&self, id: i64) -> Result<()> {
        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM wiki_nodes WHERE id = ?1", params![id])?;
            prune_empty_dirs_tx(&tx)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Build the ordered sidebar tree directly from SQLite `wiki_nodes`.
    pub async fn build_tree(&self) -> Vec<CatalogTreeNode> {
        let rows = self
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, parent_id, kind, name, rel_path, sort_order, updated_at
                     FROM wiki_nodes
                     ORDER BY sort_order ASC, id ASC",
                )?;
                let mapped = stmt.query_map([], map_row)?;
                mapped.collect::<std::result::Result<Vec<_>, _>>()
            })
            .await
            .unwrap_or_default();

        let mut by_parent: BTreeMap<Option<i64>, Vec<&WikiNode>> = BTreeMap::new();
        for node in &rows {
            by_parent.entry(node.parent_id).or_default().push(node);
        }
        build_tree_level(&by_parent, None)
    }

    /// Move or reorder a node by ID in SQLite (preserving IDs!).
    pub async fn apply_move_updates(
        &self,
        moved_pairs: &[(String, String)],
        reordered: Option<(Option<i64>, i64, Option<i64>, &str)>,
    ) -> Result<()> {
        let pairs = moved_pairs.to_vec();
        let reorder = reordered.map(|(pid, mid, tid, pos)| (pid, mid, tid, pos.to_string()));

        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            let now = now_ms();

            for (src, dst) in &pairs {
                if let Some(id) = lookup_id_by_path_tx(&tx, src)? {
                    let parent_path = dst.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                    let parent_id = if parent_path.is_empty() {
                        None
                    } else {
                        let (pid, _) = ensure_path_tx(&tx, parent_path, "dir")?;
                        Some(pid)
                    };
                    let new_name = dst.rsplit('/').next().unwrap_or(dst.as_str());
                    let next_order = next_sort_order_tx(&tx, parent_id)?;
                    tx.execute(
                        "UPDATE wiki_nodes
                         SET parent_id = ?1, name = ?2, rel_path = ?3, sort_order = ?4, updated_at = ?5
                         WHERE id = ?6",
                        params![parent_id, new_name, dst, next_order, now, id],
                    )?;
                } else {
                    ensure_path_tx(&tx, dst, "file")?;
                }
            }

            prune_empty_dirs_tx(&tx)?;

            if let Some((parent_id, moving_id, target_id, position)) = reorder {
                let mut siblings: Vec<i64> = if let Some(pid) = parent_id {
                    let mut stmt = tx.prepare(
                        "SELECT id FROM wiki_nodes WHERE parent_id = ?1 ORDER BY sort_order ASC, id ASC",
                    )?;
                    let rows = stmt.query_map(params![pid], |r| r.get(0))?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                } else {
                    let mut stmt = tx.prepare(
                        "SELECT id FROM wiki_nodes WHERE parent_id IS NULL ORDER BY sort_order ASC, id ASC",
                    )?;
                    let rows = stmt.query_map([], |r| r.get(0))?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                };

                siblings.retain(|&id| id != moving_id);
                if let Some(tid) = target_id {
                    if let Some(pos_idx) = siblings.iter().position(|&id| id == tid) {
                        let insert_at = if position == "after" {
                            pos_idx + 1
                        } else {
                            pos_idx
                        };
                        siblings.insert(insert_at, moving_id);
                    } else {
                        siblings.push(moving_id);
                    }
                } else {
                    siblings.push(moving_id);
                }

                for (idx, id) in siblings.into_iter().enumerate() {
                    tx.execute(
                        "UPDATE wiki_nodes SET sort_order = ?1, updated_at = ?2 WHERE id = ?3",
                        params![idx as i64, now, id],
                    )?;
                }
            }

            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Update a directory node's `rel_path`/`name`/`parent_id` when moving a whole group.
    pub async fn move_dir_node(&self, dir_id: i64, new_rel_path: &str) -> Result<()> {
        let new_rel = new_rel_path.to_string();
        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM wiki_nodes WHERE id = ?1",
                    params![dir_id],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Ok(());
            }

            let parent_path = new_rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            let new_parent_id = if parent_path.is_empty() {
                None
            } else {
                let (pid, _) = ensure_path_tx(&tx, parent_path, "dir")?;
                Some(pid)
            };
            let new_name = new_rel.rsplit('/').next().unwrap_or(new_rel.as_str());
            let next_order = next_sort_order_tx(&tx, new_parent_id)?;
            let now = now_ms();

            tx.execute(
                "UPDATE wiki_nodes
                 SET parent_id = ?1, name = ?2, rel_path = ?3, sort_order = ?4, updated_at = ?5
                 WHERE id = ?6",
                params![new_parent_id, new_name, new_rel, next_order, now, dir_id],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }
}

fn build_tree_level(
    by_parent: &BTreeMap<Option<i64>, Vec<&WikiNode>>,
    parent_id: Option<i64>,
) -> Vec<CatalogTreeNode> {
    let Some(items) = by_parent.get(&parent_id) else {
        return Vec::new();
    };

    let dir_names: HashSet<String> = items
        .iter()
        .filter(|n| n.kind == "dir")
        .map(|n| n.name.to_ascii_lowercase())
        .collect();

    let mut consumed_file_ids: HashSet<i64> = HashSet::new();
    let mut index_by_dir_name: HashMap<String, (i64, String)> = HashMap::new();
    for n in items {
        if n.kind == "file" {
            let stem = strip_md_ext(&n.name).to_ascii_lowercase();
            if dir_names.contains(&stem) && !index_by_dir_name.contains_key(&stem) {
                consumed_file_ids.insert(n.id);
                index_by_dir_name.insert(stem, (n.id, n.rel_path.clone()));
            }
        }
    }

    let mut out = Vec::new();
    for n in items {
        if n.kind == "file" {
            if consumed_file_ids.contains(&n.id) {
                continue;
            }
            out.push(CatalogTreeNode {
                id: n.id,
                kind: "file",
                name: n.name.clone(),
                path: Some(n.rel_path.clone()),
                index_id: None,
                index_path: None,
                children: Vec::new(),
            });
        } else {
            let key = n.name.to_ascii_lowercase();
            let (index_id, index_path) = index_by_dir_name
                .get(&key)
                .map(|(id, p)| (Some(*id), Some(p.clone())))
                .unwrap_or((None, None));
            out.push(CatalogTreeNode {
                id: n.id,
                kind: "group",
                name: n.name.clone(),
                path: None,
                index_id,
                index_path,
                children: build_tree_level(by_parent, Some(n.id)),
            });
        }
    }
    out
}

/// Spawn an independent filesystem watcher that synchronizes changes into SQLite
/// [`WikiCatalog`] (`wiki_nodes` table), separate from the vector indexer's watcher.
pub fn spawn_catalog_watcher(
    catalog: WikiCatalog,
    fs: Arc<dyn FileSystem>,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(err) = catalog.reconcile_with_fs(fs.as_ref()).await {
            warn!(error = %err, "initial SQLite catalog reconciliation failed");
        }

        let (tx, mut rx) = mpsc::channel::<FsEvent>(256);
        let _watch_handle = match fs.watch(tx) {
            Ok(h) => h,
            Err(err) => {
                warn!(error = %err, "SQLite catalog watcher failed to start");
                return;
            }
        };

        info!("started independent filesystem -> SQLite wiki_nodes catalog sync");

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                maybe_ev = rx.recv() => {
                    if maybe_ev.is_none() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    while rx.try_recv().is_ok() {}
                    if let Err(err) = catalog.reconcile_with_fs(fs.as_ref()).await {
                        warn!(error = %err, "SQLite catalog watcher reconciliation failed");
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_catalog() -> (tempfile::TempDir, WikiCatalog) {
        let dir = tempfile::tempdir().unwrap();
        let catalog = WikiCatalog::open(dir.path().join("lancedb")).await.unwrap();
        (dir, catalog)
    }

    #[tokio::test]
    async fn lazy_autoincrement_ids_and_same_name_group_home() {
        let (_dir, catalog) = test_catalog().await;
        let guide = catalog.ensure_file("docs/guide.md").await.unwrap();
        let home = catalog.ensure_file("docs.md").await.unwrap();
        // The ancestor directory is materialised lazily first, so IDs start at the group.
        assert!(guide.id > 0);
        assert!(home.id > guide.id, "IDs must be allocated lazily");

        // `docs.md` acts as the home page of group `docs` and is not a duplicate file leaf.
        let tree = catalog.build_tree().await;
        assert_eq!(tree.len(), 1);
        let group = &tree[0];
        assert_eq!(group.kind, "group");
        assert_eq!(group.name, "docs");
        assert_eq!(group.index_path.as_deref(), Some("docs.md"));
        assert_eq!(group.children.len(), 1);
        assert_eq!(group.children[0].path.as_deref(), Some("docs/guide.md"));

        let by_id = catalog.get_by_id(guide.id).await.unwrap();
        assert_eq!(by_id.rel_path, "docs/guide.md");
        assert_eq!(
            catalog.get_id_by_path("docs/guide.md").await,
            Some(guide.id)
        );
    }

    #[tokio::test]
    async fn move_and_reorder_preserve_ids() {
        let (_dir, catalog) = test_catalog().await;
        let a = catalog.ensure_file("a.md").await.unwrap();
        let b = catalog.ensure_file("b.md").await.unwrap();
        let c = catalog.ensure_file("c.md").await.unwrap();

        catalog
            .apply_move_updates(&[("a.md".to_string(), "notes/a.md".to_string())], None)
            .await
            .unwrap();
        let moved = catalog.get_by_id(a.id).await.unwrap();
        assert_eq!(moved.rel_path, "notes/a.md");
        assert_eq!(
            catalog.get_id_by_path("notes/a.md").await,
            Some(a.id),
            "moving must preserve the SQLite ID"
        );

        // Put `c` before `b`.
        catalog
            .apply_move_updates(&[], Some((None, c.id, Some(b.id), "before")))
            .await
            .unwrap();
        let tree = catalog.build_tree().await;
        let roots: Vec<&str> = tree.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(roots, vec!["c.md", "b.md", "notes"]);
        assert!(catalog.get_by_id(c.id).await.is_some());
    }

    #[tokio::test]
    async fn remove_prunes_empty_directories() {
        let (_dir, catalog) = test_catalog().await;
        let node = catalog.ensure_file("deep/nested/note.md").await.unwrap();
        assert_eq!(catalog.build_tree().await[0].kind, "group");
        catalog.remove_file_by_id(node.id).await.unwrap();
        assert!(catalog.build_tree().await.is_empty());
    }
}
