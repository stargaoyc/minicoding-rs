//! `web.search`：搜索引擎查询。
//!
//! 使用 `DuckDuckGo` HTML 端点（无需 API key），返回前 N 条结果（title + snippet + url）。
//! `SideEffect::Network`（需经权限审批）。SSRF 防护目标 host 已白名单（duckduckgo.com）。

use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool};

/// `DuckDuckGo` HTML 搜索端点（无需 API key）。
const DDG_HTML_ENDPOINT: &str = "https://html.duckduckgo.com/html/";

/// 重定向逐跳跟随上限。
const MAX_REDIRECTS: usize = 5;

/// `web.search` 工具。
pub struct WebSearch {
    schema: ToolSchema,
}

impl WebSearch {
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "web.search".into(),
            description: "搜索引擎查询（DuckDuckGo）。返回 title/snippet/url 列表。".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "搜索关键词"
                    },
                    "max_results": {
                        "type": "integer",
                        "description": "返回结果上限（默认 5）",
                        "default": 5
                    }
                },
                "required": ["query"]
            }),
        };
        Self { schema }
    }
}

impl Default for WebSearch {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for WebSearch {
    fn name(&self) -> &str {
        &self.schema.name
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::Network
    }

    fn execute(
        &self,
        params: serde_json::Value,
        ctx: &minicoding_core::tool::ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let timeout = ctx.timeout;
        let max_output_bytes = ctx.max_output_bytes;
        let max_body = max_output_bytes.max(64 * 1024);
        let canceller = ctx.canceller.clone();
        Box::pin(async move {
            let query: String = params
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidInput("query 缺失".into()))?
                .to_string();
            #[allow(clippy::cast_possible_truncation)]
            let max_results: usize = params
                .get("max_results")
                .and_then(serde_json::Value::as_u64)
                .map_or(5, |n| (n as usize).clamp(1, 20));

            // 整条重定向 + 读体流水线统一受 `ctx.timeout` 与 `ctx.canceller` 约束，避免慢速滴水响应体绕过超时。
            let html = tokio::select! {
                () = canceller.cancelled() => return Err(ToolError::Cancelled),
                res = tokio::time::timeout(timeout, fetch_ddg_html(&query, timeout, max_body)) => {
                    res.map_err(|_| {
                        ToolError::Exec(format!("搜索请求超时（>{}s）", timeout.as_secs()))
                    })??
                }
            };

            // 2. 解析结果（DDG HTML 结果页的 result__a / result__snippet class）
            let results = parse_ddg_results(&html, max_results);
            if results.is_empty() {
                // 结构化报错而非空成功：解析依赖 DDG
                // 页面结构，改版即碎——空"成功"会让 LLM 误判"确实无结果"。
                return Ok(ToolResult::err_text(
                    "搜索解析得到 0 条结果：可能是查询确实无匹配，或 DuckDuckGo 结果页\
                     结构变更导致解析失败（可稍后重试，或改用 web.fetch 直接访问已知来源）",
                ));
            }

            // 3. 格式化为可读文本
            let mut text = String::new();
            for (i, r) in results.iter().enumerate() {
                use std::fmt::Write;
                let _ = write!(
                    text,
                    "{}. {}\n   {}\n   {}\n\n",
                    i + 1,
                    r.title,
                    r.url,
                    r.snippet
                );
            }

            let (text, truncated) = crate::util::truncate_output(text, max_output_bytes);
            let mut result = ToolResult::ok_text(text);
            result.metadata.truncated = truncated;
            Ok(result)
        })
    }

    /// 渲染意图：搜索结果格式化文本，文本直出。
    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        RenderIntent::default_for(result)
    }
}

/// 单条搜索结果。
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

