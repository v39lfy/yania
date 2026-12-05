use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::embedder::Embedder;
use crate::error::{Result, YaniaError};

/// Optional OpenAI-compatible HTTP `/v1/embeddings` backend (e.g. Ollama, vLLM, OpenAI).
pub struct RemoteEmbedder {
    client: reqwest::Client,
    endpoint: String,
    api_key: Option<String>,
    model: String,
    dim: usize,
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: &'a [String],
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    index: usize,
    embedding: Vec<f32>,
}

impl RemoteEmbedder {
    pub fn new(
        base_url: String,
        api_key: Option<String>,
        model: String,
        dim: usize,
    ) -> Result<Self> {
        if dim == 0 {
            return Err(YaniaError::Config(
                "remote embedder vector dimension must be > 0".into(),
            ));
        }
        let trimmed = base_url.trim_end_matches('/');
        let endpoint = if trimmed.ends_with("/embeddings") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/embeddings")
        };

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| YaniaError::Embedder(format!("failed to build HTTP client: {e}")))?;

        Ok(Self {
            client,
            endpoint,
            api_key,
            model,
            dim,
        })
    }
}

#[async_trait]
impl Embedder for RemoteEmbedder {
    fn model_name(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let mut req = self.client.post(&self.endpoint).json(&EmbeddingRequest {
            model: &self.model,
            input: texts,
        });
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| YaniaError::Embedder(format!("remote embedding request failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(YaniaError::Embedder(format!(
                "remote embedding HTTP {status}: {body}"
            )));
        }

        let mut parsed: EmbeddingResponse = resp.json().await.map_err(|e| {
            YaniaError::Embedder(format!("invalid remote embedding JSON response: {e}"))
        })?;
        parsed.data.sort_by_key(|item| item.index);

        if parsed.data.len() != texts.len() {
            return Err(YaniaError::Embedder(format!(
                "remote embedder returned {} vectors for {} inputs",
                parsed.data.len(),
                texts.len()
            )));
        }

        let mut vectors = Vec::with_capacity(parsed.data.len());
        for item in parsed.data {
            if item.embedding.len() != self.dim {
                return Err(YaniaError::DimensionMismatch {
                    expected: self.dim,
                    actual: item.embedding.len(),
                });
            }
            vectors.push(item.embedding);
        }
        Ok(vectors)
    }
}
