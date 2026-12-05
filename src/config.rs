//! Configuration model and TOML loading.
//!
//! Precedence, highest first: **CLI flag > environment variable > config file > built-in default**.
//! clap resolves the CLI/env pair; [`LoadedConfig`] supplies the layer beneath that.
//!
//! Relative paths inside the config file resolve against **the config file's own directory**, not
//! the process working directory, so a long-running app started by launchd/Explorer has stable
//! semantics. Leading `~` is expanded.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{Result, YaniaError};

/// Built-in defaults shared by the CLI and the config-file layer.
pub mod defaults {
    pub const MODEL: &str = "bge-small-zh-v1.5";
    pub const EMBED_THREADS: usize = 2;
    pub const MAX_CHUNK_CHARS: usize = 1200;
    pub const OVERLAP_CHARS: usize = 150;
    pub const DEBOUNCE_MS: u64 = 400;
    pub const BIND: &str = "127.0.0.1:3920";
    pub const TRANSPORT: &str = "http";
    pub const OPTIMIZE_COMMIT_THRESHOLD: usize = 50;
    pub const OPTIMIZE_IDLE_SECS: u64 = 300;
    pub const VECTOR_INDEX_MIN_ROWS: usize = 10_000;
    pub const MCP_AUTO_START: bool = true;
    pub const MCP_REQUIRE_AUTH: bool = true;
    pub const MCP_JSON_RESPONSE: bool = true;
    pub const ACCESS_TOKEN_TTL_SECS: u64 = 900;
    pub const REFRESH_TOKEN_TTL_SECS: u64 = 30 * 24 * 3600;
    pub const MAX_OAUTH_CLIENTS: usize = 128;
    pub const UPDATE_AUTO_CHECK: bool = true;
    pub const UPDATE_REPO: &str = "v39lfy/yania";
    pub const UPDATE_CHECK_INTERVAL_HOURS: u64 = 24;
}

/// Search strategy supported by Yania.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    /// Dense vector similarity search (default).
    #[default]
    Vector,
    /// Full-text BM25 search over indexed content.
    Fts,
    /// Hybrid Vector + FTS with Reciprocal Rank Fusion.
    Hybrid,
}

impl std::str::FromStr for SearchMode {
    type Err = YaniaError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "vector" => Ok(Self::Vector),
            "fts" | "bm25" => Ok(Self::Fts),
            "hybrid" => Ok(Self::Hybrid),
            other => Err(YaniaError::Config(format!(
                "unsupported search mode '{other}', expected one of: vector, fts, hybrid"
            ))),
        }
    }
}

/// Embedding backend configuration.
#[derive(Debug, Clone)]
pub enum EmbedderConfig {
    /// Local statically embedded ONNX Runtime via `fastembed`.
    #[cfg(feature = "local-embedder")]
    Local {
        model: String,
        cache_dir: PathBuf,
        /// ONNX Runtime intra-op thread count.
        intra_threads: usize,
    },
    /// Optional OpenAI-compatible HTTP `/v1/embeddings` endpoint.
    #[cfg(feature = "remote-embedder")]
    Remote {
        base_url: String,
        api_key: Option<String>,
        model: String,
        dim: usize,
    },
    /// Only reachable when the crate is built with no embedder feature; keeps the degrade build
    /// constructible and lets the CLI print a clear error instead of failing to compile.
    #[cfg(not(any(feature = "local-embedder", feature = "remote-embedder")))]
    Unavailable,
}

/// Which ANN index to build once the table grows past the configured minimum row count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorIndexKind {
    /// Never build an ANN index; always brute-force exact scan (100% recall).
    None,
    /// IVF + product quantization. Default.
    #[default]
    IvfPq,
    /// IVF + HNSW over scalar-quantized vectors.
    HnswSq,
}

impl std::str::FromStr for VectorIndexKind {
    type Err = YaniaError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "flat" => Ok(Self::None),
            "ivf_pq" | "ivfpq" | "pq" => Ok(Self::IvfPq),
            "hnsw_sq" | "hnswsq" | "hnsw" => Ok(Self::HnswSq),
            other => Err(YaniaError::Config(format!(
                "unknown vector index kind '{other}', expected one of: none, ivf_pq, hnsw_sq"
            ))),
        }
    }
}

