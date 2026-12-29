use super::*;
use minicoding_core::model::ToolContent;
use minicoding_core::tool::ToolContext;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod redirect_tests {
    use super::join_redirect_url;

    #[test]
    fn absolute_location_passthrough() {
        assert_eq!(
            join_redirect_url("https://a.com/x", "https://b.com/y").expect("abs"),
            "https://b.com/y"
        );
    }

    #[test]
    fn relative_location_joined_to_origin() {
        assert_eq!(
            join_redirect_url("https://a.com/x/y", "/z").expect("rel"),
            "https://a.com/z"
        );
    }

    #[test]
    fn relative_location_resolves_against_current_directory() {
        // 相对 Location 基于当前路径目录合并（RFC 3986）
        assert_eq!(
            join_redirect_url("https://a.com/b/c", "d/e").expect("rel"),
            "https://a.com/b/d/e"
        );
        assert_eq!(
            join_redirect_url("https://a.com/b/c", "../d").expect("up"),
            "https://a.com/d"
        );
        assert_eq!(
            join_redirect_url("https://a.com/b", "./c/").expect("dot"),
            "https://a.com/c/"
        );
    }

    #[test]
    fn invalid_base_rejected() {
        assert!(join_redirect_url("not-a-url", "/z").is_err());
    }

    #[test]
    fn uppercase_scheme_location_treated_as_absolute() {
        // RFC 7230 scheme 大小写不敏感——
        // `HTTPS://`/`HTTP://` 此前被误判为相对路径拼到 origin 前缀。
        assert_eq!(
            join_redirect_url("https://a.com/x", "HTTPS://b.com/y").expect("upper https"),
            "HTTPS://b.com/y"
        );
        assert_eq!(
            join_redirect_url("http://a.com/x", "HTTP://b.com/y").expect("upper http"),
            "HTTP://b.com/y"
        );
        assert_eq!(
            join_redirect_url("https://a.com/x", "HtTpS://b.com/y").expect("mixed case"),
            "HtTpS://b.com/y"
        );
    }

    #[test]
    fn base_query_with_slash_and_non_http_scheme_resolved_per_rfc3986() {
        assert_eq!(
            join_redirect_url("https://a.com/docs/page?next=/x/y", "other").expect("query slash"),
            "https://a.com/docs/other"
        );
        assert_eq!(
            join_redirect_url("https://a.com/docs/page", "?page=2").expect("query only"),
            "https://a.com/docs/page?page=2"
        );
        assert_eq!(
            join_redirect_url("https://a.com/x", "file:///etc/passwd").expect("non-http"),
            "file:///etc/passwd"
        );
    }
}

mod pin_tests {
    #![allow(clippy::pedantic)]
    use super::{IpAddr, host_port_of, pin_decision};

    fn ips(list: &[&str]) -> Vec<IpAddr> {
        list.iter().map(|s| s.parse().expect("test ip")).collect()
    }

    #[test]
    fn ip_literal_passes_through_without_resolution() {
        // IP 字面量直通：无解析环节，直接作为钉住目标
        let ip = pin_decision("93.184.216.34", &[]).expect("literal");
        assert_eq!(ip, "93.184.216.34".parse::<IpAddr>().unwrap());
        let v6 = pin_decision("2606:4700::1111", &[]).expect("v6 literal");
        assert_eq!(v6.to_string(), "2606:4700::1111");
    }

