import unittest

from limiter import SlidingWindowLimiter


class TestSlidingWindowLimiter(unittest.TestCase):
    def test_enforces_exact_quota(self) -> None:
        lim = SlidingWindowLimiter(max_requests=2, window_sec=10.0)
        self.assertTrue(lim.allow("u1", 100.0))
        self.assertTrue(lim.allow("u1", 101.0))
        self.assertFalse(lim.allow("u1", 102.0))
        self.assertEqual(lim.remaining("u1", 102.0), 0)

    def test_expires_exact_window_boundary(self) -> None:
        lim = SlidingWindowLimiter(max_requests=1, window_sec=5.0)
        self.assertTrue(lim.allow("u1", 10.0))
        self.assertFalse(lim.allow("u1", 14.9))
        self.assertTrue(lim.allow("u1", 15.0))

    def test_isolates_independent_keys(self) -> None:
        lim = SlidingWindowLimiter(max_requests=1, window_sec=10.0)
        self.assertTrue(lim.allow("a", 1.0))
        self.assertFalse(lim.allow("a", 2.0))
        self.assertTrue(lim.allow("b", 2.0))


if __name__ == "__main__":
    unittest.main()
