mod duckduckgo;
mod exa;
mod github;
mod retrieval;

pub(super) use github::{github_definition, search_repos};
pub(super) use retrieval::{Downloads, FetchedPage, download_definition, fetch, fetch_definition};

use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use reqwest::{Client, Response, StatusCode, Url, redirect::Policy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Tool;

const MAX_RESULTS: usize = 10;
const MAX_QUERY_CHARS: usize = 256;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
/// How long a provider that refused a request is left alone. Repeating sooner is
/// answered the same way and may prolong the refusal.
const PAUSE: Duration = Duration::from_secs(10 * 60);

/// Refusals apply to the address of this computer, so all sessions share them.
static PAUSES: Pauses = Pauses(Mutex::new(BTreeMap::new()));

/// Where `web_search` sends queries.
#[derive(Clone)]
pub enum WebSearch {
    /// Exa, anonymously or with a key; DuckDuckGo when Exa does not answer.
    Exa { api_key: Option<Arc<str>> },
    /// DuckDuckGo alone. No other service receives a query.
    DuckDuckGo,
}

impl Default for WebSearch {
    fn default() -> Self {
        Self::Exa { api_key: None }
    }
}

pub(super) fn definition() -> Value {
    json!({"name":Tool::WebSearch.name(),"description":"Search the public web and return ranked titles, direct URLs, and snippets. Describe the page you need in a phrase, such as \"Bevy example that shows an image in the UI\". The query is sent to the search provider; do not include private information.","parameters":{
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

pub(super) async fn search(settings: &WebSearch, args: Value) -> io::Result<Value> {
    let primary = match settings {
        WebSearch::Exa { api_key } => Some(exa::Exa(api_key.clone())),
        WebSearch::DuckDuckGo => None,
    };
    invoke(primary.as_ref(), &duckduckgo::DuckDuckGo, &PAUSES, args).await
}

/// Ask `primary`, then `last` if it failed. The answer names the provider that gave it
/// and those that did not.
async fn invoke(
    primary: Option<&impl Provider>,
    last: &impl Provider,
    pauses: &Pauses,
    args: Value,
) -> io::Result<Value> {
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

    let mut unavailable = None;
    if let Some(primary) = primary {
        match attempt(primary, pauses, query, limit).await {
            Ok(answer) => return Ok(answer),
            Err(error) => unavailable = Some(error),
        }
    }
    let mut answer = match attempt(last, pauses, query, limit).await {
        Ok(answer) => answer,
        Err(mut error) => {
            // The page to open instead.
            error["search_url"] = json!(last.search_url(query).as_ref().map(Url::as_str));
            error["next_step"] = json!(
                "Do not repeat the search now. Open a known documentation or source URL with web_fetch, or continue without the web."
            );
            error
        }
    };
    if let Some(unavailable) = unavailable {
        answer["unavailable"] = json!([unavailable]);
    }
    Ok(answer)
}

/// Results, or the failure to report.
async fn attempt<P: Provider>(
    provider: &P,
    pauses: &Pauses,
    query: &str,
    limit: usize,
) -> Result<Value, Value> {
    let result = match pauses.remaining(P::NAME) {
        Some(seconds) => Err(SearchError::Paused(seconds)),
        None => provider.search(query, limit).await,
    };
    match result {
        Ok(results) => Ok(json!({"provider":P::NAME,"results":results})),
        Err(error) => {
            if matches!(error, SearchError::Blocked | SearchError::RateLimited) {
                pauses.start(P::NAME);
            }
            agentor_diagnostics::warn!(
                event = "web_search_failed",
                provider = P::NAME,
                code = error.code()
            );
            Err(json!({"provider":P::NAME,"code":error.code(),"error":error.to_string()}))
        }
    }
}

struct Pauses(Mutex<BTreeMap<&'static str, Instant>>);

impl Pauses {
    fn start(&self, provider: &'static str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(provider, Instant::now());
    }

    /// Seconds left before the provider may be asked again.
    fn remaining(&self, provider: &str) -> Option<u64> {
        let started = *self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(provider)?;
        PAUSE
            .checked_sub(started.elapsed())
            .map(|left| left.as_secs() + 1)
    }
}

fn client() -> reqwest::Result<Client> {
    Client::builder()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .user_agent(concat!("Agentor/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(15))
        .build()
}

fn status(status: StatusCode) -> Result<(), SearchError> {
    if !status.is_success() {
        agentor_diagnostics::warn!(event = "web_search_http_status", status = status.as_u16());
    }
    match status.as_u16() {
        200..=299 => Ok(()),
        401 => Err(SearchError::Unauthorized),
        403 => Err(SearchError::Blocked),
        // Payment required: the credit of the key is used up.
        402 | 429 => Err(SearchError::RateLimited),
        _ => Err(SearchError::Http(status)),
    }
}

async fn read_text(mut response: Response) -> Result<String, SearchError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| SearchError::Request(error.without_url()))?
    {
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return Err(SearchError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| SearchError::UnexpectedPage)
}

/// A web address without credentials and of a reasonable length.
fn public_link(url: Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    (url.as_str().len() <= 2048).then(|| url.into())
}

/// The beginning of a page fragment with its lines, since it may be code.
fn excerpt(text: &str, limit: usize) -> Option<String> {
    let mut lines = Vec::new();
    for line in text.trim().lines().map(str::trim_end) {
        if !line.is_empty() {
            lines.push(line);
        }
    }
    let text = lines.join("\n");
    let cut = text.char_indices().nth(limit).map(|(end, _)| end);
    match cut {
        Some(end) => Some(format!("{}…", &text[..end])),
        None => (!text.is_empty()).then_some(text),
    }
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
    #[error("the search provider rejected the API key")]
    Unauthorized,
    #[error("the request limit of the search provider is used up")]
    RateLimited,
    #[error("the search provider refused an earlier request and is not asked for {0} more seconds")]
    Paused(u64),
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
            Self::Unauthorized => "unauthorized",
            Self::RateLimited => "rate_limited",
            Self::Paused(_) => "paused",
            Self::Http(_) => "http_error",
            Self::TooLarge => "response_too_large",
            Self::UnexpectedPage => "unexpected_page",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct Working(AtomicUsize);

    impl Provider for Working {
        const NAME: &'static str = "working";

        fn search_url(&self, _: &str) -> Option<Url> {
            None
        }

        async fn search(
            &self,
            query: &str,
            limit: usize,
        ) -> Result<Vec<SearchResult>, SearchError> {
            assert_eq!((query, limit), ("Cargo", 1));
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(vec![SearchResult {
                title: "Cargo Book".into(),
                url: "https://doc.rust-lang.org/cargo/".into(),
                snippet: None,
            }])
        }
    }

    struct Failing(fn() -> SearchError, AtomicUsize);

    impl Provider for Failing {
        const NAME: &'static str = "failing";

        fn search_url(&self, query: &str) -> Option<Url> {
            Url::parse_with_params("https://example.org/", [("q", query)]).ok()
        }

        async fn search(&self, _: &str, _: usize) -> Result<Vec<SearchResult>, SearchError> {
            self.1.fetch_add(1, Ordering::Relaxed);
            Err(self.0())
        }
    }

    fn pauses() -> Pauses {
        Pauses(Mutex::default())
    }

    fn args() -> Value {
        json!({"query":" Cargo ","limit":1})
    }

    #[tokio::test]
    async fn the_last_provider_is_asked_only_when_the_first_fails() {
        let hits = json!([{
            "title":"Cargo Book","url":"https://doc.rust-lang.org/cargo/","snippet":null
        }]);
        let working = Working(AtomicUsize::new(0));
        let failing = Failing(|| SearchError::RateLimited, AtomicUsize::new(0));
        let answer = invoke(Some(&working), &failing, &pauses(), args())
            .await
            .unwrap();
        assert_eq!(answer, json!({"provider":"working","results":hits}));
        assert_eq!(failing.1.load(Ordering::Relaxed), 0);

        // A refusal is remembered; the provider is not asked again soon.
        let pauses = pauses();
        for code in ["rate_limited", "paused"] {
            let answer = invoke(Some(&failing), &working, &pauses, args())
                .await
                .unwrap();
            assert_eq!(answer["results"], hits);
            assert_eq!(answer["provider"], "working");
            assert_eq!(answer["unavailable"][0]["provider"], "failing");
            assert_eq!(answer["unavailable"][0]["code"], code);
        }
        assert_eq!(failing.1.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_failed_search_says_what_to_do_and_pauses_only_after_a_refusal() {
        let failing = Failing(|| SearchError::UnexpectedPage, AtomicUsize::new(0));
        let pauses = pauses();
        for _ in 0..2 {
            let answer = invoke(None::<&Working>, &failing, &pauses, args())
                .await
                .unwrap();
            assert_eq!(answer["code"], "unexpected_page");
            assert_eq!(answer["search_url"], "https://example.org/?q=Cargo");
            assert!(answer["next_step"].as_str().unwrap().contains("web_fetch"));
            assert!(answer.get("unavailable").is_none());
        }
        assert_eq!(failing.1.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    #[ignore = "requires the public Exa endpoint"]
    async fn finds_a_page_without_a_key() {
        let query = json!({"query":"documentation of the Rust globset crate","limit":3});
        let answer = search(&WebSearch::default(), query).await.unwrap();
        assert_eq!(answer["provider"], "exa", "{answer}");
        assert_eq!(answer["results"].as_array().unwrap().len(), 3, "{answer}");
        assert!(answer.to_string().contains("docs.rs/globset"), "{answer}");
    }
}
