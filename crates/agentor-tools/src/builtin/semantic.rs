use std::{error::Error, io, path::PathBuf};

use crate::{OutputLimits, ReadOptions, SearchOptions, Workspace};
use agentor_model::{EmbeddingProvider, ToolDefinition};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) fn definition() -> serde_json::Result<ToolDefinition> {
    serde_json::from_value(
        json!({"name":"semantic_search","description":"Find relevant project passages using the configured embeddings endpoint. Sends query and text excerpts of matching files to that endpoint.","parameters":{
            "type":"object","required":["query","include"],"additionalProperties":false,
            "properties":{"query":{"type":"string"},"include":{"type":"string"},"directory":{"type":"string"}}
        }}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    query: String,
    include: String,
    #[serde(default)]
    directory: PathBuf,
}

struct Passage {
    path: PathBuf,
    line: usize,
    text: String,
}

pub(super) async fn invoke(
    provider: &impl EmbeddingProvider,
    cache: Option<&mut agentor_storage::EmbeddingCache>,
    workspace: Workspace,
    args: Value,
) -> Result<Value, Box<dyn Error>> {
    let args: Args = super::decode(args)?;
    if args.query.trim().is_empty() || args.query.len() > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "semantic query must be 1–4096 bytes",
        )
        .into());
    }
    let (passages, truncated) = tokio::task::spawn_blocking(move || -> io::Result<_> {
        let found = workspace.glob(
            &args.include,
            SearchOptions {
                directory: args.directory,
                limits: OutputLimits {
                    max_items: 24,
                    max_bytes: 16 * 1024,
                },
            },
        )?;
        let mut passages = Vec::new();
        let mut truncated = found.truncated;
        for path in found.items {
            let file = match workspace.read(
                &path,
                ReadOptions {
                    limits: OutputLimits {
                        max_items: 120,
                        max_bytes: 4096,
                    },
                    ..ReadOptions::default()
                },
            ) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    truncated = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            truncated |= file.next_line.is_some() || file.lines.iter().any(|line| line.truncated);
            for chunk in file.lines.chunks(30) {
                if passages.len() == 64 {
                    return Ok((passages, true));
                }
                let text = chunk
                    .iter()
                    .map(|line| line.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.trim().is_empty() {
                    passages.push(Passage {
                        path: path.clone(),
                        line: chunk[0].number,
                        text,
                    });
                }
            }
        }
        Ok((passages, truncated))
    })
    .await??;
    if passages.is_empty() {
        return Ok(json!({"matches":[],"truncated":truncated}));
    }
    let inputs = std::iter::once(args.query)
        .chain(
            passages
                .iter()
                .map(|passage| format!("{}\n{}", passage.path.display(), passage.text)),
        )
        .collect::<Vec<_>>();
    let vectors = embed(provider, cache, inputs).await?;
    let (query, vectors) = vectors
        .split_first()
        .filter(|(_, vectors)| vectors.len() == passages.len())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "embedding count does not match input",
            )
        })?;
    let mut scores = passages
        .iter()
        .zip(vectors)
        .filter_map(|(passage, vector)| cosine(query, vector).map(|score| (passage, score)))
        .collect::<Vec<_>>();
    scores.sort_by(|a, b| b.1.total_cmp(&a.1));
    let matches = scores.into_iter().take(8).map(|(passage, score)| {
        let end = passage.text.floor_char_boundary(1000.min(passage.text.len()));
        json!({"path":passage.path,"line":passage.line,"text":&passage.text[..end],"score":score})
    }).collect::<Vec<_>>();
    Ok(json!({"matches":matches,"truncated":truncated}))
}

async fn embed(
    provider: &impl EmbeddingProvider,
    cache: Option<&mut agentor_storage::EmbeddingCache>,
    inputs: Vec<String>,
) -> Result<Vec<Vec<f32>>, Box<dyn Error>> {
    let Some(cache) = cache else {
        return Ok(provider.embed(inputs).await?);
    };
    let mut hits = vec![None]; // Queries always use the current model and are never persisted.
    let mut misses = vec![inputs[0].clone()];
    for text in &inputs[1..] {
        let hit = cache.get(text)?;
        if hit.is_none() {
            misses.push(text.clone());
        }
        hits.push(hit);
    }
    let mut fetched = provider.embed(misses).await?;
    let dimension = fetched
        .first()
        .ok_or_else(|| io::Error::other("embedding provider returned no vectors"))?
        .len();
    if hits
        .iter()
        .flatten()
        .any(|vector| vector.len() != dimension)
    {
        fetched = provider.embed(inputs.clone()).await?;
        hits.fill(None);
    }
    let mut fetched = fetched.into_iter();
    let mut updated = Vec::new();
    let vectors = inputs
        .into_iter()
        .zip(hits)
        .enumerate()
        .map(|(index, (text, hit))| {
            if let Some(vector) = hit {
                return Ok(vector);
            }
            let vector = fetched
                .next()
                .ok_or_else(|| io::Error::other("embeddings provider returned too few vectors"))?;
            if index != 0 {
                updated.push((text, vector.clone()));
            }
            Ok(vector)
        })
        .collect::<io::Result<Vec<_>>>()?;
    if !updated.is_empty() {
        cache.put(updated)?;
    }
    Ok(vectors)
}

fn cosine(query: &[f32], vector: &[f32]) -> Option<f64> {
    if query.len() != vector.len() {
        return None;
    }
    let (dot, a, b) = query
        .iter()
        .zip(vector)
        .fold((0.0, 0.0, 0.0), |(dot, a, b), (&x, &y)| {
            let (x, y) = (f64::from(x), f64::from(y));
            (dot + x * y, a + x * x, b + y * y)
        });
    let norm = (a * b).sqrt();
    (norm > 0.0).then_some(dot / norm)
}
