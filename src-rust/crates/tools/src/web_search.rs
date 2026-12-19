// WebSearch tool that queries SearXNG, the Brave Search API, the Serply API, SearchApi, or DuckDuckGo depending on which backend is configured.
//
// Mirrors the TypeScript WebSearch tool behaviour:
// - Accepts a query string
// - Returns a list of results with title, url, and snippet
// - Falls back to DuckDuckGo if no search API key is configured

use crate::{PermissionLevel, Tool, ToolContext, ToolResult};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::debug;

pub struct WebSearchTool;

#[derive(Debug, Deserialize)]
struct WebSearchInput {
    query: String,
    #[serde(default = "default_num_results")]
    num_results: usize,
}

fn default_num_results() -> usize {
    5
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        claurst_core::constants::TOOL_NAME_WEB_SEARCH
    }

    fn description(&self) -> &str {
        "Search the web for information. Returns a list of relevant web pages with \
         titles, URLs, and snippets. Use this when you need current information \
         not available in your training data, or when searching for documentation, \
         examples, or news."
    }

    fn permission_level(&self) -> PermissionLevel {
        PermissionLevel::ReadOnly
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query"
                },
                "num_results": {
                    "type": "number",
                    "description": "Number of results to return (default: 5, max: 10)"
                }
            },
            "required": ["query"]
        })
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> ToolResult {
        let params: WebSearchInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        let num_results = params.num_results.clamp(1, 10);
        debug!(query = %params.query, num_results, "Web search");

        // The tool tries SearXNG first, then Brave Search, then Serply, then SearchApi, then DuckDuckGo as a final fallback.
        if let Some(base) = std::env::var("SEARXNG_URL").ok().filter(|s| !s.is_empty()) {
            search_searxng(&params.query, num_results, &base).await
        } else if let Some(api_key) = std::env::var("BRAVE_SEARCH_API_KEY").ok().filter(|k| !k.is_empty()) {
            search_brave(&params.query, num_results, &api_key).await
        } else if let Some(api_key) = std::env::var("SERPLY_API_KEY").ok().filter(|k| !k.is_empty()) {
            search_serply(&params.query, num_results, &api_key).await
        } else if let Some(api_key) = std::env::var("SEARCHAPI_API_KEY").ok().filter(|k| !k.is_empty()) {
            search_searchapi(&params.query, num_results, &api_key).await
        } else {
            search_duckduckgo(&params.query, num_results).await
        }
    }
}

/// Queries a SearXNG instance's JSON API at the given base origin and returns formatted results.
async fn search_searxng(query: &str, num_results: usize, base: &str) -> ToolResult {
    // A self-hosted SearXNG instance can be slow or unreachable; bound the
    // request so the tool can't hang the turn.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap_or_default();
    let url = format!(
        "{}/search?q={}&format=json&safesearch=0",
        base.trim_end_matches('/'),
        urlencoding_simple(query)
    );

    let resp = match client
        .get(&url)
        .header("Accept", "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return ToolResult::error(format!("SearXNG request failed: {}", e)),
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return ToolResult::error(format!(
            "SearXNG returned status {} (is JSON format enabled in settings.yml?)",
            status
        ));
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return ToolResult::error(format!("Failed to parse SearXNG response: {}", e)),
    };

    let mut output = String::new();
    if let Some(items) = data.get("results").and_then(|r| r.as_array()) {
        for (i, item) in items.iter().take(num_results).enumerate() {
            let title = item.get("title").and_then(|t| t.as_str()).unwrap_or("(No title)");
            let url = item.get("url").and_then(|u| u.as_str()).unwrap_or("");
            let snippet = item.get("content").and_then(|s| s.as_str()).unwrap_or("");
            output.push_str(&format!("{}. **{}**\n   URL: {}\n   {}\n\n", i + 1, title, url, snippet));
        }
    }

    if output.is_empty() {
        ToolResult::success("No results found.".to_string())
    } else {
        ToolResult::success(output)
    }
}

