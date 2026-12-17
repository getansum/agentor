use std::{collections::HashSet, sync::LazyLock, time::Duration};

use super::{Provider, SearchError, SearchResult};
use reqwest::{Client, Url, redirect::Policy};
use scraper::{ElementRef, Html, Selector};

const ENDPOINT: &str = "https://lite.duckduckgo.com/lite/";
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

static CLIENT: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
    Client::builder()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .user_agent(concat!("Agentor/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(15))
        .build()
});

pub(super) struct DuckDuckGo;

impl Provider for DuckDuckGo {
    const NAME: &'static str = "duckduckgo";

    fn search_url(&self, query: &str) -> Option<Url> {
        let mut url = Url::parse(ENDPOINT).ok()?;
        url.query_pairs_mut().append_pair("q", query);
        Some(url)
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>, SearchError> {
        let url = self.search_url(query).ok_or(SearchError::Client)?;
        let page = page(&url).await?;
        parse_results(&page, &url, limit)
    }
}

async fn page(url: &Url) -> Result<String, SearchError> {
    let client = CLIENT.as_ref().map_err(|_| SearchError::Client)?;
    let mut response = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "text/html")
        .send()
        .await
        .map_err(|error| SearchError::Request(error.without_url()))?;
    match response.status().as_u16() {
        200 => (),
        202 | 403 => return Err(SearchError::Blocked),
        429 => return Err(SearchError::RateLimited),
        _ => return Err(SearchError::Http(response.status())),
    }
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

fn parse_results(page: &str, base: &Url, limit: usize) -> Result<Vec<SearchResult>, SearchError> {
    let document = Html::parse_document(page);
    let challenge = Selector::parse("#challenge-form, form[action*='anomaly.js']")
        .map_err(|_| SearchError::Client)?;
    if document.select(&challenge).next().is_some() {
        return Err(SearchError::Blocked);
    }
    let entries =
        Selector::parse("a.result-link, td.result-snippet").map_err(|_| SearchError::Client)?;
    let mut results: Vec<SearchResult> = Vec::new();
    let mut seen = HashSet::new();
    let mut pending_snippet = None;
    for element in document.select(&entries) {
        if element.value().name() == "a" {
            if results.len() == limit {
                break;
            }
            pending_snippet = None;
            let Some(url) = element.attr("href").and_then(|href| result_url(base, href)) else {
                continue;
            };
            let title = text(element, 240);
            if !title.is_empty() && seen.insert(url.clone()) {
                results.push(SearchResult {
                    title,
                    url,
                    snippet: None,
                });
                pending_snippet = results.last_mut();
            }
        } else if let Some(result) = pending_snippet.take() {
            let snippet = text(element, 600);
            result.snippet = (!snippet.is_empty()).then_some(snippet);
        }
    }
    if results.is_empty() {
        let no_results =
            Selector::parse(".no-results, .no-results__message, .no-results__message-container")
                .map_err(|_| SearchError::Client)?;
        if document.select(&no_results).next().is_none() {
            return Err(SearchError::UnexpectedPage);
        }
    }
    Ok(results)
}

fn result_url(base: &Url, href: &str) -> Option<String> {
    let mut url = base.join(href).ok()?;
    if matches!(
        url.host_str(),
        Some("duckduckgo.com" | "www.duckduckgo.com" | "lite.duckduckgo.com")
    ) && matches!(url.path(), "/l" | "/l/")
    {
        let (_, destination) = url.query_pairs().find(|(key, _)| key == "uddg")?;
        url = Url::parse(&destination).ok()?;
    }
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    (url.as_str().len() <= 2048).then(|| url.into())
}

fn text(element: ElementRef<'_>, limit: usize) -> String {
    element
        .text()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_ranked_direct_links_and_their_own_snippets() {
        let page = r#"<table>
          <tr><td><a class="result-link" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fdocs%3Fx%3D1%26y%3D2&amp;rut=opaque">Cargo &amp; Rust</a></td></tr>
          <tr><td class="result-snippet">Read the <b>docs</b> for details.</td></tr>
          <tr><td><a class="result-link" href="https://example.org/docs?x=1&amp;y=2">Duplicate</a></td></tr>
          <tr><td class="result-snippet">Do not attach this snippet.</td></tr>
          <tr><td><a class="result-link" href="javascript:void(0)">Not a web link</a></td></tr>
          <tr><td><a class="result-link" href="https://example.org/next">Next</a></td></tr>
        </table>"#;
        let base = Url::parse(ENDPOINT).unwrap();
        let results = parse_results(page, &base, 5).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, "https://example.org/docs?x=1&y=2");
        assert_eq!(results[0].title, "Cargo & Rust");
        assert_eq!(
            results[0].snippet.as_deref(),
            Some("Read the docs for details.")
        );
        assert_eq!(results[1].snippet, None);
        assert_eq!(parse_results(page, &base, 1).unwrap().len(), 1);
    }

    #[test]
    fn distinguishes_challenges_and_unknown_pages_from_empty_results() {
        let base = Url::parse(ENDPOINT).unwrap();
        assert!(matches!(
            parse_results("<form id='challenge-form'></form>", &base, 5),
            Err(SearchError::Blocked)
        ));
        assert!(matches!(
            parse_results("<h1>Unexpected</h1>", &base, 5),
            Err(SearchError::UnexpectedPage)
        ));
        assert!(
            parse_results("<p class='no-results'>No results found.</p>", &base, 5)
                .unwrap()
                .is_empty()
        );
    }
}
