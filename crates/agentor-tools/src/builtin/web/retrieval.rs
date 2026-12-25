use std::{
    error::Error,
    io::{self, Write},
    net::IpAddr,
    path::PathBuf,
    time::Duration,
};

use crate::Workspace;
use reqwest::{Client, Response, Url, header, redirect::Policy};
use ring::digest::{SHA256, digest};
use scraper::{Html, Selector};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::builtin::Tool;
const FETCH_LIMIT: usize = 2 * 1024 * 1024;
const DOWNLOAD_LIMIT: usize = 32 * 1024 * 1024;
const PAGE_LINES: usize = 250;
/// JSON with a longer line is reformatted.
const JSON_LINE_BYTES: usize = 512;
const PAGE_BYTES: usize = 16 * 1024;
/// Most of one long line in a page. It leaves room for JSON escapes of ordinary text.
const FRAGMENT_BYTES: usize = 12 * 1024;

pub(in crate::builtin) fn fetch_definition() -> Value {
    json!({"name":Tool::WebFetch.name(),"description":"Read a public web page or text file (SVG, JSON, source code) as text, optionally filtering lines by a phrase. Continue with next_offset as offset and next_start_byte as start_byte (if returned); keep the same URL and query.","parameters":{
        "type":"object","required":["url"],"additionalProperties":false,"properties":{
            "url":{"type":"string"},"offset":{"type":"integer","minimum":0},"start_byte":{"type":"integer","minimum":0},"query":{"type":"string"}
        }
    }})
}

pub(in crate::builtin) fn download_definition(can_write: bool) -> Value {
    let mut definition = json!({"name":Tool::WebDownload.name(),"description":"Download a public file as a local session artifact. Optionally verify an expected SHA-256 or media type before saving. Does not run or extract the file.","parameters":{
        "type":"object","required":["url"],"additionalProperties":false,"properties":{
            "url":{"type":"string"},"sha256":{"type":"string","pattern":"^[a-fA-F0-9]{64}$"},"media_type":{"type":"string"}
        }
    }});
    if can_write {
        definition["parameters"]["properties"]["path"] = json!({"type":"string","description":"Optional new workspace path. Existing files are never replaced."});
    }
    definition
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchArgs {
    url: String,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    start_byte: usize,
    query: Option<String>,
}

pub(in crate::builtin) struct FetchedPage {
    requested_url: Url,
    final_url: Url,
    media: String,
    title: Option<String>,
    text: String,
}

pub(in crate::builtin) async fn fetch(
    cache: &mut Option<FetchedPage>,
    args: Value,
) -> Result<Value, Box<dyn Error>> {
    let args: FetchArgs = super::super::decode(args)?;
    let url = parse_url(&args.url)?;
    if (args.offset == 0 && args.start_byte == 0)
        || !cache.as_ref().is_some_and(|page| page.requested_url == url)
    {
        *cache = Some(load_page(url).await?);
    }
    let cached = cache
        .as_ref()
        .ok_or_else(|| io::Error::other("web page unavailable"))?;
    page(cached, &args).map_err(Into::into)
}

fn page(cached: &FetchedPage, args: &FetchArgs) -> io::Result<Value> {
    let query = args
        .query
        .as_deref()
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(str::to_lowercase);
    let lines = cached
        .text
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            query
                .as_ref()
                .is_none_or(|query| line.to_lowercase().contains(query))
        })
        .skip(args.offset);
    let mut page = Vec::new();
    let mut used = 0;
    let mut offset = args.offset;
    let mut start = args.start_byte;
    let mut lines = lines.peekable();
    if start != 0 && lines.peek().is_none() {
        return Err(invalid_byte_cursor());
    }
    while page.len() < PAGE_LINES {
        let Some(&(index, line)) = lines.peek() else {
            break;
        };
        if start != 0 && (start >= line.len() || !line.is_char_boundary(start)) {
            return Err(invalid_byte_cursor());
        }
        let mut fragment = FRAGMENT_BYTES;
        let (end, row, size) = loop {
            let end = line.floor_char_boundary((start + fragment).min(line.len()));
            let mut row = json!({"line":index+1,"text":&line[start..end]});
            if end < line.len() {
                row["truncated"] = json!(true);
            }
            if start != 0 {
                row["start_byte"] = json!(start);
            }
            let size = row.to_string().len() + 1;
            // Escapes can make a fragment larger than an empty page.
            if size <= PAGE_BYTES || !page.is_empty() {
                break (end, row, size);
            }
            fragment /= 2;
        };
        if used + size > PAGE_BYTES {
            break;
        }
        used += size;
        page.push(row);
        if end < line.len() {
            start = end;
            break;
        }
        lines.next();
        offset += 1;
        start = 0;
    }
    let next = lines.peek().map(|_| offset);
    let mut output = json!({"url":cached.final_url.as_str(),"media_type":cached.media,"title":cached.title,"lines":page,"next_offset":next});
    if start != 0 {
        output["next_start_byte"] = json!(start);
    }
    Ok(output)
}

