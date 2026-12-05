use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use ignore::WalkBuilder;
use notify_debouncer_full::notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache, new_debouncer};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::error::{Result, YaniaError};
use crate::fs::{
    FileEntry, FileMeta, FileSystem, FsEvent, WatchHandle, canonical_starts_with,
    has_hidden_segment, is_always_ignored_rel_path, is_editor_temp_filename, is_markdown_rel_path,
    normalize_rel_path,
};

struct LocalWatchHandle {
    _debouncer: Debouncer<RecommendedWatcher, RecommendedCache>,
}

impl WatchHandle for LocalWatchHandle {}

/// Local disk implementation of the pluggable [`FileSystem`] trait.
///
/// - Uses `ignore::WalkBuilder` for scanning (respects `.gitignore`, `.ignore`, `.yaniaignore`).
/// - Enforces `canonicalize()` root sandboxing on every read/stat/write to block `..` and symlink
///   escape, with Windows `\\?\` canonical prefixes normalized before comparison.
/// - Uses `notify-debouncer-full` for cross-platform debounced watching.
#[derive(Debug, Clone)]
pub struct LocalFileSystem {
    canonical_root: PathBuf,
    debounce: Duration,
}

impl LocalFileSystem {
    pub fn new(root: impl AsRef<Path>, debounce_ms: u64) -> Result<Self> {
        let root_ref = root.as_ref();
        if !root_ref.exists() || !root_ref.is_dir() {
            return Err(YaniaError::InvalidRoot(root_ref.to_path_buf()));
        }
        let canonical_root = std::fs::canonicalize(root_ref)
            .map_err(|_| YaniaError::InvalidRoot(root_ref.to_path_buf()))?;

        Ok(Self {
            canonical_root,
            debounce: Duration::from_millis(debounce_ms.max(50)),
        })
    }

    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    fn is_ignored_rel_path(&self, _rel_path: &str) -> bool {
        // Built-ins only; user ignore files are honored by the scanner and are deliberately
        // writable (the user's own exclusion choice, not a security boundary).
        false
    }

    /// Resolve a relative path to a canonical absolute path strictly inside `self.canonical_root`.
    async fn resolve_existing_safe_path(
        &self,
        rel_path: &str,
    ) -> Result<Option<(String, PathBuf)>> {
        let normalized = normalize_rel_path(rel_path)?;
        if self.is_ignored_rel_path(&normalized) {
            return Ok(None);
        }

        let joined = self.canonical_root.join(&normalized);
        let canonical = match tokio::fs::canonicalize(&joined).await {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(YaniaError::Io(e)),
        };

        if !canonical_starts_with(&canonical, &self.canonical_root) {
            return Err(YaniaError::PathOutOfBounds(rel_path.to_string()));
        }

        Ok(Some((normalized, canonical)))
    }

    /// Resolve a path that may **not exist yet**, for write/delete operations.
    ///
    /// Walks down from the root, canonicalizes the deepest existing ancestor and verifies it stays
    /// inside the root — that check is what blocks a symlinked intermediate directory
    /// (`root/link -> /etc`) from turning this into an arbitrary-file-write primitive.
    async fn resolve_writable_safe_path(&self, rel_path: &str) -> Result<(String, PathBuf)> {
        let normalized = normalize_rel_path(rel_path)?;
        if self.is_ignored_rel_path(&normalized) {
            return Err(YaniaError::PathOutOfBounds(normalized));
        }
        // The scanner hard-codes `hidden(true)`, so a dotted segment is unconditionally invisible
        // to the index. Refusing the write beats silently creating a document that vanishes.
        if has_hidden_segment(&normalized) {
            return Err(YaniaError::InvalidPath(
                normalized,
                "hidden (dotted) paths are never indexed".into(),
            ));
        }
        let file_name = normalized.rsplit('/').next().unwrap_or(normalized.as_str());
        if is_editor_temp_filename(file_name) {
            return Err(YaniaError::InvalidPath(
                normalized,
                "editor temporary/swap files cannot be written".into(),
            ));
        }
        if !is_markdown_rel_path(&normalized) {
            return Err(YaniaError::InvalidPath(
                normalized,
                "only .md / .markdown files can be written".into(),
            ));
        }

        let segments: Vec<&str> = normalized.split('/').collect();
        let mut deepest = self.canonical_root.clone();
        let mut resolved_depth = 0usize;
        for (i, seg) in segments.iter().enumerate() {
            let candidate = deepest.join(seg);
            if tokio::fs::symlink_metadata(&candidate).await.is_ok() {
                deepest = candidate;
                resolved_depth = i + 1;
            } else {
                break;
            }
        }

        let canonical_deepest = tokio::fs::canonicalize(&deepest)
            .await
            .map_err(|e| YaniaError::Fs(format!("failed to resolve '{normalized}': {e}")))?;
        if !canonical_starts_with(&canonical_deepest, &self.canonical_root) {
            return Err(YaniaError::PathOutOfBounds(normalized));
        }

        let mut target = canonical_deepest;
        for seg in &segments[resolved_depth..] {
            target = target.join(seg);
        }
        if !canonical_starts_with(&target, &self.canonical_root) {
            return Err(YaniaError::PathOutOfBounds(normalized.clone()));
        }

        if let Ok(meta) = tokio::fs::symlink_metadata(&target).await {
            if meta.is_dir() {
                return Err(YaniaError::InvalidPath(
                    normalized,
                    "target path is an existing directory".into(),
                ));
            }
            if meta.file_type().is_symlink() {
                // Overwriting through a symlink: only allow it if the real target is in-root.
                let canonical_target = tokio::fs::canonicalize(&target).await?;
                if !canonical_starts_with(&canonical_target, &self.canonical_root) {
                    return Err(YaniaError::PathOutOfBounds(normalized));
                }
                return Ok((normalized, canonical_target));
            }
        }

        Ok((normalized, target))
    }

