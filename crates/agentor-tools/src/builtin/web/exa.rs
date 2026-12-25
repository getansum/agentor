//! Exa. Without a key it is reached through its public MCP endpoint, the only one that
//! answers anonymous searches; with a key, through the search API.
use std::sync::{Arc, LazyLock};

use super::{Provider, SearchError, SearchResult, client, excerpt, public_link, read_text, status};
use reqwest::{Client, Url, header};
use serde::Deserialize;
use serde_json::{Value, json};

const API: &str = "https://api.exa.ai/search";
const PUBLIC: &str = "https://mcp.exa.ai/mcp";
/// Enough for a code example. Uncut pages take several times more context.
const SNIPPET_CHARS: usize = 1500;

static CLIENT: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(client);

pub(super) struct Exa(pub(super) Option<Arc<str>>);

impl Provider for Exa {
    const NAME: &'static str = "exa";

    fn search_url(&self, _: &str) -> Option<Url> {
        None
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>, SearchError> {
        let client = CLIENT.as_ref().map_err(|_| SearchError::Client)?;
        let request = match &self.0 {
            Some(key) => {
                let mut key =
                    header::HeaderValue::from_str(key).map_err(|_| SearchError::Unauthorized)?;
                key.set_sensitive(true);
                client.post(API).header("x-api-key", key).json(&json!({
                    "query":query,"numResults":limit,
                    "contents":{"highlights":{"maxCharacters":SNIPPET_CHARS}},
                }))
            }
            None => client
                .post(PUBLIC)
                .header(header::ACCEPT, "application/json, text/event-stream")
                .json(
                    &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                        "name":"web_search_exa",
                        "arguments":{"query":query,"numResults":limit,
                            "objective":"Find the pages that best answer the query."},
                    }}),
                ),
        };
        let response = request
            .send()
            .await
            .map_err(|error| SearchError::Request(error.without_url()))?;
        status(response.status())?;
        let body = read_text(response).await?;
        if self.0.is_some() {
            api_results(&body, limit)
        } else {
            public_results(&body, limit)
        }
    }
}

#[derive(Deserialize)]
struct Answer {
    results: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    title: Option<String>,
    url: String,
    #[serde(default)]
    highlights: Vec<String>,
}

fn api_results(body: &str, limit: usize) -> Result<Vec<SearchResult>, SearchError> {
    let answer: Answer = serde_json::from_str(body).map_err(|_| SearchError::UnexpectedPage)?;
    Ok(answer
        .results
        .iter()
        .filter_map(|hit| {
            result(
                hit.title.as_deref().unwrap_or_default(),
                &hit.url,
                &hit.highlights.join("\n...\n"),
            )
        })
        .take(limit)
        .collect())
}

/// The endpoint answers with one JSON-RPC message, bare or as a server-sent event. Its
/// result is text made for a model: blocks of `Title:`, `URL:` and `Highlights:`.
fn public_results(body: &str, limit: usize) -> Result<Vec<SearchResult>, SearchError> {
    let message = body
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(body);
    let message: Value =
        serde_json::from_str(message.trim()).map_err(|_| SearchError::UnexpectedPage)?;
    let answer = &message["result"];
    let text = answer["content"][0]["text"]
        .as_str()
        .ok_or(SearchError::UnexpectedPage)?;
    if answer["isError"] == true {
        // "web_search_exa error (401): Invalid API key."
        let code = text
            .split_once("error (")
            .and_then(|(_, rest)| rest.split_once(')'))
            .and_then(|(code, _)| reqwest::StatusCode::from_bytes(code.as_bytes()).ok());
        return match code.map(status) {
            Some(Err(error)) => Err(error),
            _ => Err(SearchError::UnexpectedPage),
        };
    }
    let mut blocks: Vec<String> = Vec::new();
    for part in text.split("\n\n---\n\n") {
        // Page text may contain the same separator.
        if part.starts_with("Title: ") || blocks.is_empty() {
            blocks.push(part.to_owned());
        } else if let Some(block) = blocks.last_mut() {
            block.push('\n');
            block.push_str(part);
        }
    }
    let results: Vec<_> = blocks
        .iter()
        .filter_map(|block| {
            let (title, rest) = block.strip_prefix("Title: ")?.split_once("\nURL: ")?;
            let (url, rest) = rest.split_once('\n')?;
            let snippet = rest
                .split_once("Highlights:\n")
                .map_or("", |(_, text)| text);
            result(title, url, snippet)
        })
        .take(limit)
        .collect();
    if results.is_empty() && text.contains("URL: ") {
        return Err(SearchError::UnexpectedPage);
    }
    Ok(results)
}

