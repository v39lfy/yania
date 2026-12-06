// A release build is a GUI app on Windows: no console window is created when the user double-
// clicks the Start-menu shortcut. CLI invocations re-attach to the parent console in `main`.
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

//! `yania` CLI entry point.
//!
//! Subcommands:
//! - `serve` — headless loopback MCP server (`--transport http|stdio`)
//! - `index` — one-shot incremental reconciliation
//! - `search` — query the existing index from the terminal
//! - `bench` — isolated synthetic-corpus benchmark
//!
//! Running without a subcommand launches the native desktop GUI (AppKit on macOS, Win32 on
//! Windows). The GUI shares the same configuration, index and auth services as the CLI.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use yania::auth::AuthService;
use yania::auth::store::auth_db_path;
use yania::bench::{self, BenchOptions};
use yania::catalog::WikiCatalog;
use yania::config::{
    self, EmbedderConfig, LoadedConfig, McpConfig, SearchMode, UpdateConfig, VectorIndexKind,
    YaniaConfig, defaults, expand_tilde,
};
use yania::dao::{LocalDao, YaniaDao};
use yania::embedder::{Embedder, build_embedder};
use yania::error::{Result, YaniaError};
use yania::fs::{FileSystem, LocalFileSystem};
use yania::indexer::{run_one_shot_index, start_live_indexer};
use yania::mcp::http::{HttpOptions, serve_http};
use yania::mcp::serve_stdio;
use yania::store::LanceStore;

#[derive(Debug, Parser)]
#[command(
    name = "yania",
    version,
    about = "Native desktop Markdown knowledge base with embedded incremental vector index"
)]
struct Cli {
    /// Config file (default: <config_dir>/yania/config.toml, or $YANIA_CONFIG).
    #[arg(long, global = true, env = "YANIA_CONFIG", value_name = "FILE")]
    config: Option<PathBuf>,

    /// Markdown knowledge-base root.
    #[arg(long, global = true, env = "YANIA_ROOT", value_name = "DIR")]
    root: Option<PathBuf>,

    /// Data directory for LanceDB, wiki_catalog.db and bot_auth.db.
    #[arg(long, global = true, env = "YANIA_DATA_DIR", value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// Local embedding model alias (e.g. bge-small-zh-v1.5).
    #[arg(long, global = true, env = "YANIA_MODEL", value_name = "MODEL")]
    model: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the loopback MCP server (headless).
    Serve {
        /// `http` (Streamable HTTP on loopback) or `stdio`.
        #[arg(long, env = "YANIA_TRANSPORT", default_value = defaults::TRANSPORT)]
        transport: String,

        /// Loopback bind address; non-loopback values are refused.
        #[arg(long, env = "YANIA_BIND", value_name = "ADDR")]
        bind: Option<String>,

        /// With `--transport stdio`, act as this bot instead of the local owner.
        #[arg(long, value_name = "BOT_ID")]
        as_bot: Option<i64>,

        /// Require a Bearer token on /mcp (loopback only either way).
        #[arg(long, env = "YANIA_REQUIRE_AUTH", value_name = "BOOL")]
        require_auth: Option<bool>,
    },

    /// Run one incremental reconciliation pass and exit.
    Index,

    /// Search the existing index from the terminal.
    Search {
        /// Natural-language query or keywords.
        query: String,

        /// `vector`, `fts`, or `hybrid`.
        #[arg(long, default_value = "vector")]
        mode: String,

        /// Number of chunks to return.
        #[arg(long, default_value_t = 5)]
        top: usize,

        /// Optional relative directory/file path prefix.
        #[arg(long)]
        prefix: Option<String>,
    },

    /// Run the isolated synthetic-corpus benchmark.
    Bench {
        /// Number of synthetic Markdown documents.
        #[arg(long, default_value_t = 200)]
        files: usize,

        /// Number of timed searches.
        #[arg(long, default_value_t = 20)]
        queries: usize,

        /// Top-N per search.
        #[arg(long, default_value_t = 5)]
        top: usize,

        /// Corpus directory (default: <data_dir>/bench/corpus).
        #[arg(long)]
        corpus_dir: Option<PathBuf>,

        /// Throwaway database directory (default: <data_dir>/bench/db).
        #[arg(long)]
        db_dir: Option<PathBuf>,
    },
}

