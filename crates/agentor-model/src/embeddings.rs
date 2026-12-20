use std::{future::Future, time::Duration};

use futures_util::StreamExt;
use reqwest::{Client, Url, redirect::Policy};
use serde::Deserialize;
use thiserror::Error;

/// Embeds ordered UTF-8 inputs. The provider owns model selection and transport.
pub trait EmbeddingProvider: Send + Sync {
    fn embed(
        &self,
        inputs: Vec<String>,
    ) -> impl Future<Output = Result<Vec<Vec<f32>>, EmbeddingError>> + Send;
}

#[derive(Debug, Error)]
pub enum EmbeddingError {
    #[error("expected an HTTP(S) embeddings endpoint without credentials and a nonempty model")]
    InvalidConfig,
    #[error("embeddings endpoint unavailable")]
    Request,
    #[error("embeddings endpoint returned an invalid or oversized result")]
    Response,
}

pub struct HttpEmbeddings {
    client: Client,
    endpoint: Url,
    model: String,
}

impl HttpEmbeddings {
    pub fn new(endpoint: &str, model: String) -> Result<Self, EmbeddingError> {
        let endpoint = Url::parse(endpoint).map_err(|_| EmbeddingError::InvalidConfig)?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.fragment().is_some()
            || model.trim().is_empty()
        {
            return Err(EmbeddingError::InvalidConfig);
        }
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(30))
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| EmbeddingError::InvalidConfig)?;
        Ok(Self {
            client,
            endpoint,
            model,
        })
    }
}

#[derive(Deserialize)]
struct Response {
    data: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    index: usize,
    embedding: Vec<f32>,
}

impl EmbeddingProvider for HttpEmbeddings {
    async fn embed(&self, inputs: Vec<String>) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        use agentor_diagnostics::{ArtifactKind, capture, capture_json};

        let expected = inputs.len();
        let request = {
            let body = serde_json::json!({"model":self.model,"input":inputs});
            capture_json(ArtifactKind::ModelRequest, &body);
            self.client.post(self.endpoint.clone()).json(&body)
        };
        let response = request.send().await.map_err(|_| EmbeddingError::Request)?;
        if !response.status().is_success() {
            return Err(EmbeddingError::Request);
        }
        let mut stream = response.bytes_stream();
        let mut payload = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| EmbeddingError::Request)?;
            if chunk.len() > (4 * 1024 * 1024_usize).saturating_sub(payload.len()) {
                return Err(EmbeddingError::Response);
            }
            payload.extend_from_slice(&chunk);
        }
        capture(ArtifactKind::ModelResponse, || payload.clone());
        let mut rows = serde_json::from_slice::<Response>(&payload)
            .map_err(|_| EmbeddingError::Response)?
            .data;
        if rows.len() != expected {
            return Err(EmbeddingError::Response);
        }
        rows.sort_unstable_by_key(|row| row.index);
        let dimension = rows
            .first()
            .ok_or(EmbeddingError::Response)?
            .embedding
            .len();
        if !(1..=4096).contains(&dimension)
            || rows.iter().enumerate().any(|(index, row)| {
                row.index != index
                    || row.embedding.len() != dimension
                    || row.embedding.iter().any(|value| !value.is_finite())
            })
        {
            return Err(EmbeddingError::Response);
        }
        Ok(rows.into_iter().map(|row| row.embedding).collect())
    }
}
