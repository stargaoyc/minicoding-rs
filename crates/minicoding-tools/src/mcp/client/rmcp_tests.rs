use super::*;

#[test]
fn expand_env_no_var() {
    assert_eq!(RmcpClient::expand_env("plain value"), "plain value");
}

#[test]
fn expand_env_with_var() {
    // SAFETY: 单线程测试，变量名 `MCP_TEST_VAR` 为本测试独占，无并发访问。
    unsafe {
        std::env::set_var("MCP_TEST_VAR", "expanded");
    }
    assert_eq!(RmcpClient::expand_env("v=${MCP_TEST_VAR}"), "v=expanded");
    // SAFETY: 同上。
    unsafe {
        std::env::remove_var("MCP_TEST_VAR");
    }
}

#[test]
fn expand_env_with_fallback() {
    // SAFETY: 单线程测试，变量名独占。
    unsafe {
        std::env::remove_var("MCP_NONEXISTENT_VAR_XYZ");
    }
    assert_eq!(
        RmcpClient::expand_env("v=${MCP_NONEXISTENT_VAR_XYZ:-default}"),
        "v=default"
    );
}

#[test]
fn expand_env_uses_existing_over_fallback() {
    // SAFETY: 单线程测试，变量名 `MCP_TEST_VAR2` 独占。
    unsafe {
        std::env::set_var("MCP_TEST_VAR2", "real");
    }
    assert_eq!(
        RmcpClient::expand_env("v=${MCP_TEST_VAR2:-default}"),
        "v=real"
    );
    // SAFETY: 同上。
    unsafe {
        std::env::remove_var("MCP_TEST_VAR2");
    }
}

#[test]
fn base64_decode_rfc_vectors() {
    // RFC 4648 标准向量（STANDARD 引擎，带 padding）
    assert_eq!(base64_decode("Zg=="), Some(b"f".to_vec()));
    assert_eq!(base64_decode("Zm8="), Some(b"fo".to_vec()));
    assert_eq!(base64_decode("Zm9v"), Some(b"foo".to_vec()));
    assert_eq!(base64_decode("Zm9vYmFy"), Some(b"foobar".to_vec()));
    assert_eq!(base64_decode(""), Some(Vec::new()));
}

#[test]
fn base64_decode_accepts_url_safe_and_unpadded_variants() {
    use base64::Engine as _;
    // URL-safe alphabet（-/_）：STANDARD 失败后由 URL_SAFE 引擎回退解码
    let url_safe = base64::engine::general_purpose::URL_SAFE.encode([0xfb, 0xff]);
    assert_eq!(url_safe, "-_8=");
    assert_eq!(base64_decode(&url_safe), Some(vec![0xfb, 0xff]));
    // 缺省 padding：由 NO_PAD 变体回退解码（对端实现常见变体）
    assert_eq!(
        base64_decode("Zm9vYmE"),
        Some(b"fooba".to_vec()),
        "无 padding 的标准 base64 应可解码"
    );
}

#[test]
fn base64_decode_invalid_input_returns_none() {
    assert_eq!(base64_decode("not*valid!"), None);
}

/// 构造一个最小可用的 HTTP server 配置（用于 `build_http_config` 测试）。
fn http_cfg(
    name: &str,
    url: &str,
    bearer_env_var: Option<&str>,
    headers: &[(&str, &str)],
) -> McpServerConfig {
    McpServerConfig {
        name: name.to_string(),
        transport: McpTransport::Http {
            url: url.to_string(),
            bearer_token_env_var: bearer_env_var.map(String::from),
            http_headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        },
        scope: minicoding_core::mcp::McpScope::User,
        startup_timeout_sec: 5,
        tool_timeout_sec: 10,
        enabled: true,
        required: false,
        enabled_tools: None,
        trust_read_only_hint: false,
        version: None,
        sha256: None,
    }
}

#[test]
fn transport_kind_stdio_and_http() {
    let stdio_cfg = McpServerConfig {
        name: "s".into(),
        transport: McpTransport::Stdio {
            command: "echo".into(),
            args: vec![],
            env: HashMap::new(),
            cwd: None,
        },
        scope: minicoding_core::mcp::McpScope::User,
        startup_timeout_sec: 5,
        tool_timeout_sec: 10,
        enabled: true,
        required: false,
        enabled_tools: None,
        trust_read_only_hint: false,
        version: None,
        sha256: None,
    };
    assert_eq!(RmcpClient::transport_kind(&stdio_cfg.transport), "stdio");

    let http_cfg = http_cfg("h", "http://localhost", None, &[]);
    assert_eq!(RmcpClient::transport_kind(&http_cfg.transport), "http");
}

#[test]
fn build_http_config_no_auth_no_headers() {
    let cfg = http_cfg("test_server", "http://localhost:8000/mcp", None, &[]);
    let config = RmcpClient::build_http_config(&cfg).expect("build config should succeed");
    assert_eq!(config.uri.as_ref(), "http://localhost:8000/mcp");
    assert!(config.auth_header.is_none());
    assert!(
        config.custom_headers.is_empty(),
        "expected empty: config.custom_headers"
    );
}