fn main() {
    // GUI subsystem on Windows release builds: when launched from CMD/PowerShell with CLI
    // arguments, attach to the parent console so stdout/stderr still work. A bare double-click
    // from the Start menu passes no arguments and therefore creates no console window.
    #[cfg(all(target_os = "windows", not(debug_assertions)))]
    attach_parent_console_for_cli();

    if let Err(err) = run() {
        eprintln!("yania: {err}");
        std::process::exit(1);
    }
}

/// Re-attach to the invoking console when this GUI-subsystem executable was started with CLI
/// arguments (e.g. `yania.exe serve` from PowerShell).
#[cfg(all(target_os = "windows", not(debug_assertions)))]
fn attach_parent_console_for_cli() {
    if std::env::args_os().nth(1).is_none() {
        return;
    }
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Strip macOS LaunchServices process-serial-number arguments (`-psn_0_12345`).
///
/// When Finder launches an `.app`, AppKit may append a `-psn_*` argument that predates `NSApplication`
/// consuming it. `clap` would otherwise reject it as an unknown flag and exit with status 2. The
/// program name (`argv[0]`) is kept verbatim; every other argument is preserved.
fn filter_launch_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args = args.into_iter();
    let mut filtered = Vec::new();
    if let Some(program) = args.next() {
        filtered.push(program);
    }
    for arg in args {
        if arg.to_string_lossy().starts_with("-psn_") {
            continue;
        }
        filtered.push(arg);
    }
    filtered
}

fn run() -> Result<()> {
    let mut cli = Cli::parse_from(filter_launch_args(std::env::args_os()));

    // Logs never touch stdout: stdio MCP reserves it for JSON-RPC frames.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let Some(command) = cli.command.take() else {
        return run_gui(&cli);
    };

    match command {
        Command::Serve {
            transport,
            bind,
            as_bot,
            require_auth,
        } => {
            let cfg = build_config(&cli, bind.as_deref(), require_auth)?;
            cfg.validate()?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| YaniaError::Internal(format!("failed to start Tokio runtime: {e}")))?;
            runtime.block_on(run_serve(cfg, &transport, as_bot))
        }
        Command::Index => {
            let cfg = build_config(&cli, None, None)?;
            cfg.validate()?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| YaniaError::Internal(format!("failed to start Tokio runtime: {e}")))?;
            runtime.block_on(run_index(cfg))
        }
        Command::Search {
            query,
            mode,
            top,
            prefix,
        } => {
            let cfg = build_config(&cli, None, None)?;
            cfg.validate()?;
            let mode: SearchMode = mode.parse()?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| YaniaError::Internal(format!("failed to start Tokio runtime: {e}")))?;
            runtime.block_on(run_search(cfg, &query, mode, top, prefix.as_deref()))
        }
        Command::Bench {
            files,
            queries,
            top,
            corpus_dir,
            db_dir,
        } => {
            let cfg = build_config(&cli, None, None)?;
            cfg.validate()?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| YaniaError::Internal(format!("failed to start Tokio runtime: {e}")))?;
            runtime.block_on(run_bench(cfg, files, queries, top, corpus_dir, db_dir))
        }
    }
}

// ---------------------------------------------------------------------------
// Layered configuration (CLI/env > config file > defaults)
// ---------------------------------------------------------------------------

/// How strictly the knowledge-base root is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootPolicy {
    /// CLI subcommands: fall back to `cwd`, and fail loudly when the directory is unusable.
    Strict,
    /// GUI: never assume `cwd`; an unusable root only means "ask the user for a directory".
    Gui,
}

fn build_config(
    cli: &Cli,
    bind_override: Option<&str>,
    require_auth_override: Option<bool>,
) -> Result<YaniaConfig> {
    let loaded = config::load(cli.config.as_deref())?;
    let (cfg, _reason) = build_config_from(
        cli,
        &loaded,
        bind_override,
        require_auth_override,
        RootPolicy::Strict,
    )?;
    Ok(cfg)
}

/// Resolve the config to bootstrap the native GUI with.
///
/// The returned config always builds and validates; an unusable or missing root is represented by
/// an empty `root` plus a human-readable reason that the UI shows in its workspace picker.
fn build_gui_config(cli: &Cli, loaded: &LoadedConfig) -> Result<(YaniaConfig, Option<String>)> {
    build_config_from(cli, loaded, None, None, RootPolicy::Gui)
}