fn invalid_byte_cursor() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid web line UTF-8 byte offset",
    )
}

async fn load_page(url: Url) -> Result<FetchedPage, Box<dyn Error>> {
    let requested_url = url.clone();
    let (url, media, bytes) = retrieve(url, FETCH_LIMIT).await?;
    let (title, text) = readable(&media, &bytes)?;
    Ok(FetchedPage {
        requested_url,
        final_url: url,
        media,
        title,
        text,
    })
}

/// The content decides whether a response is text: servers label SVG, YAML, scripts
/// and lock files with many types, often `application/octet-stream`.
fn readable(media: &str, bytes: &[u8]) -> io::Result<(Option<String>, String)> {
    let source = std::str::from_utf8(bytes)
        .ok()
        .filter(|source| !source.contains('\0') && !source.starts_with("%PDF-"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!("response is not UTF-8 text ({media}); save it with web_download"),
            )
        })?;
    match media {
        "text/html" | "application/xhtml+xml" => page_text(source),
        _ => Ok((
            None,
            readable_json(source).unwrap_or_else(|| source.to_owned()),
        )),
    }
}

/// JSON written in one line, one value per line instead: pages and `query` work by lines.
fn readable_json(source: &str) -> Option<String> {
    if !source.trim_start().starts_with(['{', '['])
        || source.lines().all(|line| line.len() <= JSON_LINE_BYTES)
    {
        return None;
    }
    let value: Value = serde_json::from_str(source).ok()?;
    serde_json::to_string_pretty(&value).ok()
}

