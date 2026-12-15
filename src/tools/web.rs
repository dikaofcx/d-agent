use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use crate::util::{html_to_text, truncate_chars, truncate_head_tail};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub struct WebFetchTool;
pub struct WebSearchTool;

/// Mirrors the 8 MiB text cap in `web_fetch`, but writes bytes instead of text.
pub struct DownloadFileTool;

const DOWNLOAD_MAX_BYTES: u64 = 25 * 1024 * 1024;

impl DownloadFileTool {
    /// Best-effort file name from the last URL segment; never empty.
    fn file_name(url: &str) -> String {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        if path.ends_with('/') {
            return "download.bin".into();
        }
        let last = path.rsplit('/').find(|part| !part.is_empty()).unwrap_or("");
        let decoded = percent_decode(last)
            .replace(['/', '\\', '\0'], "_")
            .trim_start_matches('.')
            .to_string();
        if decoded.is_empty() {
            "download.bin".into()
        } else {
            decoded
        }
    }
}

#[async_trait]
impl Tool for DownloadFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "download_file",
            "Download a URL to a local file, byte for byte. Use it for PDFs, images, archives \
             and other binaries that web_fetch would mangle. Asks for approval and refuses \
             responses above max_bytes (default 25 MiB).",
            object_schema(
                json!({
                    "url": {"type": "string", "description": "http:// or https:// URL to download."},
                    "path": {"type": "string", "description": "Destination file. Defaults to the URL's file name in the working directory."},
                    "max_bytes": {"type": "integer", "description": "Hard size cap (default and maximum 26214400).", "minimum": 1024}
                }),
                &["url"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "web"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.download(&args, ctx).await {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl DownloadFileTool {
    async fn download(&self, args: &Value, ctx: &ToolContext) -> Result<ToolResult> {
        let url = args
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("url is required"))?
            .trim()
            .to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(anyhow!("only http:// and https:// URLs are supported"));
        }
        let target = match args.get("path").and_then(Value::as_str) {
            Some(path) if !path.trim().is_empty() => resolve_path(&ctx.cwd, path)?,
            _ => ctx.cwd.join(Self::file_name(&url)),
        };
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(DOWNLOAD_MAX_BYTES)
            .clamp(1_024, DOWNLOAD_MAX_BYTES);

        let client = client(ctx.cfg.security.web_timeout_secs)?;
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| anyhow!("downloading {url}: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Ok(ToolResult::error(format!("{url} returned HTTP {status}")));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        if let Some(len) = resp.content_length() {
            if len > max_bytes {
                return Err(anyhow!("response is {len} bytes; max_bytes is {max_bytes}"));
            }
        }
        if !ctx.approve(&format!("Download {} -> {}?", url, target.display())) {
            return Ok(ToolResult::error("download rejected by approval policy"));
        }
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| anyhow!("creating {}: {e}", parent.display()))?;
        }
        let mut file = tokio::fs::File::create(&target)
            .await
            .map_err(|e| anyhow!("creating {}: {e}", target.display()))?;
        let mut resp = resp;
        let mut written: u64 = 0;
        let mut result = Ok(());
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| anyhow!("reading {url}: {e}"))?
        {
            written += chunk.len() as u64;
            if written > max_bytes {
                result = Err(anyhow!(
                    "download exceeded max_bytes ({max_bytes}); partial file kept at {}",
                    target.display()
                ));
                break;
            }
            if let Err(err) = file.write_all(&chunk).await {
                result = Err(anyhow!("writing {}: {err}", target.display()));
                break;
            }
        }
        if let Err(err) = file.flush().await {
            if result.is_ok() {
                result = Err(anyhow!("flushing {}: {err}", target.display()));
            }
        }
        drop(file);
        result?;
        Ok(ToolResult::ok(format!(
            "Saved {url} -> {} ({written} bytes, {content_type})",
            target.display()
        )))
    }
}