/// Load the config file and resolve the GUI bootstrap parameters. The explicit `--config` path is
/// carried through so saving preferences never falls back to the user's default config file.
fn gui_bootstrap(cli: &Cli) -> Result<(YaniaConfig, PathBuf, Option<String>)> {
    let loaded = config::load(cli.config.as_deref())?;
    let config_path = loaded
        .path
        .clone()
        .unwrap_or_else(config::default_config_path);
    let (cfg, reason) = build_gui_config(cli, &loaded)?;
    Ok((cfg, config_path, reason))
}

fn run_gui(cli: &Cli) -> Result<()> {
    let (cfg, config_path, root_reason) = gui_bootstrap(cli)?;
    cfg.validate()?;
    yania::ui::run_native_app(cfg, config_path, root_reason)
}

fn build_config_from(
    cli: &Cli,
    loaded: &LoadedConfig,
    bind_override: Option<&str>,
    require_auth_override: Option<bool>,
    root_policy: RootPolicy,
) -> Result<(YaniaConfig, Option<String>)> {
    let file = &loaded.config;

    let (canonical_root, root_reason) = resolve_root(cli, loaded, root_policy)?;

    let data_dir = match &cli.data_dir {
        Some(dir) => resolve_cli_path(dir),
        None if !canonical_root.as_os_str().is_empty() => config::default_data_dir(&canonical_root),
        // No workspace yet: no data directory is written until the user picks a root.
        None => PathBuf::new(),
    };

    let embedder = build_embedder_config(cli, loaded)?;

    let mcp_file = file.mcp.clone().unwrap_or_default();
    let bind_str = bind_override
        .map(str::to_string)
        .or_else(|| mcp_file.bind.clone())
        .unwrap_or_else(|| defaults::BIND.to_string());
    let bind: SocketAddr = bind_str
        .parse()
        .map_err(|e| YaniaError::Config(format!("invalid [mcp].bind '{bind_str}': {e}")))?;
    let mcp = McpConfig {
        auto_start: mcp_file.auto_start.unwrap_or(defaults::MCP_AUTO_START),
        bind,
        require_auth: require_auth_override
            .or(mcp_file.require_auth)
            .unwrap_or(defaults::MCP_REQUIRE_AUTH),
        json_response: mcp_file
            .json_response
            .unwrap_or(defaults::MCP_JSON_RESPONSE),
        access_token_ttl_secs: mcp_file
            .access_token_ttl_secs
            .unwrap_or(defaults::ACCESS_TOKEN_TTL_SECS),
        refresh_token_ttl_secs: mcp_file
            .refresh_token_ttl_secs
            .unwrap_or(defaults::REFRESH_TOKEN_TTL_SECS),
        max_oauth_clients: mcp_file
            .max_oauth_clients
            .unwrap_or(defaults::MAX_OAUTH_CLIENTS),
    };

    let chunking = file.chunking.clone().unwrap_or_default();
    let watch = file.watch.clone().unwrap_or_default();
    let index = file.index.clone().unwrap_or_default();
    let update_file = file.update.clone().unwrap_or_default();
    let update = UpdateConfig {
        auto_check: update_file
            .auto_check
            .unwrap_or(defaults::UPDATE_AUTO_CHECK),
        repo: update_file
            .repo
            .map(|repo| repo.trim().to_string())
            .filter(|repo| !repo.is_empty())
            .unwrap_or_else(|| defaults::UPDATE_REPO.to_string()),
        check_interval_hours: update_file
            .check_interval_hours
            .unwrap_or(defaults::UPDATE_CHECK_INTERVAL_HOURS),
        ignored_version: update_file
            .ignored_version
            .map(|version| version.trim().to_string())
            .filter(|version| !version.is_empty()),
        last_checked_at: update_file.last_checked_at.unwrap_or(0),
        token: update_file
            .token
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty()),
    };

    let vector_index_kind = match index.vector_index_kind.as_deref() {
        Some(raw) => raw.parse::<VectorIndexKind>()?,
        None => VectorIndexKind::default(),
    };

    let cfg = YaniaConfig {
        root: canonical_root,
        data_dir: data_dir.clone(),
        db_path: data_dir.join("lancedb"),
        embedder,
        max_chunk_chars: chunking.max_chars.unwrap_or(defaults::MAX_CHUNK_CHARS),
        overlap_chars: chunking.overlap_chars.unwrap_or(defaults::OVERLAP_CHARS),
        debounce_ms: watch.debounce_ms.unwrap_or(defaults::DEBOUNCE_MS),
        optimize_commit_threshold: index
            .optimize_commit_threshold
            .unwrap_or(defaults::OPTIMIZE_COMMIT_THRESHOLD),
        optimize_idle_secs: index
            .optimize_idle_secs
            .unwrap_or(defaults::OPTIMIZE_IDLE_SECS),
        vector_index_min_rows: index
            .vector_index_min_rows
            .unwrap_or(defaults::VECTOR_INDEX_MIN_ROWS),
        vector_index_kind,
        mcp,
        update,
    };
    cfg.validate()?;
    Ok((cfg, root_reason))
}