/// 逐跳校验 SSRF 并钉住解析 IP，向 `DuckDuckGo` HTML 端点发起查询并有界读取响应体。
async fn fetch_ddg_html(
    query: &str,
    timeout: std::time::Duration,
    max_body: usize,
) -> Result<String, ToolError> {
    let mut current = DDG_HTML_ENDPOINT.to_string();
    let mut use_get = false;
    let resp = {
        let mut hops = 0usize;
        loop {
            let validated_ips = super::ssrf::validate_url_resolved(&current).await?;
            let (host, port) = super::fetch::host_port_of(&current)?;
            let pinned_ip = super::fetch::pin_decision(&host, &validated_ips)?;
            let mut builder = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(timeout)
                .connect_timeout(std::time::Duration::from_secs(15));
            if host.parse::<std::net::IpAddr>().is_err() {
                builder = builder.resolve(&host, std::net::SocketAddr::new(pinned_ip, port));
            }
            let client = builder
                .build()
                .map_err(|e| ToolError::Exec(format!("HTTP client 构建失败: {e}")))?;

            let req = if use_get {
                client.get(&current)
            } else {
                client.post(&current).form(&[("q", query)])
            };
            let r = req
                .header(
                    "User-Agent",
                    concat!("minicoding/", env!("CARGO_PKG_VERSION")),
                )
                .send()
                .await
                .map_err(|e| ToolError::Exec(format!("搜索请求失败: {e}")))?;
            if !r.status().is_redirection() {
                break r;
            }
            if matches!(
                r.status(),
                reqwest::StatusCode::MOVED_PERMANENTLY
                    | reqwest::StatusCode::FOUND
                    | reqwest::StatusCode::SEE_OTHER
            ) {
                use_get = true;
            }
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(ToolError::Exec(format!(
                    "搜索重定向超过 {MAX_REDIRECTS} 跳上限"
                )));
            }
            let Some(next) = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Err(ToolError::Exec("搜索重定向缺少 Location 头".into()));
            };
            current = super::fetch::join_redirect_url(&current, next)?;
            if current.len() > 2048 {
                return Err(ToolError::Exec("搜索重定向 URL 过长".into()));
            }
        }
    };

    if !resp.status().is_success() {
        return Err(ToolError::Exec(format!("HTTP {}", resp.status())));
    }

    let (html, _capped) = super::fetch::read_body_capped_with_limit(resp, max_body).await?;
    Ok(html)
}

static DDG_TITLE_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"<a[^>]*class="result__a"[^>]*>(.*?)</a>"#)
        .unwrap_or_else(|_| unreachable!())
});

static DDG_HREF_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"href="([^"]+)""#).unwrap_or_else(|_| unreachable!())
});

static DDG_SNIPPET_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"<a[^>]*class="result__snippet"[^>]*>(.*?)</a>"#)
        .unwrap_or_else(|_| unreachable!())
});

static HTML_TAG_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"<[^>]+>").unwrap_or_else(|_| unreachable!()));

/// Parse search results from a `DuckDuckGo` HTML page.
fn parse_ddg_results(html: &str, max: usize) -> Vec<SearchResult> {
    let titles: Vec<&str> = DDG_TITLE_RE.find_iter(html).map(|m| m.as_str()).collect();
    let snippets: Vec<&str> = DDG_SNIPPET_RE.find_iter(html).map(|m| m.as_str()).collect();

    titles
        .iter()
        .zip(snippets.iter().chain(std::iter::repeat(&"")))
        .take(max)
        .map(|(t, s)| {
            let title = strip_tags(t);
            let url = DDG_HREF_RE
                .captures(t)
                .and_then(|c| c.get(1).map(|m| normalize_ddg_href(m.as_str())))
                .unwrap_or_default();
            let snippet = strip_tags(s);
            SearchResult {
                title,
                url,
                snippet,
            }
        })
        .collect()
}

