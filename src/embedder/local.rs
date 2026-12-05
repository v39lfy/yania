use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};
use tokio::sync::Mutex;
use tracing::info;

use crate::embedder::Embedder;
use crate::error::{Result, YaniaError};

/// Local embedding engine powered by statically embedded ONNX Runtime (`fastembed` + `ort`).
///
/// The ONNX Runtime library is statically linked into the `yania` binary at compile time
/// (no runtime `libonnxruntime.dylib`/`.so` required). The model session is initialized
/// lazily on first inference so cold startup and Fast-Path no-op scans stay instant.
pub struct LocalEmbedder {
    model: EmbeddingModel,
    model_name: String,
    dim: usize,
    cache_dir: PathBuf,
    intra_threads: usize,
    batch_size: usize,
    session: Arc<Mutex<Option<TextEmbedding>>>,
}

impl LocalEmbedder {
    pub fn new(model_spec: &str, cache_dir: PathBuf, intra_threads: usize) -> Result<Self> {
        let model = parse_embedding_model(model_spec)?;
        // Scope the borrow: `get_model_info` ties its returned reference to `&model`.
        let (model_name, dim) = {
            let info = TextEmbedding::get_model_info(&model).map_err(|e| {
                YaniaError::Embedder(format!("failed to read model info for '{model_spec}': {e}"))
            })?;
            (info.model_code.clone(), info.dim)
        };

        Ok(Self {
            model,
            model_name,
            dim,
            cache_dir,
            intra_threads: intra_threads.max(1),
            batch_size: 32,
            session: Arc::new(Mutex::new(None)),
        })
    }

    pub fn supported_model_aliases() -> &'static [&'static str] {
        &[
            "bge-small-zh-v1.5",
            "bge-small-en-v1.5",
            "bge-small-en-v1.5-q",
            "all-minilm-l6-v2",
            "all-minilm-l6-v2-q",
            "multilingual-e5-small",
            "bge-base-en-v1.5",
            "bge-m3",
        ]
    }
}

pub fn parse_embedding_model(spec: &str) -> Result<EmbeddingModel> {
    let normalized = spec.trim().to_ascii_lowercase();
    let model = match normalized.as_str() {
        ""
        | "bge-small-zh"
        | "bge-small-zh-v1.5"
        | "baai/bge-small-zh-v1.5"
        | "xenova/bge-small-zh-v1.5" => EmbeddingModel::BGESmallZHV15,
        "bge-large-zh" | "bge-large-zh-v1.5" | "baai/bge-large-zh-v1.5" => {
            EmbeddingModel::BGELargeZHV15
        }
        "bge-small-en" | "bge-small-en-v1.5" | "baai/bge-small-en-v1.5" => {
            EmbeddingModel::BGESmallENV15
        }
        "bge-small-en-q" | "bge-small-en-v1.5-q" => EmbeddingModel::BGESmallENV15Q,
        "bge-base-en" | "bge-base-en-v1.5" | "baai/bge-base-en-v1.5" => {
            EmbeddingModel::BGEBaseENV15
        }
        "bge-base-en-q" | "bge-base-en-v1.5-q" => EmbeddingModel::BGEBaseENV15Q,
        "bge-m3" | "baai/bge-m3" => EmbeddingModel::BGEM3,
        "all-minilm-l6-v2" | "sentence-transformers/all-minilm-l6-v2" => {
            EmbeddingModel::AllMiniLML6V2
        }
        "all-minilm-l6-v2-q" | "minilm-q" => EmbeddingModel::AllMiniLML6V2Q,
        "multilingual-e5-small" | "intfloat/multilingual-e5-small" => {
            EmbeddingModel::MultilingualE5Small
        }
        "multilingual-e5-base" | "intfloat/multilingual-e5-base" => {
            EmbeddingModel::MultilingualE5Base
        }
        "paraphrase-multilingual-minilm-l12-v2" => EmbeddingModel::ParaphraseMLMiniLML12V2,
        "paraphrase-multilingual-minilm-l12-v2-q" => EmbeddingModel::ParaphraseMLMiniLML12V2Q,
        other => {
            return Err(YaniaError::Config(format!(
                "unknown local embedding model '{other}'. Supported aliases include: {}",
                LocalEmbedder::supported_model_aliases().join(", ")
            )));
        }
    };
    Ok(model)
}

#[async_trait]
impl Embedder for LocalEmbedder {
    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let session_arc = Arc::clone(&self.session);
        let model = self.model.clone();
        let model_name = self.model_name.clone();
        let cache_dir = self.cache_dir.clone();
        let intra_threads = self.intra_threads;
        let batch_size = self.batch_size;
        let owned_texts = texts.to_vec();

        // Serialize ONNX session access and run inference on Tokio's blocking pool
        // so async MCP reads and FS events are never starved.
        let mut guard = session_arc.lock_owned().await;
        tokio::task::spawn_blocking(move || -> Result<Vec<Vec<f32>>> {
            if guard.is_none() {
                info!(
                    model = %model_name,
                    cache_dir = %cache_dir.display(),
                    intra_threads,
                    "initializing embedded ONNX Runtime embedding model"
                );
                // Bound the intra-op pool (fastembed defaults to one thread per core) and stop
                // intra-op threads from busy-spinning while idle, to keep background CPU low.
                // Note: this does NOT meaningfully lower peak RSS — that is dominated by the
                // statically linked binary's text pages and by libmalloc retaining freed large
                // blocks from model load / graph optimization.
                let opts = TextInitOptions::new(model)
                    .with_cache_dir(cache_dir)
                    .with_show_download_progress(false)
                    .with_intra_threads(intra_threads)
                    .with_session_config("session.intra_op.allow_spinning", "0");
                let engine = TextEmbedding::try_new(opts).map_err(|e| {
                    YaniaError::Embedder(format!(
                        "failed to initialize embedded ONNX model '{model_name}': {e}"
                    ))
                })?;
                *guard = Some(engine);
            }

            let engine = guard.as_mut().expect("ONNX session initialized just above");
            engine
                .embed(owned_texts, Some(batch_size))
                .map_err(|e| YaniaError::Embedder(format!("ONNX embedding inference failed: {e}")))
        })
        .await
        .map_err(|e| YaniaError::Internal(format!("embedding task panicked: {e}")))?
    }
}
