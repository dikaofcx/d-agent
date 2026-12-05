use super::{object_schema, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use crate::util::{html_to_text, truncate_chars, truncate_head_tail};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;

pub struct WebFetchTool;
pub struct WebSearchTool;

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
        duckduckgo(&client, query, max_results).await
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

async fn duckduckgo(
    client: &reqwest::Client,
    query: &str,
    max_results: usize,
) -> Result<ToolResult> {
    let url = format!(
        "https://html.duckduckgo.com/html/?q={}",
        percent_encode(query)
    );
    let resp = client
        .get(&url)
        .header(
            reqwest::header::ACCEPT,
            "text/html,application/xhtml+xml,text/plain;q=0.8",
        )
        .send()
        .await
        .map_err(|e| anyhow!("DuckDuckGo request failed: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!(
            "DuckDuckGo returned HTTP {status}. Configure TAVILY_API_KEY or BRAVE_SEARCH_API_KEY \
             for a reliable search provider."
        ));
    }
    static RESULT_RE: OnceLock<Regex> = OnceLock::new();
    static SNIPPET_RE: OnceLock<Regex> = OnceLock::new();
    let result_re = RESULT_RE.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#)
            .unwrap()
    });
    let snippet_re = SNIPPET_RE.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</a>"#).unwrap()
    });
    let snippets: Vec<String> = snippet_re
        .captures_iter(&body)
        .map(|cap| html_to_text(&cap[1]).replace('\n', " "))
        .collect();

    let mut out = String::new();
    let mut count = 0;
    for (idx, cap) in result_re.captures_iter(&body).enumerate() {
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
    let mut header = format!("[web results for \"{query}\" — DuckDuckGo HTML]\n");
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
    use super::*;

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