/// Search using the Brave Search API.
async fn search_brave(query: &str, num_results: usize, api_key: &str) -> ToolResult {
    let client = reqwest::Client::new();
    let url = format!(
        "https://api.search.brave.com/res/v1/web/search?q={}&count={}",
        urlencoding_simple(query),
        num_results
    );

    let resp = match client
        .get(&url)
        .header("Accept", "application/json")
        .header("X-Subscription-Token", api_key)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return ToolResult::error(format!("Search request failed: {}", e)),
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return ToolResult::error(format!("Brave Search API returned status {}", status));
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return ToolResult::error(format!("Failed to parse response: {}", e)),
    };

    let results = format_brave_results(&data, num_results);
    ToolResult::success(results)
}

fn format_brave_results(data: &Value, max: usize) -> String {
    let mut output = String::new();
    let web_results = data
        .get("web")
        .and_then(|w| w.get("results"))
        .and_then(|r| r.as_array());

    if let Some(items) = web_results {
        for (i, item) in items.iter().take(max).enumerate() {
            let title = item.get("title").and_then(|t| t.as_str()).unwrap_or("(No title)");
            let url = item.get("url").and_then(|u| u.as_str()).unwrap_or("");
            let snippet = item.get("description").and_then(|s| s.as_str()).unwrap_or("");

            output.push_str(&format!("{}. **{}**\n   URL: {}\n   {}\n\n", i + 1, title, url, snippet));
        }
    }

    if output.is_empty() {
        "No results found.".to_string()
    } else {
        output
    }
}

/// Search using the Serply API.
async fn search_serply(query: &str, num_results: usize, api_key: &str) -> ToolResult {
    let client = reqwest::Client::new();
    // Serply caps a page at 10 results, which is also the tool's own ceiling.
    let url = format!(
        "https://api.serply.io/v1/search/?q={}&num={}",
        urlencoding_simple(query),
        num_results
    );

    let resp = match client
        .get(&url)
        .header("Accept", "application/json")
        .header("X-Api-Key", api_key)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return ToolResult::error(format!("Search request failed: {}", e)),
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return ToolResult::error(format!("Serply API returned status {}", status));
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return ToolResult::error(format!("Failed to parse response: {}", e)),
    };

    let results = format_serply_results(&data, num_results);
    ToolResult::success(results)
}

fn format_serply_results(data: &Value, max: usize) -> String {
    let mut output = String::new();

    if let Some(items) = data.get("results").and_then(|r| r.as_array()) {
        for (i, item) in items.iter().take(max).enumerate() {
            let title = item.get("title").and_then(|t| t.as_str()).unwrap_or("(No title)");
            let url = item.get("link").and_then(|u| u.as_str()).unwrap_or("");
            let snippet = item.get("description").and_then(|s| s.as_str()).unwrap_or("");

            output.push_str(&format!("{}. **{}**\n   URL: {}\n   {}\n\n", i + 1, title, url, snippet));
        }
    }

    if output.is_empty() {
        "No results found.".to_string()
    } else {
        output
    }
}

/// Search using SearchApi's Google engine.
async fn search_searchapi(query: &str, num_results: usize, api_key: &str) -> ToolResult {
    let client = reqwest::Client::new();
    // Google serves at most 10 results per page and no longer honours a requested count,
    // so no `num` is sent and the list is trimmed to `num_results` locally.
    let url = format!(
        "https://www.searchapi.io/api/v1/search?engine=google&q={}",
        urlencoding_simple(query)
    );

    let resp = match client
        .get(&url)
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {}", api_key))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return ToolResult::error(format!("Search request failed: {}", e)),
    };

    let status = resp.status();
    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) if status.is_success() => {
            return ToolResult::error(format!("Failed to parse response: {}", e));
        }
        Err(_) => Value::Null,
    };

    // SearchApi reports failures as `{"error": "..."}`, on a non-2xx status
    // (e.g. 401 "Invalid API key.") and occasionally on a 200.
    let api_error = data.get("error").and_then(|e| e.as_str());
    if !status.is_success() {
        return ToolResult::error(match api_error {
            Some(msg) => format!("SearchApi returned status {}: {}", status.as_u16(), msg),
            None => format!("SearchApi returned status {}", status.as_u16()),
        });
    }
    if let Some(msg) = api_error.filter(|m| *m != SEARCHAPI_NO_RESULTS) {
        return ToolResult::error(format!("SearchApi error: {}", msg));
    }

    let results = format_searchapi_results(&data, num_results);
    ToolResult::success(results)
}