/// Resolve the knowledge-base root according to [`RootPolicy`].
///
/// `Strict` preserves the historical CLI behaviour. `Gui` never falls back to the process working
/// directory (Finder sets it to `/`, the MSI shortcut to the read-only install directory); instead
/// it returns an empty path plus an explanation the UI can display.
fn resolve_root(
    cli: &Cli,
    loaded: &LoadedConfig,
    root_policy: RootPolicy,
) -> Result<(PathBuf, Option<String>)> {
    match root_policy {
        RootPolicy::Strict => {
            let root = match &cli.root {
                Some(root) => resolve_cli_path(root),
                None => loaded.config.root.clone().unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                }),
            };
            if !root.exists() || !root.is_dir() {
                return Err(YaniaError::InvalidRoot(root));
            }
            let canonical_root =
                std::fs::canonicalize(&root).map_err(|_| YaniaError::InvalidRoot(root.clone()))?;
            Ok((canonical_root, None))
        }
        RootPolicy::Gui => {
            // An explicit `--root` / `$YANIA_ROOT` is always authoritative, even when unusable.
            if let Some(raw) = cli.root.as_deref() {
                if raw.as_os_str().is_empty() {
                    return Ok((
                        PathBuf::new(),
                        Some("指定的知识库目录不可用：路径为空".to_string()),
                    ));
                }
                let candidate = resolve_cli_path(raw);
                return Ok(match usable_gui_root(&candidate) {
                    Some(root) => (root, None),
                    None => (
                        PathBuf::new(),
                        Some(format!("指定的知识库目录不可用：{}", candidate.display())),
                    ),
                });
            }
            if let Some(raw) = loaded.config.root.as_deref() {
                return Ok(match usable_gui_root(raw) {
                    Some(root) => (root, None),
                    None => (
                        PathBuf::new(),
                        Some(format!(
                            "上次的知识库目录已不存在或不可用：{}",
                            raw.display()
                        )),
                    ),
                });
            }
            Ok((
                PathBuf::new(),
                Some("首次使用，请选择本地 Markdown 知识库目录".to_string()),
            ))
        }
    }
}

/// Return the canonical form of a GUI-usable knowledge-base root, or `None` when the path is not a
/// directory, is a filesystem root (`/`, `C:\`), lies inside an `.app` bundle, or is the
/// application's own installation directory.
fn usable_gui_root(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    let canonical = std::fs::canonicalize(path).ok()?;
    if !canonical.is_dir() || canonical.parent().is_none() {
        return None;
    }
    if is_installation_path(&canonical) {
        return None;
    }
    Some(canonical)
}

fn is_installation_path(canonical: &Path) -> bool {
    // macOS: never treat anything inside `Yania.app/Contents/...` as a knowledge base.
    if canonical.components().any(|component| {
        component
            .as_os_str()
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".app")
    }) {
        return true;
    }

    // The directory holding this executable (e.g. `C:\Program Files\Yania` after an MSI install).
    if let Ok(exe) = std::env::current_exe()
        && let Ok(exe) = std::fs::canonicalize(exe)
        && let Some(exe_dir) = exe.parent()
        && !exe_dir.as_os_str().is_empty()
        && (canonical == exe_dir || canonical.starts_with(exe_dir))
    {
        return true;
    }

    // Windows Program Files trees are read-only for a non-elevated process.
    //
    // `canonical` comes from `std::fs::canonicalize`, which returns a verbatim path
    // (`\\?\C:\Program Files\...`), while the environment variables hold a plain path
    // (`C:\Program Files`). A component-wise `Path::starts_with` compares the `\\?\C:` and
    // `C:` prefixes and therefore never matches, so normalize both sides first.
    #[cfg(target_os = "windows")]
    {
        for variable in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            if let Ok(dir) = std::env::var(variable) {
                let dir = PathBuf::from(dir);
                if !dir.as_os_str().is_empty() && yania::fs::canonical_starts_with(canonical, &dir)
                {
                    return true;
                }
            }
        }
    }

    false
}

