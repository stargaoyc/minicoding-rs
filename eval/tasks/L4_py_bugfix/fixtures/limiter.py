"""Sliding-window per-key rate limiter (eval fixture with 2 intentional bugs)."""

from collections import deque


class SlidingWindowLimiter:
    def __init__(self, max_requests: int, window_sec: float) -> None:
        if max_requests <= 0 or window_sec <= 0:
            raise ValueError("max_requests and window_sec must be positive")
        self.max_requests = max_requests
        self.window_sec = window_sec
        self._buckets: dict[str, deque[float]] = {}

    def allow(self, key: str, now: float) -> bool:
        bucket = self._buckets.setdefault(key, deque())
        cutoff = now - self.window_sec
        # BUG 1: `<` leaves events exactly at `now - window_sec` unexpired
        while bucket and bucket[0] < cutoff:
            bucket.popleft()
        # BUG 2: `>` permits `max_requests + 1` events before rejecting
        if len(bucket) > self.max_requests:
            return False
        bucket.append(now)
        return True

    def remaining(self, key: str, now: float) -> int:
        bucket = self._buckets.get(key)
        if not bucket:
            return self.max_requests
        cutoff = now - self.window_sec
        active = sum(1 for ts in bucket if ts > cutoff)
        return max(0, self.max_requests - active)