fn result(title: &str, url: &str, snippet: &str) -> Option<SearchResult> {
    let url = public_link(Url::parse(url.trim()).ok()?)?;
    let title = match title.trim() {
        "" | "N/A" => url.clone(),
        title => title.chars().take(240).collect(),
    };
    Some(SearchResult {
        title,
        url,
        snippet: excerpt(snippet, SNIPPET_CHARS),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(text: &str, error: bool) -> String {
        let message = json!({"result":{"content":[{"type":"text","text":text}],"isError":error}});
        format!("event: message\ndata: {message}\n\n")
    }

    #[test]
    fn reads_results_of_the_public_endpoint() {
        let text = format!(
            "Title: Image Node\nURL: https://bevy.org/node\nPublished: N/A\nAuthor: N/A\nHighlights:\nfn main() {{\n    run();\n}}\n\n---\n\nmore\n\n---\n\nTitle: N/A\nURL: https://example.org/long\nPublished: N/A\nAuthor: N/A\nHighlights:\n{}\n\n---\n\nTitle: Bad\nURL: file:///etc\nPublished: N/A\nAuthor: N/A\nHighlights:\n",
            "я".repeat(SNIPPET_CHARS + 1)
        );
        let results = public_results(&public(&text, false), 5).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Image Node");
        assert_eq!(results[0].url, "https://bevy.org/node");
        // Code keeps its lines.
        assert_eq!(
            results[0].snippet.as_deref(),
            Some("fn main() {\n    run();\n}\nmore")
        );
        assert_eq!(results[1].title, "https://example.org/long");
        let snippet = results[1].snippet.as_deref().unwrap();
        assert_eq!(snippet.chars().count(), SNIPPET_CHARS + 1);
        assert!(snippet.ends_with('…'));
        assert_eq!(public_results(&public(&text, false), 1).unwrap().len(), 1);
    }

    #[test]
    fn distinguishes_failures_of_the_public_endpoint() {
        let failure = |text, error| public_results(&public(text, error), 5).unwrap_err().code();
        assert_eq!(
            failure("web_search_exa error (401): Invalid", true),
            "unauthorized"
        );
        assert_eq!(
            failure("web_search_exa error (429): Slow", true),
            "rate_limited"
        );
        assert_eq!(failure("something else", true), "unexpected_page");
        assert_eq!(
            failure("Name: x\nURL: https://example.org", false),
            "unexpected_page"
        );
        assert!(public_results("<html>", 5).is_err());
        assert!(
            public_results(&public("No search results found.", false), 5)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn reads_results_of_the_api() {
        let body = json!({"requestId":"1","results":[
            {"title":"Docs","url":"https://docs.rs/globset","highlights":["one","two"],"score":0.5},
            {"title":null,"url":"https://example.org/"}
        ]});
        let results = api_results(&body.to_string(), 5).unwrap();
        assert_eq!(results[0].snippet.as_deref(), Some("one\n...\ntwo"));
        assert_eq!(results[1].title, "https://example.org/");
        assert_eq!(results[1].snippet, None);
        assert!(api_results("{}", 5).is_err());
    }
}
