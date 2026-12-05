pub mod http;
pub mod tools;

use std::sync::Arc;

use rmcp::ServiceExt;
use rmcp::transport::io::stdio_pipes;
use tracing::info;

use crate::auth::{AuthService, Principal};
use crate::catalog::WikiCatalog;
use crate::dao::{LocalDao, YaniaDao};
use crate::embedder::Embedder;
use crate::error::{Result, YaniaError};
use crate::fs::FileSystem;
use crate::indexer::IndexerHandle;
use crate::mcp::tools::YaniaMcpServer;
use crate::store::LanceStore;

/// Serve the Yania MCP server over `stdio` until client EOF or shutdown signal.
///
/// Protocol invariant: `stdout` is strictly reserved for MCP JSON-RPC frames.
/// All logs MUST go to `stderr`.
///
/// Without `--as-bot` the local OS user is `LocalOwner` with full permissions; with
/// `--as-bot <id>` the session is constrained by that bot's Allow/Deny rules.
pub async fn serve_stdio(
    fs: Arc<dyn FileSystem>,
    store: LanceStore,
    embedder: Arc<dyn Embedder>,
    indexer: IndexerHandle,
    auth: Option<Arc<AuthService>>,
    as_bot: Option<i64>,
) -> Result<()> {
    let catalog = Arc::new(WikiCatalog::open(store.db_path()).await?);
    let _ = catalog.reconcile_with_fs(fs.as_ref()).await;
    let dao: Arc<dyn YaniaDao> = Arc::new(LocalDao::new(fs, catalog, store, embedder));

    let server = match (auth, as_bot) {
        (Some(auth), Some(bot_id)) => {
            let principal = auth.bot_principal(bot_id)?;
            YaniaMcpServer::with_fixed_principal(dao, indexer, Some(auth), principal)
        }
        (Some(auth), None) => {
            YaniaMcpServer::with_fixed_principal(dao, indexer, Some(auth), Principal::LocalOwner)
        }
        (None, Some(_)) => {
            return Err(YaniaError::Config(
                "--as-bot requires the bot auth store to be available".into(),
            ));
        }
        (None, None) => {
            YaniaMcpServer::with_fixed_principal(dao, indexer, None, Principal::LocalOwner)
        }
    };
    info!("starting Yania MCP server on stdio transport");

    let running = server
        .serve(stdio_pipes())
        .await
        .map_err(|e| YaniaError::Internal(format!("failed to start MCP stdio server: {e}")))?;

    let cancel = running.cancellation_token();
    let shutdown_signal = wait_for_shutdown_signal();

    tokio::select! {
        res = running.waiting() => {
            if let Err(err) = res {
                return Err(YaniaError::Internal(format!("MCP stdio task failed: {err}")));
            }
            info!("MCP stdio client disconnected");
        }
        _ = shutdown_signal => {
            info!("shutdown signal received; cancelling MCP stdio server");
            cancel.cancel();
        }
    }

    Ok(())
}

pub(crate) async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