fn build_embedder_config(cli: &Cli, loaded: &LoadedConfig) -> Result<EmbedderConfig> {
    let section = loaded.config.embedder.clone().unwrap_or_default();
    let default_kind = if cfg!(feature = "local-embedder") {
        "local"
    } else if cfg!(feature = "remote-embedder") {
        "remote"
    } else {
        "none"
    };
    let kind = section
        .kind
        .as_deref()
        .unwrap_or(default_kind)
        .trim()
        .to_ascii_lowercase();

    match kind.as_str() {
        "local" => {
            #[cfg(feature = "local-embedder")]
            {
                let model = cli
                    .model
                    .clone()
                    .or_else(|| section.model.clone())
                    .unwrap_or_else(|| defaults::MODEL.to_string());
                let cache_dir = section
                    .cache_dir
                    .clone()
                    .unwrap_or_else(config::default_model_cache_dir);
                Ok(EmbedderConfig::Local {
                    model,
                    cache_dir,
                    intra_threads: section.threads.unwrap_or(defaults::EMBED_THREADS),
                })
            }
            #[cfg(not(feature = "local-embedder"))]
            {
                let _ = (&section, cli);
                Err(YaniaError::Config(
                    "this build has no `local-embedder` feature; rebuild with default features or \
                     configure [embedder].kind = \"remote\""
                        .into(),
                ))
            }
        }
        "remote" => {
            #[cfg(feature = "remote-embedder")]
            {
                let base_url = section.base_url.clone().ok_or_else(|| {
                    YaniaError::Config(
                        "[embedder].base_url is required for kind = \"remote\"".into(),
                    )
                })?;
                let model = cli
                    .model
                    .clone()
                    .or_else(|| section.model.clone())
                    .unwrap_or_else(|| "text-embedding-3-small".to_string());
                let dim = section.dim.unwrap_or(1536);
                Ok(EmbedderConfig::Remote {
                    base_url,
                    api_key: section.api_key.clone(),
                    model,
                    dim,
                })
            }
            #[cfg(not(feature = "remote-embedder"))]
            {
                let _ = (&section, cli);
                Err(YaniaError::Config(
                    "this build has no `remote-embedder` feature; rebuild with that feature or \
                     configure [embedder].kind = \"local\""
                        .into(),
                ))
            }
        }
        "none" => {
            let _ = (&section, cli);
            #[cfg(not(any(feature = "local-embedder", feature = "remote-embedder")))]
            {
                Ok(EmbedderConfig::Unavailable)
            }
            #[cfg(any(feature = "local-embedder", feature = "remote-embedder"))]
            {
                Err(YaniaError::Config(
                    "[embedder].kind must be `local` or `remote` in this build".into(),
                ))
            }
        }
        other => Err(YaniaError::Config(format!(
            "unknown [embedder].kind '{other}', expected local or remote"
        ))),
    }
}

fn resolve_cli_path(raw: &Path) -> PathBuf {
    let expanded = expand_tilde(raw);
    if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&expanded))
            .unwrap_or(expanded)
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