    fn path_to_rel_string(canonical_root: &Path, path: &Path) -> Option<String> {
        let rel = if let Ok(r) = path.strip_prefix(canonical_root) {
            r.to_path_buf()
        } else if let Ok(canon) = std::fs::canonicalize(path) {
            canon.strip_prefix(canonical_root).ok()?.to_path_buf()
        } else {
            // Handle deleted paths on macOS where `/var` vs `/private/var` may differ.
            let mut ancestor = path;
            let mut tail = Vec::new();
            let mut resolved = None;
            while let Some(parent) = ancestor.parent() {
                if let Some(name) = ancestor.file_name() {
                    tail.push(name.to_os_string());
                }
                if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                    if let Ok(prefix_rel) = canon_parent.strip_prefix(canonical_root) {
                        let mut rebuilt = prefix_rel.to_path_buf();
                        for part in tail.into_iter().rev() {
                            rebuilt.push(part);
                        }
                        resolved = Some(rebuilt);
                        break;
                    }
                }
                ancestor = parent;
            }
            resolved?
        };

        let mut parts = Vec::new();
        for comp in rel.components() {
            match comp {
                std::path::Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
                std::path::Component::CurDir => continue,
                _ => return None,
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(parts.join("/"))
    }
}

fn metadata_to_file_meta(meta: &std::fs::Metadata) -> FileMeta {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let file_size = meta.len().min(i64::MAX as u64) as i64;
    FileMeta {
        mtime_ns,
        file_size,
        etag: None,
    }
}

#[async_trait]
impl FileSystem for LocalFileSystem {
    fn kind(&self) -> &'static str {
        "local"
    }

    fn source_id(&self) -> String {
        format!("local:{}", self.canonical_root.to_string_lossy())
    }

    fn display_root(&self) -> String {
        self.canonical_root.to_string_lossy().into_owned()
    }

    async fn list_markdown_files(&self) -> Result<Vec<FileEntry>> {
        let root = self.canonical_root.clone();

        tokio::task::spawn_blocking(move || -> Result<Vec<FileEntry>> {
            let mut builder = WalkBuilder::new(&root);
            builder
                .hidden(true)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .ignore(true)
                .require_git(false)
                .follow_links(false)
                .add_custom_ignore_filename(".yaniaignore");

            let mut entries = Vec::new();
            for dent in builder.build() {
                let entry = match dent {
                    Ok(e) => e,
                    Err(err) => {
                        warn!(error = %err, "skipping unreadable directory entry during scan");
                        continue;
                    }
                };
                if entry.depth() == 0 {
                    continue;
                }
                let Some(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }

                let path = entry.path();
                let Ok(canonical_file) = std::fs::canonicalize(path) else {
                    continue;
                };
                if !canonical_starts_with(&canonical_file, &root) {
                    continue;
                }

                let Some(rel_path) = Self::path_to_rel_string(&root, &canonical_file) else {
                    continue;
                };

                if !is_markdown_rel_path(&rel_path) {
                    continue;
                }

                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                entries.push(FileEntry {
                    rel_path,
                    meta: metadata_to_file_meta(&meta),
                });
            }

            entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
            Ok(entries)
        })
        .await
        .map_err(|e| YaniaError::Internal(format!("scan task failed: {e}")))?
    }

    async fn stat(&self, rel_path: &str) -> Result<Option<FileMeta>> {
        let Some((normalized, canonical)) = self.resolve_existing_safe_path(rel_path).await? else {
            return Ok(None);
        };
        if !is_markdown_rel_path(&normalized) {
            return Ok(None);
        }

        let meta = match tokio::fs::metadata(&canonical).await {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(YaniaError::Io(e)),
        };

        if !meta.is_file() {
            return Ok(None);
        }

        Ok(Some(metadata_to_file_meta(&meta)))
    }

