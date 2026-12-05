#[cfg(feature = "local-embedder")]
pub mod local;
#[cfg(feature = "remote-embedder")]
pub mod remote;

use std::sync::Arc;

use async_trait::async_trait;

use crate::config::EmbedderConfig;
use crate::error::Result;
#[cfg(not(any(feature = "local-embedder", feature = "remote-embedder")))]
use crate::error::YaniaError;

/// Pluggable text embedding backend.
#[async_trait]
pub trait Embedder: Send + Sync + 'static {
    /// Human-readable model identifier (e.g. `BAAI/bge-small-zh-v1.5`).
    fn model_name(&self) -> &str;

    /// Output vector dimension `D` (must match LanceDB `FixedSizeList<Float32, D>`).
    fn dim(&self) -> usize;

    /// Generate embeddings for a batch of document chunks.
    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;

    /// Generate an embedding for a single search query.
    async fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        let mut out = self.embed_batch(&[query.to_string()]).await?;
        out.pop().ok_or_else(|| {
            crate::error::YaniaError::Embedder("embedder returned empty vector list".into())
        })
    }
}

/// Build an [`Embedder`] instance from [`EmbedderConfig`].
pub fn build_embedder(cfg: &EmbedderConfig) -> Result<Arc<dyn Embedder>> {
    match cfg {
        #[cfg(feature = "local-embedder")]
        EmbedderConfig::Local {
            model,
            cache_dir,
            intra_threads,
        } => Ok(Arc::new(local::LocalEmbedder::new(
            model,
            cache_dir.clone(),
            *intra_threads,
        )?)),
        #[cfg(feature = "remote-embedder")]
        EmbedderConfig::Remote {
            base_url,
            api_key,
            model,
            dim,
        } => Ok(Arc::new(remote::RemoteEmbedder::new(
            base_url.clone(),
            api_key.clone(),
            model.clone(),
            *dim,
        )?)),
        // With no embedder feature enabled the enum has no variants, but a match on a
        // reference still needs an arm to be considered exhaustive.
        #[cfg(not(any(feature = "local-embedder", feature = "remote-embedder")))]
        _ => Err(YaniaError::Config(
            "yania was built without any embedder feature; enable `local-embedder` or `remote-embedder`"
                .into(),
        )),
    }
}