fn client(timeout_secs: u64) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs.clamp(1, 120)))
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent(format!(
            "Mozilla/5.0 (compatible; d-agent/{}; +https://github.com/dikaofcx/d-agent)",
            crate::VERSION
        ))
        .build()
        .map_err(|e| anyhow!("building HTTP client: {e}"))
}

#[async_trait]
impl Tool for WebFetchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "web_fetch",
            "Fetch a URL and return readable text. HTML is converted to plain text. Use this on \
             primary sources instead of relying on search snippets.",
            object_schema(
                json!({
                    "url": {"type": "string", "description": "http:// or https:// URL to fetch."},
                    "max_chars": {"type": "integer", "description": "Maximum characters to return (default 20000, max 100000).", "minimum": 500}
                }),
                &["url"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "web"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.fetch(&args, ctx).await {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl WebFetchTool {
    async fn fetch(&self, args: &Value, ctx: &ToolContext) -> Result<ToolResult> {
        let url = args
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("url is required"))?
            .trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(anyhow!("only http:// and https:// URLs are supported"));
        }
        let max_chars = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .unwrap_or(20_000)
            .clamp(500, 100_000) as usize;
        let client = client(ctx.cfg.security.web_timeout_secs)?;
        let resp = client
            .get(url)
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml,application/json,text/plain;q=0.9,*/*;q=0.5",
            )
            .send()
            .await
            .map_err(|e| anyhow!("fetching {url}: {e}"))?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("unknown")
            .to_string();
        if let Some(len) = resp.content_length() {
            if len > 8 * 1024 * 1024 {
                return Err(anyhow!(
                    "response is {len} bytes; refusing to download more than 8 MiB"
                ));
            }
        }
        let body = resp
            .text()
            .await
            .map_err(|e| anyhow!("reading {url}: {e}"))?;
        let is_html = content_type.contains("html")
            || body.trim_start().starts_with("<!doctype")
            || body.trim_start().starts_with("<html");
        let title = if is_html { extract_title(&body) } else { None };
        let mut text = if is_html { html_to_text(&body) } else { body };
        if text.trim().is_empty() {
            return Ok(ToolResult::error(format!(
                "{url} returned HTTP {status} with an empty body ({content_type})"
            )));
        }
        text = truncate_head_tail(&text, max_chars);
        let mut header = format!("[fetched {url} — HTTP {status} — {content_type}]\n");
        if let Some(title) = title {
            header.push_str(&format!("Title: {title}\n"));
        }
        let output = format!("{header}\n{text}");
        Ok(ToolResult {
            output,
            is_error: !status.is_success(),
        })
    }
}

fn extract_title(html: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap());
    let title = re.captures(html)?.get(1)?.as_str();
    let text = html_to_text(title);
    if text.is_empty() {
        None
    } else {
        Some(truncate_chars(&text, 200))
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "web_search",
            "Search the web. Uses Tavily or Brave when their API key is configured, otherwise a \
             public DuckDuckGo HTML endpoint. Returns titles, URLs and snippets; follow up with \
             web_fetch for the actual source.",
            object_schema(
                json!({
                    "query": {"type": "string", "description": "Search query."},
                    "max_results": {"type": "integer", "description": "1-10 results (default 6).", "minimum": 1}
                }),
                &["query"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "web"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.search(&args, ctx).await {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl WebSearchTool {
    async fn search(&self, args: &Value, ctx: &ToolContext) -> Result<ToolResult> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("query is required"))?
            .trim();
        if query.is_empty() {
            return Err(anyhow!("query must not be empty"));
        }
        let max_results = args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(6)
            .clamp(1, 10) as usize;
        let client = client(ctx.cfg.security.web_timeout_secs)?;

        if let Ok(key) = std::env::var("TAVILY_API_KEY") {
            if !key.trim().is_empty() {
                return tavily(&client, query, max_results, key.trim().to_string()).await;
            }
        }
        if let Ok(key) = std::env::var("BRAVE_SEARCH_API_KEY") {
            if !key.trim().is_empty() {
                return brave(&client, query, max_results, key.trim()).await;
            }
        }
        free_search(&client, query, max_results).await
    }
}

async fn tavily(
    client: &reqwest::Client,
    query: &str,
    max_results: usize,
    key: String,
) -> Result<ToolResult> {
    let resp = client
        .post("https://api.tavily.com/search")
        .json(&json!({
            "api_key": key,
            "query": query,
            "max_results": max_results,
            "search_depth": "basic",
            "include_answer": false
        }))
        .send()
        .await
        .map_err(|e| anyhow!("Tavily request failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!(
            "Tavily returned HTTP {status}: {}",
            truncate_chars(&text, 700)
        ));
    }
    let value: Value = serde_json::from_str(&text).map_err(|e| anyhow!("Tavily JSON: {e}"))?;
    let mut out = format!("[web results for \"{query}\" — Tavily]\n");
    let mut count = 0;
    if let Some(results) = value.get("results").and_then(Value::as_array) {
        for (idx, item) in results.iter().take(max_results).enumerate() {
            count += 1;
            out.push_str(&format!(
                "{}. {}\n   {}\n   {}\n",
                idx + 1,
                item.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("(untitled)"),
                item.get("url").and_then(Value::as_str).unwrap_or(""),
                compact(
                    item.get("content").and_then(Value::as_str).unwrap_or(""),
                    500
                )
            ));
        }
    }
    if count == 0 {
        out.push_str("No results.\n");
    }
    Ok(ToolResult::ok(out))
}

async fn brave(
    client: &reqwest::Client,
    query: &str,
    max_results: usize,
    key: &str,
) -> Result<ToolResult> {
    let url = format!(
        "https://api.search.brave.com/res/v1/web/search?q={}&count={}",
        percent_encode(query),
        max_results
    );
    let resp = client
        .get(url)
        .header("X-Subscription-Token", key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| anyhow!("Brave request failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!(
            "Brave returned HTTP {status}: {}",
            truncate_chars(&text, 700)
        ));
    }
    let value: Value = serde_json::from_str(&text).map_err(|e| anyhow!("Brave JSON: {e}"))?;
    let mut out = format!("[web results for \"{query}\" — Brave]\n");
    let mut count = 0;
    if let Some(results) = value
        .get("web")
        .and_then(|w| w.get("results"))
        .and_then(Value::as_array)
    {
        for (idx, item) in results.iter().take(max_results).enumerate() {
            count += 1;
            out.push_str(&format!(
                "{}. {}\n   {}\n   {}\n",
                idx + 1,
                item.get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("(untitled)"),
                item.get("url").and_then(Value::as_str).unwrap_or(""),
                compact(
                    item.get("description")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    500
                )
            ));
        }
    }
    if count == 0 {
        out.push_str("No results.\n");
    }
    Ok(ToolResult::ok(out))
}

async fn free_search(
    client: &reqwest::Client,
    query: &str,
    max_results: usize,
) -> Result<ToolResult> {
    let mut errors: Vec<String> = Vec::new();
    match duckduckgo(client, query, max_results).await {
        Ok(result) => return Ok(result),
        Err(err) => errors.push(format!("duckduckgo: {err}")),
    }
    match bing(client, query, max_results).await {
        Ok(result) => return Ok(result),
        Err(err) => errors.push(format!("bing: {err}")),
    }
    Err(anyhow!(
        "no free search engine answered:\n{}\n\nSet TAVILY_API_KEY or BRAVE_SEARCH_API_KEY \
         for a reliable provider, or use web_fetch on a specific URL.",
        errors.join("\n")
    ))
}

async fn bing(client: &reqwest::Client, query: &str, max_results: usize) -> Result<ToolResult> {
    let url = format!(
        "https://www.bing.com/search?q={}&setlang=en",
        percent_encode(query)
    );
    let fetched = tokio::time::timeout(
        Duration::from_secs(20),
        client
            .get(&url)
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
            )
            .send(),
    )
    .await;
    let resp = match fetched {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => return Err(anyhow!("Bing request failed: {err}")),
        Err(_) => return Err(anyhow!("Bing timed out after 20s")),
    };
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!("Bing returned HTTP {status}"));
    }
    parse_bing(query, &body, max_results)
}

fn parse_bing(query: &str, body: &str, max_results: usize) -> Result<ToolResult> {
    let item_re = Regex::new(r#"(?is)<li class="b_algo".*?</li>"#).unwrap();
    let link_re = Regex::new(r#"(?is)<h2[^>]*>\s*<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#).unwrap();
    let caption_re =
        Regex::new(r#"(?is)<p[^>]*class="[^"]*b_lineclamp[^"]*"[^>]*>(.*?)</p>"#).unwrap();
    let mut out = String::new();
    let mut count = 0usize;
    for item in item_re.find_iter(body).map(|m| m.as_str()) {
        if count >= max_results {
            break;
        }
        let Some(caps) = link_re.captures(item) else {
            continue;
        };
        let url = decode_bing_redirect(&html_unescape(&caps[1]));
        let title = html_to_text(&caps[2]).replace('\n', " ");
        let snippet = caption_re
            .captures(item)
            .map(|c| html_to_text(&c[1]).replace('\n', " "))
            .unwrap_or_default();
        count += 1;
        out.push_str(&format!(
            "{count}. {}\n   {}\n   {}\n",
            truncate_chars(title.trim(), 200),
            url,
            compact(&snippet, 400)
        ));
    }
    if count == 0 {
        return Err(anyhow!(
            "Bing returned no parseable results (CAPTCHA or layout change)"
        ));
    }
    Ok(ToolResult::ok(format!(
        "[web results for \"{query}\" — Bing]\n{out}"
    )))
}

/// Bing wraps result URLs in `bing.com/ck/a?...&u=a1<base64url>`; decode
/// the real target, else keep the redirect (still openable).
fn decode_bing_redirect(raw: &str) -> String {
    let Some(pos) = raw.find("u=a1") else {
        return raw.to_string();
    };
    let tail = &raw[pos + 4..]; // skip "u=a1"
    let encoded = tail.split('&').next().unwrap_or(tail);
    let mut b64 = encoded.replace('-', "+").replace('_', "/");
    while !b64.len().is_multiple_of(4) {
        b64.push('=');
    }
    let decoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &b64)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    if decoded.starts_with("http") {
        decoded
    } else {
        html_unescape(raw)
    }
}

async fn duckduckgo(
    client: &reqwest::Client,
    query: &str,
    max_results: usize,
) -> Result<ToolResult> {
    // Try the full HTML endpoint, then the lite one: DDG rate-limits one
    // while the other still answers, and lite markup differs.
    let endpoints = [
        ("https://html.duckduckgo.com/html/", "html"),
        ("https://lite.duckduckgo.com/lite/", "lite"),
    ];
    let mut last_error: Option<anyhow::Error> = None;
    for (base, kind) in endpoints {
        let url = format!("{base}?q={}", percent_encode(query));
        let fetched = tokio::time::timeout(
            Duration::from_secs(20),
            client
                .get(&url)
                .header(
                    reqwest::header::ACCEPT,
                    "text/html,application/xhtml+xml,text/plain;q=0.8",
                )
                .send(),
        )
        .await;
        let resp = match fetched {
            Ok(Ok(resp)) => resp,
            Ok(Err(err)) => {
                last_error = Some(anyhow!("DuckDuckGo ({kind}) request failed: {err}"));
                continue;
            }
            Err(_) => {
                last_error = Some(anyhow!("DuckDuckGo ({kind}) timed out after 20s"));
                continue;
            }
        };
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            last_error = Some(anyhow!("DuckDuckGo ({kind}) returned HTTP {status}"));
            continue;
        }
        match parse_duckduckgo(query, &body, max_results, kind) {
            Ok(result) => return Ok(result),
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("DuckDuckGo returned no results")))
}

fn parse_duckduckgo(query: &str, body: &str, max_results: usize, kind: &str) -> Result<ToolResult> {
    // Compiled per call: two markup variants, and web search is not hot.
    let (result_re, snippet_re) = if kind == "lite" {
        (
            Regex::new(
                r#"(?is)<a[^>]*class="[^"]*result-link[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#,
            )
            .unwrap(),
            Regex::new(r#"(?is)<td[^>]*class="[^"]*result-snippet[^"]*"[^>]*>(.*?)</td>"#).unwrap(),
        )
    } else {
        (
            Regex::new(
                r#"(?is)<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#,
            )
            .unwrap(),
            Regex::new(r#"(?is)<a[^>]*class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</a>"#).unwrap(),
        )
    };
    let snippets: Vec<String> = snippet_re
        .captures_iter(body)
        .map(|cap| html_to_text(&cap[1]).replace('\n', " "))
        .collect();

    let mut out = String::new();
    let mut count = 0;
    for (idx, cap) in result_re.captures_iter(body).enumerate() {
        if count >= max_results {
            break;
        }
        let raw_url = html_unescape(&cap[1]);
        let url = decode_duckduckgo_url(&raw_url);
        if url.is_empty() {
            continue;
        }
        let title = html_to_text(&cap[2]).replace('\n', " ");
        if title.trim().is_empty() && !url.starts_with("http") {
            continue;
        }
        count += 1;
        out.push_str(&format!(
            "{}. {}\n   {}\n   {}\n",
            count,
            truncate_chars(title.trim(), 200),
            url,
            compact(snippets.get(idx).map(String::as_str).unwrap_or(""), 500)
        ));
    }
    if count == 0 {
        return Err(anyhow!(
            "DuckDuckGo returned no parseable results (the endpoint may be rate-limiting or \
             serving a CAPTCHA). Configure TAVILY_API_KEY or BRAVE_SEARCH_API_KEY, or try \
             web_fetch on a specific documentation URL."
        ));
    }
    let mut header = format!("[web results for \"{query}\" — DuckDuckGo {kind}]\n");
    header.push_str(&out);
    Ok(ToolResult::ok(header))
}

fn compact(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > max {
        format!("{}…", text.chars().take(max).collect::<String>())
    } else {
        text
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::new();
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            b' ' => out.push_str("%20"),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn html_unescape(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn decode_duckduckgo_url(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("//duckduckgo.com/l/") {
        if let Some(query) = rest.split('?').nth(1) {
            for pair in query.split('&') {
                if let Some(value) = pair.strip_prefix("uddg=") {
                    return percent_decode(value);
                }
            }
        }
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return raw.to_string();
    }
    format!("https://duckduckgo.com{raw}")
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            let hi = hex_value(bytes[idx + 1]);
            let lo = hex_value(bytes[idx + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push(hi * 16 + lo);
                idx += 3;
                continue;
            }
        }
        if bytes[idx] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[idx]);
        }
        idx += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_duckduckgo;

    #[test]
    fn bing_parses_and_decodes_redirect() {
        let body = r#"<li class="b_algo"><h2><a href="https://www.rust-lang.org/">Rust</a></h2>
            <p class="b_lineclamp4">Fast and memory efficient.</p></li>"#;
        let result = parse_bing("rust", body, 5).unwrap();
        assert!(result.output.contains("Rust"), "{}", result.output);
        assert!(result.output.contains("https://www.rust-lang.org/"));
        assert!(result.output.contains("Fast and memory"));
        // base64url-wrapped redirect: u=a1<base64url of URL>
        let target = "https://example.com/page";
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            target.as_bytes(),
        );
        let redirect = format!("https://www.bing.com/ck/a?!&&u=a1{encoded}&ntb=1");
        assert_eq!(decode_bing_redirect(&redirect), target);
        assert_eq!(
            decode_bing_redirect("https://plain.example/x"),
            "https://plain.example/x"
        );
    }

    #[test]
    fn duckduckgo_html_and_lite_parse() {
        let html = r#"<a class="result__a" href="https://example.com/a">Example <b>A</b></a>
            <a class="result__snippet">Snippet one.</a>"#;
        let result = parse_duckduckgo("q", html, 5, "html").unwrap();
        assert!(result.output.contains("Example A"), "{}", result.output);
        assert!(result.output.contains("https://example.com/a"));
        assert!(result.output.contains("Snippet one."));
        let lite = r#"<a rel="nofollow" class="result-link" href="https://example.org/b">Lite B</a>
            <td class="result-snippet">Lite snippet.</td>"#;
        let result = parse_duckduckgo("q", lite, 5, "lite").unwrap();
        assert!(result.output.contains("Lite B"), "{}", result.output);
        assert!(result.output.contains("Lite snippet."));
        assert!(parse_duckduckgo("q", "<html>captcha</html>", 5, "html").is_err());
    }
    use super::*;
    use crate::config::{ApprovalMode, Config};
    use crate::memory::MemoryStore;
    use crate::paths::Paths;
    use crate::session::SessionStore;
    use crate::skills::SkillsStore;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    fn context(cwd: &std::path::Path, home: &std::path::Path) -> ToolContext {
        let paths = Paths::discover(Some(home.to_path_buf()), None).unwrap();
        let mut cfg = Config::defaults();
        cfg.security.approval_mode = ApprovalMode::Never;
        let cfg = Arc::new(cfg);
        ToolContext {
            paths: paths.clone(),
            cwd: cwd.to_path_buf(),
            session_id: "ses_test".into(),
            cfg: cfg.clone(),
            viewed_skills: Arc::new(Mutex::new(Default::default())),
            sessions: Arc::new(SessionStore::open_in_memory().unwrap()),
            memory: Arc::new(Mutex::new(MemoryStore::load(
                paths.clone(),
                cfg.memory.clone(),
            ))),
            skills: Arc::new(SkillsStore::new(paths, cfg.skills.clone())),
            todos: Arc::new(Mutex::new(Vec::new())),
            autonomous: true,
            interactive: false,
            approver: None,
            output: None,
            delegate: None,
            call_id: None,
            providers: None,
        }
    }

    #[test]
    fn download_file_name_comes_from_the_url() {
        assert_eq!(
            DownloadFileTool::file_name("https://x.test/a/report.pdf"),
            "report.pdf"
        );
        assert_eq!(
            DownloadFileTool::file_name("https://x.test/a/report.pdf?x=1"),
            "report.pdf"
        );
        assert_eq!(
            DownloadFileTool::file_name("https://x.test/"),
            "download.bin"
        );
        assert_eq!(DownloadFileTool::file_name("https://x.test/.env"), "env");
    }

    #[tokio::test]
    async fn download_file_writes_bytes_and_reports_size() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body: &'static [u8] = b"\x89PNG\r\n\x1a\nnot-really";
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
        });
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let ctx = context(dir.path(), home.path());
        let out = DownloadFileTool
            .execute(
                json!({"url": format!("http://{addr}/img.png"), "path": "out/img.png"}),
                &ctx,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains(&format!("{} bytes", body.len())),
            "{}",
            out.output
        );
        let saved = std::fs::read(dir.path().join("out/img.png")).unwrap();
        assert_eq!(saved, body);
    }

    #[tokio::test]
    async fn download_file_refuses_a_response_over_the_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let ctx = context(dir.path(), home.path());
        let out = DownloadFileTool
            .execute(
                json!({"url": format!("http://{addr}/big.bin"), "max_bytes": 1024}),
                &ctx,
            )
            .await;
        assert!(out.is_error);
        assert!(out.output.contains("max_bytes"), "{}", out.output);
        assert!(!dir.path().join("big.bin").exists());
    }

    #[test]
    fn decodes_duckduckgo_redirect() {
        let raw = "//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%3Fb%3D1&rut=x";
        assert_eq!(decode_duckduckgo_url(raw), "https://example.com/a?b=1");
    }

    #[test]
    fn percent_encoding_handles_unicode() {
        assert_eq!(percent_encode("a b"), "a%20b");
        assert!(percent_encode("hé").contains("%C3%A9"));
    }
}