async fn run_serve(cfg: YaniaConfig, transport: &str, as_bot: Option<i64>) -> Result<()> {
    if !cfg.mcp.bind.ip().is_loopback() {
        return Err(YaniaError::Config(format!(
            "[mcp].bind must be loopback, got {}",
            cfg.mcp.bind
        )));
    }
    std::fs::create_dir_all(&cfg.data_dir)?;

    let embedder = build_embedder(&cfg.embedder)?;
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::new(&cfg.root, cfg.debounce_ms)?);
    let store = LanceStore::open(&cfg.db_path, embedder.dim()).await?;
    let auth = AuthService::open(
        &auth_db_path(&cfg.db_path),
        cfg.mcp.access_token_ttl_secs,
        cfg.mcp.refresh_token_ttl_secs,
        cfg.mcp.max_oauth_clients,
    )?;

    let (running, initial) =
        start_live_indexer(Arc::clone(&fs), store.clone(), Arc::clone(&embedder), &cfg).await?;
    tracing::info!(?initial, "initial index reconciliation complete");

    let outcome = match transport.trim().to_ascii_lowercase().as_str() {
        "http" => {
            let opts = HttpOptions {
                bind: cfg.mcp.bind,
                require_auth: cfg.mcp.require_auth,
                json_response: cfg.mcp.json_response,
            };
            serve_http(fs, store, embedder, running.handle.clone(), auth, opts).await
        }
        "stdio" => {
            serve_stdio(
                fs,
                store,
                embedder,
                running.handle.clone(),
                Some(auth),
                as_bot,
            )
            .await
        }
        other => Err(YaniaError::Config(format!(
            "unknown transport '{other}', expected http or stdio"
        ))),
    };

    running.shutdown().await;
    outcome
}

async fn run_index(cfg: YaniaConfig) -> Result<()> {
    std::fs::create_dir_all(&cfg.data_dir)?;
    let embedder = build_embedder(&cfg.embedder)?;
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::new(&cfg.root, cfg.debounce_ms)?);
    let store = LanceStore::open(&cfg.db_path, embedder.dim()).await?;
    let stats = run_one_shot_index(fs, store, embedder, &cfg).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&stats).unwrap_or_default()
    );
    Ok(())
}

async fn run_search(
    cfg: YaniaConfig,
    query: &str,
    mode: SearchMode,
    top: usize,
    prefix: Option<&str>,
) -> Result<()> {
    let embedder: Arc<dyn Embedder> = build_embedder(&cfg.embedder)?;
    let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::new(&cfg.root, cfg.debounce_ms)?);
    let catalog = Arc::new(WikiCatalog::open(&cfg.db_path).await?);
    let store = LanceStore::open(&cfg.db_path, embedder.dim()).await?;
    let dao: Arc<dyn YaniaDao> = Arc::new(LocalDao::new(fs, catalog, store, embedder));
    let hits = dao
        .search(query, mode, top.clamp(1, 50), prefix, None)
        .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&hits).unwrap_or_default()
    );
    Ok(())
}

async fn run_bench(
    cfg: YaniaConfig,
    files: usize,
    queries: usize,
    top: usize,
    corpus_dir: Option<PathBuf>,
    db_dir: Option<PathBuf>,
) -> Result<()> {
    let embedder: Arc<dyn Embedder> = build_embedder(&cfg.embedder)?;
    let bench_root = cfg.data_dir.join("bench");
    let opts = BenchOptions {
        corpus_dir: corpus_dir.unwrap_or_else(|| bench_root.join("corpus")),
        db_dir: db_dir.unwrap_or_else(|| bench_root.join("db")),
        files,
        queries,
        top_n: top.clamp(1, 50),
    };
    let report = bench::run(opts, &cfg, embedder).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&report).unwrap_or_default()
    );
    Ok(())
}

