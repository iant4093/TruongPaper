//! Short, deduplicated, capped list of things a scene could not draw as authored.

/// Most diagnostics kept per scene.
pub const MAX_DIAGNOSTICS: usize = 50;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct DiagnosticsLog {
    items: Vec<String>,
}

impl DiagnosticsLog {
    /// Adds `msg` unless it is empty, already present or the cap is reached. Overlong
    /// messages are truncated so a pathological path or shader dump cannot bloat the log.
    pub fn push(&mut self, msg: impl Into<String>) {
        let mut msg = msg.into();
        // Cap/empty/dedupe checks come before truncation+shrink: once
        // the log is full (or the message is a duplicate), truncating
        // and shrinking a throwaway overlong buffer is pure waste.
        if msg.is_empty() || self.items.len() >= MAX_DIAGNOSTICS || self.items.contains(&msg) {
            return;
        }
        if msg.len() > 1024 {
            let mut end = 1024;
            while !msg.is_char_boundary(end) {
                end -= 1;
            }
            // The truncated form may already be logged (the exact-match
            // check above compared against the untruncated text).
            if self.items.iter().any(|s| {
                s.len() == end + '…'.len_utf8()
                    && s.starts_with(&msg[..end])
                    && s.as_bytes().get(end..) == Some("…".as_bytes())
            }) {
                return;
            }
            msg.truncate(end);
            msg.push('…');
            // `truncate` keeps the original capacity: shrink so a
            // pathological overlong message does not retain its full-size
            // buffer for the log's lifetime (50 entries).
            if msg.capacity() > msg.len() {
                msg.shrink_to_fit();
            }
        }
        self.items.push(msg);
    }

    pub fn extend<I: IntoIterator<Item = String>>(&mut self, msgs: I) {
        for m in msgs {
            if self.items.len() >= MAX_DIAGNOSTICS {
                break;
            }
            self.push(m);
        }
    }

    pub fn as_slice(&self) -> &[String] {
        &self.items
    }

    pub fn to_vec(&self) -> Vec<String> {
        self.items.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupes_and_caps() {
        let mut d = DiagnosticsLog::default();
        d.push("a");
        d.push("a");
        d.push("");
        assert_eq!(d.as_slice(), ["a"]);
        d.extend((0..100).map(|i| format!("m{i}")));
        assert_eq!(d.as_slice().len(), MAX_DIAGNOSTICS);
        assert_eq!(d.as_slice()[0], "a");
    }

    #[test]
    fn truncated_dedupe_requires_ellipsis_suffix() {
        // A stored message with the same 1024-byte prefix and length
        // but a different 3-byte suffix is not the truncated form:
        // the overlong push must not dedupe against it.
        let mut d2 = DiagnosticsLog::default();
        d2.items.push(format!("{}abc", "x".repeat(1024)));
        d2.push("x".repeat(2000));
        assert_eq!(d2.as_slice().len(), 2, "{:?}", d2.as_slice());
        // …and the true truncated duplicate still dedupes.
        let mut d3 = DiagnosticsLog::default();
        d3.push("y".repeat(2000));
        d3.push("y".repeat(3000));
        assert_eq!(d3.as_slice().len(), 1);
    }
}