/// 解码 `DuckDuckGo` 结果链接中的 HTML 实体并剥离 `/l/?uddg=...` 跳转封装，还原真实目标 URL。
fn normalize_ddg_href(raw: &str) -> String {
    let decoded = raw
        .trim()
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'");
    let full = if decoded.starts_with("//") {
        format!("https:{decoded}")
    } else {
        decoded
    };
    if let Ok(parsed) = url::Url::parse(&full)
        && parsed.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("duckduckgo.com") || h.ends_with(".duckduckgo.com")
        })
        && parsed.path().starts_with("/l/")
        && let Some((_, target)) = parsed.query_pairs().find(|(k, _)| k == "uddg")
    {
        let target_str = target.trim();
        if target_str.starts_with("http://") || target_str.starts_with("https://") {
            return target_str.to_string();
        }
    }
    full
}

/// Strip HTML tags and decode basic entities.
fn strip_tags(html: &str) -> String {
    let text = HTML_TAG_RE.replace_all(html, "");
    text.trim()
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicoding_core::tool::ToolContext;

    fn make_ctx() -> ToolContext {
        ToolContext::new("/tmp/proj".into(), "test".to_string())
    }

    #[tokio::test]
    async fn search_missing_query_returns_invalid_input() {
        let tool = WebSearch::new();
        let result = tool.execute(serde_json::json!({}), &make_ctx()).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[test]
    fn search_side_effect_is_network() {
        let tool = WebSearch::new();
        assert_eq!(tool.side_effect(), SideEffect::Network);
    }

    #[test]
    fn search_schema_has_correct_name() {
        let tool = WebSearch::new();
        assert_eq!(tool.name(), "web.search");
    }

    #[test]
    fn parse_ddg_results_extracts_title_url_snippet() {
        let html = r#"
        <div class="result">
            <a class="result__a" href="https://example.com/page1">Example Title</a>
            <a class="result__snippet">Some snippet text</a>
        </div>
        "#;
        let results = parse_ddg_results(html, 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Example Title");
        assert_eq!(results[0].url, "https://example.com/page1");
        assert_eq!(results[0].snippet, "Some snippet text");
    }

    #[test]
    fn parse_ddg_results_respects_max_limit() {
        let html = r#"
        <a class="result__a" href="https://a.com">A</a>
        <a class="result__snippet">sa</a>
        <a class="result__a" href="https://b.com">B</a>
        <a class="result__snippet">sb</a>
        <a class="result__a" href="https://c.com">C</a>
        <a class="result__snippet">sc</a>
        "#;
        let results = parse_ddg_results(html, 2);
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn parse_ddg_results_empty_html_returns_empty() {
        let results = parse_ddg_results("", 5);
        assert!(results.is_empty(), "expected empty: results");
    }

    #[test]
    fn parse_ddg_results_missing_snippet_uses_empty() {
        let html = r#"<a class="result__a" href="https://x.com">X</a>"#;
        let results = parse_ddg_results(html, 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].snippet, "");
    }

    #[test]
    fn strip_tags_removes_html_tags() {
        assert_eq!(strip_tags("<b>hello</b>"), "hello");
        assert_eq!(strip_tags("<a href='x'>link</a>"), "link");
    }

    #[test]
    fn strip_tags_unescapes_entities() {
        assert_eq!(strip_tags("a &amp; b"), "a & b");
        assert_eq!(strip_tags("x &lt; y"), "x < y");
    }

    #[test]
    fn strip_tags_no_tags_returns_trimmed() {
        assert_eq!(strip_tags("  plain text  "), "plain text");
    }

    #[test]
    fn parse_ddg_results_decodes_entities_and_unwraps_uddg_redirect() {
        let html = r#"
        <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio%3Fa%3D1%26b%3D2&amp;rut=abc">Tokio Docs</a>
        <a class="result__snippet">Async runtime</a>
        "#;
        let results = parse_ddg_results(html, 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://docs.rs/tokio?a=1&b=2");

        let direct = r#"<a class="result__a" href="https://example.com/q?a=1&amp;b=2">Direct</a>"#;
        let direct_res = parse_ddg_results(direct, 5);
        assert_eq!(direct_res[0].url, "https://example.com/q?a=1&b=2");
    }
}
