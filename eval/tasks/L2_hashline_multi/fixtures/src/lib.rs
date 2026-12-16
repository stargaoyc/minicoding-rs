pub struct TokenBucket {
    capacity: u64,
    tokens: u64,
    refill_per_sec: u64,
}

impl TokenBucket {
    pub fn new(capacity: u64, refill_per_sec: u64) -> Self {
        Self {
            capacity,
            // BUG 1: should start full at `capacity`, not 0
            tokens: 0,
            refill_per_sec,
        }
    }

    pub fn refill(&mut self, elapsed_secs: u64) {
        let added = elapsed_secs.saturating_mul(self.refill_per_sec);
        // BUG 2: should cap at `self.capacity` instead of unbounded saturating_add
        self.tokens = self.tokens.saturating_add(added);
    }

    pub fn try_consume(&mut self, cost: u64) -> bool {
        // BUG 3: should allow `self.tokens >= cost`, not strict `>`
        if self.tokens > cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }

    pub fn available(&self) -> u64 {
        self.tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_full_and_allows_exact_capacity_consume() {
        let mut tb = TokenBucket::new(10, 2);
        assert_eq!(tb.available(), 10);
        assert!(tb.try_consume(10));
        assert_eq!(tb.available(), 0);
        assert!(!tb.try_consume(1));
    }

    #[test]
    fn refill_caps_at_capacity() {
        let mut tb = TokenBucket::new(10, 3);
        assert!(tb.try_consume(8));
        tb.refill(10);
        assert_eq!(tb.available(), 10);
    }
}
