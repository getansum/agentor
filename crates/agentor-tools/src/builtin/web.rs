mod duckduckgo;
mod github;
mod retrieval;

pub(super) use github::{github_definition, search_repos};
pub(super) use retrieval::{Downloads, FetchedPage, download_definition, fetch, fetch_definition};

use std::io;

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Tool;

const MAX_RESULTS: usize = 10;
const MAX_QUERY_CHARS: usize = 256;

pub(super) fn definition() -> Value {
    json!({"name":Tool::WebSearch.name(),"description":"Search the public web and return ranked titles, direct URLs, and snippets. The query is sent to the search provider; do not include private information.","parameters":{
        "type":"object","required":["query"],"additionalProperties":false,
        "properties":{"query":{"type":"string","minLength":1,"maxLength":MAX_QUERY_CHARS},"limit":{"type":"integer","minimum":1,"maximum":MAX_RESULTS}}
    }})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    query: String,
    limit: Option<usize>,
}

pub(super) async fn search(args: Value) -> io::Result<Value> {
    invoke(&duckduckgo::DuckDuckGo, args).await
}

async fn invoke<P: Provider>(provider: &P, args: Value) -> io::Result<Value> {
    let args: Args = super::decode(args)?;
    let query = args.query.trim();
    let limit = args.limit.unwrap_or(5);
    if query.is_empty()
        || query.chars().count() > MAX_QUERY_CHARS
        || !(1..=MAX_RESULTS).contains(&limit)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "provide a query of 1–256 characters and a limit of 1–10",
        ));
    }

    Ok(match provider.search(query, limit).await {
        Ok(results) => json!({"results":results}),
        Err(error) => json!({
            "provider":P::NAME,
            // The page to open instead.
            "search_url":provider.search_url(query).as_ref().map(Url::as_str),
            "code":error.code(),
            "error":error.to_string(),
        }),
    })
}

/// Adapters own transport, parsing and ranking. Return at most `limit` public
/// source links in provider rank order. Dropping the search cancels the request.
trait Provider {
    const NAME: &'static str;

    fn search_url(&self, query: &str) -> Option<Url>;
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>, SearchError>;
}

#[derive(Debug, Serialize)]
struct SearchResult {
    title: String,
    url: String,
    snippet: Option<String>,
}

#[derive(Debug, thiserror::Error)]
enum SearchError {
    #[error("could not initialize the search client")]
    Client,
    #[error("search request failed: {0}")]
    Request(reqwest::Error),
    #[error("the search provider blocked the request or requires browser verification")]
    Blocked,
    #[error("the search provider rate-limited the request")]
    RateLimited,
    #[error("the search provider returned HTTP {0}")]
    Http(reqwest::StatusCode),
    #[error("the search response exceeded the size limit")]
    TooLarge,
    #[error("the search provider returned an unrecognized page")]
    UnexpectedPage,
}

impl SearchError {
    fn code(&self) -> &'static str {
        match self {
            Self::Request(error) if error.is_timeout() => "timeout",
            Self::Client | Self::Request(_) => "network_error",
            Self::Blocked => "blocked",
            Self::RateLimited => "rate_limited",
            Self::Http(_) => "http_error",
            Self::TooLarge => "response_too_large",
            Self::UnexpectedPage => "unexpected_page",
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn tool_contract_works_with_another_provider() {
    struct TestProvider;

    impl Provider for TestProvider {
        const NAME: &'static str = "test";

        fn search_url(&self, _: &str) -> Option<Url> {
            None
        }

        async fn search(
            &self,
            query: &str,
            limit: usize,
        ) -> Result<Vec<SearchResult>, SearchError> {
            assert_eq!((query, limit), ("Cargo", 1));
            Ok(vec![SearchResult {
                title: "Cargo Book".into(),
                url: "https://doc.rust-lang.org/cargo/".into(),
                snippet: None,
            }])
        }
    }

    let result = invoke(&TestProvider, json!({"query":" Cargo ","limit":1}))
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({"results":[{
            "title":"Cargo Book","url":"https://doc.rust-lang.org/cargo/","snippet":null
        }]})
    );
}
