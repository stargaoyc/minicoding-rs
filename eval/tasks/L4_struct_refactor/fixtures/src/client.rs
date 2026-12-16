use crate::ClientConfig;

pub struct Client {
    config: ClientConfig,
}

impl Client {
    pub fn new(config: ClientConfig) -> Self {
        Self { config }
    }

    pub fn endpoint(&self) -> &str {
        &self.config.endpoint
    }

    pub fn effective_timeout_ms(&self) -> u64 {
        0
    }
}