/// Loopback MCP / OAuth settings (`[mcp]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConfig {
    pub auto_start: bool,
    /// Only `127.0.0.1` / `::1` are accepted; the app refuses to start otherwise.
    pub bind: SocketAddr,
    pub require_auth: bool,
    pub json_response: bool,
    pub access_token_ttl_secs: u64,
    pub refresh_token_ttl_secs: u64,
    pub max_oauth_clients: usize,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            auto_start: defaults::MCP_AUTO_START,
            bind: defaults::BIND
                .parse()
                .expect("default loopback bind is a valid SocketAddr"),
            require_auth: defaults::MCP_REQUIRE_AUTH,
            json_response: defaults::MCP_JSON_RESPONSE,
            access_token_ttl_secs: defaults::ACCESS_TOKEN_TTL_SECS,
            refresh_token_ttl_secs: defaults::REFRESH_TOKEN_TTL_SECS,
            max_oauth_clients: defaults::MAX_OAUTH_CLIENTS,
        }
    }
}

impl McpConfig {
    /// Hard security invariant: the HTTP listener may only bind to a loopback address.
    pub fn validate(&self) -> Result<()> {
        if !self.bind.ip().is_loopback() {
            return Err(YaniaError::Config(format!(
                "[mcp].bind must be a loopback address (127.0.0.1 or ::1), got {}",
                self.bind
            )));
        }
        if self.access_token_ttl_secs == 0 {
            return Err(YaniaError::Config(
                "[mcp].access_token_ttl_secs must be > 0".into(),
            ));
        }
        if self.max_oauth_clients == 0 {
            return Err(YaniaError::Config(
                "[mcp].max_oauth_clients must be > 0".into(),
            ));
        }
        Ok(())
    }

    pub fn public_base_url(&self) -> String {
        format!("http://{}", self.bind)
    }
}

/// In-app update settings (`[update]`).
#[derive(Clone, PartialEq, Eq)]
pub struct UpdateConfig {
    /// Silent check on startup (subject to the cooldown below).
    pub auto_check: bool,
    /// GitHub repository in `owner/name` form.
    pub repo: String,
    /// Minimum hours between automatic checks.
    pub check_interval_hours: u64,
    /// Version the user asked not to be reminded about again.
    pub ignored_version: Option<String>,
    /// Unix seconds of the last check attempt; `0` means never checked.
    pub last_checked_at: i64,
    /// Optional read-only GitHub token. `YANIA_GITHUB_TOKEN` takes precedence.
    pub token: Option<String>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_check: defaults::UPDATE_AUTO_CHECK,
            repo: defaults::UPDATE_REPO.to_string(),
            check_interval_hours: defaults::UPDATE_CHECK_INTERVAL_HOURS,
            ignored_version: None,
            last_checked_at: 0,
            token: None,
        }
    }
}

impl std::fmt::Debug for UpdateConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateConfig")
            .field("auto_check", &self.auto_check)
            .field("repo", &self.repo)
            .field("check_interval_hours", &self.check_interval_hours)
            .field("ignored_version", &self.ignored_version)
            .field("last_checked_at", &self.last_checked_at)
            // Never let a token reach a log line or crash report.
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Fully resolved runtime configuration.
#[derive(Debug, Clone)]
pub struct YaniaConfig {
    pub root: PathBuf,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub embedder: EmbedderConfig,
    pub max_chunk_chars: usize,
    pub overlap_chars: usize,
    pub debounce_ms: u64,
    pub optimize_commit_threshold: usize,
    pub optimize_idle_secs: u64,
    pub vector_index_min_rows: usize,
    pub vector_index_kind: VectorIndexKind,
    pub mcp: McpConfig,
    pub update: UpdateConfig,
}