/// The `error` SearchApi returns, with HTTP 200, when Google has no results for the query.
const SEARCHAPI_NO_RESULTS: &str = "Google didn't return any results.";

fn format_searchapi_results(data: &Value, max: usize) -> String {
    let mut output = String::new();

    if let Some(items) = data.get("organic_results").and_then(|r| r.as_array()) {
        for (i, item) in items.iter().take(max).enumerate() {
            let title = item.get("title").and_then(|t| t.as_str()).unwrap_or("(No title)");
            let url = item.get("link").and_then(|u| u.as_str()).unwrap_or("");
            let snippet = item.get("snippet").and_then(|s| s.as_str()).unwrap_or("");

            // Some links are opaque `google.com/goto?url=` redirects that resolve to the
            // result page; `domain` names the site they lead to.
            let url = match item.get("domain").and_then(|d| d.as_str()) {
                Some(domain) if url.starts_with("https://www.google.com/goto?") => format!("{} ({})", url, domain),
                _ => url.to_string(),
            };

            output.push_str(&format!("{}. **{}**\n   URL: {}\n   {}\n\n", i + 1, title, url, snippet));
        }
    }

    if output.is_empty() {
        "No results found.".to_string()
    } else {
        output
    }
}

/// Fallback: DuckDuckGo Instant Answer API.
/// Note: this doesn't return full search results, only instant answers.
async fn search_duckduckgo(query: &str, num_results: usize) -> ToolResult {
    let client = reqwest::Client::new();
    let url = format!(
        "https://api.duckduckgo.com/?q={}&format=json&no_html=1&skip_disambig=1",
        urlencoding_simple(query)
    );

    let resp = match client
        .get(&url)
        .header("User-Agent", "Claurst/1.0")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return ToolResult::error(format!("Search request failed: {}", e)),
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return ToolResult::error(format!("DuckDuckGo API returned status {}", status));
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return ToolResult::error(format!("Failed to parse response: {}", e)),
    };

    let output = format_ddg_results(&data, num_results);
    ToolResult::success(output)
}

fn format_ddg_results(data: &Value, max: usize) -> String {
    let mut output = String::new();
    let mut count = 0;

    // Abstract (main answer)
    if let Some(abstract_text) = data.get("Abstract").and_then(|a| a.as_str()) {
        if !abstract_text.is_empty() {
            let source = data.get("AbstractSource").and_then(|s| s.as_str()).unwrap_or("");
            let url = data.get("AbstractURL").and_then(|u| u.as_str()).unwrap_or("");
            output.push_str(&format!("**{}**\n{}\nURL: {}\n\n", source, abstract_text, url));
            count += 1;
        }
    }

    // Related topics
    if let Some(topics) = data.get("RelatedTopics").and_then(|t| t.as_array()) {
        for topic in topics.iter().take(max.saturating_sub(count)) {
            if let Some(text) = topic.get("Text").and_then(|t| t.as_str()) {
                if !text.is_empty() {
                    let url = topic.get("FirstURL").and_then(|u| u.as_str()).unwrap_or("");
                    output.push_str(&format!("- {}\n  {}\n\n", text, url));
                }
            }
        }
    }

    if output.is_empty() {
        format!(
            "No instant answer found for '{}'. Try using the Brave Search API \
             by setting the BRAVE_SEARCH_API_KEY environment variable for full web search.",
            data.get("QuerySearchQuery")
                .and_then(|q| q.as_str())
                .unwrap_or("your query")
        )
    } else {
        output
    }
}

