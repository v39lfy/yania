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
    if let Err(err) = run() {
        eprintln!("yania: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut cli = Cli::parse();

    // Logs never touch stdout: stdio MCP reserves it for JSON-RPC frames.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let Some(command) = cli.command.take() else {
        let cfg = build_config(&cli, None, None)?;
        cfg.validate()?;
        return yania::ui::run_native_app(cfg);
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

fn build_config(
    cli: &Cli,
    bind_override: Option<&str>,
    require_auth_override: Option<bool>,
) -> Result<YaniaConfig> {
    let loaded = config::load(cli.config.as_deref())?;
    let file = &loaded.config;

    let root = match &cli.root {
        Some(root) => resolve_cli_path(root),
        None => file
            .root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
    };
    if !root.exists() || !root.is_dir() {
        return Err(YaniaError::InvalidRoot(root));
    }
    let canonical_root =
        std::fs::canonicalize(&root).map_err(|_| YaniaError::InvalidRoot(root.clone()))?;

    let data_dir = match &cli.data_dir {
        Some(dir) => resolve_cli_path(dir),
        None => config::default_data_dir(&canonical_root),
    };

    let embedder = build_embedder_config(cli, &loaded)?;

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
    Ok(cfg)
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
