use std::{error::Error, io, time::Duration};

use reqwest::{Client, Url, header, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::builtin::Tool;

pub(in crate::builtin) fn github_definition() -> Value {
    json!({"name":Tool::GithubSearchRepos.name(),"description":"Search public GitHub repositories by keywords or GitHub qualifiers. Returns repository metadata. The query is sent to GitHub.","parameters":{
        "type":"object","required":["query"],"additionalProperties":false,"properties":{
            "query":{"type":"string","minLength":1,"maxLength":256},"language":{"type":"string"},"owner":{"type":"string"},"topic":{"type":"string"},
            "archived":{"type":"boolean"},"fork":{"type":"boolean"},"sort":{"enum":["stars","updated"]},
            "limit":{"type":"integer","minimum":1,"maximum":20},"page":{"type":"integer","minimum":1,"maximum":1000}
        }
    }})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    query: String,
    language: Option<String>,
    owner: Option<String>,
    topic: Option<String>,
    archived: Option<bool>,
    fork: Option<bool>,
    sort: Option<Sort>,
    limit: Option<usize>,
    page: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Sort {
    Stars,
    Updated,
}

#[derive(Deserialize)]
struct Results {
    total_count: usize,
    incomplete_results: bool,
    items: Vec<Repository>,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
    description: Option<String>,
    html_url: String,
    language: Option<String>,
    license: Option<License>,
    stargazers_count: usize,
    pushed_at: Option<String>,
    archived: bool,
    fork: bool,
}

#[derive(Deserialize)]
struct License {
    spdx_id: Option<String>,
}

pub(in crate::builtin) async fn search_repos(args: Value) -> Result<Value, Box<dyn Error>> {
    let args: Args = super::super::decode(args)?;
    let limit = args.limit.unwrap_or(10);
    let page = args.page.unwrap_or(1);
    let mut query = args.query.trim().to_owned();
    if query.is_empty()
        || query.chars().count() > 256
        || !(1..=20).contains(&limit)
        || !(1..=1000 / limit).contains(&page)
    {
        return Err(invalid(
            "invalid GitHub query, result limit or page (GitHub exposes at most 1000 matches)",
        )
        .into());
    }
    for (label, value) in [
        ("language", args.language),
        ("user", args.owner),
        ("topic", args.topic),
    ] {
        if let Some(value) = value {
            let value = value.trim();
            if value.is_empty()
                || value.len() > 64
                || !value.chars().all(|ch| {
                    ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '+' | '#' | '.')
                })
            {
                return Err(invalid("invalid GitHub filter value").into());
            }
            query.push_str(&format!(" {label}:\"{value}\""));
        }
    }
    if let Some(archived) = args.archived {
        query.push_str(if archived {
            " archived:true"
        } else {
            " archived:false"
        });
    }
    if let Some(fork) = args.fork {
        query.push_str(if fork { " fork:only" } else { " fork:false" });
    }
    let mut url = Url::parse("https://api.github.com/search/repositories")?;
    url.query_pairs_mut()
        .append_pair("q", &query)
        .append_pair("per_page", &limit.to_string())
        .append_pair("page", &page.to_string());
    if let Some(sort) = args.sort {
        url.query_pairs_mut().append_pair(
            "sort",
            match sort {
                Sort::Stars => "stars",
                Sort::Updated => "updated",
            },
        );
    }
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("Agentor/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let response = client
        .get(url)
        .header(header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if response.status().as_u16() == 429
        || response.status().as_u16() == 403
            && response
                .headers()
                .get("x-ratelimit-remaining")
                .is_some_and(|value| value == "0")
    {
        return Ok(
            json!({"code":"rate_limited","error":"GitHub repository search rate limit reached","retry_after":response.headers().get(header::RETRY_AFTER).and_then(|value| value.to_str().ok()),"rate_limit_reset":response.headers().get("x-ratelimit-reset").and_then(|value| value.to_str().ok())}),
        );
    }
    if response.status().as_u16() != 200 {
        return Err(io::Error::other(format!(
            "GitHub repository search returned HTTP {}",
            response.status()
        ))
        .into());
    }
    let results: Results =
        serde_json::from_slice(&super::retrieval::read_body(response, 1024 * 1024).await?)?;
    let repositories = results.items.into_iter().take(limit).map(|item| json!({
        "name":item.full_name,"url":item.html_url,"description":item.description,"language":item.language,
        "license":item.license.and_then(|license| license.spdx_id),"stars":item.stargazers_count,"pushed_at":item.pushed_at,"archived":item.archived,"fork":item.fork
    })).collect::<Vec<_>>();
    let next = (repositories.len() == limit
        && page * limit < results.total_count.min(1000)
        && page < 1000 / limit)
        .then_some(page + 1);
    Ok(
        json!({"repositories":repositories,"total_count":results.total_count,"incomplete":results.incomplete_results,"next_page":next}),
    )
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the public GitHub API"]
async fn finds_a_public_repository_without_credentials() {
    let result = search_repos(json!({"query":"async-lsp in:name","owner":"oxalica","language":"Rust","archived":false,"fork":false})).await.unwrap();
    assert_eq!(
        result["repositories"][0]["name"], "oxalica/async-lsp",
        "{result}"
    );
}