fn page_text(source: &str) -> io::Result<(Option<String>, String)> {
    let selector =
        |rule| Selector::parse(rule).map_err(|_| io::Error::other("invalid HTML selector"));
    let mut document = Html::parse_document(source);
    let excluded = selector("script, style, noscript, nav, header, footer, aside, template")?;
    let unwanted = document
        .select(&excluded)
        .map(|element| element.id())
        .collect::<Vec<_>>();
    for id in unwanted {
        if let Some(mut node) = document.tree.get_mut(id) {
            node.detach();
        }
    }
    let title = document.select(&selector("title")?).next().map(|element| {
        element
            .text()
            .flat_map(str::chars)
            .take(240)
            .collect::<String>()
    });
    let main = selector("main, article")?;
    let body = selector("body")?;
    let blocks = selector("h1, h2, h3, h4, h5, h6, p, li, pre, tr, dt, dd")?;
    let root = document
        .select(&main)
        .next()
        .or_else(|| document.select(&body).next())
        .unwrap_or_else(|| document.root_element());
    let mut sections = root.select(&blocks).peekable();
    let text = if sections.peek().is_some() {
        sections
            .filter(|section| {
                !section
                    .ancestors()
                    .filter_map(scraper::ElementRef::wrap)
                    .any(|parent| blocks.matches(&parent))
            })
            .map(|section| {
                let text = section.text().collect::<String>();
                if section.value().name() == "pre" {
                    return text;
                }
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        root.text().collect::<Vec<_>>().join("\n")
    };
    Ok((title, text))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadArgs {
    url: String,
    path: Option<PathBuf>,
    sha256: Option<String>,
    media_type: Option<String>,
}

#[derive(Default)]
pub(in crate::builtin) struct Downloads {
    directory: Option<tempfile::TempDir>,
    files: usize,
    bytes: usize,
}

impl Downloads {
    pub(in crate::builtin) async fn download(
        &mut self,
        workspace: &Workspace,
        can_write: bool,
        args: Value,
    ) -> Result<Value, Box<dyn Error>> {
        let args: DownloadArgs = super::super::decode(args)?;
        if args.sha256.as_ref().is_some_and(|hash| {
            hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected 64 hexadecimal SHA-256 digits",
            )
            .into());
        }
        let limit = if let Some(path) = &args.path {
            if !can_write {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "workspace downloads require write permission",
                )
                .into());
            }
            workspace.check_create_path(path)?;
            DOWNLOAD_LIMIT
        } else {
            if self.files >= 16 || self.bytes >= 2 * DOWNLOAD_LIMIT {
                return Err(io::Error::other("session download quota reached").into());
            }
            DOWNLOAD_LIMIT.min(2 * DOWNLOAD_LIMIT - self.bytes)
        };
        let url = parse_url(&args.url)?;
        let (url, media, bytes) = retrieve(url, limit).await?;
        let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
        let preview = preview
            .trim_start_matches(['\u{feff}', ' ', '\r', '\n', '\t'])
            .to_ascii_lowercase();
        if args
            .media_type
            .as_ref()
            .is_some_and(|expected| !expected.eq_ignore_ascii_case(&media))
            || (media == "text/html"
                || media == "application/xhtml+xml"
                || preview.starts_with("<!doctype html")
                || preview.starts_with("<html"))
                && !args.media_type.as_ref().is_some_and(|expected| {
                    expected.eq_ignore_ascii_case(&media)
                        && matches!(media.as_str(), "text/html" | "application/xhtml+xml")
                })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "download returned unexpected content; check the URL or expected media type",
            )
            .into());
        }
        let hash = digest(&SHA256, &bytes)
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if args
            .sha256
            .as_ref()
            .is_some_and(|expected| !expected.eq_ignore_ascii_case(&hash))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "download SHA-256 does not match",
            )
            .into());
        }
        let size = bytes.len();
        let (path, storage) = if let Some(path) = args.path {
            (workspace.create_binary_file(&path, &bytes)?, "workspace")
        } else {
            if self.directory.is_none() {
                self.directory = Some(
                    tempfile::Builder::new()
                        .prefix("agentor-downloads-")
                        .tempdir()?,
                );
            }
            let directory = self
                .directory
                .as_ref()
                .ok_or_else(|| io::Error::other("download directory unavailable"))?;
            let mut file = tempfile::NamedTempFile::new_in(directory.path())?;
            file.write_all(&bytes)?;
            let (_, path) = file.keep()?;
            self.files += 1;
            self.bytes += size;
            (path, "session")
        };
        Ok(
            json!({"status":"created","storage":storage,"path":path,"url":url.as_str(),"media_type":media,"bytes":size,"sha256":hash,"sha256_verified":args.sha256.is_some()}),
        )
    }
}

fn parse_url(raw: &str) -> Result<Url, Box<dyn Error>> {
    let url = Url::parse(raw)?;
    if raw.len() > 4096
        || !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a public HTTP(S) URL with a standard port and no credentials",
        )
        .into());
    }
    Ok(url)
}

async fn retrieve(url: Url, limit: usize) -> Result<(Url, String, Vec<u8>), Box<dyn Error>> {
    tokio::time::timeout(Duration::from_secs(30), retrieve_inner(url, limit)).await?
}

