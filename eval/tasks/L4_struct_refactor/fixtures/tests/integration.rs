use eval_struct_refactor::{client::Client, ClientConfig};

#[test]
fn client_uses_default_and_custom_timeout() {
    let default_cfg = ClientConfig::default();
    let c1 = Client::new(default_cfg);
    assert_eq!(c1.effective_timeout_ms(), 5_000);

    let custom_cfg = ClientConfig {
        endpoint: "https://custom.local".to_string(),
        max_retries: 1,
        timeout_ms: 12_000,
    };
    let c2 = Client::new(custom_cfg);
    assert_eq!(c2.endpoint(), "https://custom.local");
    assert_eq!(c2.effective_timeout_ms(), 12_000);
}
