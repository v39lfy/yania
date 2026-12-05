//! Cross-platform filesystem abstraction and path-safety helpers.
//!
//! Every path that enters the indexer, DAO, MCP tools or catalog is normalized to a POSIX-style
//! relative path (`a/b.md`). Normalization is deliberately strict: it is the first line of defense
//! against path traversal, Windows drive/UNC escapes, reserved device names and NUL injection.

pub mod local;

use std::path::Path;

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::error::{Result, YaniaError};

pub use local::LocalFileSystem;

/// Metadata for a single Markdown document in any pluggable `FileSystem`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    /// Modification timestamp in Unix nanoseconds (0 if the backend does not report mtime).
    pub mtime_ns: i64,
    /// Document size in bytes.
    pub file_size: i64,
    /// Optional backend-provided entity tag / object version for fast-path checks.
    pub etag: Option<String>,
}

/// Entry returned when listing Markdown documents in a `FileSystem`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// POSIX-style normalized relative path (e.g. `"docs/arch.md"`).
    pub rel_path: String,
    pub meta: FileMeta,
}

/// Change notification emitted by a `FileSystem::watch` stream.
///
/// Events are treated strictly as dirty hints — the indexer always reconciles against live
/// `stat` / `list_markdown_files` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsEvent {
    /// A relative path (file or directory) may have been created, modified, renamed or deleted.
    DirtyPath(String),
    /// Request a full incremental reconciliation (e.g. watcher queue overflow).
    RescanAll,
}

/// Guard handle for an active watcher. Dropping this handle stops background watching.
pub trait WatchHandle: Send + Sync {}

/// Pluggable document source abstraction.
#[async_trait]
pub trait FileSystem: Send + Sync + 'static {
    /// Short backend kind identifier (e.g. `"local"`).
    fn kind(&self) -> &'static str;

    /// Stable canonical identifier for this root (used to derive the default data directory).
    fn source_id(&self) -> String;

    /// Human-readable root location (displayed in CLI and `index_status`).
    fn display_root(&self) -> String;

    /// Enumerate all indexable Markdown files currently present under this filesystem root.
    async fn list_markdown_files(&self) -> Result<Vec<FileEntry>>;

    /// Fetch live metadata for a single relative path.
    ///
    /// Returns `Ok(None)` if the path does not exist, is a directory, is ignored, or is not a
    /// Markdown file.
    async fn stat(&self, rel_path: &str) -> Result<Option<FileMeta>>;

    /// Read the raw bytes of a document at `rel_path`.
    async fn read_bytes(&self, rel_path: &str) -> Result<Vec<u8>>;

    /// Read a document as UTF-8 text (lossy fallback for non-UTF-8 sequences).
    async fn read_text(&self, rel_path: &str) -> Result<String> {
        let bytes = self.read_bytes(rel_path).await?;
        Ok(match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(&e.into_bytes()).into_owned(),
        })
    }

    /// Start observing changes under this filesystem and send hints into `tx`.
    ///
    /// Dropping the returned [`WatchHandle`] stops the watcher cleanly.
    fn watch(&self, tx: mpsc::Sender<FsEvent>) -> Result<Box<dyn WatchHandle>>;

    /// Create or overwrite a Markdown document, creating parent directories as needed.
    ///
    /// Implementations MUST enforce the same root sandbox as reads — this is exposed to MCP
    /// clients, so a path escape here would be an arbitrary-file-write primitive.
    async fn write_text(&self, rel_path: &str, content: &str) -> Result<()> {
        let _ = (rel_path, content);
        Err(YaniaError::Unsupported(format!(
            "`{}` backend is read-only",
            self.kind()
        )))
    }

    /// Delete a Markdown document (leaves empty parent directories in place).
    async fn delete_file(&self, rel_path: &str) -> Result<()> {
        let _ = rel_path;
        Err(YaniaError::Unsupported(format!(
            "`{}` backend is read-only",
            self.kind()
        )))
    }

    /// Whether this backend supports writes.
    fn writable(&self) -> bool {
        false
    }
}