    #[test]
    fn all_valid_ips_pinned_to_first() {
        // 多 IP 全合规：取第一个作钉住目标
        let candidates = ips(&["8.8.8.8", "1.1.1.1", "9.9.9.9"]);
        let pinned = pin_decision("dns.example.com", &candidates).expect("pin");
        assert_eq!(pinned, "8.8.8.8".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn any_blocked_ip_fails_closed() {
        // 任一候选违规即拒绝整次请求（fail-closed，防多记录部分投毒）
        let candidates = ips(&["8.8.8.8", "10.0.0.1"]);
        assert!(pin_decision("mixed.example.com", &candidates).is_err());

        // IPv4-mapped IPv6 云元数据地址同样触发 fail-closed
        let mapped = ips(&["::ffff:169.254.169.254"]);
        assert!(pin_decision("rebind.example.com", &mapped).is_err());
    }

    #[test]
    fn empty_resolution_fails_closed() {
        assert!(pin_decision("no-record.example.com", &[]).is_err());
    }

    #[test]
    fn host_port_extracts_defaults() {
        let (host, port) = host_port_of("https://example.com/x").expect("https");
        assert_eq!((host.as_str(), port), ("example.com", 443));
        let (host, port) = host_port_of("http://example.com:8080/x").expect("http port");
        assert_eq!((host.as_str(), port), ("example.com", 8080));
    }
}

#[allow(clippy::pedantic)]
mod fetch_integration_tests {
    use super::*;

    fn make_ctx() -> ToolContext {
        ToolContext::new("/tmp/proj".into(), "test".to_string())
    }

    /// 提取 `ToolResult` 文本内容（测试辅助）。
    fn result_text(result: &ToolResult) -> &str {
        match &result.content {
            ToolContent::Text(t) => t,
            _ => "",
        }
    }

    #[tokio::test]
    async fn execute_missing_url_returns_invalid_input() {
        let tool = WebFetch::new();
        let result = tool.execute(serde_json::json!({}), &make_ctx()).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn execute_url_not_string_returns_invalid_input() {
        let tool = WebFetch::new();
        let result = tool
            .execute(serde_json::json!({"url": 123}), &make_ctx())
            .await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn execute_ssrf_rejects_private_ip() {
        let tool = WebFetch::new();
        let result = tool
            .execute(serde_json::json!({"url": "http://127.0.0.1/"}), &make_ctx())
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn execute_ssrf_rejects_non_http_scheme() {
        let tool = WebFetch::new();
        let result = tool
            .execute(
                serde_json::json!({"url": "ftp://example.com/"}),
                &make_ctx(),
            )
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn execute_side_effect_is_network() {
        let tool = WebFetch::new();
        assert_eq!(tool.side_effect(), SideEffect::Network);
    }

    #[test]
    fn execute_schema_has_correct_name() {
        let tool = WebFetch::new();
        assert_eq!(tool.name(), "web.fetch");
    }

    #[test]
    fn execute_default_equals_new() {
        let a = WebFetch::new();
        let b = WebFetch::default();
        assert_eq!(a.name(), b.name());
        assert_eq!(a.schema().name, b.schema().name);
    }

    #[tokio::test]
    async fn html_content_converts_to_markdown() {
        let server = MockServer::start().await;
        let html = "<html><head><title>T</title></head>\
                    <body><h1>Hello</h1><p>World</p></body></html>";
        Mock::given(method("GET"))
            .and(path("/page"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(html.as_bytes().to_owned(), "text/html; charset=utf-8"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/page", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        assert!(!result.is_error);
        let text = result_text(&result);
        assert!(text.contains("Hello"));
        assert!(text.contains("World"));
        assert!(!text.contains("<h1>"));
        assert!(!text.contains("<p>"));
    }

    #[tokio::test]
    async fn plain_text_returned_as_is() {
        let server = MockServer::start().await;
        let body = "just plain text\nline two";
        Mock::given(method("GET"))
            .and(path("/raw"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/raw", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert_eq!(text, body);
    }

    #[tokio::test]
    async fn json_content_returned_as_is() {
        let server = MockServer::start().await;
        let body = r#"{"key":"value","n":42}"#;
        Mock::given(method("GET"))
            .and(path("/api"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(body.as_bytes().to_owned(), "application/json"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/api", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert!(text.contains(r#""key":"value""#));
        assert!(text.contains("42"));
    }

    #[tokio::test]
    async fn missing_content_type_returns_body_as_text() {
        let server = MockServer::start().await;
        let body = "no content type header";
        Mock::given(method("GET"))
            .and(path("/no-ct"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_owned(), ""))
            .mount(&server)
            .await;

        let url = format!("{}/no-ct", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert_eq!(text, body);
    }

    #[tokio::test]
    async fn non_success_status_returns_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/notfound"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let url = format!("{}/notfound", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            ToolError::Exec(msg) => assert!(msg.contains("404")),
            other => panic!("expected Exec error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_error_returns_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/err"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let url = format!("{}/err", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn large_body_truncated_to_max_bytes() {
        let server = MockServer::start().await;
        let body = "A".repeat(4 * 1024);
        Mock::given(method("GET"))
            .and(path("/big"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/big", server.uri());
        let result = fetch_and_convert(&url, 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert!(
            text.len() <= 1024,
            "截断后不应超过 max_bytes: {}",
            text.len()
        );
        assert!(text.starts_with('A'));
        assert!(text.ends_with("\n...[output truncated]"));
    }

    #[tokio::test]
    async fn oversized_body_capped_at_limit_with_metadata() {
        let server = MockServer::start().await;
        let body = "B".repeat(2 * 1024 * 1024);
        Mock::given(method("GET"))
            .and(path("/huge"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/huge", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        assert!(result.metadata.truncated, "超限应标注 truncated");
        match &result.content {
            ToolContent::Text(t) => {
                assert!(
                    t.len() <= 1024 * 1024 + 1024,
                    "响应体应被限制在 body 上限内: {}",
                    t.len()
                );
                assert!(t.starts_with('B'));
            }
            other => panic!("expected text content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn small_body_not_marked_truncated() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/small"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"tiny".to_vec(), "text/plain"))
            .mount(&server)
            .await;
        let url = format!("{}/small", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        assert!(!result.metadata.truncated);
    }

    #[tokio::test]
    async fn sends_user_agent_header() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ua"))
            .and(header(
                "User-Agent",
                concat!("minicoding/", env!("CARGO_PKG_VERSION")),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("ok".as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/ua", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed (UA matched)");
        assert!(!result.is_error);
    }

    #[tokio::test]
    async fn follows_redirects_up_to_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/redir"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/target"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/target"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("redirected content".as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/redir", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should follow redirect");
        let text = result_text(&result);
        assert_eq!(text, "redirected content");
    }

    #[tokio::test]
    async fn empty_body_returns_empty_text() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/empty"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("".as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/empty", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        assert_eq!(result_text(&result), "");
        assert!(!result.is_error);
    }

    #[tokio::test]
    async fn html_with_complex_structure_converts() {
        let server = MockServer::start().await;
        let html = "<html><body>\
                    <h2>Title</h2>\
                    <ul><li>Item 1</li><li>Item 2</li></ul>\
                    <a href=\"https://example.com\">link</a>\
                    <pre><code>let x = 1;</code></pre>\
                    </body></html>";
        Mock::given(method("GET"))
            .and(path("/complex"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(html.as_bytes().to_owned(), "text/html"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/complex", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert!(text.contains("Title"));
        assert!(text.contains("Item 1"));
        assert!(text.contains("Item 2"));
        assert!(text.contains("link"));
        assert!(text.contains("let x = 1;"));
    }

    #[tokio::test]
    async fn xhtml_content_type_converts_to_markdown() {
        let server = MockServer::start().await;
        let html = "<html><body><h1>XHTML</h1></body></html>";
        Mock::given(method("GET"))
            .and(path("/xhtml"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(html.as_bytes().to_owned(), "application/xhtml+xml"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/xhtml", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert!(text.contains("XHTML"));
        assert!(!text.contains("<h1>"));
    }

    #[tokio::test]
    async fn xml_content_type_not_treated_as_html() {
        let server = MockServer::start().await;
        let xml = "<root><item>XML</item></root>";
        Mock::given(method("GET"))
            .and(path("/xml"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(xml.as_bytes().to_owned(), "application/xml"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/xml", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert!(text.contains("<item>XML</item>"));
    }

    #[tokio::test]
    async fn html_with_charset_in_content_type_converts() {
        let server = MockServer::start().await;
        let html = "<html><body><h1>Test</h1></body></html>";
        Mock::given(method("GET"))
            .and(path("/charset"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(html.as_bytes().to_owned(), "text/html; charset=iso-8859-1"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/charset", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert!(text.contains("Test"));
        assert!(!text.contains("<h1>"));
    }
}