// Re-export for tests that need to assert the trait is object-safe; also documents the import.
#[allow(dead_code)]
fn _assert_object_safe(_: Arc<dyn YaniaDao>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use yania::config::FileConfig;

    fn cli(config: Option<PathBuf>, root: Option<PathBuf>) -> Cli {
        Cli {
            config,
            root,
            data_dir: None,
            model: None,
            command: None,
        }
    }

    #[test]
    fn launch_args_drop_psn_serial_numbers() {
        let filtered = filter_launch_args(vec![
            OsString::from("/Applications/Yania.app/Contents/MacOS/yania"),
            OsString::from("-psn_0_12345"),
        ]);
        assert_eq!(
            filtered,
            vec![OsString::from(
                "/Applications/Yania.app/Contents/MacOS/yania"
            )]
        );
    }

    #[test]
    fn launch_args_preserve_subcommands_and_flags() {
        let filtered = filter_launch_args(vec![
            OsString::from("yania"),
            OsString::from("-psn_0_99999"),
            OsString::from("serve"),
            OsString::from("--root"),
            OsString::from("/tmp/notes"),
            OsString::from("--config"),
            OsString::from("/tmp/config.toml"),
        ]);
        assert_eq!(
            filtered,
            vec![
                OsString::from("yania"),
                OsString::from("serve"),
                OsString::from("--root"),
                OsString::from("/tmp/notes"),
                OsString::from("--config"),
                OsString::from("/tmp/config.toml"),
            ]
        );
    }

    #[test]
    fn launch_args_keep_a_single_program_name() {
        assert_eq!(
            filter_launch_args(vec![OsString::from("yania")]),
            vec![OsString::from("yania")]
        );
        assert!(filter_launch_args(Vec::<OsString>::new()).is_empty());
    }

    #[test]
    fn gui_missing_config_starts_pending_without_error() {
        let loaded = LoadedConfig::default();
        let (cfg, reason) = build_gui_config(&cli(None, None), &loaded).unwrap();
        assert!(cfg.root.as_os_str().is_empty());
        assert!(cfg.validate().is_ok());
        let reason = reason.expect("first use needs a reason");
        assert!(reason.contains("首次使用"), "unexpected reason: {reason}");
    }

    #[test]
    fn gui_missing_root_directory_starts_pending_without_error() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("deleted-notes");
        let loaded = LoadedConfig {
            config: FileConfig {
                root: Some(missing),
                ..Default::default()
            },
            path: Some(temp.path().join("config.toml")),
        };
        let (cfg, reason) = build_gui_config(&cli(None, None), &loaded).unwrap();
        assert!(cfg.root.as_os_str().is_empty());
        let reason = reason.expect("a deleted root needs a reason");
        assert!(reason.contains("不存在"), "unexpected reason: {reason}");
    }

    #[test]
    fn gui_filesystem_root_is_rejected() {
        let loaded = LoadedConfig {
            config: FileConfig {
                root: Some(PathBuf::from("/")),
                ..Default::default()
            },
            path: None,
        };
        let (cfg, reason) = build_gui_config(&cli(None, None), &loaded).unwrap();
        assert!(cfg.root.as_os_str().is_empty());
        let reason = reason.expect("filesystem root needs a reason");
        assert!(reason.contains("不可用"), "unexpected reason: {reason}");
    }

    #[test]
    fn gui_valid_root_is_accepted_but_cwd_is_never_used() {
        let temp = tempfile::tempdir().unwrap();
        let notes = temp.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let loaded = LoadedConfig {
            config: FileConfig {
                root: Some(notes.clone()),
                ..Default::default()
            },
            path: Some(temp.path().join("config.toml")),
        };
        let (cfg, reason) = build_gui_config(&cli(None, None), &loaded).unwrap();
        assert_eq!(cfg.root, std::fs::canonicalize(notes).unwrap());
        assert!(reason.is_none());
    }

    #[test]
    fn explicit_config_path_is_passed_through_to_the_gui() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("custom-config.toml");
        std::fs::write(&config_path, "").unwrap();
        let (cfg, path, _reason) = gui_bootstrap(&cli(Some(config_path.clone()), None)).unwrap();
        assert_eq!(path, config_path);
        assert!(cfg.root.as_os_str().is_empty());
    }

    #[test]
    fn cli_subcommands_keep_the_strict_root_error() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing");
        let loaded = LoadedConfig {
            config: FileConfig {
                root: Some(missing.clone()),
                ..Default::default()
            },
            path: None,
        };
        let result = build_config_from(&cli(None, None), &loaded, None, None, RootPolicy::Strict);
        assert!(
            matches!(result, Err(YaniaError::InvalidRoot(path)) if path == missing),
            "CLI mode must still reject a missing root"
        );
    }

    /// Windows `canonicalize` returns `\\?\C:\...` while `%ProgramFiles%` is a plain `C:\...`.
    /// The Program Files guard must normalize both before comparing, otherwise it silently
    /// never fires outside the executable's own directory.
    #[cfg(target_os = "windows")]
    #[test]
    fn installation_path_matches_verbatim_canonical_against_plain_program_files() {
        let program_files = std::env::var("ProgramFiles").expect("ProgramFiles must be set");
        let inside = PathBuf::from(format!(
            r"\\?\{}\Yania\notes",
            program_files.trim_end_matches('\\')
        ));
        assert!(is_installation_path(&inside));

        let temp = tempfile::tempdir().unwrap();
        let ordinary = std::fs::canonicalize(temp.path()).unwrap();
        assert!(!is_installation_path(&ordinary));
    }
}
