/// Truncate `s` to at most `max_bytes` UTF-8 bytes without panicking on multi-byte boundaries.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    // BUG: raw byte slice panics on multi-byte UTF-8 characters
    &s[..max_bytes]
}

/// Return 1-based inclusive line slice `[start_line..=end_line]`.
pub fn slice_lines<'a>(text: &'a str, start_line: usize, end_line: usize) -> Vec<&'a str> {
    if start_line == 0 || end_line < start_line {
        return Vec::new();
    }
    // BUG: off-by-one (skips start_line instead of start_line - 1, excludes end_line)
    text.lines()
        .skip(start_line)
        .take(end_line - start_line)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_multibyte_utf8_and_inclusive_lines() {
        assert_eq!(truncate_utf8("你好世界", 4), "你");
        assert_eq!(truncate_utf8("你好世界", 6), "你好");
        assert_eq!(truncate_utf8("ascii", 3), "asc");

        let body = "L1\nL2\nL3\nL4";
        assert_eq!(slice_lines(body, 2, 3), vec!["L2", "L3"]);
        assert_eq!(slice_lines(body, 1, 1), vec!["L1"]);
    }
}