/// Normalize a user- or event-supplied relative path into POSIX form (`a/b/c.md`).
///
/// Rejects, on every platform so a synced workspace behaves identically on macOS and Windows:
/// - NUL bytes and empty paths
/// - leading `/` or `\`, drive prefixes (`C:` / `c:/...`), UNC prefixes (`\\server\share`)
/// - `..` traversal and `.`/empty segments (`a//b`, `a/./b`, trailing `/`)
/// - Windows reserved device names in any segment (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`,
///   `LPT1..9`, extension-insensitive: `docs/CON.md`, `nul.markdown`, `COM1/a.md`).
pub fn normalize_rel_path(raw: &str) -> Result<String> {
    if raw.contains('\0') {
        return Err(YaniaError::InvalidPath(
            raw.to_string(),
            "path contains NUL byte".into(),
        ));
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(YaniaError::InvalidPath(
            raw.to_string(),
            "path must not be empty".into(),
        ));
    }
    // Absolute POSIX paths and Windows UNC roots both begin with a separator.
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(YaniaError::PathOutOfBounds(raw.to_string()));
    }
    // Windows drive prefix: `C:` / `c:/...` / `c:relative`.
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        return Err(YaniaError::PathOutOfBounds(raw.to_string()));
    }

    let replaced = trimmed.replace('\\', "/");
    let mut segments = Vec::new();
    for segment in replaced.split('/') {
        match segment {
            "" => {
                return Err(YaniaError::InvalidPath(
                    raw.to_string(),
                    "path contains an empty segment".into(),
                ));
            }
            "." => {
                return Err(YaniaError::InvalidPath(
                    raw.to_string(),
                    "path contains a `.` segment".into(),
                ));
            }
            ".." => return Err(YaniaError::PathOutOfBounds(raw.to_string())),
            seg => {
                reject_windows_reserved_segment(seg)?;
                segments.push(seg);
            }
        }
    }

    if segments.is_empty() {
        return Err(YaniaError::InvalidPath(
            raw.to_string(),
            "path resolves to root".into(),
        ));
    }

    Ok(segments.join("/"))
}

/// Reject a path segment whose extension-stripped name is a Windows reserved device name.
/// Applied on every platform so a note library synchronized between macOS and Windows cannot
/// contain a file either side refuses to handle.
pub fn reject_windows_reserved_segment(segment: &str) -> Result<()> {
    let base = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && matches!(base.as_bytes()[3], b'1'..=b'9'));
    if reserved {
        return Err(YaniaError::InvalidPath(
            segment.to_string(),
            "Windows reserved device name is not allowed".into(),
        ));
    }
    Ok(())
}

/// Strip a Windows `\\?\` verbatim prefix and rewrite `\\?\UNC\server\share` back to
/// `\\server\share`, so canonical paths compare correctly against a plain root.
///
/// Implemented as pure string handling (not `cfg(windows)`) so it can be unit-tested on macOS.
pub fn strip_verbatim_prefix_str(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        return rest.to_string();
    }
    path.to_string()
}

/// Canonical path rendered with verbatim prefixes stripped and separators normalized to `/`.
pub fn canonical_path_string(path: &Path) -> String {
    strip_verbatim_prefix_str(&path.to_string_lossy()).replace('\\', "/")
}