async fn retrieve_inner(
    mut url: Url,
    limit: usize,
) -> Result<(Url, String, Vec<u8>), Box<dyn Error>> {
    for _ in 0..=5 {
        let host = url
            .host_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "URL has no host"))?;
        let port = url
            .port_or_known_default()
            .ok_or_else(|| io::Error::other("URL has no port"))?;
        let addresses = tokio::net::lookup_host((host.trim_matches(['[', ']']), port))
            .await?
            .collect::<Vec<_>>();
        if addresses.is_empty() || addresses.iter().any(|address| !public_ip(address.ip())) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "web requests require a public destination",
            )
            .into());
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .resolve_to_addrs(host, &addresses)
            .user_agent(concat!("Agentor/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get(header::LOCATION)
                .ok_or_else(|| io::Error::other("redirect has no location"))?;
            let next = parse_url(url.join(location.to_str()?)?.as_str())?;
            if url.scheme() == "https" && next.scheme() != "https" {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "HTTPS downgrade redirect refused",
                )
                .into());
            }
            url = next;
            continue;
        }
        let response = response
            .error_for_status()
            .map_err(reqwest::Error::without_url)?;
        if response.status().as_u16() != 200 {
            return Err(io::Error::other(format!(
                "web resource returned HTTP {}",
                response.status()
            ))
            .into());
        }
        let media = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        return Ok((url, media, read_body(response, limit).await?));
    }
    Err(io::Error::other("too many redirects").into())
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !matches!(
                (a, b, c),
                (0 | 10 | 127 | 224..=255, _, _)
                    | (100, 64..=127, _)
                    | (169, 254, _)
                    | (172, 16..=31, _)
                    | (192, 0, 0 | 2)
                    | (192, 88, 99)
                    | (192, 168, _)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            )
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!((a, b), (0x2001, 0..=0x1ff | 0xdb8) | (0x2002 | 0x3fff, _))
        }
    }
}