/// Minimal percent-encoding for URL query parameters.
fn urlencoding_simple(s: &str) -> String {
    let mut encoded = String::new();
    for ch in s.chars() {
        match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => {
                encoded.push(ch);
            }
            ' ' => encoded.push('+'),
            _ => {
                for byte in ch.to_string().as_bytes() {
                    encoded.push_str(&format!("%{:02X}", byte));
                }
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed copy of a real Serply response body.
    fn serply_body() -> Value {
        json!({
            "results": [
                {
                    "title": "Rust Programming Language",
                    "link": "https://www.rust-lang.org/",
                    "description": "A language empowering everyone to build reliable software.",
                    "position": 1
                },
                {
                    "title": "The Rust Programming Language - The Rust Book",
                    "link": "https://doc.rust-lang.org/book/",
                    "description": "An introductory book about Rust.",
                    "position": 2
                }
            ],
            "total": 2
        })
    }

    #[test]
    fn serply_results_match_the_other_backends_format() {
        let output = format_serply_results(&serply_body(), 10);
        assert_eq!(
            output,
            "1. **Rust Programming Language**\n   URL: https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\n\
             2. **The Rust Programming Language - The Rust Book**\n   URL: https://doc.rust-lang.org/book/\n   \
             An introductory book about Rust.\n\n"
        );
    }

    #[test]
    fn serply_results_stop_at_the_requested_count() {
        let output = format_serply_results(&serply_body(), 1);
        assert!(output.contains("https://www.rust-lang.org/"));
        assert!(!output.contains("https://doc.rust-lang.org/book/"));
    }

    #[test]
    fn serply_reports_no_results_when_the_array_is_empty_or_absent() {
        assert_eq!(format_serply_results(&json!({"results": []}), 5), "No results found.");
        assert_eq!(format_serply_results(&json!({}), 5), "No results found.");
    }

    /// Trimmed copy of a real SearchApi Google response body.
    fn searchapi_body() -> Value {
        json!({
            "search_metadata": {"status": "Success"},
            "organic_results": [
                {
                    "position": 1,
                    "title": "Rust Programming Language",
                    "link": "https://www.rust-lang.org/",
                    "domain": "www.rust-lang.org",
                    "snippet": "A language empowering everyone to build reliable software."
                },
                {
                    "position": 2,
                    "title": "Rust, the New Programming Language",
                    "link": "https://www.google.com/goto?url=CAESqgEBxCJF11lIstR7",
                    "domain": "www.computer.org",
                    "snippet": "An introduction to Rust."
                }
            ]
        })
    }

    #[test]
    fn searchapi_results_match_the_other_backends_format() {
        let output = format_searchapi_results(&searchapi_body(), 10);
        assert_eq!(
            output,
            "1. **Rust Programming Language**\n   URL: https://www.rust-lang.org/\n   \
             A language empowering everyone to build reliable software.\n\n\
             2. **Rust, the New Programming Language**\n   \
             URL: https://www.google.com/goto?url=CAESqgEBxCJF11lIstR7 (www.computer.org)\n   \
             An introduction to Rust.\n\n"
        );
    }

    #[test]
    fn searchapi_results_stop_at_the_requested_count() {
        let output = format_searchapi_results(&searchapi_body(), 1);
        assert!(output.contains("https://www.rust-lang.org/"));
        assert!(!output.contains("www.computer.org"));
    }

    #[test]
    fn searchapi_reports_no_results_when_the_array_is_empty_or_absent() {
        assert_eq!(format_searchapi_results(&json!({"organic_results": []}), 5), "No results found.");
        assert_eq!(
            format_searchapi_results(&json!({"search_metadata": {"status": "Success"}}), 5),
            "No results found."
        );
        assert_eq!(format_searchapi_results(&json!({"error": SEARCHAPI_NO_RESULTS}), 5), "No results found.");
    }
}