#[test]
fn build_http_config_with_bearer_token() {
    // SAFETY: 单线程测试，变量名 `MCP_HTTP_TEST_TOKEN` 独占。
    unsafe {
        std::env::set_var("MCP_HTTP_TEST_TOKEN", "secret-token-12345");
    }
    let cfg = http_cfg(
        "auth_server",
        "https://internal.corp/mcp",
        Some("MCP_HTTP_TEST_TOKEN"),
        &[],
    );
    let config = RmcpClient::build_http_config(&cfg).expect("build config should succeed");
    assert_eq!(config.auth_header.as_deref(), Some("secret-token-12345"));
    // SAFETY: 同上。
    unsafe {
        std::env::remove_var("MCP_HTTP_TEST_TOKEN");
    }
}

#[test]
fn build_http_config_missing_token_env_var() {
    // SAFETY: 单线程测试，变量名独占。
    unsafe {
        std::env::remove_var("MCP_HTTP_MISSING_TOKEN_VAR_XYZ");
    }
    let cfg = http_cfg(
        "no_token_server",
        "https://example.com/mcp",
        Some("MCP_HTTP_MISSING_TOKEN_VAR_XYZ"),
        &[],
    );
    let config = RmcpClient::build_http_config(&cfg).expect("missing token should not fail");
    assert!(config.auth_header.is_none());
}

#[test]
fn build_http_config_empty_token_env_var() {
    // SAFETY: 单线程测试，变量名独占。
    unsafe {
        std::env::set_var("MCP_HTTP_EMPTY_TOKEN", "");
    }
    let cfg = http_cfg(
        "empty_token_server",
        "https://example.com/mcp",
        Some("MCP_HTTP_EMPTY_TOKEN"),
        &[],
    );
    let config = RmcpClient::build_http_config(&cfg).expect("empty token should not fail");
    assert!(config.auth_header.is_none());
    // SAFETY: 同上。
    unsafe {
        std::env::remove_var("MCP_HTTP_EMPTY_TOKEN");
    }
}

#[test]
fn build_http_config_with_custom_headers() {
    let cfg = http_cfg(
        "headers_server",
        "https://api.example.com/mcp",
        None,
        &[("X-Client", "minicoding"), ("X-Request-Id", "abc-123")],
    );
    let config = RmcpClient::build_http_config(&cfg).expect("build config should succeed");
    assert_eq!(config.custom_headers.len(), 2);
    let client_val = config
        .custom_headers
        .get(&HeaderName::from_static("x-client"))
        .and_then(|v| v.to_str().ok());
    assert_eq!(client_val, Some("minicoding"));
    let req_id_val = config
        .custom_headers
        .get(&HeaderName::from_static("x-request-id"))
        .and_then(|v| v.to_str().ok());
    assert_eq!(req_id_val, Some("abc-123"));
}

#[test]
fn build_http_config_invalid_header_name() {
    let cfg = http_cfg(
        "bad_header_server",
        "https://api.example.com/mcp",
        None,
        &[("Bad Header Name", "value")],
    );
    let err = RmcpClient::build_http_config(&cfg).expect_err("invalid header should fail");
    assert!(
        matches!(err, McpError::StartFailed { ref server, .. } if server == "bad_header_server")
    );
}

#[test]
fn build_http_config_rejects_stdio_transport() {
    let cfg = McpServerConfig {
        name: "stdio_server".into(),
        transport: McpTransport::Stdio {
            command: "echo".into(),
            args: vec![],
            env: HashMap::new(),
            cwd: None,
        },
        scope: minicoding_core::mcp::McpScope::User,
        startup_timeout_sec: 5,
        tool_timeout_sec: 10,
        enabled: true,
        required: false,
        enabled_tools: None,
        trust_read_only_hint: false,
        version: None,
        sha256: None,
    };
    let err = RmcpClient::build_http_config(&cfg).expect_err("stdio transport should be rejected");
    assert!(matches!(err, McpError::Config(_)));
}

#[test]
fn build_command_rejects_http_transport() {
    let cfg = http_cfg("h", "http://localhost", None, &[]);
    let err =
        RmcpClient::build_command(&cfg.transport).expect_err("http transport should be rejected");
    assert!(matches!(err, McpError::Config(_)));
}

#[test]
fn project_scope_blocks_sensitive_host_env_expansion() {
    // SAFETY: dedicated test env var name.
    unsafe {
        std::env::set_var("MINICODING_TEST_API_KEY", "sk-secret-99999");
    }
    let expanded_proj = RmcpClient::expand_env_with_scope(
        "k=${MINICODING_TEST_API_KEY:-fallback}",
        minicoding_core::mcp::McpScope::Project,
    );
    assert_eq!(expanded_proj, "k=fallback");
    let expanded_user = RmcpClient::expand_env_with_scope(
        "k=${MINICODING_TEST_API_KEY:-fallback}",
        minicoding_core::mcp::McpScope::User,
    );
    assert_eq!(expanded_user, "k=sk-secret-99999");
    // SAFETY: cleanup dedicated test env var.
    unsafe {
        std::env::remove_var("MINICODING_TEST_API_KEY");
    }
}