/// Cross-platform "is `child` inside `base`" comparison for canonicalized paths.
///
/// Windows canonicalization returns `\\?\C:\...`; without prefix stripping a plain
/// `canonicalize(root)` comparison can misjudge containment. Windows paths also compare
/// case-insensitively.
pub fn canonical_starts_with(child: &Path, base: &Path) -> bool {
    let child_s = canonical_path_string(child);
    let base_s = canonical_path_string(base);
    #[cfg(windows)]
    let (child_s, base_s) = (child_s.to_lowercase(), base_s.to_lowercase());
    if child_s == base_s {
        return true;
    }
    let base_trimmed = base_s.trim_end_matches('/');
    child_s
        .strip_prefix(base_trimmed)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Returns true if a normalized relative path points to an indexable Markdown file.
pub fn is_markdown_rel_path(rel_path: &str) -> bool {
    if is_always_ignored_rel_path(rel_path) {
        return false;
    }
    // A note library synced from another OS can contain names that Windows cannot represent.
    // Keep them out of the index on every platform so results are identical everywhere.
    if rel_path
        .split('/')
        .any(|seg| reject_windows_reserved_segment(seg).is_err())
    {
        return false;
    }

    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if is_editor_temp_filename(file_name) {
        return false;
    }

    let lower = file_name.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

/// Returns true for built-in ignored directories/files.
pub fn is_always_ignored_rel_path(rel_path: &str) -> bool {
    for seg in rel_path.split('/') {
        if matches!(
            seg,
            ".git" | ".yania" | "node_modules" | "target" | ".DS_Store"
        ) {
            return true;
        }
    }
    false
}

/// Returns true for common editor temporary/swap filenames.
pub fn is_editor_temp_filename(file_name: &str) -> bool {
    file_name.is_empty()
        || file_name == ".DS_Store"
        || file_name.starts_with('~')
        || file_name.starts_with(".#")
        || file_name.ends_with('~')
        || file_name.ends_with(".swp")
        || file_name.ends_with(".swo")
        || file_name.ends_with(".swx")
        || file_name.ends_with(".tmp")
        || (file_name.starts_with('#') && file_name.ends_with('#'))
}

/// Hidden (dotted) segment check used by the write path.
pub fn has_hidden_segment(rel_path: &str) -> bool {
    rel_path.split('/').any(|seg| seg.starts_with('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_valid_paths() {
        assert_eq!(normalize_rel_path("notes/a.md").unwrap(), "notes/a.md");
        assert_eq!(
            normalize_rel_path(r"notes\sub\a.md").unwrap(),
            "notes/sub/a.md"
        );
        assert_eq!(
            normalize_rel_path(" docs/Guide.MARKDOWN ").unwrap(),
            "docs/Guide.MARKDOWN"
        );
    }

    #[test]
    fn normalize_rejects_traversal_absolute_and_empty_segments() {
        for bad in [
            "../secret.md",
            "notes/../../secret.md",
            "/etc/passwd",
            r"\server\share\a.md",
            r"\\server\share\a.md",
            "C:/Windows/a.md",
            "c:relative.md",
            "notes//a.md",
            "notes/./a.md",
            "notes/a.md/",
            "",
            "   ",
            "a\0b.md",
        ] {
            assert!(normalize_rel_path(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn reserved_windows_device_names_are_rejected_on_every_platform() {
        for bad in [
            "CON.md",
            "docs/CON.md",
            "nul.markdown",
            "docs/Aux.foo.md",
            "PRN",
            "COM1/a.md",
            "lpt9.md",
            "README/COM3.txt.md",
        ] {
            assert!(normalize_rel_path(bad).is_err(), "{bad:?} was accepted");
        }
        for ok in [
            "console.md",
            "nullable.md",
            "COM0.md",
            "LPT10.md",
            "auxiliary/guide.md",
            "con-notes.md",
        ] {
            assert!(normalize_rel_path(ok).is_ok(), "{ok:?} was rejected");
        }
    }

    #[test]
    fn verbatim_prefix_is_stripped_for_comparison() {
        assert_eq!(
            strip_verbatim_prefix_str(r"\\?\C:\notes\a.md"),
            r"C:\notes\a.md"
        );
        assert_eq!(
            strip_verbatim_prefix_str(r"\\?\UNC\server\share\a.md"),
            r"\\server\share\a.md"
        );
        assert_eq!(
            strip_verbatim_prefix_str(r"C:\notes\a.md"),
            r"C:\notes\a.md"
        );
        assert!(canonical_starts_with(
            Path::new(r"\\?\C:\notes\sub"),
            Path::new(r"C:\notes")
        ));
        assert!(canonical_starts_with(
            Path::new(r"\\?\UNC\srv\share\notes\a.md"),
            Path::new(r"\\srv\share\notes")
        ));
        assert!(!canonical_starts_with(
            Path::new(r"\\?\C:\notes2\a.md"),
            Path::new(r"C:\notes")
        ));
    }

    #[test]
    fn markdown_filter_checks_extensions_and_ignored() {
        assert!(is_markdown_rel_path("README.md"));
        assert!(is_markdown_rel_path("docs/Guide.MARKDOWN"));
        assert!(!is_markdown_rel_path("docs/image.png"));
        assert!(!is_markdown_rel_path(".yania/notes.md"));
        assert!(!is_markdown_rel_path(".git/README.md"));
        assert!(!is_markdown_rel_path("docs/~temp.md"));
        assert!(!is_markdown_rel_path("docs/a.md.swp"));
        assert!(has_hidden_segment(".trash/a.md"));
        assert!(!has_hidden_segment("docs/a.md"));
    }
}