pub(super) async fn read_body(mut response: Response, limit: usize) -> io::Result<Vec<u8>> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "response exceeded the size limit",
        )
    };
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| io::Error::other(error.without_url()))?
    {
        if chunk.len() > limit - bytes.len() {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pages_by_serialized_bytes_and_preserves_a_long_matching_line() {
        let url = parse_url("https://example.invalid/").unwrap();
        let body = format!("needle😀{}tail", "\u{1}".repeat(13_000));
        let mut cache = Some(FetchedPage {
            requested_url: url.clone(),
            final_url: url.clone(),
            media: "text/plain".into(),
            title: None,
            text: format!("ignored\n{body}\nneedle again"),
        });
        let args = |offset, start_byte| json!({"url":url.as_str(),"offset":offset,"start_byte":start_byte,"query":"needle"});
        assert!(fetch(&mut cache, args(0, 7)).await.is_err()); // inside the emoji
        let mut offset = 0;
        let mut byte = 1;
        let mut restored = body[..1].to_owned();
        let mut last = None;
        loop {
            let result = fetch(&mut cache, args(offset, byte)).await.unwrap();
            assert!(result.to_string().len() < PAGE_BYTES + 512);
            for row in result["lines"].as_array().unwrap() {
                if row["line"] == 2 {
                    restored.push_str(row["text"].as_str().unwrap());
                } else {
                    last = row["text"].as_str().map(str::to_owned);
                }
            }
            let Some(next) = result["next_offset"].as_u64() else {
                break;
            };
            offset = next;
            byte = result["next_start_byte"].as_u64().unwrap_or(0);
        }
        assert_eq!(restored, body);
        assert_eq!(last.as_deref(), Some("needle again"));
    }

    #[tokio::test]
    async fn continues_the_cached_page_without_another_request() {
        let url = parse_url("https://example.invalid/").unwrap();
        let mut cache = Some(FetchedPage {
            requested_url: url.clone(),
            final_url: url.clone(),
            media: "text/plain".into(),
            title: None,
            text: "first\nsecond\nthird".into(),
        });
        let page = fetch(&mut cache, json!({"url":url.as_str(),"offset":1}))
            .await
            .unwrap();
        assert_eq!(page["lines"][0]["text"], "second");
        assert_eq!(page["lines"][0]["line"], 2);
        assert!(page["next_offset"].is_null());
    }

    #[test]
    fn a_page_of_short_lines_is_bounded_by_their_number() {
        let url = parse_url("https://example.invalid/").unwrap();
        let cached = FetchedPage {
            requested_url: url.clone(),
            final_url: url,
            media: "text/plain".into(),
            title: None,
            text: "line\n".repeat(PAGE_LINES + 1),
        };
        let args = serde_json::from_value(json!({"url":"https://example.invalid/"})).unwrap();
        let result = page(&cached, &args).unwrap();
        assert_eq!(result["next_offset"], PAGE_LINES);
        assert_eq!(result["lines"][0], json!({"line":1,"text":"line"}));
    }

    #[test]
    fn text_is_recognized_by_content_and_binary_points_to_download() {
        for media in [
            "image/svg+xml",
            "application/yaml",
            "application/octet-stream",
        ] {
            let (title, text) = readable(media, b"<svg/>\n").unwrap();
            assert_eq!((title, text.as_str()), (None, "<svg/>\n"), "{media}");
        }
        for bytes in [&b"\x89PNG\r\n"[..], b"a\0b", b"%PDF-1.7\n"] {
            let error = readable("image/png", bytes).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(error.to_string().contains("image/png"));
            assert!(error.to_string().contains("web_download"));
        }
    }

    #[test]
    fn json_in_one_line_is_read_and_filtered_by_lines() {
        let tree: Vec<_> = (0..40)
            .map(|n| json!({"path":format!("icon_{n}.png"),"mode":"100644"}))
            .collect();
        let source = json!({"tree":tree,"sha":"abc"}).to_string();
        let (_, text) = readable("application/json", source.as_bytes()).unwrap();
        // The order of the fields is kept.
        assert!(text.find("tree").unwrap() < text.find("sha").unwrap());
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["sha"], "abc");
        let url = parse_url("https://example.invalid/").unwrap();
        let cached = FetchedPage {
            requested_url: url.clone(),
            final_url: url,
            media: "application/json".into(),
            title: None,
            text,
        };
        let args = json!({"url":"https://example.invalid/","query":".png"});
        let result = page(&cached, &serde_json::from_value(args).unwrap()).unwrap();
        assert_eq!(result["lines"].as_array().unwrap().len(), 40);
        assert!(result["next_offset"].is_null());

        // Short JSON and text that only looks like it stay as they are.
        for source in ["{\"a\":1}".to_owned(), format!("[{}", "x".repeat(600))] {
            let (_, text) = readable("text/plain", source.as_bytes()).unwrap();
            assert_eq!(text, source);
        }
    }

    #[test]
    fn extracts_page_content_and_preserves_code_indentation() {
        let (title, text) = page_text("<title>Docs</title><nav>Menu</nav><main><h2>Config</h2><p>Useful <b>text</b>.</p><pre>one\n  two</pre><script>ignore</script></main>").unwrap();
        assert_eq!(title.as_deref(), Some("Docs"));
        assert_eq!(text, "Config\nUseful text.\none\n  two");
    }

    #[tokio::test]
    async fn rejects_local_destinations_and_unapproved_workspace_writes() {
        for url in [
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://169.254.169.254/",
        ] {
            let error = retrieve(parse_url(url).unwrap(), 10).await.unwrap_err();
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let error = Downloads::default()
            .download(
                &workspace,
                false,
                json!({"url":"https://example.org/","path":"file.zip"}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!directory.path().join("file.zip").exists());
    }

    #[tokio::test]
    #[ignore = "requires public internet access"]
    async fn reads_a_live_page_and_verifies_downloads_before_publication() {
        let url = "https://raw.githubusercontent.com/rust-lang/cargo/master/README.md";
        let page = fetch(&mut None, json!({"url":url,"query":"Cargo"}))
            .await
            .unwrap();
        assert!(!page["lines"].as_array().unwrap().is_empty());
        let directory = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(directory.path()).unwrap();
        let mut downloads = Downloads::default();
        let downloaded = downloads
            .download(&workspace, false, json!({"url":url}))
            .await
            .unwrap();
        assert_eq!(downloaded["storage"], "session");
        let bad = downloads
            .download(
                &workspace,
                true,
                json!({"url":url,"path":"cargo.md","sha256":"0".repeat(64)}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            bad.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(!directory.path().join("cargo.md").exists());
        let saved = downloads
            .download(
                &workspace,
                true,
                json!({"url":url,"path":"cargo.md","sha256":downloaded["sha256"]}),
            )
            .await
            .unwrap();
        assert_eq!(saved["sha256_verified"], true);
        assert!(directory.path().join("cargo.md").exists());
    }
}