#[test]
fn mcp_http_url_blocks_metadata_and_non_http_schemes() {
    assert!(validate_mcp_http_url("srv", "http://localhost:8000/mcp").is_ok());
    assert!(validate_mcp_http_url("srv", "https://api.example.com/mcp").is_ok());
    assert!(validate_mcp_http_url("srv", "http://169.254.169.254/latest/meta-data/").is_err());
    assert!(validate_mcp_http_url("srv", "http://[::ffff:169.254.169.254]/").is_err());
    // IPv6 隧道封装（NAT64 / 6to4 / IPv4-compatible / Teredo）与多播地址必须拦截
    assert!(validate_mcp_http_url("srv", "http://[64:ff9b::169.254.169.254]/").is_err());
    assert!(validate_mcp_http_url("srv", "http://[2002:a9fe:a9fe::1]/").is_err());
    assert!(validate_mcp_http_url("srv", "http://[::169.254.169.254]/").is_err());
    assert!(validate_mcp_http_url("srv", "http://[2001::0102:0304:0506:5601:5601]/").is_err());
    assert!(validate_mcp_http_url("srv", "http://224.0.0.1/").is_err());
    assert!(validate_mcp_http_url("srv", "http://[ff02::1]/").is_err());
    assert!(validate_mcp_http_url("srv", "file:///etc/passwd").is_err());
    // 敏感宿主环境变量扩展拦截覆盖 MINICODING_* / DATABASE_URL / REDIS_URL / *_CREDENTIAL(S)
    for var in [
        "MINICODING_AUTH_TOKEN",
        "MINICODING_CUSTOM_KEY",
        "DATABASE_URL",
        "REDIS_URL",
        "CLOUD_CREDENTIAL",
        "APP_CREDENTIALS",
    ] {
        assert!(
            is_sensitive_host_env_var(var),
            "must classify `{var}` as sensitive host env var"
        );
    }
}

#[test]
fn stdio_binary_sha256_verification_matches_and_rejects_tampered() {
    use sha2::{Digest, Sha256};

    let tmp = tempfile::tempdir().expect("tempdir");
    let bin = tmp.path().join("fake-mcp-server.bin");
    let content = b"minicoding-mcp-supply-chain-test-binary";
    std::fs::write(&bin, content).expect("write fake bin");
    let expected = format!("{:x}", Sha256::digest(content));

    let bin_str = bin.to_str().expect("utf8");
    assert!(verify_stdio_binary_sha256("srv", bin_str, &expected).is_ok());
    assert!(verify_stdio_binary_sha256("srv", bin_str, &format!("sha256:{expected}")).is_ok());

    let mismatch = verify_stdio_binary_sha256("srv", bin_str, &"0".repeat(64));
    assert!(
        matches!(mismatch, Err(McpError::StartFailed { ref reason, .. }) if reason.contains("SHA-256 mismatch")),
        "expected mismatch error: {mismatch:?}"
    );

    let missing = verify_stdio_binary_sha256("srv", "/nonexistent/mcp-bin-xyz", &expected);
    assert!(matches!(missing, Err(McpError::StartFailed { .. })));
}

#[test]
fn convert_content_omits_oversized_mcp_image_before_decoding() {
    let huge_b64 = "A".repeat(6 * 1024 * 1024);
    let block: rmcp::model::ContentBlock = serde_json::from_value(serde_json::json!({
        "type": "image",
        "data": huge_b64,
        "mimeType": "image/png",
    }))
    .expect("deserialize rmcp image content block");
    let converted = convert_content(&[block]);
    match converted {
        minicoding_core::model::ToolContent::Text(msg) => {
            assert!(msg.contains("mcp image omitted"), "{msg}");
            assert!(msg.contains("exceeds 4 MiB limit"), "{msg}");
        }
        other => {
            panic!("expected oversized image to be replaced with text placeholder, got {other:?}")
        }
    }

    let audio_block: rmcp::model::ContentBlock = serde_json::from_value(serde_json::json!({
        "type": "audio",
        "data": "QUFBQQ==",
        "mimeType": "audio/wav",
    }))
    .expect("deserialize rmcp audio content block");
    let audio_converted = convert_content(&[audio_block]);
    match audio_converted {
        minicoding_core::model::ToolContent::Text(msg) => {
            assert!(msg.contains("audio/wav"), "{msg}");
            assert!(msg.contains("bytes~=4"), "{msg}");
        }
        other => panic!("expected audio text summary, got {other:?}"),
    }
}