    async fn read_bytes(&self, rel_path: &str) -> Result<Vec<u8>> {
        let Some((_normalized, canonical)) = self.resolve_existing_safe_path(rel_path).await?
        else {
            return Err(YaniaError::NotFound(rel_path.to_string()));
        };

        let meta = tokio::fs::metadata(&canonical).await?;
        if !meta.is_file() {
            return Err(YaniaError::NotFound(rel_path.to_string()));
        }

        Ok(tokio::fs::read(&canonical).await?)
    }

    async fn write_text(&self, rel_path: &str, content: &str) -> Result<()> {
        let (normalized, target) = self.resolve_writable_safe_path(rel_path).await?;
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                YaniaError::Fs(format!(
                    "failed to create parent directory for '{normalized}': {e}"
                ))
            })?;
        }
        tokio::fs::write(&target, content.as_bytes())
            .await
            .map_err(|e| YaniaError::Fs(format!("failed to write '{normalized}': {e}")))?;

        // Post-write recheck: if anything swapped in a symlink between the ancestor check and the
        // write, reject instead of leaving bytes outside the sandbox.
        let canonical_target = tokio::fs::canonicalize(&target)
            .await
            .map_err(|e| YaniaError::Fs(format!("failed to verify '{normalized}': {e}")))?;
        if !canonical_starts_with(&canonical_target, &self.canonical_root) {
            let _ = tokio::fs::remove_file(&target).await;
            return Err(YaniaError::PathOutOfBounds(normalized));
        }
        Ok(())
    }

    async fn delete_file(&self, rel_path: &str) -> Result<()> {
        let (normalized, target) = self.resolve_writable_safe_path(rel_path).await?;
        match tokio::fs::remove_file(&target).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(YaniaError::NotFound(normalized))
            }
            Err(e) => Err(YaniaError::Fs(format!(
                "failed to delete '{normalized}': {e}"
            ))),
        }
    }

    fn writable(&self) -> bool {
        true
    }

    fn watch(&self, tx: mpsc::Sender<FsEvent>) -> Result<Box<dyn WatchHandle>> {
        let canonical_root = self.canonical_root.clone();

        let mut debouncer = new_debouncer(
            self.debounce,
            None,
            move |result: DebounceEventResult| match result {
                Ok(events) => {
                    for debounced in events {
                        for path in &debounced.event.paths {
                            let Some(rel_path) = Self::path_to_rel_string(&canonical_root, path)
                            else {
                                continue;
                            };

                            if is_always_ignored_rel_path(&rel_path) {
                                continue;
                            }

                            let file_name = rel_path.rsplit('/').next().unwrap_or(&rel_path);
                            if is_editor_temp_filename(file_name) {
                                continue;
                            }

                            // Keep both markdown files AND potential directory paths (directory
                            // deletion/rename) so the worker can perform prefix cleanup.
                            let looks_like_non_md_file =
                                path.is_file() && !is_markdown_rel_path(&rel_path);
                            if looks_like_non_md_file {
                                continue;
                            }

                            debug!(rel_path = %rel_path, kind = ?debounced.event.kind, "fs event");
                            if let Err(err) = tx.try_send(FsEvent::DirtyPath(rel_path)) {
                                match err {
                                    mpsc::error::TrySendError::Full(_) => {
                                        warn!("fs event channel full, scheduling full rescan");
                                        let _ = tx.try_send(FsEvent::RescanAll);
                                    }
                                    mpsc::error::TrySendError::Closed(_) => return,
                                }
                            }
                        }
                    }
                }
                Err(errors) => {
                    for err in errors {
                        warn!(error = %err, "filesystem watcher error, triggering rescan");
                    }
                    let _ = tx.try_send(FsEvent::RescanAll);
                }
            },
        )
        .map_err(|e| YaniaError::Watcher(format!("failed to create debounced watcher: {e}")))?;

        debouncer
            .watch(&self.canonical_root, RecursiveMode::Recursive)
            .map_err(|e| YaniaError::Watcher(format!("failed to watch root directory: {e}")))?;

        Ok(Box::new(LocalWatchHandle {
            _debouncer: debouncer,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn local_fs_lists_and_reads_markdown_and_blocks_escape() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("notes")).unwrap();
        std::fs::create_dir_all(root.join(".yania")).unwrap();
        std::fs::write(root.join("README.md"), "# Hello").unwrap();
        std::fs::write(root.join("notes/guide.markdown"), "Body").unwrap();
        std::fs::write(root.join("notes/ignore.txt"), "skip").unwrap();
        std::fs::write(root.join(".yania/internal.md"), "skip").unwrap();

        let fs = LocalFileSystem::new(root, 200).unwrap();
        let files = fs.list_markdown_files().await.unwrap();
        let paths: Vec<_> = files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(paths, vec!["README.md", "notes/guide.markdown"]);

        assert_eq!(fs.read_text("README.md").await.unwrap(), "# Hello");
        assert!(fs.read_text("../outside.md").await.is_err());
        assert!(fs.stat("notes/ignore.txt").await.unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_fs_blocks_symlink_escape() {
        let root_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let secret = outside_dir.path().join("secret.md");
        std::fs::write(&secret, "top secret").unwrap();
        std::os::unix::fs::symlink(&secret, root_dir.path().join("escape.md")).unwrap();

        let fs = LocalFileSystem::new(root_dir.path(), 200).unwrap();
        let files = fs.list_markdown_files().await.unwrap();
        assert!(files.is_empty());

        let err = fs.read_text("escape.md").await.unwrap_err();
        assert!(matches!(err, YaniaError::PathOutOfBounds(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_fs_write_roundtrip_and_rejections() {
        let root_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let root = root_dir.path();

        // A symlinked directory pointing out of the root: writing "through" it must fail.
        std::os::unix::fs::symlink(outside_dir.path(), root.join("link")).unwrap();
        // The user's own ignore rules stay the user's choice: writable, just not indexed.
        std::fs::write(root.join(".gitignore"), "drafts/\n").unwrap();

        let fs = LocalFileSystem::new(root, 200).unwrap();
        assert!(fs.writable());

        fs.write_text("notes/deep/new.md", "# 新建\n\n正文。\n")
            .await
            .unwrap();
        assert_eq!(
            fs.read_text("notes/deep/new.md").await.unwrap(),
            "# 新建\n\n正文。\n"
        );

        fs.write_text("notes/deep/new.md", "# 改写\n")
            .await
            .unwrap();
        assert_eq!(fs.read_text("notes/deep/new.md").await.unwrap(), "# 改写\n");

        fs.write_text("drafts/idea.md", "# 草稿\n").await.unwrap();
        let listed: Vec<String> = fs
            .list_markdown_files()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.rel_path)
            .collect();
        assert_eq!(listed, vec!["notes/deep/new.md".to_string()]);

        for (label, path) in [
            ("parent traversal", "../escape.md"),
            ("deep traversal", "notes/../../escape.md"),
            ("absolute path", "/tmp/escape.md"),
            ("non-markdown", "notes.txt"),
            ("hidden dotfile", ".webnote.md"),
            ("hidden directory", ".trash/old.md"),
            ("editor swap file", "notes.swp"),
            ("editor backup file", "notes~"),
            ("empty segment", "notes//a.md"),
            ("dot segment", "notes/./a.md"),
            ("windows reserved", "docs/CON.md"),
            ("windows reserved lower", "nul.markdown"),
            ("windows drive", "C:/escape.md"),
            ("UNC prefix", r"\\server\share\a.md"),
        ] {
            match fs.write_text(path, "# x\n").await {
                Err(err) => assert!(
                    matches!(
                        err,
                        YaniaError::PathOutOfBounds(_) | YaniaError::InvalidPath(..)
                    ),
                    "{label} ({path}) produced {err:?}"
                ),
                Ok(()) => panic!("{label} ({path}) was NOT rejected"),
            }
            assert!(
                !outside_dir.path().join("escape.md").exists(),
                "{label} wrote outside the root"
            );
        }

        let err = fs.write_text("link/evil.md", "# x\n").await.unwrap_err();
        assert!(matches!(err, YaniaError::PathOutOfBounds(_)), "{err:?}");
        assert!(!outside_dir.path().join("evil.md").exists());

        fs.delete_file("notes/deep/new.md").await.unwrap();
        assert!(!root.join("notes/deep/new.md").exists());
        assert!(matches!(
            fs.delete_file("notes/deep/new.md").await.unwrap_err(),
            YaniaError::NotFound(_)
        ));
    }

    #[tokio::test]
    async fn existing_files_with_reserved_names_are_not_indexed() {
        // A file cannot be created with a reserved device name on Windows, but a macOS-authored
        // directory could be synced and must not enter the index on either platform.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("ok.md"), "# ok\n").unwrap();
        #[cfg(unix)]
        {
            std::fs::write(dir.path().join("CON.md"), "# reserved\n").unwrap();
            std::fs::write(dir.path().join("nul.markdown"), "# reserved\n").unwrap();
        }
        let fs = LocalFileSystem::new(dir.path(), 200).unwrap();
        let paths: Vec<String> = fs
            .list_markdown_files()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.rel_path)
            .collect();
        assert_eq!(paths, vec!["ok.md"]);
    }
}