impl YaniaConfig {
    /// A config with every tuning knob at its documented default.
    pub fn with_defaults(root: PathBuf, data_dir: PathBuf, embedder: EmbedderConfig) -> Self {
        let db_path = data_dir.join("lancedb");
        Self {
            root,
            data_dir,
            db_path,
            embedder,
            max_chunk_chars: defaults::MAX_CHUNK_CHARS,
            overlap_chars: defaults::OVERLAP_CHARS,
            debounce_ms: defaults::DEBOUNCE_MS,
            optimize_commit_threshold: defaults::OPTIMIZE_COMMIT_THRESHOLD,
            optimize_idle_secs: defaults::OPTIMIZE_IDLE_SECS,
            vector_index_min_rows: defaults::VECTOR_INDEX_MIN_ROWS,
            vector_index_kind: VectorIndexKind::default(),
            mcp: McpConfig::default(),
            update: UpdateConfig::default(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.mcp.validate()?;
        if self.update.repo.trim().is_empty() {
            return Err(YaniaError::Config("[update].repo must not be empty".into()));
        }
        if self.max_chunk_chars < 64 {
            return Err(YaniaError::Config(
                "[chunking].max_chars must be >= 64".into(),
            ));
        }
        if self.overlap_chars >= self.max_chunk_chars {
            return Err(YaniaError::Config(
                "[chunking].overlap_chars must be smaller than max_chars".into(),
            ));
        }
        Ok(())
    }
}

/// Default per-workspace data directory:
/// `<data_local_dir>/yania/<blake3(canonical_root)[..16]>/`.
pub fn default_data_dir(canonical_root: &Path) -> PathBuf {
    let source = canonical_root.to_string_lossy();
    let hash = blake3::hash(source.as_bytes()).to_hex();
    let short = &hash[..16];
    let base = dirs::data_local_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("yania").join(short)
}

/// Default model cache directory.
pub fn default_model_cache_dir() -> PathBuf {
    if let Ok(env_cache) = std::env::var("YANIA_MODEL_CACHE_DIR") {
        let trimmed = env_cache.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::cache_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("yania")
        .join("models")
}

// ---------------------------------------------------------------------------
// TOML file layer
// ---------------------------------------------------------------------------

/// Root of the TOML document. Unknown keys are rejected so typos fail loudly.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub root: Option<PathBuf>,
    pub mcp: Option<McpSection>,
    pub embedder: Option<EmbedderSection>,
    pub chunking: Option<ChunkingSection>,
    pub watch: Option<WatchSection>,
    pub index: Option<IndexSection>,
    pub update: Option<UpdateSection>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpSection {
    pub auto_start: Option<bool>,
    pub bind: Option<String>,
    pub require_auth: Option<bool>,
    pub json_response: Option<bool>,
    pub access_token_ttl_secs: Option<u64>,
    pub refresh_token_ttl_secs: Option<u64>,
    pub max_oauth_clients: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbedderSection {
    /// `local` (statically embedded ONNX Runtime) or `remote` (OpenAI-compatible endpoint).
    pub kind: Option<String>,
    pub model: Option<String>,
    pub cache_dir: Option<PathBuf>,
    pub threads: Option<usize>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub dim: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkingSection {
    pub max_chars: Option<usize>,
    pub overlap_chars: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchSection {
    pub debounce_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexSection {
    pub optimize_commit_threshold: Option<usize>,
    pub optimize_idle_secs: Option<u64>,
    pub vector_index_min_rows: Option<usize>,
    pub vector_index_kind: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSection {
    pub auto_check: Option<bool>,
    pub repo: Option<String>,
    pub check_interval_hours: Option<u64>,
    pub ignored_version: Option<String>,
    pub last_checked_at: Option<i64>,
    /// Optional read-only GitHub token (prefer `YANIA_GITHUB_TOKEN`).
    pub token: Option<String>,
}

/// A loaded config file plus the path it came from (`None` when no file exists).
#[derive(Debug, Clone, Default)]
pub struct LoadedConfig {
    pub config: FileConfig,
    pub path: Option<PathBuf>,
}

impl LoadedConfig {
    fn base_dir(&self) -> PathBuf {
        self.path
            .as_ref()
            .and_then(|p| p.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Expand `~` and anchor relative paths to the config file's directory.
    pub fn resolve_path(&self, raw: &Path) -> PathBuf {
        resolve_against(&self.base_dir(), raw)
    }
}

fn resolve_against(base: &Path, raw: &Path) -> PathBuf {
    let expanded = expand_tilde(raw);
    if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    }
}

/// Default config file location: `<config_dir>/yania/config.toml`.
pub fn default_config_path() -> PathBuf {
    dirs::config_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("yania")
        .join("config.toml")
}

/// Load the config file. An explicit path that does not exist is an error; a missing default
/// path is not.
pub fn load(explicit: Option<&Path>) -> Result<LoadedConfig> {
    let explicit_present = explicit.is_some();
    let path = match explicit {
        Some(p) => expand_tilde(p),
        None => {
            if let Ok(env_path) = std::env::var("YANIA_CONFIG") {
                let trimmed = env_path.trim();
                if !trimmed.is_empty() {
                    expand_tilde(Path::new(trimmed))
                } else {
                    default_config_path()
                }
            } else {
                default_config_path()
            }
        }
    };

    if !path.exists() {
        if explicit_present || std::env::var("YANIA_CONFIG").is_ok_and(|v| !v.trim().is_empty()) {
            return Err(YaniaError::Config(format!(
                "config file not found: {}",
                path.display()
            )));
        }
        return Ok(LoadedConfig::default());
    }

    let text = std::fs::read_to_string(&path).map_err(|e| {
        YaniaError::Config(format!(
            "failed to read config file {}: {e}",
            path.display()
        ))
    })?;
    let mut config: FileConfig = toml::from_str(&text)
        .map_err(|e| YaniaError::Config(format!("invalid config file {}: {e}", path.display())))?;

    let base_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    if let Some(root) = config.root.take() {
        config.root = Some(resolve_against(&base_dir, &root));
    }
    if let Some(embedder) = config.embedder.as_mut()
        && let Some(cache_dir) = embedder.cache_dir.take()
    {
        embedder.cache_dir = Some(resolve_against(&base_dir, &cache_dir));
    }

    Ok(LoadedConfig {
        config,
        path: Some(path),
    })
}

/// Expand a leading `~` (or `~/...`) to the user's home directory.
pub fn expand_tilde(raw: &Path) -> PathBuf {
    let s = raw.to_string_lossy();
    if s == "~" {
        return dirs::home_dir().unwrap_or_else(|| raw.to_path_buf());
    }
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    raw.to_path_buf()
}

/// Layer a CLI/env value over a config-file value over a built-in default.
pub fn pick<T>(cli_or_env: Option<T>, file: Option<T>, default: T) -> T {
    cli_or_env.or(file).unwrap_or(default)
}

/// Like [`pick`] but for settings with no built-in default.
pub fn pick_opt<T>(cli_or_env: Option<T>, file: Option<T>) -> Option<T> {
    cli_or_env.or(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_loopback_bind_is_rejected() {
        for bind in ["0.0.0.0:3920", "192.168.1.2:3920", "[::]:3920"] {
            let mut cfg = McpConfig::default();
            cfg.bind = bind.parse().unwrap();
            assert!(cfg.validate().is_err(), "{bind} should be rejected");
        }
        for bind in ["127.0.0.1:3920", "[::1]:3920", "127.0.0.1:0"] {
            let mut cfg = McpConfig::default();
            cfg.bind = bind.parse().unwrap();
            assert!(cfg.validate().is_ok(), "{bind} should be accepted");
        }
    }

    #[test]
    fn tilde_and_relative_paths_resolve_predictably() {
        assert!(expand_tilde(Path::new("~")).is_absolute());
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "root = \"notes\"\n").unwrap();
        let loaded = load(Some(&path)).unwrap();
        assert_eq!(
            loaded.config.root.as_deref(),
            Some(tmp.path().join("notes").as_path())
        );
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "root = \"notes\"\nnot_a_key = 1\n").unwrap();
        let err = load(Some(&path)).unwrap_err().to_string();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn config_file_layers_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
root = "notes"
[mcp]
bind = "127.0.0.1:4100"
require_auth = false
max_oauth_clients = 7
[chunking]
max_chars = 900
overlap_chars = 60
[index]
vector_index_kind = "hnsw_sq"
"#,
        )
        .unwrap();
        let loaded = load(Some(&path)).unwrap();
        let mcp = loaded.config.mcp.as_ref().unwrap();
        assert_eq!(mcp.bind.as_deref(), Some("127.0.0.1:4100"));
        assert_eq!(mcp.require_auth, Some(false));
        assert_eq!(
            loaded.config.chunking.as_ref().unwrap().max_chars,
            Some(900)
        );
        assert_eq!(
            loaded
                .config
                .index
                .as_ref()
                .unwrap()
                .vector_index_kind
                .as_deref(),
            Some("hnsw_sq")
        );
    }

    #[test]
    fn precedence_helper_order_is_cli_then_file_then_default() {
        assert_eq!(pick(Some(1), Some(2), 3), 1);
        assert_eq!(pick(None, Some(2), 3), 2);
        assert_eq!(pick::<usize>(None, None, 3), 3);
    }

    #[test]
    fn update_section_layers_are_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[update]
auto_check = false
repo = "owner/repo"
check_interval_hours = 6
ignored_version = "0.2.0"
last_checked_at = 42
token = "secret"
"#,
        )
        .unwrap();
        let loaded = load(Some(&path)).unwrap();
        let update = loaded.config.update.as_ref().unwrap();
        assert_eq!(update.auto_check, Some(false));
        assert_eq!(update.repo.as_deref(), Some("owner/repo"));
        assert_eq!(update.check_interval_hours, Some(6));
        assert_eq!(update.ignored_version.as_deref(), Some("0.2.0"));
        assert_eq!(update.last_checked_at, Some(42));
        assert_eq!(update.token.as_deref(), Some("secret"));
    }

    #[test]
    fn update_preferences_preserve_unknown_keys_and_redact_token_debug() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
root = "notes"
[update]
repo = "owner/repo"
check_interval_hours = 6
token = "top-secret-token"
[custom]
keep = "me"
"#,
        )
        .unwrap();

        save_update_preferences(&path, false, Some("0.2.0"), 1_700_000_000).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let table: toml::Table = text.parse().unwrap();
        let update = table.get("update").unwrap().as_table().unwrap();
        assert_eq!(
            update.get("auto_check").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(
            update.get("ignored_version").and_then(|v| v.as_str()),
            Some("0.2.0")
        );
        assert_eq!(
            update.get("last_checked_at").and_then(|v| v.as_integer()),
            Some(1_700_000_000)
        );
        assert_eq!(
            update.get("repo").and_then(|v| v.as_str()),
            Some("owner/repo")
        );
        assert_eq!(
            update
                .get("check_interval_hours")
                .and_then(|v| v.as_integer()),
            Some(6)
        );
        assert_eq!(
            update.get("token").and_then(|v| v.as_str()),
            Some("top-secret-token")
        );
        assert_eq!(
            table
                .get("custom")
                .and_then(|v| v.as_table())
                .and_then(|custom| custom.get("keep"))
                .and_then(|v| v.as_str()),
            Some("me"),
            "unknown sections survive a preferences write"
        );
        assert_eq!(table.get("root").and_then(|v| v.as_str()), Some("notes"));

        // Clearing the ignored version removes the key instead of writing an empty string.
        save_update_preferences(&path, true, None, 1_700_000_100).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let table: toml::Table = text.parse().unwrap();
        let update = table.get("update").unwrap().as_table().unwrap();
        assert!(update.get("ignored_version").is_none());
        assert_eq!(
            update.get("auto_check").and_then(|v| v.as_bool()),
            Some(true)
        );

        let mut cfg = UpdateConfig::default();
        cfg.token = Some("top-secret-token".into());
        let debug = format!("{cfg:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("top-secret-token"));
    }
}

/// Persist the GUI preferences a user can change at runtime: the last opened root plus the MCP
/// auto-start and bind settings. All other keys in the existing file are preserved verbatim.
///
/// Writing is atomic (temp file + rename) so a crash cannot leave a truncated config behind.
pub fn save_preferences(
    path: &Path,
    root: &Path,
    bind: SocketAddr,
    auto_start: bool,
) -> Result<()> {
    let mut table = read_toml_table(path)?;

    table.insert(
        "root".to_string(),
        toml::Value::String(root.to_string_lossy().into_owned()),
    );
    let mcp_entry = table
        .entry("mcp".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let mcp = mcp_entry
        .as_table_mut()
        .ok_or_else(|| YaniaError::Config("[mcp] in the config file must be a table".into()))?;
    mcp.insert("auto_start".to_string(), toml::Value::Boolean(auto_start));
    mcp.insert("bind".to_string(), toml::Value::String(bind.to_string()));

    write_toml_table(path, &table)
}

/// Persist the runtime-updatable `[update]` keys, preserving every other key (including
/// `repo`, `check_interval_hours` and `token`) byte-for-value in the parsed TOML table.
pub fn save_update_preferences(
    path: &Path,
    auto_check: bool,
    ignored_version: Option<&str>,
    last_checked_at: i64,
) -> Result<()> {
    let mut table = read_toml_table(path)?;
    let update_entry = table
        .entry("update".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let update = update_entry
        .as_table_mut()
        .ok_or_else(|| YaniaError::Config("[update] in the config file must be a table".into()))?;
    update.insert("auto_check".to_string(), toml::Value::Boolean(auto_check));
    update.insert(
        "last_checked_at".to_string(),
        toml::Value::Integer(last_checked_at),
    );
    match ignored_version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(version) => {
            update.insert(
                "ignored_version".to_string(),
                toml::Value::String(version.to_string()),
            );
        }
        None => {
            update.remove("ignored_version");
        }
    }
    write_toml_table(path, &table)
}

fn read_toml_table(path: &Path) -> Result<toml::Table> {
    if !path.exists() {
        return Ok(toml::Table::new());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| YaniaError::Config(format!("failed to read {}: {e}", path.display())))?;
    text.parse::<toml::Table>()
        .map_err(|e| YaniaError::Config(format!("failed to parse {}: {e}", path.display())))
}

fn write_toml_table(path: &Path, table: &toml::Table) -> Result<()> {
    let rendered = toml::to_string_pretty(table)
        .map_err(|e| YaniaError::Config(format!("failed to serialize config: {e}")))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            YaniaError::Config(format!("failed to create {}: {e}", parent.display()))
        })?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, rendered)
        .map_err(|e| YaniaError::Config(format!("failed to write {}: {e}", tmp.display())))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| YaniaError::Config(format!("failed to replace {}: {e}", path.display())))?;
    Ok(())
}
